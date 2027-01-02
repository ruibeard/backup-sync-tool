//! Blocking client for the sync endpoints: list the customer folder, ask what
//! changed since, say what this device changed, and sign URLs. The bucket is
//! the index; Laravel keeps only a short list of changes.

use super::store::over_live_line;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// One object in the customer folder.
#[derive(Debug, Clone, Deserialize)]
pub struct RemoteFile {
    pub path: String,
    pub size: u64,
    /// Object ETag without quotes; the file's MD5 for single-part uploads.
    pub etag: String,
    /// ISO 8601 UTC, e.g. `2026-01-02T03:04:05.000Z`.
    pub modified: String,
    /// Backup folder: when this file was uploaded on the site. Each such
    /// upload is downloaded once.
    #[serde(default)]
    pub sent: Option<String>,
}

impl RemoteFile {
    /// The entry of a folder itself: an empty object.
    pub fn folder(path: &str) -> Self {
        Self { path: path.into(), size: 0, etag: String::new(), modified: String::new(), sent: None }
    }
}

/// The customer folder: its files, and whether it is a backup folder.
#[derive(Debug, Clone, Deserialize)]
pub struct Listing {
    pub files: Vec<RemoteFile>,
    /// Folders with an entry of their own, so they exist without files.
    /// `None`: a server that does not tell.
    pub folders: Option<Vec<String>>,
    /// Backup folder: this device downloads only files uploaded on the site,
    /// and a file deleted here stays in the bucket.
    #[serde(default, rename = "mode", deserialize_with = "is_backup")]
    pub backup: bool,
    /// The newest change when the listing began. `None`: a server without a
    /// list of changes.
    pub cursor: Option<u64>,
}

/// What the bucket holds at one path since change `number`.
#[derive(Debug, Clone, Deserialize)]
pub struct Change {
    pub number: u64,
    /// Ends in "/" for a folder's own entry.
    pub path: String,
    /// `None`: it is gone.
    pub file: Option<RemoteFile>,
    /// A signed GET URL, so the download needs no extra request.
    pub url: Option<String>,
}

/// The changes after a cursor, in order.
#[derive(Debug, Clone, Deserialize)]
pub struct Changes {
    /// Ask again after this one.
    pub cursor: u64,
    /// The list does not go back that far: read the whole folder.
    pub reset: bool,
    /// A device with an older app is at work. It does not say what it changes.
    pub old_apps: bool,
    pub changes: Vec<Change>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Put,
    Delete,
}

impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
        }
    }
}

#[derive(Debug, Clone)]
pub enum ApiError {
    Auth(String),
    Other(String),
}

impl ApiError {
    /// The server answered, and said no to this request: others may still work.
    pub fn is_refusal(&self) -> bool {
        matches!(self, Self::Other(text) if text.starts_with("HTTP 4") && !text.starts_with("HTTP 429"))
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth(m) | Self::Other(m) => write!(f, "{m}"),
        }
    }
}

impl From<ApiError> for String {
    fn from(value: ApiError) -> Self {
        value.to_string()
    }
}

/// One rename inside the bucket: `from` must still hold `etag`.
#[derive(Debug, Clone)]
pub struct MoveRequest {
    /// `None`: copy any stored version (current or old) with this MD5.
    pub from: Option<String>,
    pub to: String,
    pub etag: String,
}

pub struct SyncApiClient {
    base: String,
    token: String,
    agent: ureq::Agent,
    /// Moves copy inside the store; a batch of big files takes minutes.
    slow_agent: ureq::Agent,
    /// Short questions, many times a minute, on a connection that stays open.
    quick_agent: ureq::Agent,
    /// A new connection each time, see `over_live_line`.
    new_agent: ureq::Agent,
    /// The server knows this app's version.
    version_told: AtomicBool,
}

/// `limit` covers a whole request. ureq forgets `timeout_read` on a reused
/// connection, so without a limit one lost reply stops the sync for good.
fn agent(limit: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(8))
        .timeout(limit)
        .max_idle_connections_per_host(4)
        .build()
}

