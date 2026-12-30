//! Google Drive storage: a plain restic repository and coordination records
//! in a folder of the person's own Google Drive (`drive.file` scope).
//!
//! Unlike S3 and Dropbox, Google Drive identifies files by server-assigned IDs
//! and allows duplicate filenames in the same folder, with no `If-None-Match`
//! on path writes. It does enforce uniqueness on `files.create` when given a
//! pre-generated ID from `files.generateIds` (returning 409 Conflict if taken).
//! [`GdriveCoordinator`] uses that for every append-only log (`heads`,
//! `devices`, `epochs`, `keys`): `account.json` carries the pre-generated IDs
//! for position 1 of each log in its `appProperties`, and each entry `seq`
//! carries the pre-generated ID for `seq + 1` in its `appProperties.next_id`.
//! Concurrent appends race on the same Drive file ID, so Google Drive accepts
//! one and turns the other away with 409, and probing forward reads directly by
//! ID without waiting on `files.list` indexing.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use rustic_core::{
    ALL_FILE_TYPES, BytesList, ErrorKind as RusticErrorKind, FileType, Id, ReadBackend, RusticError, RusticResult,
    WriteBackend,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    Head,
    bucket::{NoCreateOnly, nonce},
    devices::{Anchor, DeviceEntry, JoinRequest},
    epoch::{EpochRecord, Grant},
    head::{Coordinator, seq_filename},
    http::{HttpClient, StreamingResponse, Url, form_encode, parse_retry_after},
    repo::RepoSpec,
    storage::MAX_OBJECT_BYTES,
};

/// Default Google Drive API base URL.
const DEFAULT_API_URL: &str = "https://www.googleapis.com";
/// Default Google OAuth2 token endpoint.
pub const DEFAULT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// Default folder in the person's My Drive.
pub const DEFAULT_ROOT: &str = "/Omacloud";

const SHORT_TIMEOUT: Duration = Duration::from_secs(60);
const IO_TIMEOUT: Duration = Duration::from_secs(600);

const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
/// Google Drive's multipart upload limit is 5 MiB; larger packs use resumable uploads.
const MULTIPART_LIMIT: usize = 5 * 1024 * 1024;
/// Maximum parents combined into one `files.list` query when listing `data/00..ff`.
const LIST_PARENT_BATCH: usize = 25;
/// Parallel readers for catching up on logs or listing pack buckets.
const READERS: usize = 8;
/// Default retries for transient errors (429, 403 rate limit, 5xx, timeouts).
const DEFAULT_RETRIES: usize = 5;

const CHANGED: &str = "changed";
const CHECK: &str = "create-only-check";
const COORDINATION: &str = "omacloud-coordination";

/// Errors from Google Drive, typed so [`crate::bucket::key_refused`] and
/// [`crate::bucket::unreachable`] classify them consistently with S3/Dropbox.
#[derive(Debug, thiserror::Error)]
pub enum GdriveError {
    #[error("Google Drive refused this device's sign-in: {0}")]
    KeyRefused(String),
    #[error("Google Drive could not be reached: {0}")]
    Unreachable(String),
    #[error("Google Drive file not found: {0}")]
    NotFound(String),
    #[error("Google Drive file ID already exists: {0}")]
    Conflict(String),
    #[error("Google Drive answered {status}: {body}")]
    Api { status: u16, body: String },
}

#[derive(Clone)]
struct CachedToken {
    access: String,
    until: Instant,
}

type TokenKey = (String, String, String);
type TokenSlot = Arc<Mutex<Option<CachedToken>>>;

fn token_slot(key: &TokenKey) -> TokenSlot {
    static CACHE: OnceLock<Mutex<HashMap<TokenKey, TokenSlot>>> = OnceLock::new();
    let mut map = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap();
    map.entry(key.clone())
        .or_insert_with(|| Arc::new(Mutex::new(None)))
        .clone()
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default = "default_expires")]
    expires_in: u64,
}

