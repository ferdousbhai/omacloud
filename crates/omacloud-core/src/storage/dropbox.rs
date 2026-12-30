//! Direct Dropbox API v2 storage backend with PKCE secretless token refresh,
//! process-wide access token sharing, and create-only (`add` + `strict_conflict`) writes.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::{
    http::{HttpResponse, form_encode, parse_iso8601_utc, parse_retry_after},
    net::storage_client,
    storage::{
        IO_TIMEOUT, ListEntry, MAX_OBJECT_BYTES, ObjectMeta, ObjectStore, SHORT_TIMEOUT, StorageError,
        StorageErrorKind, parse_retries, retry, retry_create_only,
    },
};

const DEFAULT_API_URL: &str = "https://api.dropboxapi.com";
const DEFAULT_CONTENT_URL: &str = "https://content.dropboxapi.com";
const DEFAULT_TOKEN_URL: &str = "https://api.dropboxapi.com/oauth2/token";

#[derive(Clone)]
struct CachedToken {
    access_token: String,
    expires_at: Instant,
}

type TokenKey = (String, String, String);
type TokenSlot = Arc<Mutex<Option<CachedToken>>>;

/// Process-wide access token cache keyed by `(token_url, client_id, refresh_token)`.
fn token_slot(key: &TokenKey) -> TokenSlot {
    static TOKENS: OnceLock<Mutex<HashMap<TokenKey, TokenSlot>>> = OnceLock::new();
    let mut map = TOKENS.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap();
    map.entry(key.clone())
        .or_insert_with(|| Arc::new(Mutex::new(None)))
        .clone()
}

enum Auth {
    Static(String),
    Refresh {
        client_id: String,
        client_secret: String,
        refresh_token: String,
    },
}

/// Dropbox API v2 object store.
pub struct DropboxStore {
    root: String,
    api_url: String,
    content_url: String,
    token_url: String,
    auth: Auth,
    retries: usize,
}

impl std::fmt::Debug for DropboxStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DropboxStore")
            .field("root", &self.root)
            .field("api_url", &self.api_url)
            .finish_non_exhaustive()
    }
}

