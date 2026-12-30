//! Coordination in the account's bucket, beside the files.
//!
//! The same layout as [`crate::DirCoordinator`] (`heads/`, `devices/`,
//! `epochs/`, `grants/`, `requests/`, `synced/`, `account.json`), as objects,
//! and `keys/` and `key-acks/` for changes of the bucket's key.
//! An append is a create-only write (`If-None-Match: *`), which the bucket
//! refuses if another device took that position first: a compare and swap
//! from the bucket itself. S3, R2, MinIO and Hetzner support it on unversioned
//! buckets (Hetzner not on versioned ones, so a bucket with object lock keeps
//! its coordination in a second, plain bucket). [`BucketCoordinator::check`]
//! finds out before an account depends on it. Dropbox does it with its add mode.
//!
//! Devices learn of changes by polling: every write others need also rewrites
//! `changed`, so an idle device checks that one object instead of syncing.
//! Cutting off a lost device's storage takes changing the bucket key, since
//! every device holds it.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    Head,
    devices::{Anchor, DeviceEntry, JoinRequest},
    epoch::{EpochRecord, Grant},
    head::Coordinator,
    repo::RepoSpec,
    storage::{ObjectStore, StorageError, StorageErrorKind, open_store},
};

/// Rewritten on every write others need; see the module docs.
const CHANGED: &str = "changed";

/// Written twice by [`BucketCoordinator::check`], then deleted.
const CHECK: &str = "create-only-check";

/// Something different on every write.
pub(crate) fn nonce() -> Vec<u8> {
    hex::encode(rand::random::<[u8; 16]>()).into_bytes()
}

/// Extract the optional `h=<seq>` head-tip hint from a `changed` marker.
/// Older clients write a plain hex nonce without `h=`; this is an untrusted
/// lookup hint only (every head is still cryptographically verified).
fn parse_head_hint(marker: &str) -> Option<u64> {
    marker
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("h="))?
        .parse::<u64>()
        .ok()
        .filter(|&n| n > 0)
}

/// Open a storage client under `dir` beside `repo`.
fn store_beside(repo: &RepoSpec, dir: &str, err_ctx: &str) -> Result<(Arc<dyn ObjectStore>, String)> {
    let scheme = repo
        .repository
        .strip_prefix("opendal:")
        .with_context(|| err_ctx.to_string())?;
    let mut options = repo.options.clone();
    let root = repo.under_root(dir);
    _ = options.insert("root".into(), root.clone());
    let store = open_store(scheme, &options, None)?;
    Ok((store, root))
}

fn clear_dir(store: &dyn ObjectStore, list_ctx: &str, del_ctx: &str) -> Result<()> {
    for entry in store.list("/", false, None).with_context(|| list_ctx.to_string())? {
        if !entry.is_dir {
            store.delete(&entry.path).with_context(|| del_ctx.to_string())?;
        }
    }
    Ok(())
}

/// Where a computer leaves what a web link opens: beside the repository,
/// in its bucket, because that's the one place a browser is already allowed
/// to read (the bucket's CORS rule) and the account already pays for.
const LINKS: &str = "omacloud-links";

/// What web links were left in an account's bucket, each sealed (the bucket
/// can't read it) and reachable for a few minutes through an address that
/// needs no key.
pub struct Links {
    store: Arc<dyn ObjectStore>,
    root: String,
}

impl Links {
    /// # Errors
    ///
    /// If `repo` isn't in a bucket, or its options don't make a client.
    pub fn beside(repo: &RepoSpec) -> Result<Self> {
        let (store, root) = store_beside(repo, LINKS, "a web link needs the repository in a bucket")?;
        Ok(Self { store, root })
    }

    /// Where a link named `name` is in the storage, from its top.
    #[must_use]
    pub fn path(&self, name: &str) -> String {
        format!("{}/{name}", self.root.trim_end_matches('/'))
    }

    /// Leave `sealed` under a new name: the name.
    ///
    /// # Errors
    ///
    /// If the storage refuses the write.
    pub fn leave(&self, sealed: Vec<u8>) -> Result<String> {
        let name = hex::encode(rand::random::<[u8; 8]>());
        self.store.write(&name, sealed).context("leaving the web link")?;
        Ok(name)
    }

    /// Where a browser reads the link named `name` without the key, for
    /// `valid` and no longer: an address the storage signs (or, on Dropbox, a
    /// temporary link that lasts until the file is removed).
    ///
    /// # Errors
    ///
    /// If this storage can't make one.
    pub fn address(&self, name: &str, valid: Duration) -> Result<String> {
        self.store
            .presign_read(name, valid)
            .context("this storage can't make an address a browser reads without the key")
    }

    /// Take one back. One that's already gone is no error.
    ///
    /// # Errors
    ///
    /// If the storage can't be reached.
    pub fn remove(&self, name: &str) -> Result<()> {
        self.store.delete(name).context("removing the web link")
    }

