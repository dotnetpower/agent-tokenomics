use crate::counting::get_counter;
use crate::detect::{parse_url_parts, Detector, Verdict};
use crate::model::CallRecord;
use crate::parse_request::parse_request;
use crate::parse_response::{find_subslice, parse_response_body, SSEParser};
use crate::segment::{build_record, hash_text, BuildRecordArgs};
use crate::upstream::{connect_tcp_timeout, connect_via_proxy, make_upstream_tls_config, proxy_for};
use flate2::read::{DeflateDecoder, ZlibDecoder};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MAX_HEAD: usize = 64 * 1024;
pub const MAX_BODY: usize = 64 * 1024 * 1024;
pub const DEFAULT_AZURE_SUFFIXES: &[&str] = &[
    ".openai.azure.com",
    ".cognitiveservices.azure.com",
    ".services.ai.azure.com",
];

const HOP_BY_HOP: &[&str] = &[
    "connection",
    "proxy-connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
];

#[derive(Debug, Clone)]
pub struct Route {
    pub prefix: String,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub base_path: String,
}

impl Route {
    pub fn from_urls(prefix: &str, upstream: &str) -> Self {
        let (scheme, host, port, path) = parse_url_parts(upstream);
        Self {
            prefix: prefix.trim_end_matches('/').to_string(),
            scheme,
            host,
            port,
            base_path: path.trim_end_matches('/').to_string(),
        }
    }
}

pub fn parse_content_length(cl: Option<&str>) -> Option<usize> {
    let raw = cl?.trim();
    if raw.is_empty() {
        return None;
    }
    let mut parsed: Option<usize> = None;
    for part in raw.split(',') {
        let p = part.trim();
        let val = p.parse::<usize>().ok()?;
        match parsed {
            None => parsed = Some(val),
            Some(prev) if prev == val => {}
            Some(_) => return None, // reject conflicting Content-Length values
        }
    }
    parsed
}

pub struct BodyFramer {
    pub chunked: bool,
    pub remaining: Option<usize>,
    pub done: bool,
    pub malformed: bool,
    buf: Vec<u8>,
    pos: usize,
    chunk_left: usize,
    state: &'static str,
}

impl BodyFramer {
    pub fn new(headers: &HashMap<String, String>, no_body: bool) -> Self {
        let te = headers
            .get("transfer-encoding")
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let chunked = te.contains("chunked");
        let remaining = if chunked {
            None
        } else {
            parse_content_length(headers.get("content-length").map(|s| s.as_str()))
        };
        let done = no_body || remaining == Some(0);
        Self {
            chunked,
            remaining,
            done,
            malformed: false,
            buf: Vec::new(),
            pos: 0,
            chunk_left: 0,
            state: "size",
        }
    }

    pub fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        if self.done || data.is_empty() {
            return Vec::new();
        }
        if self.chunked {
            return self.feed_chunked(data);
        }
        if let Some(rem) = self.remaining {
            if data.len() <= rem {
                self.remaining = Some(rem - data.len());
                if self.remaining == Some(0) {
                    self.done = true;
                }
                return data.to_vec();
            }
            let take = data[..rem].to_vec();
            self.remaining = Some(0);
            self.done = true;
            return take;
        }
        data.to_vec()
    }

    fn feed_chunked(&mut self, data: &[u8]) -> Vec<u8> {
        if self.buf.len().saturating_sub(self.pos) + data.len() > MAX_BODY {
            self.done = true;
            self.buf.clear();
            self.pos = 0;
            return Vec::new();
        }
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        while self.pos < self.buf.len() {
            match self.state {
                "size" => {
                    let Some(rel_crlf) = find_subslice(&self.buf[self.pos..], b"\r\n") else {
                        if self.buf.len() - self.pos > 4096 {
                            self.done = true;
                        }
                        break;
                    };
                    let line_end = self.pos + rel_crlf;
                    let raw_line = &self.buf[self.pos..line_end];
                    let size_slice = match raw_line.iter().position(|&b| b == b';') {
                        Some(semi) => &raw_line[..semi],
                        None => raw_line,
                    };
                    self.pos = line_end + 2;
                    let size_str = std::str::from_utf8(size_slice).unwrap_or("").trim();
                    let Ok(sz) = usize::from_str_radix(size_str, 16) else {
                        self.malformed = true;
                        self.done = true;
                        break;
                    };
                    if sz > MAX_BODY {
                        self.malformed = true;
                        self.done = true;
                        break;
                    }
                    if sz == 0 {
                        self.state = "trailer";
                    } else {
                        self.chunk_left = sz;
                        self.state = "data";
                    }
                }
                "data" => {
                    let avail = self.buf.len() - self.pos;
                    if avail == 0 {
                        break;
                    }
                    let take = avail.min(self.chunk_left);
                    out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
                    self.pos += take;
                    self.chunk_left -= take;
                    if self.chunk_left == 0 {
                        self.state = "crlf";
                    }
                }
                "crlf" => {
                    if self.buf.len() - self.pos < 2 {
                        break;
                    }
                    self.pos += 2;
                    self.state = "size";
                }
                "trailer" => {
                    let Some(rel_crlf) = find_subslice(&self.buf[self.pos..], b"\r\n") else {
                        break;
                    };
                    let line_len = rel_crlf;
                    self.pos += rel_crlf + 2;
                    if line_len == 0 {
                        self.done = true;
                        break;
                    }
                }
                _ => break,
            }
        }
        if self.pos > 65_536 || self.pos == self.buf.len() {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        out
    }
}

fn decode_single_encoding(data: &[u8], enc: &str, cap: usize) -> Vec<u8> {
    if enc.is_empty() || enc == "identity" {
        return data.to_vec();
    }
    let limit = cap as u64 + 1;
    if enc.contains("gzip") {
        let mut dec = flate2::read::MultiGzDecoder::new(data).take(limit);
        let mut out = Vec::new();
        if dec.read_to_end(&mut out).is_ok() && !out.is_empty() {
            if out.len() > cap {
                out.truncate(cap);
            }
            return out;
        }
    } else if enc.contains("deflate") {
        let mut zdec = ZlibDecoder::new(data).take(limit);
        let mut out = Vec::new();
        if zdec.read_to_end(&mut out).is_ok() && !out.is_empty() {
            if out.len() > cap {
                out.truncate(cap);
            }
            return out;
        }
        out.clear();
        let mut rdec = DeflateDecoder::new(data).take(limit);
        if rdec.read_to_end(&mut out).is_ok() {
            if out.len() > cap {
                out.truncate(cap);
            }
            return out;
        }
    } else if enc.contains("br") {
        let mut dec = brotli::Decompressor::new(data, 4096).take(limit);
        let mut out = Vec::new();
        if dec.read_to_end(&mut out).is_ok() {
            if out.len() > cap {
                out.truncate(cap);
            }
            return out;
        }
    } else if enc.contains("zstd") {
        if let Ok(dec) = ruzstd::StreamingDecoder::new(data) {
            let mut out = Vec::new();
            if dec.take(limit).read_to_end(&mut out).is_ok() {
                if out.len() > cap {
                    out.truncate(cap);
                }
                return out;
            }
        }
    }
    data.to_vec()
}

