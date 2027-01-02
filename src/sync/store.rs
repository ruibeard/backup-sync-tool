//! Whole-file PUT/GET against signed URLs from the control plane.
//!
//! The device holds no store keys. Laravel signs short-lived URLs for one
//! object key (`{customer}/{relative path}`); bytes go straight to the
//! object store and never sit whole in memory. A single-part object's ETag is
//! the MD5 of its bytes, so MD5 is the hash used everywhere here.

use md5::{Digest, Md5};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ureq::Agent;

/// Files at least this big download as parallel byte ranges: one connection
/// to the store is slow (about 3 MB/s to Spaces), many are not.
pub const RANGED_MIN_BYTES: u64 = 32 * 1024 * 1024;
const PART_BYTES: u64 = 16 * 1024 * 1024;
const PART_WORKERS: usize = 8;
const PART_RETRIES: u32 = 2;

/// Largest object one signed PUT can carry (S3 single-request limit).
pub const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct FileStore {
    /// Reuses connections, which lose their read timeout in ureq: every
    /// request sets its own `time_limit`.
    agent: Agent,
    /// Big uploads: a new connection each, so the read timeout holds.
    big_agent: Agent,
    /// Bytes received so far, across all workers (for speed and progress).
    moved: Arc<AtomicU64>,
    /// Bytes sent so far, across all workers.
    sent: Arc<AtomicU64>,
    /// Set when the engine stops: transfers in flight end at the next read.
    stop: Arc<AtomicBool>,
    /// Where the files are, and when a connection to it was last used.
    line: Arc<std::sync::Mutex<(String, Option<std::time::Instant>)>>,
    /// Files moving now: bytes moved so far, size, and whether it goes up.
    files: Arc<Mutex<HashMap<String, (Arc<AtomicU64>, u64, bool)>>>,
    /// Counter of the one file this handle moves (see `for_file`).
    file: Option<Arc<AtomicU64>>,
}

/// Adds every byte read to a shared counter, and to the file's own.
struct Counting<R> {
    inner: R,
    moved: Arc<AtomicU64>,
    file: Option<Arc<AtomicU64>>,
    stop: Arc<AtomicBool>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.stop.load(Ordering::Acquire) {
            return Err(std::io::Error::other("stopped"));
        }
        let n = self.inner.read(buf)?;
        self.moved.fetch_add(n as u64, Ordering::Relaxed);
        if let Some(file) = &self.file {
            file.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok(n)
    }
}

/// A kept connection may be dead: the other end cut it, and ureq then returns
/// an error for each one it kept. When a request fails at once, send it again
/// over a new connection.
pub(super) fn over_live_line(
    kept: &ureq::Agent,
    new: &ureq::Agent,
    mut send: impl FnMut(&ureq::Agent) -> Result<ureq::Response, ureq::Error>,
) -> Result<ureq::Response, ureq::Error> {
    let started = std::time::Instant::now();
    match send(kept) {
        Err(ureq::Error::Transport(t))
            if t.kind() == ureq::ErrorKind::Io && started.elapsed() < Duration::from_secs(2) =>
        {
            send(new)
        }
        other => other,
    }
}

/// How long one request may take: a lost reply ends, a slow line (4 KB/s for
/// each file) still finishes.
fn time_limit(bytes: u64) -> Duration {
    Duration::from_secs(120 + bytes / 4096)
}

