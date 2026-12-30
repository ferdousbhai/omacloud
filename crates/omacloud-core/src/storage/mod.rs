//! Native storage backends for restic repositories and Omacloud coordination:
//! S3/R2 (`s3`), Dropbox (`dropbox`), and local filesystem (`local`).
//!
//! Replaces `rustic_backend` + `opendal` + `opendal-service-dropbox` + `tokio`
//! with direct blocking implementations over [`crate::net::storage_client`].

pub mod dropbox;
pub mod local;
pub mod s3;

use std::{
    collections::BTreeMap,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use bytes::Bytes;
use rustic_core::{
    ALL_FILE_TYPES, BytesList, ErrorKind as RusticErrorKind, FileType, Id, ReadBackend, RusticError, RusticResult,
    WriteBackend,
};

use crate::http::HttpError;

/// Timeout for metadata, listing, and coordination calls.
pub(crate) const SHORT_TIMEOUT: Duration = Duration::from_secs(60);
/// Timeout for repository data transfers (packs up to 64 MiB on slow links).
pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(600);
/// Maximum buffered response body size for object reads (256 MiB; packs cap at 64 MiB).
pub(crate) const MAX_OBJECT_BYTES: u64 = 256 * 1024 * 1024;
/// Default retry count for transient storage errors.
pub(crate) const DEFAULT_RETRIES: usize = 5;

/// Classification of storage errors for retries, key-refusal detection, and offline handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageErrorKind {
    NotFound,
    AlreadyExists,
    PermissionDenied,
    RateLimited,
    Unsupported,
    ConfigInvalid,
    Unexpected,
}

/// Error returned by an [`ObjectStore`] implementation.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct StorageError {
    pub kind: StorageErrorKind,
    pub temporary: bool,
    pub status: Option<u16>,
    pub retry_after: Option<Duration>,
    pub message: String,
}

impl StorageError {
    #[must_use]
    pub fn new(kind: StorageErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            temporary: false,
            status: None,
            retry_after: None,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn temporary(mut self) -> Self {
        self.temporary = true;
        self
    }

    #[must_use]
    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    #[must_use]
    pub fn with_retry_after(mut self, retry_after: Option<Duration>) -> Self {
        self.retry_after = retry_after;
        self
    }

    #[must_use]
    pub fn config_invalid(message: impl Into<String>) -> Self {
        Self::new(StorageErrorKind::ConfigInvalid, message)
    }

    #[must_use]
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(StorageErrorKind::Unsupported, message)
    }

    #[must_use]
    pub fn from_http(err: HttpError) -> Self {
        if err.is_out_of_reach() {
            // Do not retry once fail-fast declared the host out of reach.
            return Self::new(StorageErrorKind::Unexpected, err.to_string());
        }
        if err.is_network() {
            return Self::new(StorageErrorKind::Unexpected, err.to_string()).temporary();
        }
        Self::new(StorageErrorKind::ConfigInvalid, err.to_string())
    }
}

/// Metadata of a single stored object.
#[derive(Debug, Clone, Copy)]
pub struct ObjectMeta {
    pub size: u64,
    pub last_modified: Option<SystemTime>,
}

/// Entry returned by [`ObjectStore::list`].
#[derive(Debug, Clone)]
pub struct ListEntry {
    /// Path relative to the store's root, without a leading `/`.
    pub path: String,
    /// Basename (final path segment, without trailing `/`).
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub last_modified: Option<SystemTime>,
}

/// Common blocking object-store interface implemented by S3 and Dropbox.
pub trait ObjectStore: Send + Sync + std::fmt::Debug {
    fn scheme(&self) -> &'static str;
    fn location(&self) -> String;
    fn root(&self) -> &str;
    fn supports_start_after(&self) -> bool;

    /// Fetch metadata for `path`, or [`StorageErrorKind::NotFound`].
    fn stat(&self, path: &str) -> Result<ObjectMeta, StorageError>;

    /// Read full bytes of `path`.
    fn read(&self, path: &str) -> Result<Bytes, StorageError>;

    /// Read exact byte range `[offset, offset + length)` of `path`.
    fn read_range(&self, path: &str, offset: u64, length: u64) -> Result<Bytes, StorageError>;

    /// Write `data` to `path`, overwriting any existing object.
    fn write(&self, path: &str, data: Vec<u8>) -> Result<(), StorageError>;

    /// Create-only write: `Ok(true)` if written, `Ok(false)` if an object already exists at `path`.
    /// Never retries ambiguous transient failures (5xx/timeout) because the write may have landed.
    fn write_if_not_exists(&self, path: &str, data: Vec<u8>) -> Result<bool, StorageError>;

    /// Delete `path`; already-absent objects return `Ok(())`.
    fn delete(&self, path: &str) -> Result<(), StorageError>;

    /// Ensure directory `path` exists if the provider needs explicit folders (no-op on S3).
    fn create_dir(&self, path: &str) -> Result<(), StorageError>;

