//go:build linux && (amd64 || arm64)

package main

import (
	"bufio"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/cilium/ebpf"
	"github.com/cilium/ebpf/ringbuf"

	"github.com/dotnetpower/agent-tokenomics/profiler/ebpf/internal/httpasm"
	"github.com/dotnetpower/agent-tokenomics/profiler/ebpf/internal/inspect"
	"github.com/dotnetpower/agent-tokenomics/profiler/ebpf/internal/tap"
)

const maxAttachTries = 120 // rescans (about a minute) before giving up on a selected process

type selector struct {
	pids  map[int]bool
	comms []string
	all   bool
}

var ignoredInAll = map[string]bool{
	"snapd": true, "dockerd": true, "containerd": true, "containerd-shim": true,
	"clamd": true, "freshclam": true, "redpanda": true, "esbuild": true, "ruff": true,
	"postgres": true, "copilot": true, "ssh": true, "sshd": true,
}

func (s selector) match(p inspect.Process) bool {
	if s.pids[p.PID] {
		return true
	}
	if s.all {
		if ignoredInAll[p.Comm] || strings.Contains(p.Exe, "/.vscode-server/") || strings.Contains(p.Cmdline, "/.vscode-server/") {
			return false
		}
		return true
	}
	hay := strings.ToLower(p.Comm + " " + p.Exe + " " + p.Cwd + " " + p.Container + " " + p.Cmdline)
	for _, c := range s.comms {
		if strings.Contains(hay, c) {
			return true
		}
	}
	return false
}

type outLine struct {
	Source   string  `json:"source"`
	TS       float64 `json:"ts"`
	PID      uint32  `json:"pid"`
	Comm     string  `json:"comm"`
	Host     string  `json:"host"`
	Path     string  `json:"path"`
	Request  string  `json:"request"`
	Response string  `json:"response"`
	SSE      bool    `json:"sse"`
	Status   int     `json:"status"`
	TTFBMs   float64 `json:"ttfb_ms"`
	Latency  float64 `json:"latency_ms"`
}