impl FileStore {
    pub fn new() -> Self {
        Self {
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(8))
                // Keep one warm connection per transfer worker.
                .max_idle_connections_per_host(48)
                .build(),
            big_agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(8))
                .timeout_read(Duration::from_secs(60))
                .timeout_write(Duration::from_secs(60))
                .max_idle_connections(0)
                .build(),
            moved: Arc::new(AtomicU64::new(0)),
            sent: Arc::new(AtomicU64::new(0)),
            stop: Arc::new(AtomicBool::new(false)),
            line: Arc::default(),
            files: Arc::default(),
            file: None,
        }
    }

    fn used(&self, url: &str) {
        let end = url.find("://").and_then(|at| url[at + 3..].find('/').map(|len| at + 3 + len));
        let host = &url[..end.unwrap_or(url.len())];
        let mut line = super::lock(&self.line);
        if line.0 != host {
            line.0 = host.to_string();
        }
        line.1 = Some(std::time::Instant::now());
    }

    /// True when the store has probably closed the connections since the last
    /// file.
    pub fn is_cold(&self) -> bool {
        let line = super::lock(&self.line);
        !line.0.is_empty() && line.1.is_none_or(|at| at.elapsed() > Duration::from_secs(10))
    }

    /// Connect again before the file is ready to go: that saves the wait.
    pub fn warm_up(&self) {
        let host = super::lock(&self.line).0.clone();
        self.used(&host);
        // The answer does not matter, but must be read to keep the connection.
        if let Ok(resp) | Err(ureq::Error::Status(_, resp)) =
            self.agent.get(&format!("{host}/")).timeout(Duration::from_secs(5)).call()
        {
            let _ = resp.into_string();
        }
    }

    /// A handle that also counts the bytes of `rel`, for its progress row.
    pub fn for_file(&self, rel: &str, size: u64, sending: bool) -> Self {
        let counter = Arc::new(AtomicU64::new(0));
        super::lock(&self.files)
            .insert(rel.to_string(), (Arc::clone(&counter), size, sending));
        Self {
            file: Some(counter),
            ..self.clone()
        }
    }

    /// `rel` stopped moving.
    pub fn file_ended(&self, rel: &str) {
        super::lock(&self.files)
            .remove(rel);
    }

    /// Percent of each file moving now. Stays at 99 until the store confirms.
    pub fn file_progress(&self) -> HashMap<String, u8> {
        super::lock(&self.files)
            .iter()
            .map(|(rel, (moved, size, _))| {
                let pct = moved.load(Ordering::Relaxed).saturating_mul(100) / (*size).max(1);
                (rel.clone(), pct.min(99) as u8)
            })
            .collect()
    }

    /// For each file moving now: whether it goes up, the bytes left and its size.
    pub fn moving(&self) -> Vec<(bool, u64, u64)> {
        super::lock(&self.files)
            .values()
            .map(|(moved, size, sending)| {
                (*sending, size.saturating_sub(moved.load(Ordering::Relaxed)), *size)
            })
            .collect()
    }

    /// Each attempt sends or receives the file from the start.
    fn restart_file(&self) {
        if let Some(file) = &self.file {
            file.store(0, Ordering::Relaxed);
        }
    }

    /// Make in-flight transfers end soon after `stop` is set.
    pub fn with_stop(mut self, stop: Arc<AtomicBool>) -> Self {
        self.stop = stop;
        self
    }

    /// Bytes uploaded since this store was made. Only goes up.
    pub fn bytes_sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    /// Bytes downloaded since this store was made. Only goes up.
    pub fn bytes_received(&self) -> u64 {
        self.moved.load(Ordering::Relaxed)
    }

    fn counting<R: Read>(&self, inner: R) -> Counting<R> {
        Counting {
            inner,
            moved: Arc::clone(&self.moved),
            file: self.file.clone(),
            stop: Arc::clone(&self.stop),
        }
    }

    fn counting_sent<R: Read>(&self, inner: R) -> Counting<R> {
        Counting {
            inner,
            moved: Arc::clone(&self.sent),
            file: self.file.clone(),
            stop: Arc::clone(&self.stop),
        }
    }

    /// Stream `path` to the store with one PUT. Returns the new ETag.
    pub fn put_file(&self, url: &str, path: &Path) -> Result<String, String> {
        let len = fs::metadata(path)
            .map_err(|e| format!("stat {}: {e}", path.display()))?
            .len();
        if len > MAX_FILE_BYTES {
            return Err(format!("{} is larger than 5 GiB", path.display()));
        }
        let small = len < RANGED_MIN_BYTES;
        self.used(url);
        let send = |agent: &ureq::Agent| {
            self.restart_file();
            let file = fs::File::open(path)?;
            let request = if small { agent.put(url).timeout(time_limit(len)) } else { agent.put(url) };
            request
                .set("Content-Type", "application/octet-stream")
                .set("Content-Length", &len.to_string())
                // `take` keeps the body at the declared length if the file grows.
                .send(self.counting_sent(file.take(len)))
        };
        let resp = if small { over_live_line(&self.agent, &self.big_agent, send) } else { send(&self.big_agent) }
            .map_err(|e| map_ureq_err("file PUT", e))?;
        match resp.header("etag").map(|v| v.trim().trim_matches('"')) {
            Some(etag) if !etag.is_empty() => Ok(etag.to_string()),
            // The store sent no ETag: hash the file, as the store did.
            _ => hash_file(path).map(|(md5, _)| md5),
        }
    }

    /// Make the empty object that stands for a folder.
    pub fn put_folder(&self, url: &str) -> Result<(), String> {
        match over_live_line(&self.agent, &self.big_agent, |agent| agent.put(url).timeout(time_limit(0)).send_bytes(&[])) {
            Ok(_) => Ok(()),
            Err(e) => Err(map_ureq_err("folder PUT", e)),
        }
    }

    /// Delete one object. A missing object counts as deleted.
    pub fn delete(&self, url: &str) -> Result<(), String> {
        match over_live_line(&self.agent, &self.big_agent, |agent| agent.delete(url).timeout(time_limit(0)).call()) {
            Ok(_) | Err(ureq::Error::Status(404, _)) => Ok(()),
            Err(e) => Err(map_ureq_err("file DELETE", e)),
        }
    }

    /// Stream one object into `dest_tmp` and check it against `size` and
    /// `md5_hex` (the hash check is skipped when it is empty). On any
    /// error the temp file is removed.
    pub fn get_file(
        &self,
        url: &str,
        dest_tmp: &Path,
        size: u64,
        md5_hex: &str,
    ) -> Result<(), String> {
        self.restart_file();
        self.used(url);
        let resp = over_live_line(&self.agent, &self.big_agent, |agent| agent.get(url).timeout(time_limit(size)).call())
            .map_err(|e| map_ureq_err("file GET", e))?;
        let result = stream_to_file(self.counting(resp.into_reader()), dest_tmp, size, md5_hex);
        if result.is_err() {
            let _ = fs::remove_file(dest_tmp);
        }
        result
    }
}