impl SyncApiClient {
    pub fn new(pair_api_base: &str, device_token: &str) -> Self {
        Self {
            base: pair_api_base.trim_end_matches('/').to_string(),
            token: device_token.to_string(),
            agent: agent(Duration::from_secs(300)),
            slow_agent: agent(Duration::from_secs(900)),
            quick_agent: agent(Duration::from_secs(20)),
            new_agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(8))
                .timeout(Duration::from_secs(300))
                .max_idle_connections(0)
                .build(),
            version_told: AtomicBool::new(false),
        }
    }

    fn get(&self, kept: &ureq::Agent, what: &str) -> Result<ureq::Response, ApiError> {
        let (url, auth) = (format!("{}/api/sync/{what}", self.base), format!("Bearer {}", self.token));
        over_live_line(kept, &self.new_agent, |agent| agent.get(&url).set("Authorization", &auth).call())
            .map_err(map_ureq)
    }

    /// Only for requests that do no harm when they arrive twice.
    fn post(&self, kept: &ureq::Agent, what: &str, body: &serde_json::Value) -> Result<ureq::Response, ApiError> {
        let (url, auth) = (format!("{}/api/sync/{what}", self.base), format!("Bearer {}", self.token));
        let body = body.to_string();
        over_live_line(kept, &self.new_agent, |agent| {
            agent
                .post(&url)
                .set("Authorization", &auth)
                .set("Content-Type", "application/json")
                .send_string(&body)
        })
        .map_err(map_ureq)
    }

    /// Every file in the customer folder, and the folder's mode. The first
    /// one that works also tells the server this app's version.
    pub fn list_files(&self) -> Result<Listing, ApiError> {
        let what = if self.version_told.load(Ordering::Relaxed) {
            "files"
        } else {
            concat!("files?app_version=", env!("CARGO_PKG_VERSION"))
        };
        let resp = self.get(&self.agent, what)?;
        self.version_told.store(true, Ordering::Relaxed);
        read_json(resp)
    }

    /// What changed in the bucket after change `since`.
    pub fn changes(&self, since: u64) -> Result<Changes, ApiError> {
        let resp = self.get(&self.quick_agent, &format!("changes?since={since}"))?;
        read_json(resp)
    }

    /// Say that this device changed these paths in the bucket. The server
    /// looks there itself, and answers with the number of each change.
    pub fn changed(&self, paths: &[String]) -> Result<HashMap<String, u64>, ApiError> {
        let resp = self.post(&self.quick_agent, "changed", &json!({ "paths": paths }))?;
        let numbers = read_json::<serde_json::Value>(resp)?.get("numbers").cloned().unwrap_or_default();
        serde_json::from_value(numbers).map_err(|e| ApiError::Other(format!("numbers: {e}")))
    }

    /// Presigned URLs for one method, one per path, in request order.
    pub fn sign(&self, method: Method, paths: &[String]) -> Result<Vec<String>, ApiError> {
        let body = json!({ "method": method.as_str(), "paths": paths, "reports": true });
        let resp = self.post(&self.quick_agent, "sign", &body)?;
        signed_urls(&read_json(resp)?, paths.len())
    }

    /// Server-side renames. One result per move, in order: the new ETag,
    /// or the reason it failed (the caller then uploads the file).
    pub fn move_files(
        &self,
        moves: &[MoveRequest],
    ) -> Result<Vec<Result<String, String>>, ApiError> {
        let list: Vec<_> = moves
            .iter()
            .map(|m| json!({ "from": m.from, "to": m.to, "etag": m.etag }))
            .collect();
        let resp = self
            .slow_agent
            .post(&format!("{}/api/sync/move", self.base))
            .set("Authorization", &format!("Bearer {}", self.token))
            .set("Content-Type", "application/json")
            .send_string(&json!({ "moves": list }).to_string())
            .map_err(map_ureq)?;
        move_results(&read_json(resp)?, moves.len())
    }

    /// Revoke this device, so the server stops listing it.
    pub fn disconnect(&self) -> Result<(), ApiError> {
        self.agent
            .post(&format!("{}/api/sync/disconnect", self.base))
            .set("Authorization", &format!("Bearer {}", self.token))
            .send_string("")
            .map_err(map_ureq)?;
        Ok(())
    }
}

fn move_results(
    parsed: &serde_json::Value,
    expected: usize,
) -> Result<Vec<Result<String, String>>, ApiError> {
    let results = parsed
        .get("results")
        .and_then(|v| v.as_array())
        .filter(|r| r.len() == expected)
        .ok_or_else(|| ApiError::Other(format!("expected {expected} move results")))?;
    Ok(results
        .iter()
        .map(|r| match r.get("etag").and_then(|e| e.as_str()) {
            Some(etag) => Ok(etag.to_string()),
            None => Err(r
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("move failed")
                .to_string()),
        })
        .collect())
}

fn is_backup<'de, D: serde::Deserializer<'de>>(mode: D) -> Result<bool, D::Error> {
    Ok(Option::<String>::deserialize(mode)?.as_deref() == Some("backup"))
}

/// Read `urls` from a response; it must hold exactly `expected` strings.
fn signed_urls(parsed: &serde_json::Value, expected: usize) -> Result<Vec<String>, ApiError> {
    let urls = parsed
        .get("urls")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ApiError::Other("response without urls".into()))?;
    let urls: Vec<String> = urls
        .iter()
        .filter_map(|u| u.as_str().map(str::to_string))
        .collect();
    if urls.len() != expected {
        return Err(ApiError::Other(format!(
            "expected {expected} signed URLs, got {}",
            urls.len()
        )));
    }
    Ok(urls)
}

fn map_ureq(err: ureq::Error) -> ApiError {
    match err {
        // Only 401 means the token is not valid any more. A 403 can come from
        // a firewall or a proxy: keep the pairing and try again.
        ureq::Error::Status(401, resp) => {
            let body = resp.into_string().unwrap_or_default();
            ApiError::Auth(format!("HTTP auth failure: {body}"))
        }
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            ApiError::Other(format!("HTTP {code}: {body}"))
        }
        other => ApiError::Other(other.to_string()),
    }
}