const MAX_ENCODING_LAYERS: usize = 3;

pub fn decode_content_encoding(data: &[u8], encoding: Option<&str>) -> Vec<u8> {
    let raw = encoding.unwrap_or("").trim().to_ascii_lowercase();
    if raw.is_empty() || raw == "identity" {
        return data.to_vec();
    }
    let cap = 32 * 1024 * 1024usize;
    let mut cur = data.to_vec();
    let mut layers = 0usize;
    for layer in raw.rsplit(',') {
        if layers >= MAX_ENCODING_LAYERS {
            break;
        }
        let l = layer.trim();
        if !l.is_empty() && l != "identity" {
            cur = decode_single_encoding(&cur, l, cap);
            layers += 1;
        }
    }
    cur
}

fn read_head<R: Read>(reader: &mut R, limit: usize) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 16384];
    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "EOF while reading HTTP head",
            ));
        }
        let search_from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if let Some(rel) = find_subslice(&buf[search_from..], b"\r\n\r\n") {
            let i = search_from + rel;
            let head = buf[..i].to_vec();
            let leftover = buf[i + 4..].to_vec();
            return Ok((head, leftover));
        }
        if buf.len() > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "HTTP head too large",
            ));
        }
    }
}

fn parse_head(raw: &[u8]) -> (String, Vec<(String, String)>, HashMap<String, String>) {
    let text = String::from_utf8_lossy(raw);
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    let mut hdict: HashMap<String, String> = HashMap::new();
    for ln in lines {
        if ln.is_empty() {
            continue;
        }
        if let Some((k, v)) = ln.split_once(':') {
            let ks = k.trim().to_string();
            let vs = v.trim().to_string();
            let kl = ks.to_ascii_lowercase();
            if kl == "content-length" {
                // Combine duplicate Content-Length headers with ',' so parse_content_length rejects conflicting values.
                hdict
                    .entry(kl)
                    .and_modify(|prev| {
                        if prev != &vs {
                            prev.push(',');
                            prev.push_str(&vs);
                        }
                    })
                    .or_insert_with(|| vs.clone());
            } else if kl == "host" {
                if let Some(prev) = hdict.get(&kl) {
                    if !prev.eq_ignore_ascii_case(&vs) {
                        hdict.insert(
                            "__tokprof_duplicate_header_conflict".to_string(),
                            "conflicting duplicate host".to_string(),
                        );
                    }
                } else {
                    hdict.insert(kl, vs.clone());
                }
            } else {
                hdict.insert(kl, vs.clone());
            }
            headers.push((ks, vs));
        }
    }
    (first, headers, hdict)
}

fn read_request_body<R: Read>(
    reader: &mut R,
    hd: &HashMap<String, String>,
    prefix: &[u8],
) -> std::io::Result<Vec<u8>> {
    let te = hd
        .get("transfer-encoding")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let has_cl = hd.contains_key("content-length");
    if te.contains("chunked") {
        if has_cl {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "conflicting Transfer-Encoding and Content-Length headers (smuggling rejected)",
            ));
        }
        let mut framer = BodyFramer::new(hd, false);
        let mut out = Vec::new();
        if !prefix.is_empty() {
            out.extend_from_slice(&framer.feed(prefix));
        }
        let mut chunk = [0u8; 32768];
        while !framer.done {
            let n = reader.read(&mut chunk)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "premature EOF in chunked request body",
                ));
            }
            out.extend_from_slice(&framer.feed(&chunk[..n]));
            if framer.malformed {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "malformed chunked request body",
                ));
            }
            if out.len() > MAX_BODY {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "request body too large",
                ));
            }
        }
        if framer.malformed {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "malformed chunked request body",
            ));
        }
        return Ok(out);
    }
    let n = if let Some(raw_cl) = hd.get("content-length") {
        parse_content_length(Some(raw_cl.as_str())).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "malformed or conflicting Content-Length header",
            )
        })?
    } else {
        0
    };
    if n > MAX_BODY {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "request body too large",
        ));
    }
    if prefix.len() >= n {
        return Ok(prefix[..n].to_vec());
    }
    let mut out = Vec::with_capacity(n);
    out.extend_from_slice(prefix);
    let mut rem = n - prefix.len();
    let mut chunk = [0u8; 32768];
    while rem > 0 {
        let to_read = rem.min(chunk.len());
        let got = reader.read(&mut chunk[..to_read])?;
        if got == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "premature EOF before Content-Length satisfied",
            ));
        }
        out.extend_from_slice(&chunk[..got]);
        rem -= got;
    }
    Ok(out)
}

enum UpstreamIo {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for UpstreamIo {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            UpstreamIo::Plain(s) => s.read(buf),
            UpstreamIo::Tls(s) => s.read(buf),
        }
    }
}

impl Write for UpstreamIo {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            UpstreamIo::Plain(s) => s.write(buf),
            UpstreamIo::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            UpstreamIo::Plain(s) => s.flush(),
            UpstreamIo::Tls(s) => s.flush(),
        }
    }
}

pub struct GatewayStats {
    pub requests: AtomicUsize,
    pub recorded: AtomicUsize,
    pub record_errors: AtomicUsize,
    pub bypassed: AtomicUsize,
    pub dropped: AtomicUsize,
    pub active: AtomicUsize,
    pub overflow_threads: AtomicUsize,
    pub last_request_ts: Mutex<Option<f64>>,
}

impl Default for GatewayStats {
    fn default() -> Self {
        Self {
            requests: AtomicUsize::new(0),
            recorded: AtomicUsize::new(0),
            record_errors: AtomicUsize::new(0),
            bypassed: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            overflow_threads: AtomicUsize::new(0),
            last_request_ts: Mutex::new(None),
        }
    }
}

const MAX_OVERFLOW_THREADS: usize = 64;

const IDLE_POOL_TTL: Duration = Duration::from_secs(45);
const MAX_IDLE_PER_HOST: usize = 8;
type UpstreamPoolKey = (String, String, u16);