impl DropboxStore {
    /// Construct a Dropbox store from `RepoSpec::options`.
    ///
    /// # Errors
    ///
    /// If auth options are missing or conflicting, or `retry` is invalid.
    pub fn new(options: &BTreeMap<String, String>, retries_override: Option<usize>) -> Result<Self, StorageError> {
        let access_token = options.get("access_token").filter(|s| !s.is_empty()).cloned();
        let refresh_token = options.get("refresh_token").filter(|s| !s.is_empty()).cloned();
        let auth = match (access_token, refresh_token) {
            (Some(tok), None) => Auth::Static(tok),
            (None, Some(refresh)) => {
                let client_id = options
                    .get("client_id")
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| StorageError::config_invalid("client_id must be set when refresh_token is set"))?
                    .clone();
                // Public PKCE clients have no secret; omit `client_secret` on refresh.
                let client_secret = options.get("client_secret").cloned().unwrap_or_default();
                Auth::Refresh {
                    client_id,
                    client_secret,
                    refresh_token: refresh,
                }
            }
            (Some(_), Some(_)) => {
                return Err(StorageError::config_invalid(
                    "access_token and refresh_token can not be set at the same time",
                ));
            }
            (None, None) => {
                return Err(StorageError::config_invalid(
                    "access_token or refresh_token must be set",
                ));
            }
        };
        let root = options
            .get("root")
            .map_or("", String::as_str)
            .trim_matches('/')
            .to_string();
        let api_url = options
            .get("api_url")
            .map_or(DEFAULT_API_URL, String::as_str)
            .trim_end_matches('/')
            .to_string();
        let content_url = options
            .get("content_url")
            .map_or(DEFAULT_CONTENT_URL, String::as_str)
            .trim_end_matches('/')
            .to_string();
        let token_url = options
            .get("token_url")
            .map_or(DEFAULT_TOKEN_URL, String::as_str)
            .to_string();
        let retries = match retries_override {
            Some(n) => n,
            None => parse_retries(options)?,
        };
        Ok(Self {
            root,
            api_url,
            content_url,
            token_url,
            auth,
            retries,
        })
    }

    /// Build a Dropbox API path (leading `/`, no trailing `/`; `""` for app folder root).
    fn build_path(&self, rel: &str) -> String {
        let rel = rel.trim_matches('/');
        match (self.root.is_empty(), rel.is_empty()) {
            (true, true) => String::new(),
            (true, false) => format!("/{rel}"),
            (false, true) => format!("/{}", self.root),
            (false, false) => format!("/{}/{rel}", self.root),
        }
    }

    fn access_token(&self) -> Result<String, StorageError> {
        let (client_id, client_secret, refresh_token) = match &self.auth {
            Auth::Static(tok) => return Ok(tok.clone()),
            Auth::Refresh {
                client_id,
                client_secret,
                refresh_token,
            } => (client_id, client_secret, refresh_token),
        };
        let key = (self.token_url.clone(), client_id.clone(), refresh_token.clone());
        let slot = token_slot(&key);
        let mut guard = slot.lock().unwrap();
        if let Some(cached) = guard.as_ref()
            && Instant::now() < cached.expires_at
        {
            return Ok(cached.access_token.clone());
        }

        let mut form = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
            ("client_id", client_id.as_str()),
        ];
        if !client_secret.is_empty() {
            form.push(("client_secret", client_secret.as_str()));
        }
        let body = form_encode(&form);
        let resp = storage_client()
            .request(
                "POST",
                &self.token_url,
                &[("content-type", "application/x-www-form-urlencoded")],
                Some(body.as_bytes()),
                Some(SHORT_TIMEOUT),
                1024 * 1024,
            )
            .map_err(StorageError::from_http)?;

        if matches!(resp.status, 400 | 401) {
            return Err(
                StorageError::new(StorageErrorKind::PermissionDenied, "Dropbox refused this refresh token")
                    .with_status(resp.status),
            );
        }
        if resp.status == 429 || resp.status >= 500 {
            return Err(
                StorageError::new(StorageErrorKind::Unexpected, "Dropbox couldn't refresh access")
                    .with_status(resp.status)
                    .with_retry_after(parse_retry_after(&resp.headers))
                    .temporary(),
            );
        }
        if !resp.is_success() {
            return Err(parse_dropbox_error(&resp));
        }

        let parsed: TokenResponse = serde_json::from_slice(&resp.body)
            .map_err(|e| StorageError::new(StorageErrorKind::Unexpected, format!("bad Dropbox token response: {e}")))?;
        // Refresh 2 minutes early.
        let ttl = parsed.expires_in.saturating_sub(120).max(10);
        *guard = Some(CachedToken {
            access_token: parsed.access_token.clone(),
            expires_at: Instant::now() + Duration::from_secs(ttl),
        });
        Ok(parsed.access_token)
    }

    fn invalidate_token(&self, used: &str) {
        if let Auth::Refresh {
            client_id,
            refresh_token,
            ..
        } = &self.auth
        {
            let key = (self.token_url.clone(), client_id.clone(), refresh_token.clone());
            let slot = token_slot(&key);
            let mut guard = slot.lock().unwrap();
            if guard.as_ref().is_some_and(|c| c.access_token == used) {
                *guard = None;
            }
        }
    }

    /// Execute one authenticated Dropbox request, refreshing a stale access token once on 401.
    fn send_authed(
        &self,
        url: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<HttpResponse, StorageError> {
        let mut refreshed = false;
        loop {
            let tok = self.access_token()?;
            let auth_header = format!("Bearer {tok}");
            let mut headers = Vec::with_capacity(extra_headers.len() + 1);
            headers.push(("authorization", auth_header.as_str()));
            headers.extend_from_slice(extra_headers);
            let resp = storage_client()
                .request("POST", url, &headers, body, Some(timeout), MAX_OBJECT_BYTES)
                .map_err(StorageError::from_http)?;
            if resp.status == 401 && !refreshed && matches!(self.auth, Auth::Refresh { .. }) {
                self.invalidate_token(&tok);
                refreshed = true;
                continue;
            }
            return Ok(resp);
        }
    }

    fn api_json<T: Serialize>(&self, endpoint: &str, args: &T) -> Result<HttpResponse, StorageError> {
        let url = format!("{}{endpoint}", self.api_url);
        let payload = serde_json::to_vec(args)
            .map_err(|e| StorageError::new(StorageErrorKind::Unexpected, format!("serializing Dropbox args: {e}")))?;
        self.send_authed(
            &url,
            &[("content-type", "application/json")],
            Some(&payload),
            SHORT_TIMEOUT,
        )
    }

    fn strip_root<'a>(&self, path_display: &'a str) -> Option<&'a str> {
        let trimmed = path_display.trim_start_matches('/');
        if self.root.is_empty() {
            return Some(trimmed);
        }
        let prefix = format!("{}/", self.root);
        if trimmed.len() >= prefix.len()
            && trimmed.is_char_boundary(prefix.len())
            && trimmed[..prefix.len()].eq_ignore_ascii_case(&prefix)
        {
            Some(&trimmed[prefix.len()..])
        } else {
            None
        }
    }
}