    /// Take back the links left here longer ago than `age`: none is meant to
    /// last, and where the storage's own address for one outlives ours
    /// (Dropbox's does, by hours), removing it is what ends it.
    ///
    /// # Errors
    ///
    /// If the storage can't be reached.
    pub fn clear_older(&self, age: Duration) -> Result<()> {
        let now = std::time::SystemTime::now();
        for entry in self.store.list("/", false, None).context("listing web links")? {
            if entry.is_dir {
                continue;
            }
            let written = match entry.last_modified {
                Some(t) => Some(t),
                None => match self.store.stat(&entry.path) {
                    Ok(meta) => meta.last_modified,
                    Err(e) if e.kind == StorageErrorKind::NotFound => continue,
                    Err(e) => return Err(e).context("looking at a web link"),
                },
            };
            if written.is_none_or(|t| now.duration_since(t).is_ok_and(|d| d > age)) {
                self.store.delete(&entry.path).context("removing a web link")?;
            }
        }
        Ok(())
    }

    /// Take back every link left here: a command that was killed couldn't
    /// remove its own. Only one is ever wanted at a time.
    ///
    /// # Errors
    ///
    /// If the storage can't be reached.
    pub fn clear(&self) -> Result<()> {
        clear_dir(self.store.as_ref(), "listing web links", "removing a web link")
    }
}

/// Where a browser leaves files for the account's computers, beside the
/// repository (see [`crate::inbox`]).
const INBOX: &str = "omacloud-inbox";

/// The inbox in an account's storage: sealed files a browser put there, and
/// a `changed` object it rewrites after each, so a computer learns of one
/// with a single read. Google Drive has none: a browser reads it, but
/// doesn't upload there.
pub struct Inbox {
    store: Arc<dyn ObjectStore>,
    prefix: String,
}

impl Inbox {
    /// # Errors
    ///
    /// If `repo` isn't in a bucket or Dropbox, or its options don't make a client.
    pub fn beside(repo: &RepoSpec) -> Result<Self> {
        let (store, prefix) = store_beside(repo, INBOX, "uploads need the repository in a bucket or Dropbox")?;
        Ok(Self { store, prefix })
    }

    /// The inbox's folder in the storage, as a browser writes to it.
    #[must_use]
    pub fn prefix(&self) -> &str {
        self.prefix.trim_matches('/')
    }

    /// What the `changed` object says now, `None` before any upload.
    ///
    /// # Errors
    ///
    /// If the storage can't be reached.
    pub fn marker(&self) -> Result<Option<String>> {
        match self.store.read(CHANGED) {
            Ok(buf) => Ok(Some(String::from_utf8_lossy(&buf).into_owned())),
            Err(e) if e.kind == StorageErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).context("reading the inbox's marker"),
        }
    }

    /// The files waiting, each with when the storage says it was written
    /// (Unix seconds; a file the storage gives no time for counts as written
    /// now, which no vouching outlasts).
    ///
    /// # Errors
    ///
    /// If the storage can't be reached.
    pub fn waiting(&self) -> Result<Vec<(String, u64)>> {
        let mut found = Vec::new();
        for entry in self.store.list("/", false, None).context("listing the inbox")? {
            if entry.is_dir || entry.name == CHANGED {
                continue;
            }
            let last_mod = match entry.last_modified {
                Some(t) => Some(t),
                None => match self.store.stat(&entry.path) {
                    Ok(meta) => meta.last_modified,
                    Err(e) if e.kind == StorageErrorKind::NotFound => continue,
                    Err(e) => return Err(e).context("looking at an upload"),
                },
            };
            let written = last_mod
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(u64::MAX, |d| d.as_secs());
            found.push((entry.name, written));
        }
        Ok(found)
    }

    /// # Errors
    ///
    /// If the storage can't be reached or the file is gone.
    pub fn read(&self, name: &str) -> Result<Vec<u8>> {
        Ok(self.store.read(name).context("reading an upload")?.to_vec())
    }

    /// # Errors
    ///
    /// If the storage can't be reached.
    pub fn remove(&self, name: &str) -> Result<()> {
        self.store.delete(name).context("removing an upload")
    }
}

/// Parallel reads when catching up on a long history.
const READERS: usize = 16;

/// `f` on each of `items`, [`READERS`] at a time; the results in order.
fn in_parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> Result<R> + Sync) -> Result<Vec<R>> {
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(items.len().div_ceil(READERS).max(1))
            .map(|part| scope.spawn(|| part.iter().map(&f).collect::<Result<Vec<R>>>()))
            .collect();
        let mut out = Vec::with_capacity(items.len());
        for worker in workers {
            out.extend(worker.join().expect("a reader")?);
        }
        Ok(out)
    })
}

/// Whether `err` is the storage refusing this computer's key: deleted at the
/// provider, most likely after a key change this computer missed.
#[must_use]
pub fn key_refused(err: &anyhow::Error) -> bool {
    // a computer whose clock is off signs every request with the wrong
    // time, and gets a 403 for it: that's no news about the key
    !clock_wrong(err)
        && err.chain().any(|e| {
            matches!(
                e.downcast_ref::<crate::gdrive::GdriveError>(),
                Some(crate::gdrive::GdriveError::KeyRefused(_))
            ) || e
                .downcast_ref::<StorageError>()
                .is_some_and(|e| e.kind == StorageErrorKind::PermissionDenied || e.status == Some(401))
        })
}

