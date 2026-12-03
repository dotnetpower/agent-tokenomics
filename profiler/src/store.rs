use crate::model::CallRecord;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

enum WriterBackend {
    Plain(BufWriter<File>),
    Gzip(GzEncoder<BufWriter<File>>),
}

pub struct JsonlWriter {
    pub path: String,
    inner: Mutex<Option<WriterBackend>>,
    write_errors: AtomicU64,
}

impl JsonlWriter {
    pub fn new(path: impl Into<String>) -> std::io::Result<Self> {
        let p = path.into();
        if let Some(parent) = Path::new(&p).parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let is_gz = p.to_ascii_lowercase().ends_with(".gz");
        let mut opts = OpenOptions::new();
        opts.create(true).write(true);
        if is_gz {
            opts.truncate(true);
        } else {
            opts.append(true);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&p)?;
        let buf = BufWriter::with_capacity(65_536, file);
        let backend = if is_gz {
            WriterBackend::Gzip(GzEncoder::new(buf, Compression::fast()))
        } else {
            WriterBackend::Plain(buf)
        };
        Ok(Self {
            path: p,
            inner: Mutex::new(Some(backend)),
            write_errors: AtomicU64::new(0),
        })
    }

    pub fn write_errors(&self) -> u64 {
        self.write_errors.load(Ordering::Relaxed)
    }

    fn record_io_err(&self, context: &str, err: std::io::Error) {
        let prev = self.write_errors.fetch_add(1, Ordering::Relaxed);
        if prev == 0 {
            eprintln!("tokprof: JSONL {context} error on '{}': {err}", self.path);
        }
    }

    pub fn write_record(&self, rec: &CallRecord) {
        if let Ok(line) = serde_json::to_string(rec) {
            self.write_raw_line(&line);
        }
    }

    pub fn write_value(&self, val: &Value) {
        if let Ok(line) = serde_json::to_string(val) {
            self.write_raw_line(&line);
        }
    }

    pub fn write_raw_line(&self, line: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(ref mut backend) = *guard {
                let res = match backend {
                    WriterBackend::Plain(w) => w
                        .write_all(line.as_bytes())
                        .and_then(|_| w.write_all(b"\n"))
                        .and_then(|_| w.flush()),
                    WriterBackend::Gzip(w) => w
                        .write_all(line.as_bytes())
                        .and_then(|_| w.write_all(b"\n"))
                        .and_then(|_| w.flush()),
                };
                if let Err(e) = res {
                    self.record_io_err("write", e);
                }
            }
        }
    }

    fn flush_and_sync(backend: WriterBackend) -> std::io::Result<()> {
        match backend {
            WriterBackend::Plain(mut w) => {
                w.flush()?;
                w.get_ref().sync_all()
            }
            WriterBackend::Gzip(w) => {
                let mut inner = w.finish()?;
                inner.flush()?;
                inner.get_ref().sync_all()
            }
        }
    }

    pub fn close(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(backend) = guard.take() {
                if let Err(e) = Self::flush_and_sync(backend) {
                    self.record_io_err("close", e);
                }
            }
        }
    }
}

impl Drop for JsonlWriter {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Debug, Default, Clone)]
pub struct ReadStats {
    pub bad_lines: usize,
}

pub fn read_jsonl(path: &str, stats: Option<&mut ReadStats>) -> Vec<CallRecord> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let mut magic = [0u8; 2];
    let is_gz = path.to_ascii_lowercase().ends_with(".gz")
        || (file.read(&mut magic).ok() == Some(2) && magic == [0x1f, 0x8b]);
    if file.seek(SeekFrom::Start(0)).is_err() {
        return Vec::new();
    }
    if is_gz {
        let mut reader = BufReader::with_capacity(65_536, MultiGzDecoder::new(file));
        read_jsonl_from_bufread(&mut reader, stats)
    } else {
        let mut reader = BufReader::with_capacity(65_536, file);
        read_jsonl_from_bufread(&mut reader, stats)
    }
}

const MAX_JSONL_RECORDS: usize = 500_000;
const MAX_JSONL_TOTAL_BYTES: usize = 512 * 1024 * 1024;

pub fn read_jsonl_from_bufread<R: BufRead>(
    reader: &mut R,
    mut stats: Option<&mut ReadStats>,
) -> Vec<CallRecord> {
    let mut raw_line = String::with_capacity(16_384);
    let mut out = Vec::new();
    let mut total_bytes: usize = 0;
    loop {
        if out.len() >= MAX_JSONL_RECORDS || total_bytes >= MAX_JSONL_TOTAL_BYTES {
            eprintln!(
                "tokprof: warning: JSONL input reached safety cap ({} records / {} bytes); stopping read",
                out.len(),
                total_bytes
            );
            break;
        }
        raw_line.clear();
        match reader.read_line(&mut raw_line) {
            Ok(0) => break,
            Ok(n) => {
                total_bytes = total_bytes.saturating_add(n);
                if n > 32 * 1024 * 1024 {
                    if let Some(ref mut st) = stats {
                        st.bad_lines += 1;
                    }
                    continue;
                }
            }
            Err(_) => {
                if let Some(ref mut st) = stats {
                    st.bad_lines += 1;
                }
                continue;
            }
        }
        let line = raw_line.trim_start_matches('\u{feff}').trim();
        if line.is_empty() {
            continue;
        }
        if !line.contains("\"segments\"") {
            if serde_json::from_str::<Value>(line).is_err() {
                if let Some(ref mut st) = stats {
                    st.bad_lines += 1;
                }
            }
            continue;
        }
        match serde_json::from_str::<CallRecord>(line) {
            Ok(rec) => out.push(rec),
            Err(_) => {
                if let Some(ref mut st) = stats {
                    st.bad_lines += 1;
                }
            }
        }
    }
    out
}

pub fn atomic_write_0600(dest: &str, content: &str) -> std::io::Result<()> {
    static ATOMIC_SEQ: AtomicU64 = AtomicU64::new(1);
    let p = Path::new(dest);
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
            if fs::symlink_metadata(parent)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to write through symlink parent directory",
                ));
            }
        }
    }
    if let Ok(meta) = fs::symlink_metadata(p) {
        if meta.file_type().is_symlink() || meta.file_type().is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to overwrite symlink or directory destination",
            ));
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let seq = ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = format!("{}.{}.{}.{}.tmp", dest, std::process::id(), nanos, seq);
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        #[cfg(target_os = "linux")]
        opts.custom_flags(0o400000 | 0o2000000); // O_NOFOLLOW | O_CLOEXEC
    }
    let mut f = opts.open(&tmp)?;
    if let Err(e) = f.write_all(content.as_bytes()).and_then(|_| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    drop(f);
    if fs::rename(&tmp, dest).is_err() {
        let _ = fs::remove_file(dest);
        if let Err(e) = fs::rename(&tmp, dest) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    }
    Ok(())
}