func runTrace(args []string) {
	fs := flag.NewFlagSet("trace", flag.ExitOnError)
	pidList := fs.String("pid", "", "comma-separated PIDs to watch")
	commList := fs.String("comm", "", "comma-separated substrings matched against process name, path and command line")
	all := fs.Bool("all", false, "watch every process the helper can attach to (captures all TLS traffic it can parse; see the privacy notes)")
	duration := fs.Duration("duration", 0, "stop after this long (0 = until interrupted)")
	idle := fs.Duration("idle", 2*time.Second, "treat a response as finished after this much silence")
	exitOnEOF := fs.Bool("exit-on-stdin-eof", false, "exit (and remove all probes) when stdin closes; used by the Python launcher")
	ignorePID := fs.Uint("ignore-pid", 0, "PID to ignore (used by the Python gateway so its own outbound traffic is not recorded twice)")
	crashAfter := fs.Duration("crash-after", 0, "testing only: SIGKILL this process after the delay, to check that the kernel removes the probes")
	noPlain := fs.Bool("no-plain", false, "only observe TLS libraries; skip the syscall probes for cleartext HTTP")
	noContent := fs.Bool("no-content", false, "omit plaintext request/response bodies from helper stdout JSON")
	debugUnmatched := fs.Bool("debug-unmatched", false, "testing only: log the first bytes of writes that do not start an HTTP POST")
	debug := fs.Bool("debug", false, "print the full eBPF verifier log when the program fails to load")
	verbose := fs.Bool("verbose", false, "log connections that were ignored and why")
	dump := fs.Bool("dump-events", false, "log every captured chunk (debugging; prints the first bytes of plaintext)")
	_ = fs.Parse(args)

	sel := selector{pids: map[int]bool{}, all: *all}
	for _, f := range strings.Split(*pidList, ",") {
		if f = strings.TrimSpace(f); f != "" {
			n, err := strconv.Atoi(f)
			if err != nil {
				fatal("invalid --pid %q", f)
			}
			sel.pids[n] = true
		}
	}
	for _, f := range strings.Split(strings.ToLower(*commList), ",") {
		if f = strings.TrimSpace(f); f != "" {
			sel.comms = append(sel.comms, f)
		}
	}
	if !sel.all && len(sel.pids) == 0 && len(sel.comms) == 0 {
		fatal("choose what to watch: --pid, --comm or --all")
	}

	t, err := tap.New(tap.Options{WatchAll: sel.all, NoPlain: *noPlain, IgnorePID: uint32(*ignorePID), DebugUnmatched: *debugUnmatched})
	if err != nil {
		if *debug {
			var ve *ebpf.VerifierError
			if errors.As(err, &ve) {
				fmt.Fprintf(os.Stderr, "%+v\n", ve) // full verifier log
			}
		}
		if errors.Is(err, syscall.EPERM) || errors.Is(err, syscall.EACCES) || strings.Contains(err.Error(), "operation not permitted") {
			fatal("cannot load the eBPF program: %v\nrun it as root (for example through sudo) or grant CAP_BPF, CAP_PERFMON and CAP_SYS_RESOURCE", err)
		}
		fatal("%v", err)
	}
	out := bufio.NewWriter(os.Stdout)
	enc := json.NewEncoder(out)
	procComm := func(pid uint32, fallback string) string {
		if b, err := os.ReadFile(fmt.Sprintf("/proc/%d/comm", pid)); err == nil {
			if name := strings.TrimSpace(string(b)); name != "" {
				return name
			}
		}
		return fallback
	}
	asm := httpasm.New(func(e httpasm.Exchange) {
		reqBody, respBody := e.Request, e.Response
		if *noContent {
			reqBody, respBody = "", ""
		}
		_ = enc.Encode(outLine{
			Source: "ebpf", TS: float64(e.Time.UnixNano()) / 1e9, PID: e.PID, Comm: procComm(e.PID, e.Comm), Host: e.Host, Path: e.Path,
			Request: reqBody, Response: respBody, SSE: e.SSE, Status: e.Status, TTFBMs: e.TTFBMs, Latency: e.LatencyMs,
		})
		_ = out.Flush()
	}, *idle)

	asm.OnDone = func(pid uint32, ssl uint64) {
		if ssl&tap.PlainFlag != 0 {
			_ = t.ClearPlain(pid, uint32(ssl&0xffffffff))
		}
	}
	if *verbose {
		asm.Debug = logf
	}
	events := make(chan tap.Event, 4096)
	readerDone := make(chan struct{})
	go func() {
		defer close(readerDone)
		for {
			ev, err := t.Read()
			if err != nil {
				if errors.Is(err, ringbuf.ErrClosed) {
					return
				}
				continue
			}
			events <- ev
		}
	}()

	stop := make(chan struct{})
	sigs := make(chan os.Signal, 1)
	signal.Notify(sigs, os.Interrupt, syscall.SIGTERM)
	go func() { <-sigs; close(stop) }()
	if *exitOnEOF {
		go func() {
			_, _ = io.Copy(io.Discard, os.Stdin)
			select {
			case <-stop:
			default:
				close(stop)
			}
		}()
	}
	if *crashAfter > 0 {
		go func() { time.Sleep(*crashAfter); _ = syscall.Kill(os.Getpid(), syscall.SIGKILL) }()
	}
	var deadline <-chan time.Time
	if *duration > 0 {
		deadline = time.After(*duration)
	}

	scanner := inspect.NewScanner("/proc")
	self := os.Getpid()
	type pidState struct {
		sig      string
		tries    int
		done     bool
		watched  bool // plain-HTTP syscall probes look at this process
		cgroupID uint64
	}
	states := map[int]*pidState{}
	cgroupRefs := map[uint64]int{}
	maxTries := maxAttachTries
	if sel.all {
		maxTries = 10
	}
	scans := 0
	rescan := func() {
		scans++
		live := map[int]bool{}
		for _, pid := range scanner.PIDs() {
			live[pid] = true
			if pid == self || (*ignorePID != 0 && pid == int(*ignorePID)) {
				continue
			}
			sig := scanner.Signature(pid)
			st := states[pid]
			if st == nil || st.sig != sig { // new process, or it exec'd into something else
				st = &pidState{sig: sig}
				states[pid] = st
			}
			attached := t.IsAttached(pid) || st.watched
			if st.done && !(attached && scans%5 == 0) {
				continue
			}
			p := scanner.Process(pid)
			if !attached && !sel.match(p) {
				st.done = true
				continue
			}
			if !sel.all && !st.watched {
				if err := t.Watch(pid); err != nil && *verbose {
					logf("watch pid %d failed: %v", pid, err)
				}
				if p.CgroupID != 0 {
					if cgroupRefs[p.CgroupID] == 0 {
						if err := t.WatchCgroup(p.CgroupID); err != nil && *verbose {
							logf("watch cgroup %d failed: %v", p.CgroupID, err)
						}
					}
					cgroupRefs[p.CgroupID]++
					st.cgroupID = p.CgroupID
				}
				st.watched = true
			}
			if p.Attach != "yes" {
				if st.watched || sel.all {
					if st.tries == 0 && (!sel.all || *verbose) {
						logf("watching pid %d (%s) for plain HTTP (%s)", pid, p.Comm, firstNonEmpty(p.Note, "no TLS library visible yet"))
					}
					if st.tries++; st.tries >= maxTries {
						st.done = true
					}
					continue
				}
				if st.tries++; st.tries >= maxTries {
					st.done = true
					logf("pid %d (%s): not attachable: %s", pid, p.Comm, firstNonEmpty(p.Note, "no TLS library found"))
				}
				continue
			}
			added, err := t.Attach(p)
			if err != nil {
				if st.tries++; st.tries >= maxTries {
					st.done = true
					if !sel.all || *verbose {
						logf("pid %d (%s): attach failed: %v", pid, p.Comm, err)
					}
				}
			}
			if added > 0 && (!sel.all || *verbose) {
				logf("attached pid %d (%s)", pid, p.Comm)
			}
			if t.IsAttached(pid) || sel.all {
				st.done = true // re-checked every few scans for libraries loaded later
			}
		}
		for pid, st := range states {
			if !live[pid] {
				t.Detach(pid)
				_ = t.Unwatch(pid)
				if st.cgroupID != 0 {
					cgroupRefs[st.cgroupID]--
					if cgroupRefs[st.cgroupID] <= 0 {
						delete(cgroupRefs, st.cgroupID)
						_ = t.UnwatchCgroup(st.cgroupID)
					}
				}
				asm.ForgetPID(uint32(pid))
				delete(states, pid)
			}
		}
	}

	rescan()
	if sel.all {
		logf("watching all processes (%d TLS libraries/binaries hooked)", t.AttachedFiles())
	}
	logf("ready")
	tick := time.NewTicker(time.Second)
	defer tick.Stop()
	for running := true; running; {
		select {
		case ev := <-events:
			if ev.SSL&tap.DebugFlag != 0 && ev.SSL&tap.PlainFlag == 0 {
				logf("unmatched write pid=%d comm=%s fd=%d len=%d first=%q", ev.PID, ev.Comm, ev.SSL&0xffffffff, ev.Total, firstBytes(ev.Data, 32))
				continue
			}
			if *dump {
				logf("ev pid=%d tid=%d ssl=%#x dir=%d total=%d off=%d len=%d %q", ev.PID, ev.TID, ev.SSL, ev.Dir, ev.Total, ev.Off, len(ev.Data), firstBytes(ev.Data, 20))
			}
			asm.Feed(ev.PID, ev.Comm, ev.SSL, int(ev.Dir), ev.Data, ev.Time)
			if ev.Total > tap.MaxCapture && ev.Off+uint32(len(ev.Data)) >= tap.MaxCapture {
				asm.MarkDamaged(ev.PID, ev.SSL, int(ev.Dir))
			}
		case <-tick.C:
			if len(events) == 0 { // while behind, silence in the stream is not a finished response
				asm.Sweep(time.Now())
			}
			rescan()
		case <-stop:
			running = false
		case <-deadline:
			running = false
		}
	}
	dropped := t.Dropped()
	if *verbose {
		c := t.Counters()
		logf("plain-HTTP probe counters: seen=%d completed=%d marked=%d emitted=%d not_post=%d exit_unwatched=%d head_unreadable=%d", c[0], c[1], c[2], c[3], c[4], c[6], c[7])
	}
	t.CloseReader()
	// The reader goroutine may be blocked sending to a full channel, so keep consuming until it has stopped.
drain:
	for {
		select {
		case ev := <-events:
			asm.Feed(ev.PID, ev.Comm, ev.SSL, int(ev.Dir), ev.Data, ev.Time)
			if ev.Total > tap.MaxCapture && ev.Off+uint32(len(ev.Data)) >= tap.MaxCapture {
				asm.MarkDamaged(ev.PID, ev.SSL, int(ev.Dir))
			}
		case <-readerDone:
			break drain
		}
	}
	for len(events) > 0 {
		ev := <-events
		asm.Feed(ev.PID, ev.Comm, ev.SSL, int(ev.Dir), ev.Data, ev.Time)
		if ev.Total > tap.MaxCapture && ev.Off+uint32(len(ev.Data)) >= tap.MaxCapture {
			asm.MarkDamaged(ev.PID, ev.SSL, int(ev.Dir))
		}
	}
	asm.Close()
	_ = out.Flush()
	_ = os.Stdout.Close() // let callers reading stdout finish immediately while the kernel detaches probes
	closeStart := time.Now()
	t.Close()
	if *verbose {
		logf("probes detached in %s", time.Since(closeStart).Round(time.Millisecond))
	}
	s := asm.Stats
	logf("stopped: exchanges=%d ignored=%d non_http=%d incomplete=%d unreadable=%d kernel_dropped=%d",
		s.Exchanges, s.Ignored, s.NonHTTP, s.Incomplete, s.Unreadable, dropped)
}

func firstNonEmpty(a, b string) string {
	if a != "" {
		return a
	}
	return b
}

func logf(format string, a ...any) {
	fmt.Fprintf(os.Stderr, "tokprof-ebpf %s: "+format+"\n", append([]any{time.Now().Format("15:04:05.000")}, a...)...)
}

func fatal(format string, a ...any) {
	logf(format, a...)
	os.Exit(1)
}

func firstBytes(b []byte, n int) []byte {
	if len(b) > n {
		return b[:n]
	}
	return b
}

func runStatus() {
	n, err := tap.LoadedPrograms()
	if err != nil {
		fatal("%v (needs root or CAP_SYS_ADMIN/CAP_BPF)", err)
	}
	fmt.Printf("tokprof eBPF programs loaded in the kernel: %d\n", n)
}