pub struct Gateway {
    pub routes: Vec<Route>,
    pub sink: Arc<dyn Fn(CallRecord) + Send + Sync>,
    pub salt: Vec<u8>,
    pub components: HashMap<String, String>,
    pub run_id: Option<String>,
    pub azure_hosts: HashSet<String>,
    pub azure_suffixes: Vec<String>,
    pub host: String,
    pub port: AtomicUsize,
    pub use_tiktoken: bool,
    pub ingest_token: Option<String>,
    pub detector: Arc<Detector>,
    pub record_hosts: bool,
    pub shutdown_flag: Arc<AtomicBool>,
    pub stats: GatewayStats,
    tls_cfg: std::sync::OnceLock<Arc<ClientConfig>>,
    warned: Mutex<HashSet<String>>,
    idle_upstreams: Mutex<HashMap<UpstreamPoolKey, Vec<(UpstreamIo, Instant)>>>,
}

impl Gateway {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mut routes: Vec<Route>,
        sink: Arc<dyn Fn(CallRecord) + Send + Sync>,
        salt: Vec<u8>,
        components: HashMap<String, String>,
        run_id: Option<String>,
        azure_hosts: HashSet<String>,
        use_tiktoken: bool,
        ingest_token: Option<String>,
        detector: Option<Arc<Detector>>,
        record_hosts: bool,
    ) -> Arc<Self> {
        routes.sort_by_key(|b| std::cmp::Reverse(b.prefix.len()));
        let rec_hosts =
            record_hosts || std::env::var("TOKPROF_RECORD_HOSTS").ok().as_deref() == Some("1");
        let (bind_host, bind_port) = std::env::var("TOKPROF_LISTEN")
            .ok()
            .and_then(|s| {
                let st = s.trim();
                if st.is_empty() {
                    return None;
                }
                let (mut host, port) = if let Some((h, p)) = st.rsplit_once(':') {
                    let pn = p.parse::<usize>().unwrap_or(0);
                    let host = if h.is_empty() {
                        "127.0.0.1".to_string()
                    } else {
                        h.to_string()
                    };
                    (host, pn)
                } else if let Ok(pn) = st.parse::<usize>() {
                    ("127.0.0.1".to_string(), pn)
                } else {
                    (st.to_string(), 0)
                };
                if !crate::hardening::is_loopback_listen_host(&host)
                    && std::env::var("TOKPROF_ALLOW_REMOTE_LISTEN").ok().as_deref() != Some("1")
                {
                    eprintln!(
                        "tokprof: refusing non-loopback TOKPROF_LISTEN host '{host}' without TOKPROF_ALLOW_REMOTE_LISTEN=1; binding 127.0.0.1 instead"
                    );
                    host = "127.0.0.1".to_string();
                }
                Some((host, port))
            })
            .unwrap_or_else(|| ("127.0.0.1".to_string(), 0));
        Arc::new(Self {
            routes,
            sink,
            salt,
            components,
            run_id,
            azure_hosts,
            azure_suffixes: DEFAULT_AZURE_SUFFIXES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            host: bind_host,
            port: AtomicUsize::new(bind_port),
            use_tiktoken,
            ingest_token,
            detector: detector.unwrap_or_else(|| Arc::new(Detector::default())),
            record_hosts: rec_hosts,
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            stats: GatewayStats::default(),
            tls_cfg: std::sync::OnceLock::new(),
            warned: Mutex::new(HashSet::new()),
            idle_upstreams: Mutex::new(HashMap::new()),
        })
    }

    fn take_pooled_upstream(&self, scheme: &str, host: &str, port: u16) -> Option<UpstreamIo> {
        let key = (scheme.to_string(), host.to_string(), port);
        let mut guard = self.idle_upstreams.lock().ok()?;
        let list = guard.get_mut(&key)?;
        let now = Instant::now();
        while let Some((io, parked_at)) = list.pop() {
            if now.duration_since(parked_at) <= IDLE_POOL_TTL {
                return Some(io);
            }
        }
        None
    }

    fn return_pooled_upstream(&self, scheme: &str, host: &str, port: u16, io: UpstreamIo) {
        let key = (scheme.to_string(), host.to_string(), port);
        if let Ok(mut guard) = self.idle_upstreams.lock() {
            let list = guard.entry(key).or_default();
            let now = Instant::now();
            list.retain(|(_, ts)| now.duration_since(*ts) <= IDLE_POOL_TTL);
            if list.len() < MAX_IDLE_PER_HOST {
                list.push((io, now));
            }
        }
    }

    fn warn_once(&self, key: &str, msg: &str) {
        if let Ok(mut w) = self.warned.lock() {
            if w.insert(key.to_string()) {
                eprintln!("tokprof: {msg}");
            }
        }
    }

    fn valid_token(&self, provided: Option<&str>) -> bool {
        let Some(ref expected) = self.ingest_token else {
            return false;
        };
        let Some(prov) = provided else {
            return false;
        };
        if expected.len() != prov.len() {
            return false;
        }
        let mut diff = 0u8;
        for (a, b) in expected.bytes().zip(prov.bytes()) {
            diff |= a ^ b;
        }
        diff == 0
    }

    fn resolve(&self, path: &str) -> Option<(String, String, u16, String)> {
        let (bare, query_opt) = match path.split_once('?') {
            Some((b, q)) => (b, Some(q)),
            None => (path, None),
        };
        if let Some(rest) = bare.strip_prefix("/azure/") {
            let (host, tail) = rest.split_once('/').unwrap_or((rest, ""));
            if crate::hardening::is_valid_hostname(host)
                && (self.azure_hosts.contains(host)
                    || self.azure_suffixes.iter().any(|suf| host.ends_with(suf)))
            {
                let mut p = format!("/{tail}");
                if let Some(q) = query_opt {
                    p.push('?');
                    p.push_str(q);
                }
                return Some(("https".to_string(), host.to_string(), 443, p));
            }
            return None;
        }
        for r in &self.routes {
            if bare == r.prefix || bare.starts_with(&format!("{}/", r.prefix)) {
                let tail = &bare[r.prefix.len()..];
                let joined = format!("{}{}", r.base_path, tail);
                let mut p = if joined.is_empty() {
                    "/".to_string()
                } else {
                    joined
                };
                if let Some(q) = query_opt {
                    p.push('?');
                    p.push_str(q);
                }
                return Some((r.scheme.clone(), r.host.clone(), r.port, p));
            }
        }
        None
    }

    fn open_upstream(&self, scheme: &str, host: &str, port: u16) -> Result<UpstreamIo, String> {
        if crate::hardening::is_blocked_metadata_host(host)
            && std::env::var("TOKPROF_ALLOW_IMDS").ok().as_deref() != Some("1")
        {
            return Err(format!(
                "refusing connection to cloud metadata host '{host}' (set TOKPROF_ALLOW_IMDS=1 to override)"
            ));
        }
        let timeout = Duration::from_secs(30);
        if scheme != "https" {
            let s = connect_tcp_timeout(host, port, timeout).map_err(|e| e.to_string())?;
            return Ok(UpstreamIo::Plain(s));
        }
        let tcp = if let Some(proxy) = proxy_for(host) {
            connect_via_proxy(&proxy, host, port, timeout).map_err(|e| e.to_string())?
        } else {
            connect_tcp_timeout(host, port, timeout).map_err(|e| e.to_string())?
        };
        let sname = ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
        let tls_cfg = self.tls_cfg.get_or_init(make_upstream_tls_config).clone();
        let conn = ClientConnection::new(tls_cfg, sname).map_err(|e| e.to_string())?;
        let mut tls_stream = StreamOwned::new(conn, tcp);
        // Complete TLS handshake eagerly so certificate errors surface on connect
        if let Err(e) = tls_stream.conn.complete_io(&mut tls_stream.sock) {
            return Err(format!("TLS handshake failed: {e} (CERTIFICATE_VERIFY_FAILED)"));
        }
        Ok(UpstreamIo::Tls(Box::new(tls_stream)))
    }

    fn respond(
        writer: &mut TcpStream,
        status: u16,
        reason: &str,
        body: &[u8],
        ctype: &str,
    ) -> std::io::Result<()> {
        Self::respond_conn(writer, status, reason, body, ctype, false)
    }

    fn respond_conn(
        writer: &mut TcpStream,
        status: u16,
        reason: &str,
        body: &[u8],
        ctype: &str,
        keep_alive: bool,
    ) -> std::io::Result<()> {
        let conn_hdr = if keep_alive { "keep-alive" } else { "close" };
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n\r\n",
            body.len()
        );
        writer.write_all(head.as_bytes())?;
        writer.write_all(body)?;
        writer.flush()
    }

    pub fn handle_connection(self: &Arc<Self>, mut stream: TcpStream) {
        self.stats.active.fetch_add(1, Ordering::SeqCst);
        let io_timeout = crate::upstream::upstream_io_timeout();
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(io_timeout));
        let _ = stream.set_write_timeout(Some(io_timeout));
        let mut req_idx = 0usize;
        while !self.shutdown_flag.load(Ordering::SeqCst) {
            if req_idx > 0 {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
            }
            match self.serve_one(&mut stream) {
                Ok(true) => {
                    req_idx += 1;
                }
                Ok(false) => break,
                Err(e) => {
                    if req_idx == 0 && e.kind() != std::io::ErrorKind::UnexpectedEof {
                        self.stats.dropped.fetch_add(1, Ordering::SeqCst);
                        self.warn_once(
                            &format!("drop:{:?}", e.kind()),
                            &format!("client connection ended early ({e})"),
                        );
                    }
                    break;
                }
            }
        }
        let _ = stream.shutdown(std::net::Shutdown::Both);
        self.stats.active.fetch_sub(1, Ordering::SeqCst);
    }

    fn now_secs() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    }

    fn serve_one(self: &Arc<Self>, stream: &mut TcpStream) -> std::io::Result<bool> {
        let (raw_head, leftover) = read_head(stream, MAX_HEAD)?;
        let (first, headers, hd) = parse_head(&raw_head);
        if hd.contains_key("__tokprof_duplicate_header_conflict") {
            Self::respond(
                stream,
                400,
                "Bad Request",
                b"tokprof: conflicting duplicate Host headers rejected",
                "text/plain",
            )?;
            return Ok(false);
        }
        let mut parts = first.split(' ');
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("").to_string();
        let want_keep_alive = hd
            .get("connection")
            .map(|v| v.eq_ignore_ascii_case("keep-alive"))
            .unwrap_or(false);
        self.stats.requests.fetch_add(1, Ordering::SeqCst);

        if target.starts_with("/__tokprof/health") {
            let now = Self::now_secs();
            let age = self
                .stats
                .last_request_ts
                .lock()
                .ok()
                .and_then(|g| *g)
                .map(|ts| (now - ts).max(0.0));
            let body = serde_json::to_vec(&json!({
                "ok": true,
                "service": "tokprof",
                "pid": std::process::id(),
                "last_request_age_s": age,
                "requests": self.stats.requests.load(Ordering::SeqCst),
                "recorded": self.stats.recorded.load(Ordering::SeqCst),
                "record_errors": self.stats.record_errors.load(Ordering::SeqCst),
                "bypassed": self.stats.bypassed.load(Ordering::SeqCst),
            }))
            .unwrap_or_default();
            Self::respond_conn(stream, 200, "OK", &body, "application/json", want_keep_alive)?;
            return Ok(want_keep_alive);
        }

        if target.starts_with("/__tokprof/shutdown") && method == "POST" {
            if !self.valid_token(hd.get("x-tokprof-token").map(|s| s.as_str())) {
                Self::respond(stream, 403, "Forbidden", b"tokprof: bad shutdown token", "text/plain")?;
                return Ok(false);
            }
            self.shutdown_flag.store(true, Ordering::SeqCst);
            Self::respond(stream, 204, "No Content", b"", "text/plain")?;
            return Ok(false);
        }

        if (target.starts_with("/__tokprof/otlp")
            || target == "/v1/traces"
            || target == "/v1/logs")
            && method == "POST"
        {
            if self.ingest_token.is_some() {
                let bearer_tok = hd
                    .get("authorization")
                    .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")));
                let provided = hd
                    .get("x-tokprof-token")
                    .map(|s| s.as_str())
                    .or(bearer_tok);
                if !self.valid_token(provided) {
                    Self::respond(stream, 403, "Forbidden", b"tokprof: bad ingest token", "text/plain")?;
                    return Ok(false);
                }
            }
            let raw_body = read_request_body(stream, &hd, &leftover)?;
            let decoded = decode_content_encoding(&raw_body, hd.get("content-encoding").map(|s| s.as_str()));
            let text = String::from_utf8_lossy(&decoded);
            let opts = crate::appinsights::IngestOptions {
                salt: self.salt.clone(),
                components: self.components.clone(),
                use_tiktoken: self.use_tiktoken,
                include_text: None,
                usage_only: false,
                run_id: self.run_id.clone(),
                conv_filter: None,
                comm_filter: None,
            };
            if let Ok((recs, _)) = crate::appinsights::parse_app_insights_payload(&text, &opts) {
                for rec in recs {
                    (self.sink)(rec);
                    self.stats.recorded.fetch_add(1, Ordering::SeqCst);
                }
            } else {
                self.stats.record_errors.fetch_add(1, Ordering::SeqCst);
            }
            Self::respond_conn(stream, 200, "OK", b"{}", "application/json", want_keep_alive)?;
            return Ok(want_keep_alive);
        }

        if target.starts_with("/__tokprof/ingest") && method == "POST" {
            if !self.valid_token(hd.get("x-tokprof-token").map(|s| s.as_str())) {
                Self::respond(stream, 403, "Forbidden", b"tokprof: bad ingest token", "text/plain")?;
                return Ok(false);
            }
            let body = read_request_body(stream, &hd, &leftover)?;
            if let Ok(msg) = serde_json::from_slice::<Value>(&body) {
                self.ingest_message(&msg);
            } else {
                self.stats.record_errors.fetch_add(1, Ordering::SeqCst);
            }
            Self::respond_conn(stream, 204, "No Content", b"", "text/plain", want_keep_alive)?;
            return Ok(want_keep_alive);
        }

        let _ = stream.set_read_timeout(Some(crate::upstream::upstream_io_timeout()));
        if let Ok(mut g) = self.stats.last_request_ts.lock() {
            *g = Some(Self::now_secs());
        }
        let is_upgrade = hd
            .get("upgrade")
            .map(|u| !u.trim().is_empty())
            .unwrap_or(false)
            && hd
                .get("connection")
                .map(|c| c.to_ascii_lowercase().contains("upgrade"))
                .unwrap_or(false);
        if is_upgrade {
            let Some((scheme, host, port, upath)) = self.resolve(&target) else {
                self.stats.bypassed.fetch_add(1, Ordering::SeqCst);
                Self::respond(
                    stream,
                    404,
                    "Not Found",
                    b"tokprof: no upstream route for this path",
                    "text/plain",
                )?;
                return Ok(false);
            };
            let mut up = match self.open_upstream(&scheme, &host, port) {
                Ok(u) => u,
                Err(e) => {
                    let msg = format!("tokprof: upstream upgrade connect failed: {e}");
                    Self::respond(stream, 502, "Bad Gateway", msg.as_bytes(), "text/plain")?;
                    return Ok(false);
                }
            };
            let host_hdr = if port != 80 && port != 443 {
                format!("{host}:{port}")
            } else {
                host.clone()
            };
            let mut fwd = vec![format!("{method} {upath} HTTP/1.1"), format!("Host: {host_hdr}")];
            for (k, v) in &headers {
                if !k.eq_ignore_ascii_case("host") {
                    fwd.push(format!("{k}: {v}"));
                }
            }
            up.write_all(format!("{}\r\n\r\n", fwd.join("\r\n")).as_bytes())?;
            if !leftover.is_empty() {
                up.write_all(&leftover)?;
            }
            up.flush()?;
            let (rhead_raw, pending) = read_head(&mut up, MAX_HEAD)?;
            stream.write_all(&rhead_raw)?;
            stream.write_all(b"\r\n\r\n")?;
            if !pending.is_empty() {
                stream.write_all(&pending)?;
            }
            stream.flush()?;
            let (sline, _, _) = parse_head(&rhead_raw);
            let status_code = sline.split_whitespace().nth(1).unwrap_or("");
            if status_code == "101" {
                let _ = stream.set_nonblocking(true);
                match &mut up {
                    UpstreamIo::Plain(s) => {
                        let _ = s.set_nonblocking(true);
                    }
                    UpstreamIo::Tls(s) => {
                        let _ = s.sock.set_nonblocking(true);
                    }
                }
                let mut c_buf = [0u8; 16384];
                let mut u_buf = [0u8; 16384];
                while !self.shutdown_flag.load(Ordering::SeqCst) {
                    let mut idle = true;
                    match stream.read(&mut c_buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            idle = false;
                            let _ = stream.set_nonblocking(false);
                            match &mut up {
                                UpstreamIo::Plain(s) => {
                                    let _ = s.set_nonblocking(false);
                                }
                                UpstreamIo::Tls(s) => {
                                    let _ = s.sock.set_nonblocking(false);
                                }
                            }
                            if up.write_all(&c_buf[..n]).is_err() || up.flush().is_err() {
                                break;
                            }
                            let _ = stream.set_nonblocking(true);
                            match &mut up {
                                UpstreamIo::Plain(s) => {
                                    let _ = s.set_nonblocking(true);
                                }
                                UpstreamIo::Tls(s) => {
                                    let _ = s.sock.set_nonblocking(true);
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => break,
                    }
                    match up.read(&mut u_buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            idle = false;
                            let _ = stream.set_nonblocking(false);
                            if stream.write_all(&u_buf[..n]).is_err() || stream.flush().is_err() {
                                break;
                            }
                            let _ = stream.set_nonblocking(true);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => break,
                    }
                    if idle {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            return Ok(false);
        }
        if hd
            .get("expect")
            .map(|s| s.eq_ignore_ascii_case("100-continue"))
            .unwrap_or(false)
        {
            stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            stream.flush()?;
        }
        let body = read_request_body(stream, &hd, &leftover)?;
        let Some((scheme, host, port, upath)) = self.resolve(&target) else {
            self.stats.bypassed.fetch_add(1, Ordering::SeqCst);
            Self::respond(
                stream,
                404,
                "Not Found",
                b"tokprof: no upstream route for this path",
                "text/plain",
            )?;
            return Ok(false);
        };

        let mut verdict_opt: Option<Verdict> = None;
        let mut parsed_opt = None;
        if method == "POST" && !body.is_empty() {
            let req_decoded_cow: std::borrow::Cow<'_, [u8]> =
                if let Some(ce) = hd.get("content-encoding").filter(|s| {
                    let sl = s.trim().to_ascii_lowercase();
                    !sl.is_empty() && sl != "identity"
                }) {
                    std::borrow::Cow::Owned(decode_content_encoding(&body, Some(ce)))
                } else {
                    std::borrow::Cow::Borrowed(&body)
                };
            if let Ok(obj) = serde_json::from_slice::<Value>(&req_decoded_cow) {
                let bare_path = upath.split('?').next().unwrap_or(&upath);
                let v = self
                    .detector
                    .inspect(&method, &host, port, bare_path, Some(&obj));
                if (v.llm || v.candidate) && obj.is_object() {
                    if let Some(ref api) = v.api {
                        if let Ok(mut pr) = parse_request(api, &obj) {
                            if pr.model.is_none() && v.model_hint.is_some() {
                                pr.model = v.model_hint.clone();
                            }
                            pr.stream = pr.stream || v.stream_hint;
                            parsed_opt = Some(pr);
                        }
                    }
                }
                verdict_opt = Some(v);
            }
        }

        let t0_ts = Self::now_secs();
        let t0_inst = Instant::now();
        let host_hdr = if port != 80 && port != 443 {
            format!("{host}:{port}")
        } else {
            host.clone()
        };
        let mut fwd = vec![format!("{method} {upath} HTTP/1.1"), format!("Host: {host_hdr}")];
        for (k, v) in &headers {
            let kl = k.to_ascii_lowercase();
            if !HOP_BY_HOP.contains(&kl.as_str())
                && !matches!(
                    kl.as_str(),
                    "host" | "content-length" | "accept-encoding" | "expect"
                )
            {
                fwd.push(format!("{k}: {v}"));
            }
        }
        fwd.push("Accept-Encoding: identity".to_string());
        fwd.push("Connection: keep-alive".to_string());
        if !body.is_empty() || matches!(method.as_str(), "POST" | "PUT" | "PATCH") {
            fwd.push(format!("Content-Length: {}", body.len()));
        }
        let req_head_bytes = format!("{}\r\n\r\n", fwd.join("\r\n"));

        let mut reused_upstream = false;
        let mut up = if let Some(pooled) = self.take_pooled_upstream(&scheme, &host, port) {
            reused_upstream = true;
            pooled
        } else {
            match self.open_upstream(&scheme, &host, port) {
                Ok(u) => u,
                Err(e) => {
                    let mut hint = "";
                    if e.contains("CERTIFICATE_VERIFY_FAILED") || e.contains("InvalidCertificate") {
                        hint = " (the endpoint's certificate is not trusted: for a private CA pass --upstream-ca FILE or set SSL_CERT_FILE)";
                    }
                    let msg = format!("tokprof: upstream connect failed: {e}{hint}");
                    Self::respond(stream, 502, "Bad Gateway", msg.as_bytes(), "text/plain")?;
                    return Ok(false);
                }
            }
        };

        let send_and_read_head = |conn: &mut UpstreamIo| -> std::io::Result<(Vec<u8>, Vec<u8>)> {
            conn.write_all(req_head_bytes.as_bytes())?;
            conn.write_all(&body)?;
            conn.flush()?;
            let mut hr = read_head(conn, MAX_HEAD);
            while let Ok((ref rhead_raw, ref pending)) = hr {
                let (sline, _, _) = parse_head(rhead_raw);
                let code = sline
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse::<i64>().ok());
                if code == Some(100) && pending.is_empty() {
                    hr = read_head(conn, MAX_HEAD);
                } else {
                    break;
                }
            }
            hr
        };

        let is_idempotent_method = matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS");
        let mut head_res = send_and_read_head(&mut up);
        if head_res.is_err() && reused_upstream {
            let safe_to_retry = is_idempotent_method
                || matches!(
                    head_res.as_ref().err().map(|e| e.kind()),
                    Some(
                        std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::UnexpectedEof
                    )
                );
            if safe_to_retry {
                if let Ok(fresh) = self.open_upstream(&scheme, &host, port) {
                    up = fresh;
                    head_res = send_and_read_head(&mut up);
                }
            }
        }

        let status: Option<i64>;
        let ttfb_ms: Option<i64>;
        let is_sse: bool;
        let mut collected = Vec::new();
        let mut sse_parser: Option<SSEParser> = None;
        let mut err_str: Option<String> = None;
        let resp_encoding: Option<String>;
        let mut can_pool_upstream = false;

        match head_res {
            Ok((rhead_raw, mut pending)) => {
                ttfb_ms = Some(t0_inst.elapsed().as_millis() as i64);
                let (sline, rheaders, rhd) = parse_head(&rhead_raw);
                status = sline
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse::<i64>().ok());
                resp_encoding = rhd.get("content-encoding").cloned();
                let up_wants_close = rhd
                    .get("connection")
                    .map(|c| c.to_ascii_lowercase().contains("close"))
                    .unwrap_or(false)
                    || sline.starts_with("HTTP/1.0");

                let has_resp_te = rhd
                    .get("transfer-encoding")
                    .map(|t| t.to_ascii_lowercase().contains("chunked"))
                    .unwrap_or(false);
                let mut out_hdr = vec![sline];
                for (k, v) in &rheaders {
                    let kl = k.to_ascii_lowercase();
                    if matches!(
                        kl.as_str(),
                        "connection" | "proxy-connection" | "keep-alive" | "te" | "trailers"
                    ) {
                        continue;
                    }
                    if has_resp_te && kl == "content-length" {
                        continue;
                    }
                    out_hdr.push(format!("{k}: {v}"));
                }
                let has_explicit_end = method == "HEAD"
                    || matches!(status, Some(204 | 304))
                    || status.map(|c| (100..200).contains(&c)).unwrap_or(false)
                    || rhd.contains_key("content-length")
                    || rhd
                        .get("transfer-encoding")
                        .map(|t| t.to_ascii_lowercase().contains("chunked"))
                        .unwrap_or(false);
                let down_conn = if want_keep_alive && has_explicit_end {
                    "keep-alive"
                } else {
                    "close"
                };
                out_hdr.push(format!("Connection: {down_conn}"));
                stream.write_all(format!("{}\r\n\r\n", out_hdr.join("\r\n")).as_bytes())?;
                stream.flush()?;

                is_sse = rhd
                    .get("content-type")
                    .map(|c| c.contains("text/event-stream"))
                    .unwrap_or(false);
                let is_compressed = resp_encoding
                    .as_deref()
                    .map(|e| {
                        let el = e.trim().to_ascii_lowercase();
                        !el.is_empty() && el != "identity"
                    })
                    .unwrap_or(false);
                if let Some(ref pr) = parsed_opt {
                    if is_sse && !is_compressed {
                        sse_parser = Some(SSEParser::new(&pr.provider));
                    }
                }
                let no_body = method == "HEAD"
                    || matches!(status, Some(204 | 304))
                    || status.map(|c| (100..200).contains(&c)).unwrap_or(false);
                let mut framer = BodyFramer::new(&rhd, no_body);
                let mut buf = [0u8; 65536];
                while !framer.done {
                    let data = if !pending.is_empty() {
                        std::mem::take(&mut pending)
                    } else {
                        match up.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => buf[..n].to_vec(),
                            Err(e) => {
                                err_str = Some(format!("stream_interrupted:{:?}", e.kind()));
                                break;
                            }
                        }
                    };
                    stream.write_all(&data)?;
                    stream.flush()?;
                    if parsed_opt.is_some() {
                        let decoded = framer.feed(&data);
                        if let Some(ref mut sp) = sse_parser {
                            sp.feed(&decoded);
                        }
                        if (sse_parser.is_none()
                            || verdict_opt.as_ref().map(|v| v.candidate).unwrap_or(false))
                            && collected.len() < MAX_BODY
                        {
                            let room = MAX_BODY.saturating_sub(collected.len());
                            collected.extend_from_slice(&decoded[..decoded.len().min(room)]);
                        }
                    } else {
                        let _ = framer.feed(&data);
                    }
                }
                if framer.done && has_explicit_end && !up_wants_close && err_str.is_none() {
                    can_pool_upstream = true;
                }
            }
            Err(e) => {
                let msg = format!("tokprof: upstream closed the connection: {e}");
                Self::respond(stream, 502, "Bad Gateway", msg.as_bytes(), "text/plain")?;
                return Ok(false);
            }
        }
        let keep_downstream = want_keep_alive && can_pool_upstream;
        if can_pool_upstream {
            self.return_pooled_upstream(&scheme, &host, port, up);
        }

        let latency_ms = t0_inst.elapsed().as_millis() as i64;
        if let (Some(parsed), Some(mut verdict)) = (parsed_opt, verdict_opt) {
            let decompressed = decode_content_encoding(&collected, resp_encoding.as_deref());
            let text = String::from_utf8_lossy(&decompressed).into_owned();
            let response = if let Some(mut sp) = sse_parser {
                sp.finish()
            } else {
                crate::parse_response::parse_response_body_bytes(&parsed.provider, &decompressed, is_sse)
            };
            if self.decide(&mut verdict, &host, port, &upath, &text, is_sse) {
                self.record_call(
                    &parsed,
                    Some(&response),
                    &target,
                    status,
                    t0_ts,
                    ttfb_ms,
                    err_str,
                    Some(latency_ms),
                    Some(&verdict),
                    &host,
                    port,
                    None,
                    None,
                );
            }
        }
        Ok(keep_downstream)
    }

    fn decide(
        &self,
        verdict: &mut Verdict,
        host: &str,
        port: u16,
        path: &str,
        text: &str,
        sse: bool,
    ) -> bool {
        let bare = path.split('?').next().unwrap_or(path);
        if verdict.candidate
            && !verdict.llm
            && self
                .detector
                .confirm(verdict, host, port, bare, text, sse)
                .is_none()
        {
            return false;
        }
        self.detector.accept(verdict, host, port, bare);
        true
    }

    pub fn ingest_message(&self, msg: &Value) {
        let Some(obj) = msg.as_object() else {
            return;
        };
        let path = obj.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let mut host = obj
            .get("host")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut port = obj
            .get("port")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .map(|n| n as u16)
            .unwrap_or(0);
        if port == 0 && !host.is_empty() {
            if host.starts_with('[') {
                if let Some(end_b) = host.find(']') {
                    let h_part = host[1..end_b].to_string();
                    if let Some(p_str) = host[end_b + 1..].strip_prefix(':') {
                        if let Ok(pn) = p_str.parse::<u16>() {
                            port = pn;
                            host = h_part;
                        }
                    }
                }
            } else if let Some((h_part, p_str)) = host.rsplit_once(':') {
                if let Ok(pn) = p_str.parse::<u16>() {
                    port = pn;
                    host = h_part.to_string();
                }
            }
        }
        let gw_port = self.port.load(Ordering::SeqCst) as u16;
        if matches!(host.as_str(), "127.0.0.1" | "localhost") && gw_port != 0 && port == gw_port {
            return;
        }
        let mut truncated_repaired = false;
        let req_obj = match obj.get("request") {
            Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                Ok(v) => Some(v),
                Err(_) => crate::appinsights::parse_or_repair_json(s).map(|(v, rep)| {
                    if rep {
                        truncated_repaired = true;
                    }
                    v
                }),
            },
            Some(v @ Value::Object(_)) => Some(v.clone()),
            _ => None,
        };
        let Some(req_val) = req_obj else {
            return;
        };
        if !req_val.is_object() {
            return;
        }
        let method = obj.get("method").and_then(|v| v.as_str()).unwrap_or("POST");
        let mut verdict = self
            .detector
            .inspect(method, &host, port, path, Some(&req_val));
        if !(verdict.llm || verdict.candidate) {
            return;
        }
        let Some(ref api) = verdict.api else {
            return;
        };
        let Ok(mut parsed) = parse_request(api, &req_val) else {
            return;
        };
        if parsed.model.is_none() && verdict.model_hint.is_some() {
            parsed.model = verdict.model_hint.clone();
        }
        parsed.stream = parsed.stream || verdict.stream_hint;
        let raw_resp_text = obj.get("response").and_then(|v| v.as_str()).unwrap_or("");
        let sse = obj.get("sse").and_then(|v| v.as_bool()).unwrap_or(false);
        let repaired_resp_buf;
        let resp_text = if !sse
            && raw_resp_text.trim_start().starts_with('{')
            && serde_json::from_str::<Value>(raw_resp_text).is_err()
        {
            let (rep_s, did_rep) = crate::appinsights::repair_truncated_json(raw_resp_text);
            if did_rep {
                truncated_repaired = true;
                repaired_resp_buf = rep_s;
                repaired_resp_buf.as_str()
            } else {
                raw_resp_text
            }
        } else {
            raw_resp_text
        };
        if truncated_repaired {
            verdict
                .evidence
                .insert(0, "truncated JSON payload auto-repaired".to_string());
        }
        let response = parse_response_body(&parsed.provider, resp_text, sse);
        if !self.decide(&mut verdict, &host, port, path, resp_text, sse) {
            return;
        }
        let ts = obj
            .get("ts")
            .and_then(|v| v.as_f64())
            .unwrap_or_else(Self::now_secs);
        let status = obj.get("status").and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f.round() as i64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        });
        let ttfb_ms = obj
            .get("ttfb_ms")
            .and_then(|v| v.as_f64())
            .map(|f| f.round() as i64);
        let latency_ms = obj
            .get("latency_ms")
            .and_then(|v| v.as_f64())
            .map(|f| f.round() as i64);
        let err = obj
            .get("error")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let pid = obj
            .get("pid")
            .and_then(|v| v.as_u64())
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n > 0);
        let comm = obj
            .get("comm")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        self.record_call(
            &parsed,
            Some(&response),
            path,
            status,
            ts,
            ttfb_ms,
            err,
            latency_ms,
            Some(&verdict),
            &host,
            port,
            pid,
            comm,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn record_call(
        &self,
        parsed: &crate::parse_request::ParsedRequest,
        response: Option<&crate::parse_response::ParsedResponse>,
        target: &str,
        status: Option<i64>,
        t0: f64,
        ttfb_ms: Option<i64>,
        err: Option<String>,
        latency_ms: Option<i64>,
        verdict: Option<&Verdict>,
        host: &str,
        port: u16,
        pid: Option<u32>,
        comm: Option<String>,
    ) {
        let counter = get_counter(parsed.model.as_deref(), self.use_tiktoken);
        let bare_ep = target.split('?').next().unwrap_or(target);
        let mut rec = build_record(BuildRecordArgs {
            parsed,
            response,
            counter: &counter,
            salt: &self.salt,
            components: Some(&self.components),
            endpoint: bare_ep,
            status,
            latency_ms,
            ttfb_ms,
            run: self.run_id.clone(),
            error: err,
            ts: Some(t0),
            include_text: None,
        });
        rec.pid = pid;
        rec.comm = comm;
        if let Some(v) = verdict {
            if !v.host_class.is_empty() {
                rec.host_class = Some(v.host_class.clone());
            }
            if !host.is_empty() {
                rec.host_id = Some(hash_text(&format!("{host}:{port}"), &self.salt));
                if self.record_hosts {
                    rec.host = Some(if port != 0 {
                        format!("{host}:{port}")
                    } else {
                        host.to_string()
                    });
                }
            }
            let was_repaired = v
                .evidence
                .iter()
                .any(|s| s.contains("truncated JSON payload auto-repaired"));
            let ev: Vec<String> = v.evidence.iter().take(6).cloned().collect();
            rec.detect = Some(json!({
                "score": v.score,
                "evidence": ev,
                "forced": if v.forced { Value::Bool(true) } else { Value::Null },
                "truncated_repaired": if was_repaired { Value::Bool(true) } else { Value::Null },
            }));
        }
        (self.sink)(rec);
        self.stats.recorded.fetch_add(1, Ordering::SeqCst);
    }
}