/// Whether `err` is the storage turning a request down for the time it was
/// signed at: this computer's clock is off, as it can be just after waking.
#[must_use]
pub fn clock_wrong(err: &anyhow::Error) -> bool {
    err.chain().any(|e| {
        let said = e.to_string();
        said.contains("RequestTimeTooSkewed") || said.contains("RequestExpired")
    })
}

/// Whether `err` is the storage out of reach or busy: no connection, a
/// timeout, or an answer that says to try again later.
#[must_use]
pub fn unreachable(err: &anyhow::Error) -> bool {
    err.chain().any(|e| {
        matches!(
            e.downcast_ref::<crate::gdrive::GdriveError>(),
            Some(crate::gdrive::GdriveError::Unreachable(_))
        ) || e.downcast_ref::<StorageError>().is_some_and(|e| {
            e.temporary
                || e.kind == StorageErrorKind::RateLimited
                || e.message.contains("timeout")
                || e.message.contains("timed out")
        }) || e
            .downcast_ref::<crate::http::HttpError>()
            .is_some_and(crate::http::HttpError::is_network)
            || e.to_string().contains(crate::net::OUT_OF_REACH)
    })
}

/// Coordinate beside `repo`: in Google Drive for a Google Drive repository, or
/// in the bucket/Dropbox via [`BucketCoordinator`].
///
/// # Errors
///
/// If `repo` isn't at a remote provider, or its options don't make a client.
pub fn coordinator_beside(repo: &RepoSpec, bucket: Option<&str>) -> Result<Arc<dyn Coordinator>> {
    if repo.is_gdrive() {
        Ok(Arc::new(crate::gdrive::GdriveCoordinator::beside(repo)?))
    } else {
        Ok(Arc::new(BucketCoordinator::beside(repo, bucket)?))
    }
}

/// Why a bucket can't hold an account.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error(
    "this storage doesn't refuse a second create-only write, so two computers could overwrite each other's history"
)]
pub struct NoCreateOnly;

pub struct BucketCoordinator {
    /// Underlying S3 or Dropbox object store (handles idempotent retries and
    /// create-only single-shot semantics internally).
    store: Arc<dyn ObjectStore>,
    /// The last seq seen per log; appends only add at the end, so finding
    /// the latest is probing forward from here.
    last: Mutex<HashMap<&'static str, u64>>,
    /// Logs [`Coordinator::look_ahead`] found the end of and nothing read
    /// since: the next read takes that end instead of looking again.
    fresh: Mutex<HashSet<&'static str>>,
    /// The heads a `start_after` tail listing found: `(after, seqs)`.
    heads_tail: Mutex<Option<(u64, BTreeSet<u64>)>>,
    /// The heads the last full listing found.
    heads_listed: Mutex<Option<BTreeSet<u64>>>,
    /// `(changed_marker, head_seq)` from the last verified tail check or own
    /// head append. While `changed` still matches, warm lookups can skip
    /// `ListObjectsV2` and probe forward cheaply.
    head_marker: Mutex<Option<(String, u64)>>,
    /// The change marker as last written here, until asked for.
    touched: Mutex<Option<String>>,
}

impl BucketCoordinator {
    /// Coordinate in a remote location: `scheme` (`s3` or `dropbox`) with
    /// its options (`bucket`, `endpoint`, keys, `root`).
    ///
    /// # Errors
    ///
    /// If the options don't make a client.
    pub fn new(scheme: &str, options: &BTreeMap<String, String>) -> Result<Self> {
        let store = open_store(scheme, options, None)?;
        Ok(Self {
            store,
            last: Mutex::new(HashMap::new()),
            fresh: Mutex::new(HashSet::new()),
            heads_tail: Mutex::new(None),
            heads_listed: Mutex::new(None),
            head_marker: Mutex::new(None),
            touched: Mutex::new(None),
        })
    }

    /// Coordinate beside the repository `repo`: in its bucket (or `bucket`,
    /// with the same endpoint and key), under `omacloud-coordination`.
    ///
    /// # Errors
    ///
    /// If `repo` isn't in a bucket, or its options don't make a client.
    pub fn beside(repo: &RepoSpec, bucket: Option<&str>) -> Result<Self> {
        let scheme = repo
            .repository
            .strip_prefix("opendal:")
            .context("coordinating in the bucket needs the repository to be one")?;
        let mut options = repo.options.clone();
        let root = match bucket {
            Some(b) => {
                _ = options.insert("bucket".into(), b.into());
                "/omacloud-coordination".to_string()
            }
            None => repo.under_root("omacloud-coordination"),
        };
        _ = options.insert("root".into(), root);
        Self::new(scheme, &options)
    }

    /// Write only if nothing is there: `Ok(false)` if something is.
    fn write_new(&self, key: &str, bytes: Vec<u8>) -> Result<bool, StorageError> {
        self.store.write_if_not_exists(key, bytes)
    }