impl ObjectStore for DropboxStore {
    fn scheme(&self) -> &'static str {
        "dropbox"
    }

    fn location(&self) -> String {
        String::new()
    }

    fn root(&self) -> &str {
        &self.root
    }

    fn supports_start_after(&self) -> bool {
        false
    }

    fn stat(&self, path: &str) -> Result<ObjectMeta, StorageError> {
        let args = MetadataArgs {
            path: self.build_path(path),
            include_deleted: false,
            include_has_explicit_shared_members: false,
            include_media_info: false,
        };
        retry(self.retries, || {
            let resp = self.api_json("/2/files/get_metadata", &args)?;
            if resp.is_success() {
                let meta: MetadataResponse = serde_json::from_slice(&resp.body).map_err(|e| {
                    StorageError::new(StorageErrorKind::Unexpected, format!("bad Dropbox metadata JSON: {e}"))
                })?;
                if meta.tag == "file" {
                    let size = meta.size.ok_or_else(|| {
                        StorageError::new(StorageErrorKind::Unexpected, format!("no size found for file {path}"))
                    })?;
                    let last_modified = parse_iso8601_utc(&meta.client_modified);
                    return Ok(ObjectMeta { size, last_modified });
                }
                return Ok(ObjectMeta {
                    size: 0,
                    last_modified: None,
                });
            }
            Err(parse_dropbox_error(&resp))
        })
    }

    fn read(&self, path: &str) -> Result<Bytes, StorageError> {
        let arg = ascii_json_header(&serde_json::json!({ "path": self.build_path(path) }).to_string());
        let url = format!("{}/2/files/download", self.content_url);
        retry(self.retries, || {
            let resp = self.send_authed(&url, &[("dropbox-api-arg", &arg)], None, IO_TIMEOUT)?;
            if resp.is_success() {
                return Ok(Bytes::from(resp.body));
            }
            Err(parse_dropbox_error(&resp))
        })
    }

    fn read_range(&self, path: &str, offset: u64, length: u64) -> Result<Bytes, StorageError> {
        if length == 0 {
            return Ok(Bytes::new());
        }
        let end = offset
            .checked_add(length - 1)
            .ok_or_else(|| StorageError::new(StorageErrorKind::Unexpected, "range overflow"))?;
        let arg = ascii_json_header(&serde_json::json!({ "path": self.build_path(path) }).to_string());
        let range = format!("bytes={offset}-{end}");
        let url = format!("{}/2/files/download", self.content_url);
        retry(self.retries, || {
            let resp = self.send_authed(&url, &[("dropbox-api-arg", &arg), ("range", &range)], None, IO_TIMEOUT)?;
            if resp.status == 206 || (resp.status == 200 && offset == 0 && resp.body.len() as u64 == length) {
                if resp.body.len() as u64 != length {
                    return Err(StorageError::new(
                        StorageErrorKind::Unexpected,
                        format!(
                            "Dropbox range read returned {} bytes for bytes={offset}-{end} (expected {length})",
                            resp.body.len()
                        ),
                    )
                    .temporary());
                }
                return Ok(Bytes::from(resp.body));
            }
            if resp.is_success() {
                return Err(StorageError::new(
                    StorageErrorKind::Unexpected,
                    format!("Dropbox range read answered {} instead of 206", resp.status),
                )
                .with_status(resp.status));
            }
            Err(parse_dropbox_error(&resp))
        })
    }

    fn write(&self, path: &str, data: Vec<u8>) -> Result<(), StorageError> {
        let arg = ascii_json_header(
            &serde_json::to_string(&UploadArgs {
                path: self.build_path(path),
                mode: "overwrite",
                mute: true,
                autorename: false,
                strict_conflict: false,
            })
            .expect("json"),
        );
        let url = format!("{}/2/files/upload", self.content_url);
        retry(self.retries, || {
            let resp = self.send_authed(
                &url,
                &[("content-type", "application/octet-stream"), ("dropbox-api-arg", &arg)],
                Some(&data),
                IO_TIMEOUT,
            )?;
            if resp.is_success() {
                return Ok(());
            }
            Err(parse_dropbox_error(&resp))
        })
    }

    fn write_if_not_exists(&self, path: &str, data: Vec<u8>) -> Result<bool, StorageError> {
        let arg = ascii_json_header(
            &serde_json::to_string(&UploadArgs {
                path: self.build_path(path),
                mode: "add",
                mute: true,
                autorename: false,
                strict_conflict: true,
            })
            .expect("json"),
        );
        let url = format!("{}/2/files/upload", self.content_url);
        retry_create_only(|| {
            let resp = self.send_authed(
                &url,
                &[("content-type", "application/octet-stream"), ("dropbox-api-arg", &arg)],
                Some(&data),
                SHORT_TIMEOUT,
            )?;
            if resp.is_success() {
                return Ok(true);
            }
            let err = parse_dropbox_error(&resp);
            if err.kind == StorageErrorKind::AlreadyExists {
                return Ok(false);
            }
            Err(err)
        })
    }

    fn delete(&self, path: &str) -> Result<(), StorageError> {
        let args = PathArgs {
            path: self.build_path(path),
        };
        retry(self.retries, || {
            let resp = self.api_json("/2/files/delete_v2", &args)?;
            if resp.is_success() {
                return Ok(());
            }
            let err = parse_dropbox_error(&resp);
            if err.kind == StorageErrorKind::NotFound {
                return Ok(());
            }
            Err(err)
        })
    }

    fn create_dir(&self, path: &str) -> Result<(), StorageError> {
        let args = PathArgs {
            path: self.build_path(path),
        };
        retry(self.retries, || {
            let resp = self.api_json("/2/files/create_folder_v2", &args)?;
            if resp.is_success() {
                return Ok(());
            }
            let err = parse_dropbox_error(&resp);
            // A folder already at the path is what we asked for; a file there is an error.
            if err.message.contains("path/conflict/folder") {
                return Ok(());
            }
            Err(err)
        })
    }

    fn list(&self, dir: &str, recursive: bool, _start_after: Option<&str>) -> Result<Vec<ListEntry>, StorageError> {
        let dir_clean = dir.trim_matches('/');
        let first_args = ListArgs {
            path: self.build_path(dir),
            recursive,
            limit: 1000,
        };
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;

        loop {
            let resp = retry(self.retries, || {
                let r = match &cursor {
                    None => self.api_json("/2/files/list_folder", &first_args)?,
                    Some(c) => {
                        self.api_json("/2/files/list_folder/continue", &ListContinueArgs { cursor: c.clone() })?
                    }
                };
                if r.is_success() {
                    return Ok(r);
                }
                let err = parse_dropbox_error(&r);
                if err.kind == StorageErrorKind::NotFound {
                    return Ok(r);
                }
                Err(err)
            })?;

            if !resp.is_success() {
                // Directory doesn't exist yet -> empty list.
                break;
            }
            let page: ListResponse = serde_json::from_slice(&resp.body)
                .map_err(|e| StorageError::new(StorageErrorKind::Unexpected, format!("bad Dropbox list JSON: {e}")))?;
            for entry in page.entries {
                let is_dir = entry.tag == "folder";
                let path = self
                    .strip_root(&entry.path_display)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        if dir_clean.is_empty() {
                            entry.name.clone()
                        } else {
                            format!("{dir_clean}/{}", entry.name)
                        }
                    });
                let last_modified = (!is_dir).then(|| parse_iso8601_utc(&entry.client_modified)).flatten();
                out.push(ListEntry {
                    path,
                    name: entry.name,
                    is_dir,
                    size: entry.size.unwrap_or(0),
                    last_modified,
                });
            }
            if page.has_more && !page.cursor.is_empty() {
                cursor = Some(page.cursor);
            } else {
                break;
            }
        }
        Ok(out)
    }

    fn presign_read(&self, path: &str, _valid: Duration) -> Result<String, StorageError> {
        let args = PathArgs {
            path: self.build_path(path),
        };
        retry(self.retries, || {
            let resp = self.api_json("/2/files/get_temporary_link", &args)?;
            if resp.is_success() {
                let parsed: TemporaryLinkResponse = serde_json::from_slice(&resp.body).map_err(|e| {
                    StorageError::new(
                        StorageErrorKind::Unexpected,
                        format!("bad Dropbox temporary link JSON: {e}"),
                    )
                })?;
                if parsed.link.is_empty() {
                    return Err(StorageError::new(
                        StorageErrorKind::Unexpected,
                        "Dropbox temporary link response had no link",
                    ));
                }
                return Ok(parsed.link);
            }
            Err(parse_dropbox_error(&resp))
        })
    }
}