pub struct GatewayServer {
    pub gateway: Arc<Gateway>,
    pub port: u16,
    stop: Arc<AtomicBool>,
    stopped: bool,
    handle: Option<thread::JoinHandle<()>>,
    workers: Vec<thread::JoinHandle<()>>,
}

impl GatewayServer {
    pub fn start(gateway: Arc<Gateway>) -> std::io::Result<Self> {
        let req_port = gateway.port.load(Ordering::SeqCst) as u16;
        let listener = TcpListener::bind((gateway.host.as_str(), req_port))?;
        let port = listener.local_addr()?.port();
        gateway.port.store(port as usize, Ordering::SeqCst);
        let stop = gateway.shutdown_flag.clone();
        let stop_thread = stop.clone();

        let worker_count = std::thread::available_parallelism()
            .map(|n| (n.get() * 4).clamp(16, 64))
            .unwrap_or(16);
        let (tx, rx) = std::sync::mpsc::sync_channel::<TcpStream>(512);
        let shared_rx = Arc::new(Mutex::new(rx));
        let mut workers = Vec::with_capacity(worker_count);
        for w_idx in 0..worker_count {
            let rx_clone = shared_rx.clone();
            let gw_worker = gateway.clone();
            if let Ok(wh) = thread::Builder::new()
                .name(format!("tokprof-w{w_idx}"))
                .spawn(move || loop {
                    let stream_opt = rx_clone.lock().ok().and_then(|r| r.recv().ok());
                    match stream_opt {
                        Some(stream) => gw_worker.handle_connection(stream),
                        None => break,
                    }
                })
            {
                workers.push(wh);
            }
        }

        let gw_accept = gateway.clone();
        let handle = thread::Builder::new()
            .name("tokprof-gateway".to_string())
            .spawn(move || {
                while !stop_thread.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if stop_thread.load(Ordering::SeqCst) {
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                                break;
                            }
                            let active_now = gw_accept.stats.active.load(Ordering::Relaxed);
                            if active_now >= 256 {
                                gw_accept.stats.dropped.fetch_add(1, Ordering::SeqCst);
                                let _ = Gateway::respond(
                                    &mut stream,
                                    503,
                                    "Service Unavailable",
                                    b"tokprof: gateway overloaded",
                                    "text/plain",
                                );
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                            } else if active_now + 2 >= worker_count {
                                let ovf_now = gw_accept.stats.overflow_threads.load(Ordering::Relaxed);
                                if ovf_now >= MAX_OVERFLOW_THREADS {
                                    gw_accept.stats.dropped.fetch_add(1, Ordering::SeqCst);
                                    let _ = Gateway::respond(
                                        &mut stream,
                                        503,
                                        "Service Unavailable",
                                        b"tokprof: gateway overflow cap reached",
                                        "text/plain",
                                    );
                                    let _ = stream.shutdown(std::net::Shutdown::Both);
                                } else {
                                    let gw_ovf = gw_accept.clone();
                                    gw_ovf.stats.overflow_threads.fetch_add(1, Ordering::SeqCst);
                                    if thread::Builder::new()
                                        .name("tokprof-ovf".to_string())
                                        .spawn(move || {
                                            gw_ovf.handle_connection(stream);
                                            gw_ovf.stats.overflow_threads.fetch_sub(1, Ordering::SeqCst);
                                        })
                                        .is_err()
                                    {
                                        gw_accept.stats.overflow_threads.fetch_sub(1, Ordering::SeqCst);
                                        gw_accept.stats.dropped.fetch_add(1, Ordering::SeqCst);
                                    }
                                }
                            } else if let Err(std::sync::mpsc::TrySendError::Full(s_full))
                            | Err(std::sync::mpsc::TrySendError::Disconnected(s_full)) =
                                tx.try_send(stream)
                            {
                                let ovf_now = gw_accept.stats.overflow_threads.load(Ordering::Relaxed);
                                if ovf_now >= MAX_OVERFLOW_THREADS {
                                    gw_accept.stats.dropped.fetch_add(1, Ordering::SeqCst);
                                    let _ = s_full.shutdown(std::net::Shutdown::Both);
                                } else {
                                    let gw_ovf = gw_accept.clone();
                                    gw_ovf.stats.overflow_threads.fetch_add(1, Ordering::SeqCst);
                                    if thread::Builder::new()
                                        .name("tokprof-ovf".to_string())
                                        .spawn(move || {
                                            gw_ovf.handle_connection(s_full);
                                            gw_ovf.stats.overflow_threads.fetch_sub(1, Ordering::SeqCst);
                                        })
                                        .is_err()
                                    {
                                        gw_accept.stats.overflow_threads.fetch_sub(1, Ordering::SeqCst);
                                        gw_accept.stats.dropped.fetch_add(1, Ordering::SeqCst);
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            if stop_thread.load(Ordering::SeqCst) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(2));
                        }
                    }
                }
            })?;

        Ok(Self {
            gateway,
            port,
            stop,
            stopped: false,
            handle: Some(handle),
            workers,
        })
    }

    pub fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect_timeout(
                &std::net::SocketAddr::from(([127, 0, 0, 1], self.port)),
                Duration::from_millis(50),
            );
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.gateway.stats.active.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        for wh in self.workers.drain(..) {
            let _ = wh.join();
        }
    }
}

impl Drop for GatewayServer {
    fn drop(&mut self) {
        self.stop();
    }
}