    fn key(kind: &str, seq: u64) -> String {
        format!("{kind}/{}", crate::head::seq_filename(seq))
    }

    fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        match self.store.read(key) {
            Ok(buf) => Ok(Some(serde_json::from_slice(&buf)?)),
            Err(e) if e.kind == StorageErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {key}")),
        }
    }

    /// Write only if nothing is there, and tell idle devices: `Ok(false)` if
    /// something is.
    fn create<T: Serialize>(&self, key: &str, value: &T) -> Result<bool> {
        let written = self
            .write_new(key, serde_json::to_vec(value)?)
            .with_context(|| format!("writing {key}"))?;
        if written {
            _ = self.touch(None);
        }
        Ok(written)
    }

    /// Write without telling idle devices: what only says where a device
    /// stands is no news to the others, and moving the marker would have each
    /// sync wake the rest in turn.
    fn put_quietly<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.store
            .write(key, serde_json::to_vec(value)?)
            .with_context(|| format!("writing {key}"))?;
        Ok(())
    }

    fn put<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.put_quietly(key, value)?;
        _ = self.touch(None);
        Ok(())
    }

    /// Something was written: rewrite `changed` so idle devices look. Only
    /// head appends carry `h=<seq>` so non-head writes (`append_device`,
    /// `put_grant`, etc.) never clobber `changed` with a stale cached head.
    fn touch(&self, head: Option<u64>) -> Option<String> {
        let mark = match head.filter(|&s| s > 0) {
            Some(seq) => format!("{} h={seq}", hex::encode(rand::random::<[u8; 16]>())).into_bytes(),
            None => nonce(),
        };
        match self.store.write(CHANGED, mark.clone()) {
            Ok(()) => {
                let s = String::from_utf8(mark).ok();
                *self.touched.lock().unwrap() = s.clone();
                s
            }
            Err(e) => {
                log::warn!("marking a change: {e}");
                None
            }
        }
    }

    fn bump_last(&self, kind: &'static str, seq: u64) {
        let mut guard = self.last.lock().unwrap();
        let entry = guard.entry(kind).or_insert(0);
        if seq > *entry {
            *entry = seq;
        }
    }

    fn invalidate_head_caches(&self) {
        *self.heads_tail.lock().unwrap() = None;
        *self.heads_listed.lock().unwrap() = None;
        *self.head_marker.lock().unwrap() = None;
    }

    fn record_head_marker(&self, marker: Option<&str>, seq: u64) {
        if let Some(m) = marker.filter(|m| !m.is_empty()) {
            *self.head_marker.lock().unwrap() = Some((m.to_string(), seq));
        }
    }

    /// Highest existing head seq strictly greater than `seq`, if any.
    fn highest_head_after(&self, seq: u64) -> Result<Option<u64>> {
        let seqs = self.listing_after(HEADS, Some(seq))?;
        Ok(seqs.last().copied().filter(|&last| last > seq))
    }

    /// Walk forward from `start` via cheap Class B `HEAD` probes while
    /// consecutive entries exist.
    fn probe_forward(&self, kind: &'static str, mut seq: u64) -> Result<u64> {
        while let Some(next) = seq.checked_add(1) {
            match self.store.stat(&Self::key(kind, next)) {
                Ok(_) => seq = next,
                Err(e) if e.kind == StorageErrorKind::NotFound => break,
                Err(e) => return Err(e).context("looking for new entries"),
            }
        }
        Ok(seq)
    }

    fn names(&self, dir: &str) -> Result<Vec<String>> {
        let entries = match self.store.list(dir, false, None) {
            Ok(e) => e,
            Err(e) if e.kind == StorageErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("listing {dir}")),
        };
        Ok(entries.into_iter().filter(|e| !e.is_dir).map(|e| e.name).collect())
    }

    fn supports_start_after(&self) -> bool {
        self.store.supports_start_after()
    }

    /// The entries a listing finds in a log, by seq: only names as entries
    /// are written count. When `after` is given and the backend supports
    /// `start_after`, skip entries at or below `after`.
    fn listing_after(&self, kind: &'static str, after: Option<u64>) -> Result<BTreeSet<u64>> {
        let start_after = after
            .filter(|_| self.supports_start_after())
            .map(|seq| Self::key(kind, seq));
        let entries = match self.store.list(kind, false, start_after.as_deref()) {
            Ok(e) => e,
            Err(e) if e.kind == StorageErrorKind::NotFound => return Ok(BTreeSet::new()),
            Err(e) => return Err(e).with_context(|| format!("listing {kind}")),
        };
        Ok(entries
            .into_iter()
            .filter(|e| !e.is_dir)
            .filter_map(|e| {
                let seq = e.name.strip_suffix(".json")?.parse::<u64>().ok()?;
                (crate::head::seq_filename(seq) == e.name).then_some(seq)
            })
            .collect())
    }

    fn listing(&self, kind: &'static str) -> Result<BTreeSet<u64>> {
        self.listing_after(kind, None)
    }

    /// Find the newest head seq without assuming heads after `known` are
    /// contiguous (tidying can delete thinned heads above a sleeping device's
    /// last seen seq).
    ///
    /// On warm syncs (`known = Some(s)`), skips `ListObjectsV2` only when
    /// `changed` still equals the marker from our last verified tail check
    /// (zero Class A calls in steady state). Whenever `changed` moved (even if
    /// `h=<hint> <= s` or after `probe_forward` stops on a hint), verifies the
    /// tail via `listing_after` so a stale hint never hides heads past a tidy gap.
    fn last_head_seq(&self, known: Option<u64>) -> Result<u64> {
        // Read `changed` BEFORE listing/probing so caching `(marker, seq)` is
        // linearizable: any write landing during verification moves `changed`
        // and forces a fresh tail check next time.
        let marker = self.marker().ok().flatten();
        let hint = marker.as_deref().and_then(parse_head_hint);

        if let Some(s) = known {
            let marker_unchanged = marker.as_deref().is_some_and(|m| {
                !m.is_empty()
                    && self
                        .head_marker
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|(cm, cs)| cm == m && *cs == s)
            });
            if marker_unchanged {
                return self.probe_forward(HEADS, s);
            }

            if self.supports_start_after() {
                if let Some(hint) = hint.filter(|&h| h > s.saturating_add(1)) {
                    match self.store.stat(&Self::key(HEADS, hint)) {
                        Ok(_) => {
                            let probed = self.probe_forward(HEADS, hint)?;
                            let tail = self.listing_after(HEADS, Some(probed))?;
                            let last = tail.last().copied().filter(|&l| l > probed).unwrap_or(probed);
                            if !tail.is_empty() {
                                *self.heads_tail.lock().unwrap() = Some((probed, tail));
                            }
                            self.record_head_marker(marker.as_deref(), last);
                            return Ok(last);
                        }
                        Err(e) if e.kind == StorageErrorKind::NotFound => {}
                        Err(e) => return Err(e).context("checking changed head hint"),
                    }
                }
                let tail = self.listing_after(HEADS, Some(s))?;
                let last = tail.last().copied().filter(|&l| l > s).unwrap_or(s);
                *self.heads_tail.lock().unwrap() = Some((s, tail));
                self.record_head_marker(marker.as_deref(), last);
                return Ok(last);
            }
            let seqs = self.listing(HEADS)?;
            let last = seqs.last().copied().unwrap_or(0);
            *self.heads_listed.lock().unwrap() = Some(seqs);
            self.record_head_marker(marker.as_deref(), last);
            return Ok(last);
        }
        if self.supports_start_after() {
            let hint = hint.or_else(|| {
                self.synced()
                    .ok()
                    .and_then(|m| m.values().copied().max())
                    .filter(|&h| h > 0)
            });
            if let Some(hint) = hint {
                let tail = self.listing_after(HEADS, Some(hint))?;
                if let Some(&last) = tail.last().filter(|&&l| l > hint) {
                    *self.heads_tail.lock().unwrap() = Some((hint, tail));
                    self.record_head_marker(marker.as_deref(), last);
                    return Ok(last);
                }
                match self.store.stat(&Self::key(HEADS, hint)) {
                    Ok(_) => {
                        self.record_head_marker(marker.as_deref(), hint);
                        return Ok(hint);
                    }
                    Err(e) if e.kind == StorageErrorKind::NotFound => {}
                    Err(e) => return Err(e).context("checking synced head"),
                }
            }
        }
        let seqs = self.listing(HEADS)?;
        let last = seqs.last().copied().unwrap_or(0);
        *self.heads_listed.lock().unwrap() = Some(seqs);
        self.record_head_marker(marker.as_deref(), last);
        Ok(last)
    }

    /// The last seq in a log: listed once, then probed forward. A log other
    /// than heads is numbered from 1 without gaps (appends only add at the
    /// end), so an entry listed past the count is stray: anyone with the
    /// bucket key can write one, and it mustn't send a device reading up to
    /// it. Heads tidying deleted leave gaps, so `heads/` finds its end via
    /// `last_head_seq`, reads kept entries in `heads_after`, and verifies the
    /// newest head holds its own seq ([`Coordinator::head`]).
    fn last_seq(&self, kind: &'static str) -> Result<u64> {
        let known = self.last.lock().unwrap().get(kind).copied();
        if let Some(seq) = known
            && self.fresh.lock().unwrap().remove(kind)
        {
            return Ok(seq);
        }
        let seq = if kind == HEADS {
            self.last_head_seq(known)?
        } else {
            let start = match known {
                Some(s) => s,
                None => {
                    let seqs = self.listing(kind)?;
                    let last = seqs.last().copied().unwrap_or(0);
                    if last > seqs.len() as u64 {
                        bail!(
                            "the bucket's {kind} log has gaps: entry {last} among {} entries",
                            seqs.len()
                        );
                    }
                    last
                }
            };
            self.probe_forward(kind, start)?
        };
        let mut guard = self.last.lock().unwrap();
        let entry = guard.entry(kind).or_insert(0);
        if seq > *entry {
            *entry = seq;
        }
        Ok(if kind == HEADS { seq } else { *entry })
    }

    /// Entries after `after`, in order, read in parallel.
    fn after<T: DeserializeOwned + Send>(&self, kind: &'static str, after: u64) -> Result<Vec<T>> {
        let seqs: Vec<u64> = (after + 1..=self.last_seq(kind)?).collect();
        in_parallel(&seqs, |&seq| {
            self.get::<T>(&Self::key(kind, seq))?
                .with_context(|| format!("{kind} {seq} is missing"))
        })
    }

    /// Heads after `after`, in order, read in parallel. Fast-paths a single
    /// next head (`end == after + 1`) with zero listing calls, otherwise uses
    /// the cached tail listing or `start_after` so tidied gaps are passed over
    /// without scanning older heads.
    fn heads_after(&self, after: u64) -> Result<Vec<Head>> {
        let end = self.last_seq(HEADS)?;
        if after >= end {
            return Ok(Vec::new());
        }
        let seqs: Vec<u64> = if after.checked_add(1) == Some(end) {
            vec![end]
        } else {
            let tail = self.heads_tail.lock().unwrap().clone();
            if let Some((tail_after, seqs)) = tail
                && tail_after <= after
                && seqs.last().copied().unwrap_or(tail_after) == end
            {
                seqs.range(after + 1..=end).copied().collect()
            } else if after > 0 && self.supports_start_after() {
                let cached = self.heads_listed.lock().unwrap().clone();
                match cached.filter(|l| l.last() == Some(&end)) {
                    Some(l) => l.range(after + 1..=end).copied().collect(),
                    None => self
                        .listing_after(HEADS, Some(after))?
                        .into_iter()
                        .filter(|&s| s <= end)
                        .collect(),
                }
            } else {
                self.heads_listing(end)?.range(after + 1..=end).copied().collect()
            }
        };
        let read = in_parallel(&seqs, |&seq| self.get::<Head>(&Self::key(HEADS, seq)))?;
        let mut out = Vec::with_capacity(read.len());
        for (seq, head) in seqs.into_iter().zip(read) {
            match head {
                Some(h) if h.seq == seq => out.push(h),
                Some(h) => bail!("heads {seq} holds head {}", h.seq),
                // deleted concurrently by tidy since it was listed
                None => {}
            }
        }
        Ok(out)
    }

    /// The heads a listing finds: the last one, while the heads still end
    /// at `end` as they did then.
    fn heads_listing(&self, end: u64) -> Result<BTreeSet<u64>> {
        let cached = self.heads_listed.lock().unwrap().clone();
        if let Some(listed) = cached.filter(|l| l.last() == Some(&end)) {
            return Ok(listed);
        }
        let listed = self.listing(HEADS)?;
        *self.heads_listed.lock().unwrap() = Some(listed.clone());
        Ok(listed)
    }

    /// The last entry of a log.
    fn latest<T: DeserializeOwned>(&self, kind: &'static str) -> Result<Option<T>> {
        match self.last_seq(kind)? {
            0 => Ok(None),
            s => self.get(&Self::key(kind, s)),
        }
    }

    /// Every entry in `dir` whose name `wanted` picks.
    fn all_in<T: DeserializeOwned>(&self, dir: &str, wanted: impl Fn(&str) -> bool) -> Result<Vec<T>> {
        self.names(dir)?
            .iter()
            .filter(|n| n.ends_with(".json") && wanted(n))
            .filter_map(|n| self.get(&format!("{dir}/{n}")).transpose())
            .collect()
    }

    fn append_seq<T: Serialize>(&self, kind: &'static str, seq: u64, value: &T) -> Result<bool> {
        // the next after the last seen needs no look: a create-only write
        // refuses a position that's taken (non-HEADS logs never delete entries)
        let known = self.last.lock().unwrap().get(kind).copied();
        if known.and_then(|k| k.checked_add(1)) != Some(seq) && self.last_seq(kind)?.checked_add(1) != Some(seq) {
            return Ok(false);
        }
        let key = Self::key(kind, seq);
        let ok = self
            .write_new(&key, serde_json::to_vec(value)?)
            .with_context(|| format!("writing {key}"))?;
        if ok {
            self.bump_last(kind, seq);
            _ = self.touch(None);
        }
        Ok(ok)
    }

    fn append_head(&self, head: &Head) -> Result<bool> {
        let seq = head.seq;
        let known = self.last.lock().unwrap().get(HEADS).copied();
        if known.and_then(|k| k.checked_add(1)) != Some(seq) && self.last_seq(HEADS)?.checked_add(1) != Some(seq) {
            return Ok(false);
        }
        // Heads can be deleted by `forget_heads`: refuse before writing if any
        // higher head already exists so we never land in a compacted slot.
        if let Some(higher) = self.highest_head_after(seq)? {
            self.bump_last(HEADS, higher);
            self.invalidate_head_caches();
            return Ok(false);
        }
        let key = Self::key(HEADS, seq);
        let ok = self
            .write_new(&key, serde_json::to_vec(head)?)
            .with_context(|| format!("writing {key}"))?;
        if !ok {
            return Ok(false);
        }
        // Re-check after `write_new` in case another peer pushed past `seq` and
        // compacted `seq` while our write was in flight.
        if let Some(higher) = self.highest_head_after(seq)? {
            let linked = seq
                .checked_add(1)
                .map(|next_seq| self.get::<Head>(&Self::key(HEADS, next_seq)))
                .transpose()?
                .flatten()
                .is_some_and(|next| next.prev == head.hash());
            self.bump_last(HEADS, higher);
            self.invalidate_head_caches();
            if linked {
                return Ok(true);
            }
            if let Err(e) = self.store.delete(&key) {
                log::warn!("removing raced head {seq}: {e}");
            }
            return Ok(false);
        }
        self.bump_last(HEADS, seq);
        self.invalidate_head_caches();
        if let Some(mark) = self.touch(Some(seq)) {
            *self.head_marker.lock().unwrap() = Some((mark, seq));
        }
        Ok(true)
    }
}