fn default_expires() -> u64 {
    3600
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DriveFile {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub trashed: bool,
    #[serde(default)]
    pub parents: Vec<String>,
    #[serde(default)]
    pub app_properties: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileList {
    #[serde(default)]
    files: Vec<DriveFile>,
    #[serde(default)]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct GeneratedIds {
    #[serde(default)]
    ids: Vec<String>,
}

/// Escape a literal value for Google Drive's `q` query string.
fn escape_q(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

type FolderCache = Arc<Mutex<HashMap<String, Vec<String>>>>;

fn shared_http() -> &'static HttpClient {
    static HTTP: OnceLock<HttpClient> = OnceLock::new();
    HTTP.get_or_init(|| HttpClient::with_timeouts(Duration::from_secs(10), SHORT_TIMEOUT))
}

fn folder_cache(key: &TokenKey) -> FolderCache {
    static CACHE: OnceLock<Mutex<HashMap<TokenKey, FolderCache>>> = OnceLock::new();
    let mut map = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap();
    map.entry(key.clone())
        .or_insert_with(|| Arc::new(Mutex::new(HashMap::new())))
        .clone()
}

fn parents_clause(parent_ids: &[String]) -> String {
    parent_ids
        .iter()
        .map(|id| format!("'{}' in parents", escape_q(id)))
        .collect::<Vec<_>>()
        .join(" or ")
}

/// Whether a 403 JSON response from Google Drive is an explicit rate limit
/// (the write was not applied, so even create-only writes may retry).
fn is_rate_limit_403(body: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    v["error"]["errors"].as_array().is_some_and(|list| {
        list.iter().any(|e| {
            matches!(
                e["reason"].as_str(),
                Some("rateLimitExceeded" | "userRateLimitExceeded" | "sharingRateLimitExceeded")
            )
        })
    })
}

/// Whether a 403 JSON response is a transient Google Drive backend error
/// (only safe to retry when `retry_transient` is true).
fn is_transient_403(body: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    v["error"]["errors"].as_array().is_some_and(|list| {
        list.iter()
            .any(|e| matches!(e["reason"].as_str(), Some("backendError" | "internalError")))
    })
}

/// Whether a 403 JSON response is the person's Drive being full (not a refused key).
fn is_quota_exceeded_403(body: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    v["error"]["errors"].as_array().is_some_and(|list| {
        list.iter()
            .any(|e| e["reason"].as_str() == Some("storageQuotaExceeded"))
    })
}

/// Whether a token-endpoint 400 error means the refresh token or client was refused.
fn is_token_refused(status: u16, body: &str) -> bool {
    if status == 401 {
        return true;
    }
    if status != 400 {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_string))
        .is_some_and(|err| matches!(err.as_str(), "invalid_grant" | "invalid_client" | "unauthorized_client"))
}

fn retry_after(headers: &[(String, String)]) -> Option<Duration> {
    parse_retry_after(headers)
}

fn jitter(base: Duration) -> Duration {
    let extra_ms = u64::from(rand::random::<u16>()) % 100;
    base + Duration::from_millis(extra_ms)
}

fn build_multipart(metadata: &serde_json::Value, bytes: &[u8]) -> (String, Bytes) {
    let boundary = format!("omacloud-{}", hex::encode(rand::random::<[u8; 16]>()));
    let meta = serde_json::to_vec(metadata).expect("json");
    let mut body = Vec::with_capacity(meta.len() + bytes.len() + 256);
    body.extend_from_slice(format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n").as_bytes());
    body.extend_from_slice(&meta);
    body.extend_from_slice(format!("\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/related; boundary={boundary}"), Bytes::from(body))
}

fn parse_json_bytes<T: DeserializeOwned>(status: u16, bytes: &[u8], what: &str) -> Result<T, GdriveError> {
    serde_json::from_slice(bytes).map_err(|e| GdriveError::Api {
        status,
        body: format!("bad {what} JSON: {e}"),
    })
}

fn url_with_params(base: &str, params: &[(&str, &str)]) -> Result<String, GdriveError> {
    Url::parse_with_params(base, params.iter().copied()).map_err(|e| GdriveError::Api {
        status: 0,
        body: format!("bad URL {base}: {e}"),
    })
}

fn normalize_segments(path: &str) -> Vec<String> {
    path.split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
        .map(str::to_string)
        .collect()
}

/// Low-level Google Drive API v3 client shared by [`GdriveBackend`],
/// [`GdriveCoordinator`] and [`crate::bucket::Inbox`].
#[derive(Clone, Debug)]
pub(crate) struct GdriveClient {
    http: HttpClient,
    api_url: String,
    token_url: String,
    client_id: String,
    client_secret: String,
    refresh_token: String,
    root: String,
    root_segments: Vec<String>,
    retries: usize,
    /// Full path from My Drive root (e.g. `"Omacloud/data/0a"`) -> matching Drive folder IDs
    /// (oldest first; first is canonical for writes). Shared per account/endpoint.
    folders: FolderCache,
    /// Serializes folder creation within this client so concurrent threads don't create duplicates.
    create_dir_lock: Arc<Mutex<()>>,
    /// `(parent_folder_id, file_name)` -> Drive file ID.
    files: Arc<Mutex<HashMap<(String, String), String>>>,
    /// Pool of pre-generated Drive file IDs for deduplicated `write_bytes` retries.
    next_ids: Arc<Mutex<Vec<String>>>,
}

impl GdriveClient {
    pub(crate) fn from_options(options: &BTreeMap<String, String>, root_override: Option<&str>) -> Result<Self> {
        let client_id = options
            .get("client_id")
            .filter(|s| !s.is_empty())
            .context("Google Drive config is missing client_id")?
            .clone();
        let client_secret = options.get("client_secret").cloned().unwrap_or_default();
        let refresh_token = options
            .get("refresh_token")
            .filter(|s| !s.is_empty())
            .context("Google Drive config is missing refresh_token")?
            .clone();
        let api_url = options
            .get("api_url")
            .map_or(DEFAULT_API_URL, String::as_str)
            .trim_end_matches('/')
            .to_string();
        let token_url = options
            .get("token_url")
            .map_or(DEFAULT_TOKEN_URL, String::as_str)
            .to_string();
        let root = root_override
            .map(str::to_string)
            .or_else(|| options.get("root").cloned())
            .unwrap_or_else(|| DEFAULT_ROOT.to_string());
        let root_segments = normalize_segments(&root);
        let retries = match options.get("retry").map(String::as_str) {
            Some("false" | "off") => 0,
            None | Some("default") => DEFAULT_RETRIES,
            Some(n) => n.parse().context("parsing Google Drive retry count")?,
        };
        let folder_key = (api_url.clone(), client_id.clone(), refresh_token.clone());
        Ok(Self {
            http: shared_http().clone(),
            api_url,
            token_url,
            client_id,
            client_secret,
            refresh_token,
            root,
            root_segments,
            retries,
            folders: folder_cache(&folder_key),
            create_dir_lock: Arc::new(Mutex::new(())),
            files: Arc::new(Mutex::new(HashMap::new())),
            next_ids: Arc::new(Mutex::new(Vec::new())),
        })
    }

    pub(crate) fn root(&self) -> &str {
        &self.root
    }

    fn token_key(&self) -> TokenKey {
        (
            self.token_url.clone(),
            self.client_id.clone(),
            self.refresh_token.clone(),
        )
    }

    fn invalidate_token(&self, used: &str) {
        let slot = token_slot(&self.token_key());
        let mut guard = slot.lock().unwrap();
        if guard.as_ref().is_some_and(|c| c.access == used) {
            *guard = None;
        }
    }

    fn access_token(&self) -> Result<String, GdriveError> {
        let slot = token_slot(&self.token_key());
        let mut guard = slot.lock().unwrap();
        if let Some(cached) = guard.as_ref()
            && Instant::now() < cached.until
        {
            return Ok(cached.access.clone());
        }
        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", &self.refresh_token),
            ("client_id", &self.client_id),
        ];
        if !self.client_secret.is_empty() {
            form.push(("client_secret", &self.client_secret));
        }
        let form_body = form_encode(&form);
        let mut pause = Duration::from_millis(200);
        for attempt in 0..=self.retries {
            let resp = match self.http.request(
                "POST",
                &self.token_url,
                &[("content-type", "application/x-www-form-urlencoded")],
                Some(form_body.as_bytes()),
                Some(SHORT_TIMEOUT),
                1024 * 1024,
            ) {
                Ok(r) => r,
                Err(e) if attempt < self.retries => {
                    log::debug!("Google OAuth token request failed ({e}); retrying");
                    std::thread::sleep(jitter(pause));
                    pause = (pause * 2).min(Duration::from_secs(30));
                    continue;
                }
                Err(e) => return Err(GdriveError::Unreachable(e.to_string())),
            };
            let status = resp.status;
            let wait = retry_after(&resp.headers);
            let body = resp.text_lossy();
            if (status == 429 || status >= 500) && attempt < self.retries {
                std::thread::sleep(wait.unwrap_or_else(|| jitter(pause)));
                pause = (pause * 2).min(Duration::from_secs(30));
                continue;
            }
            if status == 429 || status >= 500 {
                return Err(GdriveError::Unreachable(format!(
                    "OAuth token endpoint answered {status}: {body}"
                )));
            }
            if is_token_refused(status, &body) {
                return Err(GdriveError::KeyRefused(format!(
                    "OAuth token refresh ({status}): {body}"
                )));
            }
            if !(200..300).contains(&status) {
                return Err(GdriveError::Api { status, body });
            }
            let parsed: TokenResponse = serde_json::from_str(&body).map_err(|e| GdriveError::Api {
                status,
                body: format!("bad token JSON: {e}"),
            })?;
            let ttl = parsed.expires_in.saturating_sub(60).max(10);
            *guard = Some(CachedToken {
                access: parsed.access_token.clone(),
                until: Instant::now() + Duration::from_secs(ttl),
            });
            return Ok(parsed.access_token);
        }
        Err(GdriveError::Unreachable(
            "OAuth token refresh ran out of retries".into(),
        ))
    }

    /// Execute an authenticated request. `retry_transient` enables retries on
    /// network failures, 5xx, and transient 403 backend errors; `false` (for
    /// create-only writes) still retries explicit 429 / 403 rate limits where
    /// Drive did not apply the write, and refreshes an expired access token once
    /// on 401.
    fn send(
        &self,
        method: &str,
        url: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Duration,
        retry_transient: bool,
    ) -> Result<StreamingResponse, GdriveError> {
        let mut pause = Duration::from_millis(200);
        let mut refreshed = false;
        let max_attempts = self.retries;
        let mut attempt = 0usize;
        loop {
            let token = self.access_token()?;
            let auth = format!("Bearer {token}");
            let mut headers = Vec::with_capacity(extra_headers.len() + 1);
            headers.push(("authorization", auth.as_str()));
            headers.extend_from_slice(extra_headers);
            let resp = match self.http.send_stream(method, url, &headers, body, Some(timeout)) {
                Ok(r) => r,
                Err(_e) if retry_transient && attempt < max_attempts => {
                    attempt += 1;
                    std::thread::sleep(jitter(pause));
                    pause = (pause * 2).min(Duration::from_secs(30));
                    continue;
                }
                Err(e) => return Err(GdriveError::Unreachable(e.to_string())),
            };
            let status = resp.status;
            if status == 401 && !refreshed {
                self.invalidate_token(&token);
                refreshed = true;
                continue;
            }
            if (200..300).contains(&status) {
                return Ok(resp);
            }
            let wait = retry_after(&resp.headers);
            let body = resp
                .into_bytes(1024 * 1024)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            if status == 404 {
                return Err(GdriveError::NotFound(body));
            }
            if status == 409 {
                return Err(GdriveError::Conflict(body));
            }
            let rate_limited = status == 429 || (status == 403 && is_rate_limit_403(&body));
            if rate_limited {
                if attempt < max_attempts {
                    attempt += 1;
                    std::thread::sleep(wait.unwrap_or_else(|| jitter(pause)));
                    pause = (pause * 2).min(Duration::from_secs(30));
                    continue;
                }
                return Err(GdriveError::Unreachable(format!("rate limited ({status}): {body}")));
            }
            if status >= 500 || (status == 403 && is_transient_403(&body)) {
                if retry_transient && attempt < max_attempts {
                    attempt += 1;
                    std::thread::sleep(wait.unwrap_or_else(|| jitter(pause)));
                    pause = (pause * 2).min(Duration::from_secs(30));
                    continue;
                }
                return Err(GdriveError::Unreachable(format!("status {status}: {body}")));
            }
            if status == 401 || (status == 403 && !is_quota_exceeded_403(&body)) {
                return Err(GdriveError::KeyRefused(format!("status {status}: {body}")));
            }
            return Err(GdriveError::Api { status, body });
        }
    }

    /// Execute an authenticated request and read the full body, retrying mid-stream
    /// read disconnects when `retry_transient` is enabled.
    fn send_bytes(
        &self,
        method: &str,
        url: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Duration,
        retry_transient: bool,
    ) -> Result<(u16, Bytes), GdriveError> {
        let mut pause = Duration::from_millis(200);
        let mut attempt = 0usize;
        loop {
            let resp = self.send(method, url, extra_headers, body, timeout, retry_transient)?;
            let status = resp.status;
            match resp.into_bytes(MAX_OBJECT_BYTES) {
                Ok(b) => return Ok((status, Bytes::from(b))),
                Err(_) if retry_transient && attempt < self.retries => {
                    attempt += 1;
                    std::thread::sleep(jitter(pause));
                    pause = (pause * 2).min(Duration::from_secs(30));
                }
                Err(e) => return Err(GdriveError::Unreachable(e.to_string())),
            }
        }
    }

    /// Execute an authenticated range request, validating `206 Partial Content` and
    /// an exact matching `Content-Range` before streaming at most `length` bytes.
    fn send_range_bytes(
        &self,
        url: &str,
        range_header: &str,
        offset: u64,
        length: u64,
        end: u64,
    ) -> Result<Bytes, GdriveError> {
        use std::io::Read;

        let expected = usize::try_from(length).map_err(|_| GdriveError::Api {
            status: 416,
            body: format!("requested range length {length} exceeds addressable memory"),
        })?;
        let read_limit = length.checked_add(1).ok_or_else(|| GdriveError::Api {
            status: 416,
            body: format!("requested range length {length} overflows read bound"),
        })?;
        let mut pause = Duration::from_millis(200);
        let mut attempt = 0usize;
        loop {
            let resp = self.send("GET", url, &[("range", range_header)], None, IO_TIMEOUT, true)?;
            let status = resp.status;
            if status != 206 {
                return Err(GdriveError::Api {
                    status,
                    body: format!("expected 206 Partial Content for range bytes={offset}-{end}, got {status}"),
                });
            }
            validate_content_range(resp.header("content-range"), offset, end)?;
            if let Some(cl_str) = resp.header("content-length") {
                let cl_val = parse_strict_u64(cl_str.trim()).ok_or_else(|| GdriveError::Api {
                    status,
                    body: format!("invalid Content-Length header on 206 response: {cl_str:?}"),
                })?;
                if cl_val != length {
                    return Err(GdriveError::Api {
                        status,
                        body: format!(
                            "206 response Content-Length {cl_val} does not match requested length {length} for bytes={offset}-{end}"
                        ),
                    });
                }
            }
            let mut buf = Vec::with_capacity(expected.min(64 * 1024));
            let mut limited = resp.take(read_limit);
            match limited.read_to_end(&mut buf) {
                Ok(_) => {
                    if buf.len() > expected {
                        return Err(GdriveError::Api {
                            status,
                            body: format!("partial read for bytes={offset}-{end} exceeded requested {length} bytes"),
                        });
                    }
                    if buf.len() < expected {
                        return Err(GdriveError::Api {
                            status,
                            body: format!(
                                "partial read for bytes={offset}-{end} returned {} bytes (expected {length})",
                                buf.len()
                            ),
                        });
                    }
                    return Ok(Bytes::from(buf));
                }
                Err(_) if attempt < self.retries => {
                    attempt += 1;
                    std::thread::sleep(jitter(pause));
                    pause = (pause * 2).min(Duration::from_secs(30));
                }
                Err(e) => return Err(GdriveError::Unreachable(e.to_string())),
            }
        }
    }

    fn full_segments(&self, rel: &[&str]) -> Vec<String> {
        let mut out = self.root_segments.clone();
        for seg in rel {
            for part in normalize_segments(seg) {
                out.push(part);
            }
        }
        out
    }

    fn list_query(&self, q: &str, fields: &str, order_by: Option<&str>) -> Result<Vec<DriveFile>, GdriveError> {
        let mut all = Vec::new();
        let mut page_token: Option<String> = None;
        let base = format!("{}/drive/v3/files", self.api_url);
        loop {
            let mut params = vec![("q", q), ("spaces", "drive"), ("pageSize", "1000"), ("fields", fields)];
            if let Some(order) = order_by {
                params.push(("orderBy", order));
            }
            if let Some(pt) = &page_token {
                params.push(("pageToken", pt.as_str()));
            }
            let url = url_with_params(&base, &params)?;
            let (status, bytes) = self.send_bytes("GET", &url, &[], None, SHORT_TIMEOUT, true)?;
            let list: FileList = parse_json_bytes(status, &bytes, "files.list")?;
            all.extend(list.files);
            match list.next_page_token {
                Some(t) if !t.is_empty() => page_token = Some(t),
                _ => break,
            }
        }
        Ok(all)
    }

    fn find_child_folders(&self, parent_ids: &[String], name: &str) -> Result<Vec<String>, GdriveError> {
        if parent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let parent_clause = parents_clause(parent_ids);
        let q = format!(
            "({parent_clause}) and name = '{}' and mimeType = '{FOLDER_MIME}' and trashed = false",
            escape_q(name)
        );
        let files = self.list_query(&q, "nextPageToken,files(id)", Some("createdTime,id"))?;
        Ok(files.into_iter().map(|f| f.id).collect())
    }

    fn create_folder(&self, parent_id: &str, name: &str) -> Result<String, GdriveError> {
        let meta = serde_json::json!({
            "name": name,
            "mimeType": FOLDER_MIME,
            "parents": [parent_id],
        });
        let url = url_with_params(&format!("{}/drive/v3/files", self.api_url), &[("fields", "id")])?;
        let payload = meta.to_string();
        let (status, bytes) = self.send_bytes(
            "POST",
            &url,
            &[("content-type", "application/json")],
            Some(payload.as_bytes()),
            SHORT_TIMEOUT,
            true,
        )?;
        let created: DriveFile = parse_json_bytes(status, &bytes, "folder create")?;
        Ok(created.id)
    }

    /// Resolve an existing folder relative to `self.root` without creating anything.
    /// Returns all matching folder IDs (oldest first), or `None` if any segment is missing.
    pub(crate) fn resolve_folder(&self, rel: &[&str]) -> Result<Option<Vec<String>>, GdriveError> {
        let segments = self.full_segments(rel);
        if segments.is_empty() {
            return Ok(Some(vec!["root".to_string()]));
        }
        let full_key = segments.join("/");
        if let Some(ids) = self.folders.lock().unwrap().get(&full_key).cloned() {
            return Ok(Some(ids));
        }
        let mut parent_ids = vec!["root".to_string()];
        let mut prefix = String::new();
        for seg in segments {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(&seg);
            if let Some(cached) = self.folders.lock().unwrap().get(&prefix).cloned() {
                parent_ids = cached;
                continue;
            }
            let found = self.find_child_folders(&parent_ids, &seg)?;
            if found.is_empty() {
                return Ok(None);
            }
            _ = self.folders.lock().unwrap().insert(prefix.clone(), found.clone());
            parent_ids = found;
        }
        Ok(Some(parent_ids))
    }

    /// Resolve a folder relative to `self.root`, creating any missing segments.
    /// Returns the canonical (oldest) folder ID.
    pub(crate) fn ensure_folder(&self, rel: &[&str]) -> Result<String, GdriveError> {
        let segments = self.full_segments(rel);
        if segments.is_empty() {
            return Ok("root".to_string());
        }
        let full_key = segments.join("/");
        if let Some(ids) = self.folders.lock().unwrap().get(&full_key)
            && let Some(first) = ids.first()
        {
            return Ok(first.clone());
        }
        let _guard = self.create_dir_lock.lock().unwrap();
        let mut parent_ids = vec!["root".to_string()];
        let mut prefix = String::new();
        for seg in segments {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(&seg);
            if let Some(cached) = self.folders.lock().unwrap().get(&prefix).cloned() {
                parent_ids = cached;
                continue;
            }
            let mut found = self.find_child_folders(&parent_ids, &seg)?;
            if found.is_empty() {
                let id = self.create_folder(&parent_ids[0], &seg)?;
                found.push(id);
            }
            _ = self.folders.lock().unwrap().insert(prefix.clone(), found.clone());
            parent_ids = found;
        }
        Ok(parent_ids[0].clone())
    }

    pub(crate) fn list_files_in(
        &self,
        parent_ids: &[String],
        include_props: bool,
    ) -> Result<Vec<DriveFile>, GdriveError> {
        if parent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let fields = if include_props {
            "nextPageToken,files(id,name,size,parents,appProperties)"
        } else {
            "nextPageToken,files(id,name,size,parents)"
        };
        let mut out = Vec::new();
        for chunk in parent_ids.chunks(LIST_PARENT_BATCH) {
            let clause = parents_clause(chunk);
            let q = format!("({clause}) and mimeType != '{FOLDER_MIME}' and trashed = false");
            let found = self.list_query(&q, fields, Some("createdTime,id"))?;
            {
                let mut cache = self.files.lock().unwrap();
                for f in &found {
                    for p in &f.parents {
                        _ = cache.entry((p.clone(), f.name.clone())).or_insert_with(|| f.id.clone());
                    }
                }
            }
            out.extend(found);
        }
        Ok(out)
    }

    pub(crate) fn list_subfolders_in(&self, parent_ids: &[String]) -> Result<Vec<DriveFile>, GdriveError> {
        if parent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let clause = parents_clause(parent_ids);
        let q = format!("({clause}) and mimeType = '{FOLDER_MIME}' and trashed = false");
        self.list_query(&q, "nextPageToken,files(id,name)", Some("createdTime,id"))
    }

    pub(crate) fn find_files(
        &self,
        parent_ids: &[String],
        name: &str,
        include_props: bool,
    ) -> Result<Vec<DriveFile>, GdriveError> {
        if parent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let clause = parents_clause(parent_ids);
        let q = format!(
            "({clause}) and name = '{}' and mimeType != '{FOLDER_MIME}' and trashed = false",
            escape_q(name)
        );
        let fields = if include_props {
            "nextPageToken,files(id,name,size,parents,appProperties)"
        } else {
            "nextPageToken,files(id,name,size,parents)"
        };
        let found = self.list_query(&q, fields, Some("createdTime,id"))?;
        if let Some(first) = found.first() {
            let mut cache = self.files.lock().unwrap();
            for p in &first.parents {
                _ = cache.insert((p.clone(), first.name.clone()), first.id.clone());
            }
        }
        Ok(found)
    }

    pub(crate) fn get_metadata(&self, file_id: &str) -> Result<DriveFile, GdriveError> {
        let url = url_with_params(
            &format!("{}/drive/v3/files/{file_id}", self.api_url),
            &[("fields", "id,name,size,trashed,appProperties")],
        )?;
        let (status, bytes) = self.send_bytes("GET", &url, &[], None, SHORT_TIMEOUT, true)?;
        parse_json_bytes(status, &bytes, "files.get")
    }

    pub(crate) fn download(&self, file_id: &str, range: Option<(u64, u64)>) -> Result<Bytes, GdriveError> {
        let url = url_with_params(
            &format!("{}/drive/v3/files/{file_id}", self.api_url),
            &[("alt", "media")],
        )?;
        match range {
            None => {
                let (_, bytes) = self.send_bytes("GET", &url, &[], None, IO_TIMEOUT, true)?;
                Ok(bytes)
            }
            Some((_, 0)) => Ok(Bytes::new()),
            Some((offset, length)) => {
                let end = offset.checked_add(length - 1).ok_or_else(|| GdriveError::Api {
                    status: 416,
                    body: format!("invalid byte range: offset {offset}, length {length}"),
                })?;
                let range_header = format!("bytes={offset}-{end}");
                self.send_range_bytes(&url, &range_header, offset, length, end)
            }
        }
    }

    pub(crate) fn generate_ids(&self, count: usize) -> Result<Vec<String>, GdriveError> {
        let count_str = count.to_string();
        let url = url_with_params(
            &format!("{}/drive/v3/files/generateIds", self.api_url),
            &[("count", count_str.as_str()), ("space", "drive")],
        )?;
        let (status, bytes) = self.send_bytes("GET", &url, &[], None, SHORT_TIMEOUT, true)?;
        let generated: GeneratedIds = parse_json_bytes(status, &bytes, "generateIds")?;
        if generated.ids.len() < count {
            return Err(GdriveError::Api {
                status: 200,
                body: format!("expected {count} generated IDs, got {}", generated.ids.len()),
            });
        }
        Ok(generated.ids)
    }

    /// Take one pre-generated Drive file ID from the pool, refilling in batches
    /// so retried repository uploads reuse the same ID instead of creating duplicates.
    pub(crate) fn take_generated_id(&self) -> Result<String, GdriveError> {
        if let Some(id) = self.next_ids.lock().unwrap().pop() {
            return Ok(id);
        }
        let mut fresh = self.generate_ids(20)?;
        let id = fresh.pop().ok_or_else(|| GdriveError::Api {
            status: 200,
            body: "generateIds returned no IDs".into(),
        })?;
        self.next_ids.lock().unwrap().extend(fresh);
        Ok(id)
    }

    /// Create a file. When `id` is `Some(...)` and `retry_transient` is `false`,
    /// this is a create-only write: Google Drive enforces uniqueness on `id` and
    /// returns `GdriveError::Conflict` (409) if another device took it first.
    pub(crate) fn create_file(
        &self,
        parent_id: &str,
        name: &str,
        id: Option<&str>,
        app_properties: Option<&BTreeMap<String, String>>,
        bytes: &[u8],
        retry_transient: bool,
    ) -> Result<DriveFile, GdriveError> {
        let mut meta = serde_json::json!({
            "name": name,
            "parents": [parent_id],
        });
        if let Some(id) = id {
            meta["id"] = serde_json::json!(id);
        }
        if let Some(props) = app_properties {
            meta["appProperties"] = serde_json::json!(props);
        }
        let upload_base = format!("{}/upload/drive/v3/files", self.api_url);
        let created = if bytes.len() <= MULTIPART_LIMIT {
            let (content_type, body) = build_multipart(&meta, bytes);
            let url = url_with_params(
                &upload_base,
                &[("uploadType", "multipart"), ("fields", "id,name,size,appProperties")],
            )?;
            let (status, resp_bytes) = self.send_bytes(
                "POST",
                &url,
                &[("content-type", content_type.as_str())],
                Some(&body),
                IO_TIMEOUT,
                retry_transient,
            )?;
            parse_json_bytes::<DriveFile>(status, &resp_bytes, "multipart create")?
        } else {
            let len_str = bytes.len().to_string();
            let meta_bytes = serde_json::to_vec(&meta).expect("json");
            let url = url_with_params(
                &upload_base,
                &[("uploadType", "resumable"), ("fields", "id,name,size,appProperties")],
            )?;
            let mut session_attempt = 0usize;
            loop {
                let init = self.send(
                    "POST",
                    &url,
                    &[
                        ("content-type", "application/json; charset=UTF-8"),
                        ("x-upload-content-type", "application/octet-stream"),
                        ("x-upload-content-length", len_str.as_str()),
                    ],
                    Some(&meta_bytes),
                    SHORT_TIMEOUT,
                    retry_transient,
                )?;
                let location = init
                    .header("location")
                    .map(str::to_string)
                    .ok_or_else(|| GdriveError::Api {
                        status: 200,
                        body: "resumable upload returned no Location header".into(),
                    })?;
                let _ = init.into_bytes(64 * 1024);
                match self.send_bytes(
                    "PUT",
                    &location,
                    &[("content-type", "application/octet-stream")],
                    Some(bytes),
                    IO_TIMEOUT,
                    retry_transient,
                ) {
                    Ok((status, resp_bytes)) => {
                        break parse_json_bytes::<DriveFile>(status, &resp_bytes, "resumable create")?;
                    }
                    Err(GdriveError::NotFound(_) | GdriveError::Api { status: 410, .. })
                        if retry_transient && session_attempt < self.retries =>
                    {
                        session_attempt += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        _ = self
            .files
            .lock()
            .unwrap()
            .insert((parent_id.to_string(), name.to_string()), created.id.clone());
        Ok(created)
    }

    pub(crate) fn update_file(&self, file_id: &str, bytes: &[u8]) -> Result<(), GdriveError> {
        let url = url_with_params(
            &format!("{}/upload/drive/v3/files/{file_id}", self.api_url),
            &[("uploadType", "media")],
        )?;
        let resp = self.send(
            "PATCH",
            &url,
            &[("content-type", "application/octet-stream")],
            Some(bytes),
            IO_TIMEOUT,
            true,
        )?;
        let _ = resp.into_bytes(64 * 1024);
        Ok(())
    }

    pub(crate) fn delete_file(&self, file_id: &str) -> Result<(), GdriveError> {
        let url = format!("{}/drive/v3/files/{file_id}", self.api_url);
        match self.send("DELETE", &url, &[], None, SHORT_TIMEOUT, true) {
            Ok(resp) => {
                let _ = resp.into_bytes(64 * 1024);
                Ok(())
            }
            Err(GdriveError::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn cache_file_id(&self, parent_id: &str, name: &str, file_id: &str) {
        _ = self
            .files
            .lock()
            .unwrap()
            .insert((parent_id.to_string(), name.to_string()), file_id.to_string());
    }

    fn cached_file_id(&self, parent_ids: &[String], name: &str) -> Option<String> {
        let cache = self.files.lock().unwrap();
        parent_ids
            .iter()
            .find_map(|p| cache.get(&(p.clone(), name.to_string())).cloned())
    }

    fn evict_file_id(&self, parent_ids: &[String], name: &str) {
        let mut cache = self.files.lock().unwrap();
        for p in parent_ids {
            _ = cache.remove(&(p.clone(), name.to_string()));
        }
    }
}

fn backend_err(msg: &'static str, err: GdriveError) -> Box<RusticError> {
    RusticError::with_source(RusticErrorKind::Backend, msg, err)
}

/// Restic repository backend stored in Google Drive.
#[derive(Clone, Debug)]
pub struct GdriveBackend {
    client: GdriveClient,
}

impl GdriveBackend {
    /// Open a Google Drive restic backend from `RepoSpec::options`.
    ///
    /// # Errors
    ///
    /// If required OAuth options are missing or the HTTP client cannot be built.
    pub fn new(options: &BTreeMap<String, String>) -> Result<Self> {
        Ok(Self {
            client: GdriveClient::from_options(options, None)?,
        })
    }

    fn target_folder_and_name(&self, tpe: FileType, id: &Id) -> (Vec<String>, String) {
        let hex_id = id.to_hex().to_string();
        match tpe {
            FileType::Config => (Vec::new(), "config".to_string()),
            FileType::Pack => (vec!["data".to_string(), hex_id[0..2].to_string()], hex_id),
            _ => (vec![tpe.dirname().to_string()], hex_id),
        }
    }

    fn resolve_file_id(&self, rel_dir: &[String], name: &str) -> Result<String, GdriveError> {
        let refs: Vec<&str> = rel_dir.iter().map(String::as_str).collect();
        let Some(parent_ids) = self.client.resolve_folder(&refs)? else {
            return Err(GdriveError::NotFound(format!("{}/{name}", rel_dir.join("/"))));
        };
        if let Some(id) = self.client.cached_file_id(&parent_ids, name) {
            return Ok(id);
        }
        let found = self.client.find_files(&parent_ids, name, false)?;
        found
            .into_iter()
            .next()
            .map(|f| f.id)
            .ok_or_else(|| GdriveError::NotFound(format!("{}/{name}", rel_dir.join("/"))))
    }

    fn list_files_for_type(&self, tpe: FileType) -> Result<Vec<(Id, u32)>, GdriveError> {
        if tpe == FileType::Config {
            let Some(root_ids) = self.client.resolve_folder(&[])? else {
                return Ok(Vec::new());
            };
            let found = self.client.find_files(&root_ids, "config", false)?;
            return Ok(found
                .into_iter()
                .next()
                .map(|f| {
                    let size = f.size.as_deref().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
                    vec![(Id::default(), size)]
                })
                .unwrap_or_default());
        }
        let files = if tpe == FileType::Pack {
            let Some(data_ids) = self.client.resolve_folder(&["data"])? else {
                return Ok(Vec::new());
            };
            let subdirs = self.client.list_subfolders_in(&data_ids)?;
            if subdirs.is_empty() {
                return Ok(Vec::new());
            }
            // Populate folder cache for every data/<xx> subfolder we just saw.
            {
                let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
                for sub in &subdirs {
                    grouped.entry(sub.name.clone()).or_default().push(sub.id.clone());
                }
                let base = self.client.full_segments(&["data"]).join("/");
                let mut cache = self.client.folders.lock().unwrap();
                for (name, ids) in grouped {
                    _ = cache.insert(format!("{base}/{name}"), ids);
                }
            }
            let sub_ids: Vec<String> = subdirs.into_iter().map(|s| s.id).collect();
            let batches: Vec<Vec<String>> = sub_ids.chunks(LIST_PARENT_BATCH).map(<[String]>::to_vec).collect();
            std::thread::scope(|scope| {
                let mut handles = Vec::new();
                for group in batches.chunks(batches.len().div_ceil(READERS).max(1)) {
                    let client = &self.client;
                    handles.push(scope.spawn(move || {
                        let mut part = Vec::new();
                        for batch in group {
                            part.extend(client.list_files_in(batch, false)?);
                        }
                        Ok::<_, GdriveError>(part)
                    }));
                }
                let mut all = Vec::new();
                for h in handles {
                    all.extend(h.join().expect("gdrive pack lister")?);
                }
                Ok::<_, GdriveError>(all)
            })?
        } else {
            let Some(dir_ids) = self.client.resolve_folder(&[tpe.dirname()])? else {
                return Ok(Vec::new());
            };
            self.client.list_files_in(&dir_ids, false)?
        };
        let mut seen = HashMap::new();
        for f in files {
            let Some(id) = Id::parse_some(&f.name, tpe) else {
                continue;
            };
            let size = f.size.as_deref().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
            _ = seen.entry(id).or_insert(size);
        }
        Ok(seen.into_iter().collect())
    }
    fn read_range(&self, tpe: FileType, id: &Id, range: Option<(u64, u64)>) -> RusticResult<Bytes> {
        let (rel_dir, name) = self.target_folder_and_name(tpe, id);
        let file_id = self
            .resolve_file_id(&rel_dir, &name)
            .map_err(|e| backend_err("Finding file in Google Drive failed.", e))?;
        let read_msg = if range.is_some() {
            "Reading file range from Google Drive failed."
        } else {
            "Reading file from Google Drive failed."
        };
        match self.client.download(&file_id, range) {
            Ok(bytes) => Ok(bytes),
            Err(GdriveError::NotFound(_)) => {
                let refs: Vec<&str> = rel_dir.iter().map(String::as_str).collect();
                if let Ok(Some(parent_ids)) = self.client.resolve_folder(&refs) {
                    self.client.evict_file_id(&parent_ids, &name);
                }
                let file_id = self
                    .resolve_file_id(&rel_dir, &name)
                    .map_err(|e| backend_err("Finding file in Google Drive failed.", e))?;
                self.client
                    .download(&file_id, range)
                    .map_err(|e| backend_err(read_msg, e))
            }
            Err(e) => Err(backend_err(read_msg, e)),
        }
    }
}

impl ReadBackend for GdriveBackend {
    fn location(&self) -> String {
        format!("gdrive:{}", self.client.root())
    }

    fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
        let (rel_dir, name) = self.target_folder_and_name(tpe, id);
        let root = self.client.root().trim_matches('/');
        let mut parts = Vec::new();
        if !root.is_empty() {
            parts.push(root.to_string());
        }
        parts.extend(rel_dir);
        parts.push(name);
        parts.join("/")
    }

    fn list(&self, tpe: FileType) -> RusticResult<Vec<Id>> {
        let items = self
            .list_files_for_type(tpe)
            .map_err(|e| backend_err("Listing Google Drive repository failed.", e))?;
        Ok(items.into_iter().map(|(id, _)| id).collect())
    }

    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        self.list_files_for_type(tpe)
            .map_err(|e| backend_err("Listing Google Drive repository failed.", e))
    }

    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        self.read_range(tpe, id, None)
    }

    fn read_partial(&self, tpe: FileType, id: &Id, _cacheable: bool, offset: u32, length: u32) -> RusticResult<Bytes> {
        self.read_range(tpe, id, Some((u64::from(offset), u64::from(length))))
    }
}

impl WriteBackend for GdriveBackend {
    fn create(&self) -> RusticResult<()> {
        _ = self
            .client
            .ensure_folder(&[])
            .map_err(|e| backend_err("Creating repository folder in Google Drive failed.", e))?;
        // Like Dropbox, skip pre-creating the 256 data/00..ff subfolders: write_bytes
        // creates each bucket on demand via ensure_folder, avoiding 256 upfront POSTs
        // and keeping pack listing fast on small repositories.
        for tpe in ALL_FILE_TYPES {
            _ = self
                .client
                .ensure_folder(&[tpe.dirname()])
                .map_err(|e| backend_err("Creating repository subfolder in Google Drive failed.", e))?;
        }
        Ok(())
    }

    fn write_bytes(&self, tpe: FileType, id: &Id, _cacheable: bool, content: BytesList) -> RusticResult<()> {
        let (rel_dir, name) = self.target_folder_and_name(tpe, id);
        let refs: Vec<&str> = rel_dir.iter().map(String::as_str).collect();
        let parent_id = self
            .client
            .ensure_folder(&refs)
            .map_err(|e| backend_err("Creating folder in Google Drive failed.", e))?;
        let parts = content.into_vec();
        let total: usize = parts.iter().map(Bytes::len).sum();
        let mut bytes = Vec::with_capacity(total);
        for part in parts {
            bytes.extend_from_slice(&part);
        }
        if tpe == FileType::Config {
            let existing = self
                .client
                .find_files(std::slice::from_ref(&parent_id), &name, false)
                .map_err(|e| backend_err("Checking config in Google Drive failed.", e))?;
            if let Some(first) = existing.first() {
                self.client
                    .update_file(&first.id, &bytes)
                    .map_err(|e| backend_err("Updating config in Google Drive failed.", e))?;
                return Ok(());
            }
        }
        let file_id = self
            .client
            .take_generated_id()
            .map_err(|e| backend_err("Generating file ID in Google Drive failed.", e))?;
        match self
            .client
            .create_file(&parent_id, &name, Some(&file_id), None, &bytes, true)
        {
            Ok(_) => Ok(()),
            // A retry after a post-commit disconnect gets 409 on our private
            // pre-generated ID: verify the committed object and avoid a duplicate.
            Err(GdriveError::Conflict(body)) => {
                let meta = self
                    .client
                    .get_metadata(&file_id)
                    .map_err(|e| backend_err("Verifying retried upload in Google Drive failed.", e))?;
                let committed_len = meta.size.as_deref().and_then(|s| s.parse::<usize>().ok());
                if !meta.trashed && committed_len == Some(bytes.len()) {
                    self.client.cache_file_id(&parent_id, &name, &file_id);
                    Ok(())
                } else {
                    Err(backend_err(
                        "Writing file to Google Drive failed.",
                        GdriveError::Conflict(body),
                    ))
                }
            }
            Err(e) => Err(backend_err("Writing file to Google Drive failed.", e)),
        }
    }

    fn remove(&self, tpe: FileType, id: &Id, _cacheable: bool) -> RusticResult<()> {
        let (rel_dir, name) = self.target_folder_and_name(tpe, id);
        let refs: Vec<&str> = rel_dir.iter().map(String::as_str).collect();
        let Some(parent_ids) = self
            .client
            .resolve_folder(&refs)
            .map_err(|e| backend_err("Finding folder in Google Drive failed.", e))?
        else {
            return Ok(());
        };
        let cached = self.client.cached_file_id(&parent_ids, &name);
        let found = self
            .client
            .find_files(&parent_ids, &name, false)
            .map_err(|e| backend_err("Finding file to delete in Google Drive failed.", e))?;
        self.client.evict_file_id(&parent_ids, &name);
        let mut deleted = HashSet::new();
        for file in found {
            if deleted.insert(file.id.clone()) {
                self.client
                    .delete_file(&file.id)
                    .map_err(|e| backend_err("Deleting file in Google Drive failed.", e))?;
            }
        }
        if let Some(cached_id) = cached
            && deleted.insert(cached_id.clone())
        {
            self.client
                .delete_file(&cached_id)
                .map_err(|e| backend_err("Deleting file in Google Drive failed.", e))?;
        }
        Ok(())
    }
}

#[derive(Default, Clone)]
struct AccountIds {
    first: HashMap<String, String>,
    changed_id: Option<String>,
}

impl AccountIds {
    fn from_props(props: &BTreeMap<String, String>) -> Self {
        let mut ids = Self::default();
        for kind in ["heads", "devices", "epochs", "keys"] {
            if let Some(id) = props.get(&GdriveCoordinator::prop_name(kind)) {
                _ = ids.first.insert(kind.to_string(), id.clone());
            }
        }
        ids.changed_id = props.get("changed_id").cloned();
        ids
    }
}

#[derive(Clone)]
struct LogState {
    /// Entry seq (from 1) -> Drive file ID.
    ids: BTreeMap<u64, String>,
    /// Pre-generated Drive file ID reserved for entry `last_seq() + 1`.
    next_id: String,
}

impl LogState {
    fn last_seq(&self) -> u64 {
        self.ids.keys().next_back().copied().unwrap_or(0)
    }
}

/// Coordination records in Google Drive, beside the repository, using
/// `files.generateIds` linked IDs for atomic create-only appends.
pub struct GdriveCoordinator {
    client: GdriveClient,
    account: Mutex<Option<AccountIds>>,
    logs: Mutex<HashMap<&'static str, LogState>>,
    /// Logs just synced by `look_ahead`, reused by the first read of each.
    fresh: Mutex<HashSet<&'static str>>,
    touched: Mutex<Option<String>>,
}

impl GdriveCoordinator {
    /// Coordinate beside `repo`, under `<root>/omacloud-coordination`.
    ///
    /// # Errors
    ///
    /// If `repo` is not a Google Drive repository or its options are incomplete.
    pub fn beside(repo: &RepoSpec) -> Result<Self> {
        anyhow::ensure!(
            repo.is_gdrive(),
            "Google Drive coordination needs a Google Drive repository"
        );
        let root = repo.under_root(COORDINATION);
        let client = GdriveClient::from_options(&repo.options, Some(&root))?;
        Ok(Self {
            client,
            account: Mutex::new(None),
            logs: Mutex::new(HashMap::new()),
            fresh: Mutex::new(HashSet::new()),
            touched: Mutex::new(None),
        })
    }

    fn key(seq: u64) -> String {
        seq_filename(seq)
    }

    fn prop_name(kind: &str) -> String {
        format!("{kind}_next")
    }

    fn load_account_ids(&self) -> Result<Option<AccountIds>> {
        if let Some(cached) = self.account.lock().unwrap().clone() {
            return Ok(Some(cached));
        }
        let Some(root_ids) = self.client.resolve_folder(&[]).context("finding coordination folder")? else {
            return Ok(None);
        };
        let found = self
            .client
            .find_files(&root_ids, "account.json", true)
            .context("looking for account.json")?;
        let Some(file) = found.into_iter().next() else {
            return Ok(None);
        };
        let ids = AccountIds::from_props(&file.app_properties);
        *self.account.lock().unwrap() = Some(ids.clone());
        Ok(Some(ids))
    }

    fn changed_file_id(&self) -> Result<Option<String>> {
        if let Some(ids) = self.load_account_ids()?
            && let Some(id) = ids.changed_id
        {
            return Ok(Some(id));
        }
        let Some(root_ids) = self.client.resolve_folder(&[])? else {
            return Ok(None);
        };
        Ok(self
            .client
            .find_files(&root_ids, CHANGED, false)?
            .into_iter()
            .next()
            .map(|f| f.id))
    }

    fn touch(&self) {
        let mark = nonce();
        let written = match self.changed_file_id() {
            Ok(Some(id)) => self.client.update_file(&id, &mark),
            Ok(None) => self
                .client
                .ensure_folder(&[])
                .and_then(|root_id| self.client.create_file(&root_id, CHANGED, None, None, &mark, true))
                .map(|created| {
                    if let Some(acc) = self.account.lock().unwrap().as_mut() {
                        acc.changed_id = Some(created.id);
                    }
                }),
            Err(e) => {
                log::warn!("marking a change on Google Drive: {e}");
                return;
            }
        };
        match written {
            Ok(()) => *self.touched.lock().unwrap() = String::from_utf8(mark).ok(),
            Err(e) => log::warn!("marking a change on Google Drive: {e}"),
        }
    }

    fn sync_log(&self, kind: &'static str) -> Result<Option<LogState>> {
        let existing = self.logs.lock().unwrap().get(kind).cloned();
        if let Some(state) = existing.as_ref()
            && self.fresh.lock().unwrap().remove(kind)
        {
            return Ok(Some(state.clone()));
        }
        let mut state = match existing {
            Some(existing) => existing,
            None => {
                let Some(acc) = self.load_account_ids()? else {
                    return Ok(None);
                };
                let first_id = acc
                    .first
                    .get(kind)
                    .cloned()
                    .with_context(|| format!("account.json is missing initial ID for {kind}"))?;
                let mut by_id: HashMap<String, (u64, Option<String>)> = HashMap::new();
                let mut raw_count = 0u64;
                let mut max_raw_seq = 0u64;
                if let Some(dir_ids) = self
                    .client
                    .resolve_folder(&[kind])
                    .with_context(|| format!("finding {kind} folder"))?
                {
                    let files = self
                        .client
                        .list_files_in(&dir_ids, true)
                        .with_context(|| format!("listing {kind}"))?;
                    for f in files {
                        let Some(seq) = f.name.strip_suffix(".json").and_then(|s| s.parse::<u64>().ok()) else {
                            continue;
                        };
                        raw_count += 1;
                        max_raw_seq = max_raw_seq.max(seq);
                        let next = f.app_properties.get("next_id").cloned();
                        _ = by_id.insert(f.id, (seq, next));
                    }
                }
                if max_raw_seq > raw_count {
                    bail!("the Google Drive {kind} log has gaps: entry {max_raw_seq} among {raw_count} entries");
                }
                // Walk the linked ID chain from first_id so duplicate filenames can't hijack slots.
                let mut ids = BTreeMap::new();
                let mut next_id = first_id;
                let mut seq = 1u64;
                while let Some((found_seq, next)) = by_id.remove(&next_id) {
                    if found_seq != seq {
                        break;
                    }
                    let Some(next) = next else {
                        bail!("{kind} entry {seq} is missing its next_id");
                    };
                    _ = ids.insert(seq, next_id);
                    next_id = next;
                    seq += 1;
                }
                LogState { ids, next_id }
            }
        };

        // Probe forward directly by pre-generated ID: strongly consistent even
        // before `files.list` indexes a newly written entry.
        loop {
            match self.client.get_metadata(&state.next_id) {
                Ok(meta) if !meta.trashed => {
                    let seq = state.last_seq() + 1;
                    let next = meta
                        .app_properties
                        .get("next_id")
                        .cloned()
                        .with_context(|| format!("{kind} entry {seq} is missing its next_id"))?;
                    _ = state.ids.insert(seq, meta.id);
                    state.next_id = next;
                }
                Ok(_) | Err(GdriveError::NotFound(_)) => break,
                Err(e) => return Err(e).context("looking for new entries on Google Drive"),
            }
        }
        let mut logs = self.logs.lock().unwrap();
        let merged = match logs.get(kind) {
            Some(existing) if existing.last_seq() > state.last_seq() => existing.clone(),
            _ => {
                _ = logs.insert(kind, state.clone());
                state
            }
        };
        Ok(Some(merged))
    }

    fn read_json<T: DeserializeOwned>(&self, file_id: &str, what: &str) -> Result<T> {
        let bytes = self
            .client
            .download(file_id, None)
            .with_context(|| format!("reading {what}"))?;
        serde_json::from_slice(&bytes).with_context(|| format!("parsing {what}"))
    }

    fn after<T: DeserializeOwned + Send>(&self, kind: &'static str, after: u64) -> Result<Vec<T>> {
        let Some(state) = self.sync_log(kind)? else {
            return Ok(Vec::new());
        };
        let entries: Vec<(u64, String)> = state
            .ids
            .range((after + 1)..)
            .map(|(&seq, id)| (seq, id.clone()))
            .collect();
        std::thread::scope(|scope| {
            let workers: Vec<_> = entries
                .chunks(entries.len().div_ceil(READERS).max(1))
                .map(|part| {
                    scope.spawn(|| {
                        part.iter()
                            .map(|(seq, id)| self.read_json::<T>(id, &format!("{kind}/{seq}")))
                            .collect::<Result<Vec<T>>>()
                    })
                })
                .collect();
            let mut out = Vec::with_capacity(entries.len());
            for w in workers {
                out.extend(w.join().expect("gdrive log reader")?);
            }
            Ok(out)
        })
    }

    fn latest<T: DeserializeOwned>(&self, kind: &'static str) -> Result<Option<T>> {
        let Some(state) = self.sync_log(kind)? else {
            return Ok(None);
        };
        match state.ids.iter().next_back() {
            None => Ok(None),
            Some((&seq, id)) => Ok(Some(self.read_json(id, &format!("{kind}/{seq}"))?)),
        }
    }

    fn append_seq<T: Serialize>(&self, kind: &'static str, seq: u64, value: &T) -> Result<bool> {
        let target_id = {
            let cached = self.logs.lock().unwrap().get(kind).cloned();
            let state = match cached {
                Some(s) if s.last_seq() + 1 == seq => s,
                _ => self
                    .sync_log(kind)?
                    .context("reading Google Drive account anchor for log IDs")?,
            };
            if state.last_seq() + 1 != seq {
                return Ok(false);
            }
            state.next_id
        };
        let next_id = self
            .client
            .generate_ids(1)
            .context("pre-generating next Google Drive file ID")?
            .into_iter()
            .next()
            .context("Google Drive returned no generated ID")?;
        let dir_id = self
            .client
            .ensure_folder(&[kind])
            .with_context(|| format!("creating {kind} folder"))?;
        let mut props = BTreeMap::new();
        _ = props.insert("next_id".to_string(), next_id.clone());
        let bytes = serde_json::to_vec(value)?;
        match self
            .client
            .create_file(&dir_id, &Self::key(seq), Some(&target_id), Some(&props), &bytes, false)
        {
            Ok(_) => {
                if let Some(state) = self.logs.lock().unwrap().get_mut(kind)
                    && seq > state.last_seq()
                {
                    _ = state.ids.insert(seq, target_id);
                    state.next_id = next_id;
                }
                self.touch();
                Ok(true)
            }
            Err(GdriveError::Conflict(_)) => Ok(false),
            Err(e) => Err(e).with_context(|| format!("writing {kind}/{}", Self::key(seq))),
        }
    }

    fn put_file<T: Serialize>(&self, rel_dir: &[&str], name: &str, value: &T, quiet: bool) -> Result<()> {
        let dir_id = self
            .client
            .ensure_folder(rel_dir)
            .with_context(|| format!("creating {}", rel_dir.join("/")))?;
        let bytes = serde_json::to_vec(value)?;
        if let Some(cached) = self.client.cached_file_id(std::slice::from_ref(&dir_id), name) {
            match self.client.update_file(&cached, &bytes) {
                Ok(()) => {
                    if !quiet {
                        self.touch();
                    }
                    return Ok(());
                }
                Err(GdriveError::NotFound(_)) => {
                    self.client.evict_file_id(std::slice::from_ref(&dir_id), name);
                }
                Err(e) => return Err(e).with_context(|| format!("updating {name}")),
            }
        }
        let existing = self
            .client
            .find_files(std::slice::from_ref(&dir_id), name, false)
            .with_context(|| format!("finding {name}"))?;
        if let Some(first) = existing.first() {
            self.client
                .update_file(&first.id, &bytes)
                .with_context(|| format!("updating {name}"))?;
        } else {
            _ = self
                .client
                .create_file(&dir_id, name, None, None, &bytes, true)
                .with_context(|| format!("creating {name}"))?;
        }
        if !quiet {
            self.touch();
        }
        Ok(())
    }

    fn all_in<T: DeserializeOwned>(&self, dir: &str, wanted: impl Fn(&str) -> bool) -> Result<Vec<T>> {
        let Some(dir_ids) = self
            .client
            .resolve_folder(&[dir])
            .with_context(|| format!("finding {dir}"))?
        else {
            return Ok(Vec::new());
        };
        let files = self
            .client
            .list_files_in(&dir_ids, false)
            .with_context(|| format!("listing {dir}"))?;
        // Files are ordered oldest first (`createdTime,id`) to match `put_file` updating the oldest copy.
        let mut by_name: BTreeMap<String, String> = BTreeMap::new();
        for f in files {
            if f.name.ends_with(".json") && wanted(&f.name) {
                _ = by_name.entry(f.name).or_insert(f.id);
            }
        }
        by_name
            .into_iter()
            .map(|(name, id)| self.read_json(&id, &format!("{dir}/{name}")))
            .collect()
    }
}

impl Coordinator for GdriveCoordinator {
    fn check(&self) -> Result<()> {
        let id = self
            .client
            .generate_ids(1)
            .context("pre-generating check ID in Google Drive")?
            .into_iter()
            .next()
            .context("Google Drive returned no generated ID")?;
        let root_id = self
            .client
            .ensure_folder(&[])
            .context("creating coordination folder in Google Drive")?;
        let first = self
            .client
            .create_file(&root_id, CHECK, Some(&id), None, &nonce(), false);
        match first {
            Ok(_) => {}
            Err(GdriveError::Conflict(_)) => return Err(anyhow::Error::new(NoCreateOnly)),
            Err(e) => return Err(e).context("writing create-only check to Google Drive"),
        }
        let second = self
            .client
            .create_file(&root_id, CHECK, Some(&id), None, &nonce(), false);
        let deleted = self.client.delete_file(&id);
        match second {
            Err(GdriveError::Conflict(_)) => {}
            Ok(_) => {
                _ = deleted;
                return Err(anyhow::Error::new(NoCreateOnly));
            }
            Err(e) => return Err(e).context("verifying create-only write on Google Drive"),
        }
        deleted.context("deleting create-only check from Google Drive")?;
        Ok(())
    }

    fn look_ahead(&self, _ends: &BTreeMap<String, u64>) -> Result<BTreeMap<String, u64>> {
        const LOGS: [&str; 4] = ["devices", "epochs", "keys", "heads"];
        self.look_again();
        // Resolve account.json once up front so the 4 log syncs don't race to do it.
        if self.load_account_ids()?.is_none() {
            return Ok(BTreeMap::new());
        }
        let found = std::thread::scope(|scope| {
            let lookers: Vec<_> = LOGS
                .map(|kind| {
                    scope.spawn(move || {
                        self.sync_log(kind)
                            .map(|state| (kind, state.map_or(0, |s| s.last_seq())))
                    })
                })
                .into_iter()
                .collect();
            lookers
                .into_iter()
                .map(|l| l.join().expect("gdrive look_ahead"))
                .collect::<Result<Vec<_>>>()
        })?;
        self.fresh.lock().unwrap().extend(LOGS);
        Ok(found.into_iter().map(|(kind, seq)| (kind.to_string(), seq)).collect())
    }

    fn look_again(&self) {
        self.fresh.lock().unwrap().clear();
    }

    fn head(&self) -> Result<Option<Head>> {
        self.latest("heads")
    }

    fn since(&self, after: u64) -> Result<Vec<Head>> {
        self.after("heads", after)
    }

    fn append(&self, head: &Head) -> Result<bool> {
        self.append_seq("heads", head.seq, head)
    }

    // `forget_heads` keeps them: each entry names the next one's ID, so
    // deleting one would cut the chain `sync_log` walks

    fn device_head(&self) -> Result<Option<DeviceEntry>> {
        self.latest("devices")
    }

    fn devices_since(&self, after: u64) -> Result<Vec<DeviceEntry>> {
        self.after("devices", after)
    }

    fn append_device(&self, entry: &DeviceEntry) -> Result<bool> {
        self.append_seq("devices", entry.seq, entry)
    }

    fn anchor(&self) -> Result<Option<Anchor>> {
        let Some(root_ids) = self.client.resolve_folder(&[]).context("finding coordination folder")? else {
            return Ok(None);
        };
        let found = self
            .client
            .find_files(&root_ids, "account.json", true)
            .context("looking for account.json")?;
        let Some(file) = found.into_iter().next() else {
            return Ok(None);
        };
        let ids = AccountIds::from_props(&file.app_properties);
        *self.account.lock().unwrap() = Some(ids);
        Ok(Some(self.read_json(&file.id, "account.json")?))
    }

    fn set_anchor(&self, anchor: &Anchor) -> Result<bool> {
        let root_id = self
            .client
            .ensure_folder(&[])
            .context("creating coordination folder in Google Drive")?;
        if !self
            .client
            .find_files(std::slice::from_ref(&root_id), "account.json", false)
            .context("checking account.json")?
            .is_empty()
        {
            return Ok(false);
        }
        let generated = self
            .client
            .generate_ids(5)
            .context("pre-generating initial Google Drive coordination IDs")?;
        let [heads_1, devices_1, epochs_1, keys_1, changed_id] = <[String; 5]>::try_from(generated)
            .map_err(|_| anyhow::anyhow!("Google Drive returned fewer than 5 IDs"))?;
        let mark = nonce();
        _ = self
            .client
            .create_file(&root_id, CHANGED, Some(&changed_id), None, &mark, false)
            .context("creating Google Drive change marker")?;
        let mut props = BTreeMap::new();
        _ = props.insert(Self::prop_name("heads"), heads_1.clone());
        _ = props.insert(Self::prop_name("devices"), devices_1.clone());
        _ = props.insert(Self::prop_name("epochs"), epochs_1.clone());
        _ = props.insert(Self::prop_name("keys"), keys_1.clone());
        _ = props.insert("changed_id".to_string(), changed_id.clone());
        let bytes = serde_json::to_vec(anchor)?;
        let created = self
            .client
            .create_file(&root_id, "account.json", None, Some(&props), &bytes, false)
            .context("writing account.json")?;
        // Google Drive allows duplicate filenames; verify our file is the oldest
        // (canonical) account.json to prevent split-brain on concurrent setup.
        let all = self
            .client
            .find_files(std::slice::from_ref(&root_id), "account.json", false)
            .context("verifying account.json")?;
        if all.first().is_some_and(|first| first.id != created.id) {
            _ = self.client.delete_file(&created.id);
            _ = self.client.delete_file(&changed_id);
            return Ok(false);
        }
        let mut first = HashMap::new();
        _ = first.insert("heads".to_string(), heads_1);
        _ = first.insert("devices".to_string(), devices_1);
        _ = first.insert("epochs".to_string(), epochs_1);
        _ = first.insert("keys".to_string(), keys_1);
        *self.account.lock().unwrap() = Some(AccountIds {
            first,
            changed_id: Some(changed_id),
        });
        *self.touched.lock().unwrap() = String::from_utf8(mark).ok();
        Ok(true)
    }

    fn epochs(&self) -> Result<Vec<EpochRecord>> {
        self.after("epochs", 0)
    }

    fn epoch_head(&self) -> Result<Option<EpochRecord>> {
        self.latest("epochs")
    }

    fn epochs_since(&self, from: u64) -> Result<Vec<EpochRecord>> {
        self.after("epochs", from)
    }

    fn append_epoch(&self, record: &EpochRecord) -> Result<bool> {
        // stored at epoch + 1, as the logs count from 1
        self.append_seq("epochs", record.epoch + 1, record)
    }

    fn grants(&self, device: &str) -> Result<Vec<Grant>> {
        let prefix = format!("{device}-");
        self.all_in("grants", |n| n.starts_with(&prefix))
    }

    fn put_grant(&self, grant: &Grant) -> Result<()> {
        self.put_file(
            &["grants"],
            &format!("{}-{}.json", grant.device, grant.epoch),
            grant,
            false,
        )
    }

    fn requests(&self) -> Result<Vec<JoinRequest>> {
        self.all_in("requests", |_| true)
    }

    fn request(&self, req: &JoinRequest) -> Result<()> {
        self.put_file(&["requests"], &format!("{}.json", req.device), req, false)
    }

    fn latest_key_record(&self) -> Result<Option<crate::bucket_key::KeyRecord>> {
        self.latest("keys")
    }

    fn key_record(&self, seq: u64) -> Result<Option<crate::bucket_key::KeyRecord>> {
        let Some(state) = self.sync_log("keys")? else {
            return Ok(None);
        };
        match state.ids.get(&seq) {
            None => Ok(None),
            Some(id) => Ok(Some(self.read_json(id, &format!("keys/{seq}"))?)),
        }
    }

    fn append_key_record(&self, record: &crate::bucket_key::KeyRecord) -> Result<bool> {
        self.append_seq("keys", record.seq, record)
    }

    fn ack_key(&self, seq: u64, device: &str) -> Result<()> {
        let seq_str = seq.to_string();
        self.put_file(&["key-acks", &seq_str], device, &true, true)
    }

    fn key_acks(&self, seq: u64) -> Result<Vec<String>> {
        let seq_str = seq.to_string();
        let Some(dir_ids) = self
            .client
            .resolve_folder(&["key-acks", &seq_str])
            .context("finding key-acks")?
        else {
            return Ok(Vec::new());
        };
        let files = self.client.list_files_in(&dir_ids, false).context("listing key-acks")?;
        Ok(files.into_iter().map(|f| f.name).collect())
    }

    fn remove_request(&self, device: &str) -> Result<()> {
        let Some(dir_ids) = self.client.resolve_folder(&["requests"]).context("finding requests")? else {
            return Ok(());
        };
        let name = format!("{device}.json");
        let found = self
            .client
            .find_files(&dir_ids, &name, false)
            .context("finding join request")?;
        self.client.evict_file_id(&dir_ids, &name);
        for f in found {
            self.client.delete_file(&f.id).context("removing a join request")?;
        }
        self.touch();
        Ok(())
    }

    fn set_synced(&self, device: &str, seq: u64) -> Result<()> {
        self.put_file(&["synced"], &format!("{device}.json"), &seq, true)
    }

    fn synced(&self) -> Result<BTreeMap<String, u64>> {
        let Some(dir_ids) = self
            .client
            .resolve_folder(&["synced"])
            .context("finding synced folder")?
        else {
            return Ok(BTreeMap::new());
        };
        let files = self.client.list_files_in(&dir_ids, false).context("listing synced")?;
        let mut out = BTreeMap::new();
        for f in files {
            if let Some(device) = f.name.strip_suffix(".json")
                && !out.contains_key(device)
            {
                let seq: u64 = self.read_json(&f.id, &format!("synced/{}", f.name))?;
                _ = out.insert(device.to_string(), seq);
            }
        }
        Ok(out)
    }

    fn own_marker(&self) -> Option<String> {
        self.touched.lock().unwrap().take()
    }

    fn marker(&self) -> Result<Option<String>> {
        let Some(id) = self.changed_file_id().context("checking for changes on Google Drive")? else {
            return Ok(Some(String::new()));
        };
        match self.client.download(&id, None) {
            Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
            Err(GdriveError::NotFound(_)) => Ok(Some(String::new())),
            Err(e) => Err(e).context("checking for changes on Google Drive"),
        }
    }
}

fn parse_strict_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn validate_content_range(header: Option<&str>, expected_start: u64, expected_end: u64) -> Result<(), GdriveError> {
    let raw = header
        .ok_or_else(|| GdriveError::Api {
            status: 206,
            body: format!("missing Content-Range header for range bytes={expected_start}-{expected_end}"),
        })?
        .trim();
    let rest = raw.strip_prefix("bytes ").ok_or_else(|| GdriveError::Api {
        status: 206,
        body: format!("unexpected Content-Range header: {raw:?}"),
    })?;
    let (range_part, total_part) = rest.split_once('/').ok_or_else(|| GdriveError::Api {
        status: 206,
        body: format!("unexpected Content-Range header: {raw:?}"),
    })?;
    let (start_part, end_part) = range_part.split_once('-').ok_or_else(|| GdriveError::Api {
        status: 206,
        body: format!("unexpected Content-Range header: {raw:?}"),
    })?;
    let (Some(start), Some(end), Some(total)) = (
        parse_strict_u64(start_part),
        parse_strict_u64(end_part),
        parse_strict_u64(total_part),
    ) else {
        return Err(GdriveError::Api {
            status: 206,
            body: format!("malformed Content-Range header: {raw:?}"),
        });
    };
    if start != expected_start || end != expected_end || total <= end {
        return Err(GdriveError::Api {
            status: 206,
            body: format!("Content-Range {raw:?} does not match requested range bytes={expected_start}-{expected_end}"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_strings_escape_quotes_and_backslashes() {
        assert_eq!(escape_q("O'Brien\\dir"), "O\\'Brien\\\\dir");
    }

    #[test]
    fn rate_limit_403_is_distinguished_from_permission_refusal() {
        let rate_limited = r#"{"error":{"code":403,"errors":[{"reason":"userRateLimitExceeded"}]}}"#;
        let quota = r#"{"error":{"code":403,"errors":[{"reason":"storageQuotaExceeded"}]}}"#;
        let forbidden = r#"{"error":{"code":403,"errors":[{"reason":"insufficientFilePermissions"}]}}"#;
        assert!(is_rate_limit_403(rate_limited));
        assert!(!is_rate_limit_403(quota));
        assert!(!is_rate_limit_403(forbidden));
        assert!(is_quota_exceeded_403(quota));
        assert!(!is_quota_exceeded_403(forbidden));
    }

    #[test]
    fn token_refusal_codes_match_google_oauth() {
        assert!(is_token_refused(400, r#"{"error":"invalid_grant"}"#));
        assert!(is_token_refused(400, r#"{"error":"invalid_client"}"#));
        assert!(is_token_refused(401, ""));
        assert!(!is_token_refused(400, r#"{"error":"temporarily_unavailable"}"#));
    }

    #[test]
    fn multipart_body_wraps_metadata_and_raw_bytes() {
        let meta = serde_json::json!({"name": "a.json", "id": "id1"});
        let (ct, body) = build_multipart(&meta, b"\x00hello\xff");
        let boundary = ct.strip_prefix("multipart/related; boundary=").unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains(&format!("--{boundary}\r\nContent-Type: application/json")));
        assert!(text.contains(r#""id":"id1""#));
        assert!(text.ends_with(&format!("\r\n--{boundary}--\r\n")));
        assert!(body.windows(7).any(|w| w == b"\x00hello\xff"));
    }

    #[test]
    fn gdrive_errors_classify_into_bucket_helpers() {
        let refused = anyhow::Error::new(GdriveError::KeyRefused("invalid_grant".into())).context("syncing");
        assert!(crate::bucket::key_refused(&refused));
        assert!(!crate::bucket::unreachable(&refused));
        let down = anyhow::Error::new(GdriveError::Unreachable("timeout".into())).context("listing");
        assert!(crate::bucket::unreachable(&down));
        assert!(!crate::bucket::key_refused(&down));
    }

    #[test]
    fn content_range_validation_requires_exact_byte_range() {
        assert!(validate_content_range(Some("bytes 10-19/100"), 10, 19).is_ok());
        assert!(validate_content_range(Some("bytes 0-0/1"), 0, 0).is_ok());
        assert!(validate_content_range(None, 10, 19).is_err());
        assert!(validate_content_range(Some("bytes 0-19/100"), 10, 19).is_err());
        assert!(validate_content_range(Some("bytes 10-18/100"), 10, 19).is_err());
        assert!(validate_content_range(Some("bytes 10-20/100"), 10, 19).is_err());
        assert!(validate_content_range(Some("bytes 10-19/19"), 10, 19).is_err());
        assert!(validate_content_range(Some("bytes 10-19/*"), 10, 19).is_err());
        assert!(validate_content_range(Some("bytes */100"), 10, 19).is_err());
        assert!(validate_content_range(Some("items 10-19/100"), 10, 19).is_err());
        assert!(validate_content_range(Some("bytes +10-19/100"), 10, 19).is_err());
    }

    fn spawn_once_http(response: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = stream.read(&mut req_buf);
            let _ = stream.write_all(&response);
            let _ = stream.flush();
        });
        (format!("http://{addr}"), handle)
    }

    fn test_client(api_url: &str) -> GdriveClient {
        let mut opts = BTreeMap::new();
        opts.insert("client_id".into(), "cid".into());
        opts.insert("refresh_token".into(), "rt".into());
        opts.insert("api_url".into(), api_url.into());
        opts.insert("token_url".into(), format!("{api_url}/token"));
        opts.insert("retry".into(), "off".into());
        let client = GdriveClient::from_options(&opts, Some("/root")).unwrap();
        *token_slot(&client.token_key()).lock().unwrap() = Some(CachedToken {
            access: "tok".into(),
            until: Instant::now() + Duration::from_secs(300),
        });
        client
    }

    #[test]
    fn partial_download_accepts_valid_206_and_exact_content_range() {
        let resp = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 5-14/50\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789".to_vec();
        let (url, h) = spawn_once_http(resp);
        let client = test_client(&url);
        let got = client.download("f1", Some((5, 10))).unwrap();
        assert_eq!(&got[..], b"0123456789");
        h.join().unwrap();
    }

    #[test]
    fn partial_download_rejects_200_without_buffering_full_body() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let drained = Arc::new(AtomicBool::new(false));
        let drained_srv = Arc::clone(&drained);
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = stream.read(&mut req_buf);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
            let _ = stream.flush();
            // Stream megabytes of chunks; if the client dropped the response on status != 206,
            // writing will fail with BrokenPipe / ConnectionReset before completing.
            let chunk = format!("{:x}\r\n{}\r\n", 64 * 1024, "x".repeat(64 * 1024));
            let mut completed = true;
            for _ in 0..128 {
                if stream.write_all(chunk.as_bytes()).is_err() {
                    completed = false;
                    break;
                }
            }
            if completed && stream.write_all(b"0\r\n\r\n").is_ok() {
                drained_srv.store(true, Ordering::SeqCst);
            }
        });
        let client = test_client(&format!("http://{addr}"));
        let err = client.download("f1", Some((0, 10))).unwrap_err();
        assert!(
            matches!(err, GdriveError::Api { status: 200, .. }),
            "unexpected err: {err}"
        );
        handle.join().unwrap();
        assert!(!drained.load(Ordering::SeqCst), "200 body should not be drained");
    }

    #[test]
    fn partial_download_rejects_mismatched_content_range() {
        let resp = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-9/50\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789".to_vec();
        let (url, h) = spawn_once_http(resp);
        let client = test_client(&url);
        let err = client.download("f1", Some((5, 10))).unwrap_err();
        assert!(
            matches!(err, GdriveError::Api { status: 206, .. }),
            "unexpected err: {err}"
        );
        h.join().unwrap();
    }

    #[test]
    fn partial_download_enforces_byte_limit_while_streaming_chunked() {
        // Matching 206 + Content-Range for 5 bytes, but chunked body sends 20 bytes.
        let resp = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-4/50\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n14\r\n0123456789abcdefghij\r\n0\r\n\r\n".to_vec();
        let (url, h) = spawn_once_http(resp);
        let client = test_client(&url);
        let err = client.download("f1", Some((0, 5))).unwrap_err();
        assert!(
            matches!(err, GdriveError::Api { status: 206, ref body } if body.contains("exceeded")),
            "unexpected err: {err}"
        );
        h.join().unwrap();
    }

    #[test]
    fn partial_download_rejects_short_chunked_body() {
        let resp = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-9/50\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\n0123\r\n0\r\n\r\n".to_vec();
        let (url, h) = spawn_once_http(resp);
        let client = test_client(&url);
        let err = client.download("f1", Some((0, 10))).unwrap_err();
        assert!(
            matches!(err, GdriveError::Api { status: 206, ref body } if body.contains("returned 4 bytes")),
            "unexpected err: {err}"
        );
        h.join().unwrap();
    }

    fn test_backend(api_url: &str, root: &str, retries: &str) -> GdriveBackend {
        let mut opts = BTreeMap::new();
        opts.insert("client_id".into(), "cid".into());
        opts.insert("refresh_token".into(), format!("rt-{api_url}"));
        opts.insert("api_url".into(), api_url.into());
        opts.insert("token_url".into(), format!("{api_url}/token"));
        opts.insert("root".into(), root.into());
        opts.insert("retry".into(), retries.into());
        let backend = GdriveBackend::new(&opts).unwrap();
        *token_slot(&backend.client.token_key()).lock().unwrap() = Some(CachedToken {
            access: "tok".into(),
            until: Instant::now() + Duration::from_secs(300),
        });
        backend
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> (String, String, Vec<u8>) {
        use std::io::{BufRead, BufReader, Read};
        let mut reader = BufReader::new(stream);
        let mut req_line = String::new();
        reader.read_line(&mut req_line).unwrap();
        let mut cl = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                cl = v.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0u8; cl];
        if cl > 0 {
            reader.read_exact(&mut body).unwrap();
        }
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        (method, path, body)
    }

    fn send_json(stream: &mut std::net::TcpStream, status: &str, body: &str) {
        use std::io::Write;
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(body.as_bytes()).unwrap();
        stream.flush().unwrap();
    }

    #[test]
    fn gdrive_backend_remove_deletes_all_duplicate_ids_even_when_cached() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let id: Id = "ab".repeat(32).parse().unwrap();
        let name = id.to_hex().to_string();
        let name_srv = name.clone();
        let deleted = Arc::new(Mutex::new(Vec::<String>::new()));
        let deleted_srv = Arc::clone(&deleted);

        let handle = std::thread::spawn(move || {
            // 1. find_files returns two duplicate file IDs for the same snapshot name.
            // 2-3. DELETE is called for BOTH file IDs.
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let (method, path, _) = read_http_request(&mut stream);
                if method == "GET" && path.starts_with("/drive/v3/files?") {
                    let body = serde_json::json!({
                        "files": [
                            {"id": "dup-1", "name": name_srv, "parents": ["snaps-folder"]},
                            {"id": "dup-2", "name": name_srv, "parents": ["snaps-folder"]}
                        ]
                    })
                    .to_string();
                    send_json(&mut stream, "200 OK", &body);
                } else if method == "DELETE" && path.starts_with("/drive/v3/files/") {
                    let fid = path.trim_start_matches("/drive/v3/files/").to_string();
                    deleted_srv.lock().unwrap().push(fid);
                    send_json(&mut stream, "204 No Content", "");
                } else {
                    panic!("unexpected request: {method} {path}");
                }
            }
        });

        let backend = test_backend(&format!("http://{addr}"), "/Repo", "off");
        // Pre-populate folder and file caches (simulating a cached single ID after list/write).
        backend
            .client
            .folders
            .lock()
            .unwrap()
            .insert("Repo/snapshots".into(), vec!["snaps-folder".into()]);
        backend.client.cache_file_id("snaps-folder", &name, "dup-1");

        backend.remove(FileType::Snapshot, &id, false).unwrap();
        handle.join().unwrap();

        let got = deleted.lock().unwrap().clone();
        assert_eq!(got, vec!["dup-1".to_string(), "dup-2".to_string()]);
        assert!(backend.client.cached_file_id(&["snaps-folder".into()], &name).is_none());
    }

    #[test]
    fn gdrive_backend_write_bytes_uses_pregenerated_id_and_handles_retry_conflict() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let id: Id = "cd".repeat(32).parse().unwrap();
        let name = id.to_hex().to_string();
        let payload = b"encrypted-snapshot-bytes".to_vec();
        let payload_len = payload.len();
        let seen_ids = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_ids_srv = Arc::clone(&seen_ids);

        let handle = std::thread::spawn(move || {
            // 1. GET /drive/v3/files/generateIds -> return pre-generated IDs
            // 2. First POST /upload/drive/v3/files -> commits "gen-1" on Drive, answers 503
            // 3. Retried POST /upload/drive/v3/files -> same "gen-1", answers 409 Conflict
            // 4. GET /drive/v3/files/gen-1 -> confirms committed size & not trashed
            let mut upload_attempt = 0usize;
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let (method, path, body) = read_http_request(&mut stream);
                if method == "GET" && path.starts_with("/drive/v3/files/generateIds") {
                    let ids: Vec<String> = (1..=20).rev().map(|n| format!("gen-{n}")).collect();
                    send_json(&mut stream, "200 OK", &serde_json::json!({ "ids": ids }).to_string());
                } else if method == "POST" && path.starts_with("/upload/drive/v3/files") {
                    upload_attempt += 1;
                    let text = String::from_utf8_lossy(&body);
                    let id_start = text.find("\"id\":\"").expect("pre-generated id in metadata") + 6;
                    let id_end = text[id_start..].find('"').unwrap() + id_start;
                    seen_ids_srv.lock().unwrap().push(text[id_start..id_end].to_string());
                    if upload_attempt == 1 {
                        send_json(&mut stream, "503 Service Unavailable", r#"{"error":{"code":503}}"#);
                    } else {
                        send_json(
                            &mut stream,
                            "409 Conflict",
                            r#"{"error":{"code":409,"message":"A file already exists with the provided ID."}}"#,
                        );
                    }
                } else if method == "GET" && path.starts_with("/drive/v3/files/gen-1") {
                    let meta = serde_json::json!({
                        "id": "gen-1",
                        "name": name,
                        "size": payload_len.to_string(),
                        "trashed": false
                    })
                    .to_string();
                    send_json(&mut stream, "200 OK", &meta);
                } else {
                    panic!("unexpected request: {method} {path}");
                }
            }
        });

        let backend = test_backend(&format!("http://{addr}"), "/Repo", "2");
        backend
            .client
            .folders
            .lock()
            .unwrap()
            .insert("Repo/snapshots".into(), vec!["snaps-folder".into()]);

        backend
            .write_bytes(FileType::Snapshot, &id, false, Bytes::from(payload).into())
            .unwrap();
        handle.join().unwrap();

        let ids = seen_ids.lock().unwrap().clone();
        assert_eq!(ids, vec!["gen-1".to_string(), "gen-1".to_string()]);
        assert_eq!(
            backend.client.cached_file_id(&["snaps-folder".into()], &id.to_hex()),
            Some("gen-1".into())
        );
    }
}