/// Escape non-ASCII characters as `\uXXXX` for the `Dropbox-API-Arg` HTTP header.
fn ascii_json_header(json: &str) -> String {
    if json.is_ascii() {
        return json.to_string();
    }
    let mut out = String::with_capacity(json.len());
    for ch in json.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

fn parse_dropbox_error(resp: &HttpResponse) -> StorageError {
    let retry_after = parse_retry_after(&resp.headers);
    let (mut kind, mut temporary) = match resp.status {
        404 => (StorageErrorKind::NotFound, false),
        401 | 403 => (StorageErrorKind::PermissionDenied, false),
        // Dropbox answers 503 when rate-limiting concurrent writes, just like 429.
        429 | 503 => (StorageErrorKind::RateLimited, true),
        500 | 502 | 504 => (StorageErrorKind::Unexpected, true),
        _ => (StorageErrorKind::Unexpected, false),
    };
    let (message, summary) = match serde_json::from_slice::<DropboxErrorBody>(&resp.body) {
        Ok(parsed) if !parsed.error_summary.is_empty() => {
            let s = parsed.error_summary;
            (format!("DropboxError ({}): {s}", resp.status), Some(s))
        }
        _ => (
            format!("Dropbox answered {}: {}", resp.status, resp.text_lossy().trim()),
            None,
        ),
    };
    if let Some(summary) = summary.as_deref()
        && let Some((k, temp)) = classify_dropbox_summary(summary)
    {
        kind = k;
        temporary = temp;
    }
    let mut err = StorageError::new(kind, message)
        .with_status(resp.status)
        .with_retry_after(retry_after);
    if temporary {
        err = err.temporary();
    }
    err
}

fn classify_dropbox_summary(summary: &str) -> Option<(StorageErrorKind, bool)> {
    if summary.starts_with("path/not_found")
        || summary.starts_with("path_lookup/not_found")
        || summary.starts_with("from_lookup/not_found")
    {
        Some((StorageErrorKind::NotFound, false))
    } else if summary.starts_with("path/conflict/file/") || summary == "path/conflict/file" {
        // Only a file at the path itself is a create-only race conflict.
        Some((StorageErrorKind::AlreadyExists, false))
    } else if summary.starts_with("too_many_write_operations") {
        Some((StorageErrorKind::RateLimited, true))
    } else {
        None
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
}

#[derive(Serialize)]
struct PathArgs {
    path: String,
}

#[derive(Serialize)]
struct MetadataArgs {
    path: String,
    include_deleted: bool,
    include_has_explicit_shared_members: bool,
    include_media_info: bool,
}

#[derive(Serialize)]
struct UploadArgs<'a> {
    path: String,
    mode: &'a str,
    mute: bool,
    autorename: bool,
    strict_conflict: bool,
}

#[derive(Serialize)]
struct ListArgs {
    path: String,
    recursive: bool,
    limit: usize,
}

#[derive(Serialize)]
struct ListContinueArgs {
    cursor: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct MetadataResponse {
    #[serde(rename = ".tag")]
    tag: String,
    name: String,
    path_display: String,
    client_modified: String,
    size: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ListResponse {
    entries: Vec<MetadataResponse>,
    cursor: String,
    has_more: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct TemporaryLinkResponse {
    link: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DropboxErrorBody {
    error_summary: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    #[test]
    fn secretless_pkce_config_succeeds() {
        let opts: BTreeMap<String, String> = [
            ("root".into(), "/Omacloud".into()),
            ("client_id".into(), "app-key".into()),
            ("refresh_token".into(), "refresh-tok".into()),
        ]
        .into();
        let store = DropboxStore::new(&opts, Some(0)).unwrap();
        assert_eq!(store.build_path(""), "/Omacloud");
        assert_eq!(store.build_path("heads/001.json"), "/Omacloud/heads/001.json");
    }

    #[test]
    fn ascii_header_escapes_non_ascii() {
        assert_eq!(ascii_json_header(r#"{"path":"/café"}"#), r#"{"path":"/caf\u00e9"}"#);
    }

    #[test]
    fn create_only_add_conflict_and_token_refresh_work_over_http() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for idx in 0..3 {
                let (stream, _) = listener.accept().unwrap();
                let mut writer = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut cl = 0usize;
                let mut api_arg = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            cl = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("dropbox-api-arg") {
                            api_arg = v.trim().to_string();
                        }
                    }
                }
                let mut body = vec![0u8; cl];
                if cl > 0 {
                    reader.read_exact(&mut body).unwrap();
                }
                let (status, resp_body) = match idx {
                    0 => {
                        assert!(req_line.starts_with("POST /oauth2/token "));
                        let form = String::from_utf8(body).unwrap();
                        assert!(!form.contains("client_secret"), "must omit empty client_secret: {form}");
                        ("200 OK", r#"{"access_token":"tok1","expires_in":3600}"#)
                    }
                    1 => {
                        assert!(req_line.starts_with("POST /2/files/upload "));
                        assert!(api_arg.contains(r#""mode":"add""#));
                        assert!(api_arg.contains(r#""strict_conflict":true"#));
                        ("200 OK", r#"{"name":"a.json"}"#)
                    }
                    _ => {
                        assert!(req_line.starts_with("POST /2/files/upload "));
                        ("409 Conflict", r#"{"error_summary":"path/conflict/file/.."}"#)
                    }
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                writer.write_all(head.as_bytes()).unwrap();
                writer.write_all(resp_body.as_bytes()).unwrap();
                writer.flush().unwrap();
            }
        });

        let base = format!("http://{addr}");
        let opts: BTreeMap<String, String> = [
            ("root".into(), "/test".into()),
            ("client_id".into(), "pkce-app".into()),
            ("refresh_token".into(), format!("rt-{addr}")),
            ("api_url".into(), base.clone()),
            ("content_url".into(), base.clone()),
            ("token_url".into(), format!("{base}/oauth2/token")),
        ]
        .into();
        let store = DropboxStore::new(&opts, Some(0)).unwrap();
        assert!(store.write_if_not_exists("a.json", b"hi".to_vec()).unwrap());
        assert!(!store.write_if_not_exists("a.json", b"hi".to_vec()).unwrap());
        handle.join().unwrap();
    }

    #[test]
    fn strip_root_handles_multibyte_utf8_boundaries() {
        let opts: BTreeMap<String, String> =
            [("root".into(), "/ab".into()), ("access_token".into(), "tok".into())].into();
        let store = DropboxStore::new(&opts, Some(0)).unwrap();
        // `prefix` is "ab/" (3 bytes); "éé" has char boundaries at 0, 2, 4 (NOT 3).
        assert_eq!(store.strip_root("/éé/file.txt"), None);
        assert_eq!(store.strip_root("/日本語/file.txt"), None);
        assert_eq!(store.strip_root("/AB/heads/001.json"), Some("heads/001.json"));
        assert_eq!(store.strip_root("/ab/café.txt"), Some("café.txt"));
    }

    #[test]
    fn presign_read_uses_dropbox_temporary_link_and_works_through_links() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for idx in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                let mut writer = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut cl = 0usize;
                let mut api_arg = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            cl = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("dropbox-api-arg") {
                            api_arg = v.trim().to_string();
                        }
                    }
                }
                let mut body = vec![0u8; cl];
                if cl > 0 {
                    reader.read_exact(&mut body).unwrap();
                }
                let (status, resp_body) = match idx {
                    0 => {
                        assert!(req_line.starts_with("POST /2/files/upload "), "{req_line}");
                        assert!(api_arg.contains("/Omacloud/omacloud-links/"), "{api_arg}");
                        ("200 OK", r#"{"name":"blob"}"#)
                    }
                    _ => {
                        assert!(req_line.starts_with("POST /2/files/get_temporary_link "), "{req_line}");
                        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let path = parsed["path"].as_str().unwrap();
                        assert!(path.starts_with("/Omacloud/omacloud-links/"), "{path}");
                        (
                            "200 OK",
                            r#"{"link":"https://dl.dropboxusercontent.com/apitl/1/test-link"}"#,
                        )
                    }
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                writer.write_all(head.as_bytes()).unwrap();
                writer.write_all(resp_body.as_bytes()).unwrap();
                writer.flush().unwrap();
            }
        });

        let base = format!("http://{addr}");
        let repo = crate::RepoSpec {
            repository: "opendal:dropbox".into(),
            options: [
                ("root".into(), "/Omacloud".into()),
                ("access_token".into(), "tok".into()),
                ("api_url".into(), base.clone()),
                ("content_url".into(), base),
                ("retry".into(), "off".into()),
            ]
            .into(),
        };
        assert!(repo.supports_web_link());
        let links = crate::Links::beside(&repo).unwrap();
        let name = links.leave(b"sealed-payload".to_vec()).unwrap();
        let url = links.address(&name, Duration::from_secs(600)).unwrap();
        assert_eq!(url, "https://dl.dropboxusercontent.com/apitl/1/test-link");
        handle.join().unwrap();
    }
}