/// The logs a sync reads, each numbered from 1.
const LOGS: [&str; 4] = ["devices", "epochs", "keys", HEADS];

/// The one log with gaps: tidying deletes heads whose versions it let go
/// ([`Coordinator::forget_heads`]). The others only grow at their end.
const HEADS: &str = "heads";

impl Coordinator for BucketCoordinator {
    /// Whether the key reaches the bucket and the bucket refuses to create
    /// an object twice, which everything here relies on: [`NoCreateOnly`] if
    /// it overwrites, otherwise what the storage said.
    fn check(&self) -> Result<()> {
        // storage that can't do it says so as an error
        let write = || match self.write_new(CHECK, nonce()) {
            Err(e) if e.kind == StorageErrorKind::Unsupported => Err(anyhow::Error::new(NoCreateOnly)),
            other => other.context("writing to the storage"),
        };
        // one left by a try that stopped halfway would look like a refusal
        self.store.delete(CHECK).context("reaching the storage")?;
        anyhow::ensure!(write()?, NoCreateOnly);
        let second = write();
        let deleted = self.store.delete(CHECK);
        anyhow::ensure!(!second?, NoCreateOnly);
        deleted.context("deleting from the storage")?;
        Ok(())
    }
    fn look_ahead(&self, ends: &BTreeMap<String, u64>) -> Result<BTreeMap<String, u64>> {
        self.look_again();
        {
            let mut last = self.last.lock().unwrap();
            for kind in LOGS {
                if let Some(&end) = ends.get(kind) {
                    let seen = last.entry(kind).or_insert(0);
                    *seen = (*seen).max(end);
                }
            }
        }
        // a log is read one entry at a time: the logs side by side
        let found = std::thread::scope(|scope| {
            let lookers: Vec<_> = LOGS
                .map(|kind| scope.spawn(move || self.last_seq(kind).map(|seq| (kind, seq))))
                .into_iter()
                .collect();
            lookers
                .into_iter()
                .map(|l| l.join().expect("a look"))
                .collect::<Result<Vec<_>>>()
        })?;
        self.fresh.lock().unwrap().extend(LOGS);
        Ok(found.into_iter().map(|(kind, seq)| (kind.to_string(), seq)).collect())
    }
    fn look_again(&self) {
        self.fresh.lock().unwrap().clear();
    }
    fn head(&self) -> Result<Option<Head>> {
        let end = self.last_seq(HEADS)?;
        if end == 0 {
            return Ok(None);
        }
        let head: Option<Head> = self.get(&Self::key(HEADS, end))?;
        // a copy of another head put there, as anyone with the bucket's key
        // could, is refused
        if let Some(h) = head.as_ref().filter(|h| h.seq != end) {
            bail!("heads {end} holds head {}", h.seq);
        }
        Ok(head)
    }
    fn since(&self, after: u64) -> Result<Vec<Head>> {
        self.heads_after(after)
    }
    fn append(&self, head: &Head) -> Result<bool> {
        self.append_head(head)
    }
    fn forget_heads(&self, seqs: &[u64]) -> Result<()> {
        self.invalidate_head_caches();
        in_parallel(seqs, |&seq| {
            self.store
                .delete(&Self::key(HEADS, seq))
                .with_context(|| format!("deleting head {seq}"))
        })?;
        Ok(())
    }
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
        self.get("account.json")
    }
    fn set_anchor(&self, anchor: &Anchor) -> Result<bool> {
        self.create("account.json", anchor)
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
        self.put(&format!("grants/{}-{}.json", grant.device, grant.epoch), grant)
    }
    fn requests(&self) -> Result<Vec<JoinRequest>> {
        self.all_in("requests", |_| true)
    }
    fn request(&self, req: &JoinRequest) -> Result<()> {
        self.put(&format!("requests/{}.json", req.device), req)
    }
    fn latest_key_record(&self) -> Result<Option<crate::bucket_key::KeyRecord>> {
        match self.last_seq("keys")? {
            0 => Ok(None),
            seq => self.key_record(seq),
        }
    }
    fn key_record(&self, seq: u64) -> Result<Option<crate::bucket_key::KeyRecord>> {
        let rec: Option<crate::bucket_key::KeyRecord> = self.get(&Self::key("keys", seq))?;
        if let Some(r) = rec.as_ref().filter(|r| r.seq != seq) {
            bail!("keys {seq} holds key record {}", r.seq);
        }
        Ok(rec)
    }
    fn append_key_record(&self, record: &crate::bucket_key::KeyRecord) -> Result<bool> {
        self.append_seq("keys", record.seq, record)
    }
    fn ack_key(&self, seq: u64, device: &str) -> Result<()> {
        self.put_quietly(&format!("key-acks/{seq}/{device}"), &true)
    }
    fn key_acks(&self, seq: u64) -> Result<Vec<String>> {
        self.names(&format!("key-acks/{seq}"))
    }
    fn remove_request(&self, device: &str) -> Result<()> {
        self.store
            .delete(&format!("requests/{device}.json"))
            .context("removing a join request")?;
        _ = self.touch(None);
        Ok(())
    }
    fn set_synced(&self, device: &str, seq: u64) -> Result<()> {
        self.put_quietly(&format!("synced/{device}.json"), &seq)
    }
    fn synced(&self) -> Result<BTreeMap<String, u64>> {
        let mut out = BTreeMap::new();
        for name in self.names("synced")? {
            if let Some(device) = name.strip_suffix(".json")
                && let Some(seq) = self.get(&format!("synced/{name}"))?
            {
                _ = out.insert(device.to_string(), seq);
            }
        }
        Ok(out)
    }
    fn own_marker(&self) -> Option<String> {
        self.touched.lock().unwrap().take()
    }
    fn marker(&self) -> Result<Option<String>> {
        // its contents, random on every write: an ETag or a modification
        // time isn't there on every storage, or is too coarse
        match self.store.read(CHANGED) {
            Ok(buf) => Ok(Some(String::from_utf8_lossy(&buf).into_owned())),
            // nothing written since devices started marking changes
            Err(e) if e.kind == StorageErrorKind::NotFound => Ok(Some(String::new())),
            Err(e) => Err(e).context("checking for changes"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_clock_isnt_a_refused_key() {
        // as R2 answered a computer whose clock was a day behind, after waking
        let skewed = anyhow::Error::new(StorageError::new(
            StorageErrorKind::PermissionDenied,
            "S3Error { code: \"RequestTimeTooSkewed\", message: \"The difference between the request time and the server's time is too large.\" }",
        ))
        .context("listing devices");
        assert!(clock_wrong(&skewed));
        assert!(!key_refused(&skewed));
        // a deleted key is still that
        let refused = anyhow::Error::new(StorageError::new(
            StorageErrorKind::PermissionDenied,
            "S3Error { code: \"AccessDenied\" }",
        ));
        assert!(key_refused(&refused));
        assert!(!clock_wrong(&refused));
    }

    /// A request that ran out of time is the storage out of reach, as the
    /// daemon and the CLI word it, even after the retries gave it up.
    #[test]
    fn a_request_out_of_time_is_the_storage_out_of_reach() {
        let gave_up = StorageError::new(StorageErrorKind::Unexpected, "io operation timeout reached");
        assert!(unreachable(&anyhow::Error::new(gave_up).context("listing devices")));
        let other = StorageError::new(StorageErrorKind::Unexpected, "something else");
        assert!(!unreachable(&anyhow::Error::new(other)));
    }

    #[test]
    fn parse_head_hint_accepts_hinted_markers_and_ignores_plain_nonces() {
        assert_eq!(parse_head_hint("0123456789abcdef h=23972"), Some(23972));
        assert_eq!(parse_head_hint("0123456789abcdef"), None);
        assert_eq!(parse_head_hint("0123456789abcdef h=0"), None);
        assert_eq!(parse_head_hint("0123456789abcdef h=abc"), None);
    }

    #[test]
    fn refused_and_unreachable_by_kind() {
        let err = |e: StorageError| anyhow::Error::new(e).context("reading the anchor");
        let denied = err(StorageError::new(StorageErrorKind::PermissionDenied, "403"));
        assert!(key_refused(&denied) && !unreachable(&denied));
        // as R2 answers a key that was deleted
        let unauthorized = err(StorageError::new(StorageErrorKind::Unexpected, "status: 401").with_status(401));
        assert!(key_refused(&unauthorized) && !unreachable(&unauthorized));
        assert!(!key_refused(&err(StorageError::new(
            StorageErrorKind::Unexpected,
            "status: 500"
        ))));
        let busy = err(StorageError::new(StorageErrorKind::RateLimited, "429"));
        assert!(unreachable(&busy) && !key_refused(&busy));
        let down = err(StorageError::new(StorageErrorKind::Unexpected, "503").temporary());
        assert!(unreachable(&down));
        assert!(!unreachable(&err(StorageError::new(StorageErrorKind::NotFound, "404"))));
    }
}