fn read_json<T: serde::de::DeserializeOwned>(resp: ureq::Response) -> Result<T, ApiError> {
    // Not `into_string`: it stops at 10 MB, about 60,000 files.
    let body = std::io::BufReader::new(resp.into_reader());
    serde_json::from_reader(body).map_err(|e| ApiError::Other(format!("json: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_file_list() {
        let body = json!({ "files": [
            { "path": "a/b.txt", "size": 3, "etag": "abc", "modified": "2026-01-02T03:04:05.000Z" },
            { "path": "c.txt", "size": 3, "etag": "abc", "modified": "2026-01-02T03:04:05.000Z", "sent": "T1" }
        ]});
        let parse = |body: &serde_json::Value| serde_json::from_value::<Listing>(body.clone());
        let listing = parse(&body).unwrap();
        assert!(!listing.backup && listing.folders.is_none() && listing.cursor.is_none());
        let files = listing.files;
        assert_eq!(files[0].path, "a/b.txt");
        assert_eq!(files[0].size, 3);
        assert_eq!(files[0].sent, None);
        assert_eq!(files[1].sent.as_deref(), Some("T1"));
        assert!(parse(&json!({})).is_err());
        let backup = parse(&json!({ "files": [], "folders": ["a"], "mode": "backup", "cursor": 5 })).unwrap();
        assert_eq!((backup.backup, backup.folders, backup.cursor), (true, Some(vec!["a".to_string()]), Some(5)));
    }

    #[test]
    fn parses_changes() {
        let body = json!({ "cursor": 9, "reset": false, "old_apps": false, "changes": [
            { "number": 8, "path": "a.txt", "url": "https://s/a",
              "file": { "path": "a.txt", "size": 1, "etag": "e", "modified": "2026-01-02T03:04:05.000Z" } },
            { "number": 9, "path": "old/", "file": null, "url": null }
        ]});
        let got: Changes = serde_json::from_value(body).unwrap();
        assert_eq!((got.cursor, got.changes[0].number), (9, 8));
        assert_eq!(got.changes[0].file.as_ref().unwrap().etag, "e");
        assert!(got.changes[1].file.is_none() && got.changes[1].url.is_none());
    }

    #[test]
    fn only_401_ends_the_pairing() {
        let status = |code| map_ureq(ureq::Error::Status(code, ureq::Response::new(code, "x", "").unwrap()));
        assert!(matches!(status(401), ApiError::Auth(_)));
        assert!(matches!(status(403), ApiError::Other(_)));
    }

    #[test]
    fn a_lost_reply_on_a_reused_connection_times_out() {
        use std::io::{BufRead, BufReader, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
            while !lines.next().unwrap().unwrap().is_empty() {}
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
            // The second request on this connection never gets a reply.
            while lines.next().is_some_and(|line| line.is_ok_and(|line| !line.is_empty())) {}
            tx.send("second request").unwrap();
            std::thread::sleep(Duration::from_secs(20));
        });
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let agent = agent(Duration::from_secs(1));
            assert_eq!(agent.get(&url).call().unwrap().into_string().unwrap(), "ok");
            done.send(agent.get(&url).call().is_err()).unwrap();
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok("second request"));
        assert_eq!(result.recv_timeout(Duration::from_secs(5)), Ok(true));
    }

    #[test]
    fn the_version_is_told_once() {
        use std::io::{BufRead, BufReader, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = SyncApiClient::new(&format!("http://{}", server.local_addr().unwrap()), "token");
        let asked = std::thread::spawn(move || {
            ["500 Oops", "200 OK", "200 OK"].map(|status| {
                let (mut socket, _) = server.accept().unwrap();
                let mut lines = BufReader::new(socket.try_clone().unwrap()).lines();
                let first = lines.next().unwrap().unwrap();
                while !lines.next().unwrap().unwrap().is_empty() {}
                write!(socket, "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 12\r\n\r\n{{\"files\":[]}}").unwrap();
                first
            })
        });
        assert!(api.list_files().is_err());
        assert!(api.list_files().is_ok() && api.list_files().is_ok());
        let told = concat!("GET /api/sync/files?app_version=", env!("CARGO_PKG_VERSION"), " HTTP/1.1");
        assert_eq!(asked.join().unwrap(), [told, told, "GET /api/sync/files HTTP/1.1"]);
    }

    #[test]
    fn long_file_lists_are_read_whole() {
        let body = format!(r#"{{"files":[],"pad":"{}"}}"#, "x".repeat(11 * 1024 * 1024));
        let resp = ureq::Response::new(200, "OK", &body).unwrap();
        assert!(read_json::<serde_json::Value>(resp).is_ok());
    }

    #[test]
    fn signed_urls_keep_order_and_count() {
        let body = json!({ "urls": ["https://s/a?sig", "https://s/b?sig"], "expires_in": 3600 });
        assert_eq!(
            signed_urls(&body, 2).unwrap(),
            vec!["https://s/a?sig".to_string(), "https://s/b?sig".to_string()]
        );
        // A short or missing list must fail loudly, not touch the wrong file.
        assert!(signed_urls(&body, 3).is_err());
        assert!(signed_urls(&json!({ "missing": [] }), 0).is_err());
    }
}