    /// List objects under `dir` (relative to root).
    fn list(&self, dir: &str, recursive: bool, start_after: Option<&str>) -> Result<Vec<ListEntry>, StorageError>;

    /// Create a temporary read URL usable by a browser without credentials
    /// (S3 presigned GET valid for `valid`, or Dropbox temporary link).
    fn presign_read(&self, path: &str, valid: Duration) -> Result<String, StorageError>;
}

/// Parse the `retry` option (`off`/`false` -> 0, `default`/absent -> 5, or explicit integer).
pub(crate) fn parse_retries(options: &BTreeMap<String, String>) -> Result<usize, StorageError> {
    match options.get("retry").map(String::as_str) {
        Some("false" | "off") => Ok(0),
        None | Some("default") => Ok(DEFAULT_RETRIES),
        Some(v) => v
            .parse()
            .map_err(|e| StorageError::config_invalid(format!("invalid retry value `{v}`: {e}"))),
    }
}

pub(crate) fn jitter(base: Duration) -> Duration {
    let extra_ms = u64::from(rand::random::<u16>()) % 100;
    base + Duration::from_millis(extra_ms)
}

/// Retry an idempotent operation up to `max_retries` times on temporary/rate-limited errors.
pub(crate) fn retry<T>(max_retries: usize, mut op: impl FnMut() -> Result<T, StorageError>) -> Result<T, StorageError> {
    let mut pause = Duration::from_millis(200);
    for attempt in 0..=max_retries {
        match op() {
            Ok(val) => return Ok(val),
            Err(err) if attempt < max_retries && (err.temporary || err.kind == StorageErrorKind::RateLimited) => {
                let wait = err.retry_after.unwrap_or_else(|| jitter(pause));
                log::debug!("storage request failed ({err}); retrying in {wait:?}");
                std::thread::sleep(wait);
                pause = (pause * 2).min(Duration::from_secs(30));
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

/// Retry a create-only write ONLY when explicitly rate-limited (so the write did not apply).
pub(crate) fn retry_create_only(mut op: impl FnMut() -> Result<bool, StorageError>) -> Result<bool, StorageError> {
    let mut pause = Duration::from_secs(1);
    loop {
        match op() {
            Ok(written) => return Ok(written),
            Err(err) if err.kind == StorageErrorKind::RateLimited && pause <= Duration::from_secs(30) => {
                let wait = err.retry_after.unwrap_or(pause).max(pause);
                log::debug!("create-only write rate-limited ({err}); retrying in {wait:?}");
                std::thread::sleep(wait);
                pause *= 2;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Simple counting semaphore for bounding concurrent repository requests (e.g. Dropbox).
#[derive(Debug)]
struct Semaphore {
    permits: Mutex<usize>,
    ready: Condvar,
}

struct Permit<'a>(&'a Semaphore);

impl Semaphore {
    fn new(max: usize) -> Self {
        Self {
            permits: Mutex::new(max.max(1)),
            ready: Condvar::new(),
        }
    }

    fn acquire(&self) -> Permit<'_> {
        let mut count = self.permits.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while *count == 0 {
            count = self
                .ready
                .wait(count)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *count -= 1;
        Permit(self)
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut count = self.0.permits.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *count += 1;
        self.0.ready.notify_one();
    }
}

/// Adapts any [`ObjectStore`] (S3 or Dropbox) to `rustic_core`'s `ReadBackend` and `WriteBackend`.
#[derive(Debug)]
pub struct StoreBackend {
    store: Arc<dyn ObjectStore>,
    limiter: Option<Semaphore>,
}

impl StoreBackend {
    #[must_use]
    pub fn new(store: Arc<dyn ObjectStore>, connections: Option<usize>) -> Self {
        Self {
            store,
            limiter: connections.map(Semaphore::new),
        }
    }

    fn acquire(&self) -> Option<Permit<'_>> {
        self.limiter.as_ref().map(Semaphore::acquire)
    }

    fn path(tpe: FileType, id: &Id) -> String {
        let hex_id = id.to_hex();
        let hex = hex_id.as_str();
        match tpe {
            FileType::Config => "config".to_string(),
            FileType::Pack => format!("data/{}/{hex}", &hex[0..2]),
            _ => format!("{}/{hex}", tpe.dirname()),
        }
    }
}

fn backend_err(msg: &'static str, err: StorageError) -> Box<RusticError> {
    RusticError::with_source(RusticErrorKind::Backend, msg, err)
}

impl ReadBackend for StoreBackend {
    fn location(&self) -> String {
        format!("opendal:{}:{}", self.store.scheme(), self.store.location())
    }

    fn list(&self, tpe: FileType) -> RusticResult<Vec<Id>> {
        let _permit = self.acquire();
        if tpe == FileType::Config {
            return match self.store.stat("config") {
                Ok(_) => Ok(vec![Id::default()]),
                Err(e) if e.kind == StorageErrorKind::NotFound => Ok(Vec::new()),
                Err(e) => Err(backend_err("checking config failed in backend", e)),
            };
        }
        let entries = self
            .store
            .list(tpe.dirname(), true, None)
            .map_err(|e| backend_err("listing files failed in backend", e))?;
        Ok(entries
            .into_iter()
            .filter(|e| !e.is_dir)
            .filter_map(|e| Id::parse_some(&e.name, tpe))
            .collect())
    }

    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        let _permit = self.acquire();
        if tpe == FileType::Config {
            return match self.store.stat("config") {
                Ok(meta) => Ok(vec![(Id::default(), u32::try_from(meta.size).unwrap_or_default())]),
                Err(e) if e.kind == StorageErrorKind::NotFound => Ok(Vec::new()),
                Err(e) => Err(backend_err("stating config failed in backend", e)),
            };
        }
        let entries = self
            .store
            .list(tpe.dirname(), true, None)
            .map_err(|e| backend_err("listing files with size failed in backend", e))?;
        Ok(entries
            .into_iter()
            .filter(|e| !e.is_dir)
            .filter_map(|e| {
                let id = Id::parse_some(&e.name, tpe)?;
                let size = u32::try_from(e.size).ok()?;
                Some((id, size))
            })
            .collect())
    }

    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        let _permit = self.acquire();
        let path = Self::path(tpe, id);
        self.store
            .read(&path)
            .map_err(|e| backend_err("reading file failed in backend", e))
    }

    fn read_partial(&self, tpe: FileType, id: &Id, _cacheable: bool, offset: u32, length: u32) -> RusticResult<Bytes> {
        let _permit = self.acquire();
        let path = Self::path(tpe, id);
        self.store
            .read_range(&path, u64::from(offset), u64::from(length))
            .map_err(|e| backend_err("partially reading file failed in backend", e))
    }

    fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
        let root = self.store.root().trim_matches('/');
        let rel = Self::path(tpe, id);
        if root.is_empty() { rel } else { format!("{root}/{rel}") }
    }
}

impl WriteBackend for StoreBackend {
    fn create(&self) -> RusticResult<()> {
        let _permit = self.acquire();
        // Neither S3 nor Dropbox pre-creates the 256 `data/00..ff` subfolders:
        // S3 prefixes need no empty directory markers and Dropbox creates parent
        // folders on upload (and rate-limits 256 mkdirs at once).
        for tpe in ALL_FILE_TYPES {
            self.store
                .create_dir(tpe.dirname())
                .map_err(|e| backend_err("creating repository directory failed in backend", e))?;
        }
        Ok(())
    }

    fn write_bytes(&self, tpe: FileType, id: &Id, _cacheable: bool, content: BytesList) -> RusticResult<()> {
        let _permit = self.acquire();
        let path = Self::path(tpe, id);
        let mut data = Vec::with_capacity(content.size());
        for chunk in content.into_vec() {
            data.extend_from_slice(&chunk);
        }
        self.store
            .write(&path, data)
            .map_err(|e| backend_err("writing file failed in backend", e))
    }

    fn remove(&self, tpe: FileType, id: &Id, _cacheable: bool) -> RusticResult<()> {
        let _permit = self.acquire();
        let path = Self::path(tpe, id);
        self.store
            .delete(&path)
            .map_err(|e| backend_err("deleting file failed in backend", e))
    }
}

/// Open an [`ObjectStore`] for `scheme` (`"s3"` or `"dropbox"`).
///
/// # Errors
///
/// If the scheme is unsupported or required options are missing/invalid.
pub fn open_store(
    scheme: &str,
    options: &BTreeMap<String, String>,
    retries_override: Option<usize>,
) -> Result<Arc<dyn ObjectStore>> {
    match scheme {
        "s3" => Ok(Arc::new(
            s3::S3Store::new(options, retries_override).context("opening the s3 location")?,
        )),
        "dropbox" => Ok(Arc::new(
            dropbox::DropboxStore::new(options, retries_override).context("opening the dropbox location")?,
        )),
        other => Err(StorageError::config_invalid(format!("unsupported storage scheme `{other}`")).into()),
    }
}

/// Open a restic [`WriteBackend`] for `repository` (`opendal:s3`, `opendal:dropbox`, `gdrive`, or local path).
///
/// # Errors
///
/// If the repository specification or options are invalid.
pub fn open_backend(repository: &str, options: &BTreeMap<String, String>) -> Result<Arc<dyn WriteBackend>> {
    if repository == "gdrive" {
        return Ok(Arc::new(crate::gdrive::GdriveBackend::new(options)?));
    }
    if let Some(scheme) = repository.strip_prefix("opendal:") {
        let connections = options
            .get("connections")
            .map(|c| c.parse::<usize>().with_context(|| format!("invalid connections `{c}`")))
            .transpose()?;
        let store = open_store(scheme, options, None)?;
        return Ok(Arc::new(StoreBackend::new(store, connections)));
    }
    let path = repository.strip_prefix("local:").unwrap_or(repository);
    Ok(Arc::new(local::LocalBackend::new(path)))
}