impl FileStore {
    /// Like `get_file`, but a big file downloads as parallel byte ranges.
    pub fn get_file_fast(
        &self,
        url: &str,
        dest_tmp: &Path,
        size: u64,
        md5_hex: &str,
    ) -> Result<(), String> {
        if size < RANGED_MIN_BYTES {
            return self.get_file(url, dest_tmp, size, md5_hex);
        }
        self.get_ranged(url, dest_tmp, size, md5_hex, PART_BYTES)
    }

    fn get_ranged(
        &self,
        url: &str,
        dest_tmp: &Path,
        size: u64,
        md5_hex: &str,
        part_bytes: u64,
    ) -> Result<(), String> {
        self.restart_file();
        let result = (|| {
            let file = fs::File::create(dest_tmp)
                .map_err(|e| format!("create temp file: {e}"))?;
            file.set_len(size)
                .map_err(|e| format!("size temp file: {e}"))?;
            let parts: Vec<(u64, u64)> = (0..size)
                .step_by(part_bytes as usize)
                .map(|start| (start, (start + part_bytes).min(size) - 1))
                .collect();
            let results = super::pool::parallel_map(&parts, PART_WORKERS, |&(start, end)| {
                let mut attempt = 0;
                loop {
                    match self.get_range(url, &file, start, end) {
                        Ok(()) => return Ok(()),
                        Err(_) if attempt < PART_RETRIES && !self.stop.load(Ordering::Acquire) => {
                            attempt += 1;
                            std::thread::sleep(Duration::from_millis(250 << attempt));
                        }
                        Err(err) => return Err(err),
                    }
                }
            });
            results.into_iter().collect::<Result<Vec<()>, String>>()?;
            file.sync_all().ok();
            drop(file);
            let (got, written) = hash_file(dest_tmp)?;
            if written != size {
                return Err(format!("size mismatch: got {written}, expected {size}"));
            }
            let want = md5_hex.trim();
            if !want.is_empty() && !got.eq_ignore_ascii_case(want) {
                return Err(format!("file hash mismatch: expected {want}, got {got}"));
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(dest_tmp);
        }
        result
    }

    /// Write bytes `start..=end` of the object into `file` at the same offset.
    fn get_range(&self, url: &str, file: &fs::File, start: u64, end: u64) -> Result<(), String> {
        let range = format!("bytes={start}-{end}");
        let get = |agent: &ureq::Agent| agent.get(url).timeout(time_limit(end - start)).set("Range", &range).call();
        let resp = over_live_line(&self.agent, &self.big_agent, get)
            .map_err(|e| map_ureq_err("file GET range", e))?;
        if resp.status() != 206 {
            return Err(format!(
                "store ignored range request (HTTP {})",
                resp.status()
            ));
        }
        let mut reader = self.counting(resp.into_reader());
        let mut buf = vec![0u8; 256 * 1024];
        let mut offset = start;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("file GET range: {e}"))?;
            if n == 0 {
                break;
            }
            if offset + n as u64 > end + 1 {
                return Err("store sent more bytes than asked".into());
            }
            write_all_at(file, &buf[..n], offset).map_err(|e| format!("write: {e}"))?;
            offset += n as u64;
        }
        if offset != end + 1 {
            return Err(format!(
                "short range: got {} of {}",
                offset - start,
                end + 1 - start
            ));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn write_all_at(file: &fs::File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(windows)]
fn write_all_at(file: &fs::File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

/// MD5 and size of a file, streamed from disk.
pub fn hash_file(path: &Path) -> Result<(String, u64), String> {
    let file = fs::File::open(path).map_err(|e| format!("open file: {e}"))?;
    copy_hashed(file, std::io::sink()).map_err(|e| format!("read file: {e}"))
}

fn stream_to_file(reader: impl Read, dest: &Path, size: u64, md5_hex: &str) -> Result<(), String> {
    let mut file = fs::File::create(dest).map_err(|e| format!("create temp file: {e}"))?;
    let (got, written) =
        copy_hashed(reader, &mut file).map_err(|e| format!("file GET: {e}"))?;
    file.sync_all().ok();
    if written != size {
        return Err(format!("size mismatch: got {written}, expected {size}"));
    }
    let want = md5_hex.trim();
    if !want.is_empty() && !got.eq_ignore_ascii_case(want) {
        return Err(format!("file hash mismatch: expected {want}, got {got}"));
    }
    Ok(())
}

/// Copy `reader` into `writer`, returning the MD5 hex and byte count.
fn copy_hashed(mut reader: impl Read, mut writer: impl Write) -> std::io::Result<(String, u64)> {
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

fn map_ureq_err(op: &str, err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(404, _) => format!("{op}: file missing in store"),
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            let snippet: String = body.chars().take(200).collect();
            format!("{op} HTTP {code}: {snippet}")
        }
        // Signed URLs carry a signature; never put the URL in a log line.
        ureq::Error::Transport(t) => {
            let cause = std::error::Error::source(&t).map(|cause| cause.to_string());
            match t.message().map(str::to_string).or(cause) {
                Some(why) => format!("{op}: {}: {why}", t.kind()),
                None => format!("{op}: {}", t.kind()),
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("bst-store-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// One-shot HTTP server. Replies with `status_line`, `extra` headers and
    /// `body`. Sends back the request line, headers and PUT body it read.
    pub(in crate::sync) fn serve_once(
        status_line: &'static str,
        extra: &'static str,
        body: Vec<u8>,
    ) -> (String, mpsc::Receiver<(String, Vec<u8>)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/obj", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = v.trim().parse().unwrap();
                }
                head.push_str(&line);
            }
            let mut got = vec![0u8; content_length];
            reader.read_exact(&mut got).unwrap();
            let mut out = stream;
            write!(
                out,
                "HTTP/1.1 {status_line}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            out.write_all(&body).unwrap();
            let _ = tx.send((head, got));
        });
        (url, rx)
    }

    #[test]
    fn put_streams_body_with_content_length_and_returns_etag() {
        let dir = temp_dir("put");
        let file = dir.join("a.bin");
        let data: Vec<u8> = (0..300_000u32).map(|n| n as u8).collect();
        fs::write(&file, &data).unwrap();
        let (url, rx) = serve_once("200 OK", "ETag: \"e-123\"\r\n", Vec::new());
        let etag = FileStore::new().put_file(&url, &file).unwrap();
        assert_eq!(etag, "e-123");
        let (head, body) = rx.recv().unwrap();
        assert!(head.to_ascii_lowercase().contains("content-length: 300000"));
        assert!(!head.to_ascii_lowercase().contains("transfer-encoding"));
        assert_eq!(body, data);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn file_progress_follows_one_file_until_it_ends() {
        let dir = temp_dir("progress");
        let file = dir.join("a.bin");
        fs::write(&file, vec![1u8; 1000]).unwrap();
        let (url, _rx) = serve_once("200 OK", "ETag: \"e\"\r\n", Vec::new());
        let store = FileStore::new();
        let tracked = store.for_file("a.bin", 4000, true);
        assert_eq!(store.file_progress()["a.bin"], 0);
        tracked.put_file(&url, &file).unwrap();
        assert_eq!(store.file_progress()["a.bin"], 25);
        assert_eq!(store.bytes_sent(), 1000);
        store.file_ended("a.bin");
        assert!(store.file_progress().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn put_without_etag_header_hashes_the_file() {
        let dir = temp_dir("put-nover");
        let file = dir.join("empty.txt");
        fs::write(&file, b"").unwrap();
        let (url, _rx) = serve_once("200 OK", "", Vec::new());
        assert_eq!(
            FileStore::new().put_file(&url, &file).unwrap(),
            "d41d8cd98f00b204e9800998ecf8427e"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn get_checks_size_and_hash_and_cleans_temp_on_mismatch() {
        let dir = temp_dir("get");
        let tmp = dir.join(".1.bst-tmp");
        let body = b"hello world".to_vec();
        let sha = hex::encode(Md5::digest(&body));

        let (url, _rx) = serve_once("200 OK", "", body.clone());
        FileStore::new().get_file(&url, &tmp, 11, &sha).unwrap();
        assert_eq!(fs::read(&tmp).unwrap(), body);
        fs::remove_file(&tmp).unwrap();

        let (url, _rx) = serve_once("200 OK", "", body.clone());
        let err = FileStore::new()
            .get_file(&url, &tmp, 11, &"0".repeat(64))
            .unwrap_err();
        assert!(err.contains("hash mismatch"), "{err}");
        assert!(!tmp.exists());

        let (url, _rx) = serve_once("200 OK", "", body);
        let err = FileStore::new().get_file(&url, &tmp, 12, "").unwrap_err();
        assert!(err.contains("size mismatch"), "{err}");
        assert!(!tmp.exists());
        let _ = fs::remove_dir_all(dir);
    }

    /// Serves `body` with Range support on every connection, until dropped.
    fn serve_ranges(body: Vec<u8>) -> String {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/obj", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let body = body.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut range = None;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                            let (a, b) = v.trim().split_once('-').unwrap();
                            range =
                                Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
                        }
                    }
                    let (a, b) = range.unwrap();
                    let part = &body[a..=b];
                    let mut out = stream;
                    write!(
                        out,
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        part.len()
                    )
                    .unwrap();
                    out.write_all(part).unwrap();
                });
            }
        });
        url
    }

    #[test]
    fn ranged_get_assembles_parts_and_checks_hash() {
        let dir = temp_dir("ranged");
        let tmp = dir.join(".big.bst-tmp");
        let body: Vec<u8> = (0..1_000_003u32).map(|n| (n % 251) as u8).collect();
        let md5 = hex::encode(Md5::digest(&body));
        let url = serve_ranges(body.clone());
        let store = FileStore::new();
        store
            .get_ranged(&url, &tmp, body.len() as u64, &md5, 64 * 1024)
            .unwrap();
        assert_eq!(fs::read(&tmp).unwrap(), body);
        assert_eq!(store.bytes_received(), body.len() as u64);
        let err = store
            .get_ranged(&url, &tmp, body.len() as u64, &"0".repeat(32), 64 * 1024)
            .unwrap_err();
        assert!(err.contains("hash mismatch"), "{err}");
        assert!(!tmp.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stop_ends_a_transfer() {
        let dir = temp_dir("stop");
        let tmp = dir.join(".s.bst-tmp");
        let body: Vec<u8> = vec![7u8; 200_000];
        let url = serve_ranges(body.clone());
        let stop = Arc::new(AtomicBool::new(true));
        let store = FileStore::new().with_stop(stop);
        let err = store
            .get_ranged(&url, &tmp, body.len() as u64, "", 64 * 1024)
            .unwrap_err();
        assert!(err.contains("stopped"), "{err}");
        assert!(!tmp.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stop_ends_an_upload() {
        let dir = temp_dir("stop-put");
        let src = dir.join("a.sql");
        fs::write(&src, vec![7u8; 200_000]).unwrap();
        let (url, _rx) = serve_once("200 OK", "", Vec::new());
        let store = FileStore::new().with_stop(Arc::new(AtomicBool::new(true)));
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || tx.send(store.put_file(&url, &src)));
        let result = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the upload never ended");
        assert!(result.is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn errors_never_contain_the_url() {
        let dir = temp_dir("err");
        let tmp = dir.join("x.bst-tmp");
        let (url, _rx) = serve_once("404 Not Found", "", Vec::new());
        let err = FileStore::new().get_file(&url, &tmp, 0, "").unwrap_err();
        assert!(err.contains("missing in store"));
        assert!(!err.contains("127.0.0.1"));
        let _ = fs::remove_dir_all(dir);
    }
}
