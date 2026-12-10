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
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use opendal::{
    ErrorKind,
    blocking::Operator,
    layers::{RetryLayer, TimeoutLayer},
    options,
};
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    Head,
    devices::{Anchor, DeviceEntry, JoinRequest},
    epoch::{EpochRecord, Grant},
    head::Coordinator,
    repo::RepoSpec,
};

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a tokio runtime")
    })
}

/// A deadline for every request: OpenDAL's HTTP client has none, so one on a
/// connection that died (a laptop that changed networks, a router that
/// dropped it) would be waited on forever, and the daemon with it. These
/// records are small, so a minute is long. It goes under the retries, which
/// then try a request that ran out of time again.
fn deadline() -> TimeoutLayer {
    TimeoutLayer::new()
        .with_timeout(Duration::from_secs(60))
        .with_io_timeout(Duration::from_secs(60))
}

/// Rewritten on every write others need; see the module docs.
const CHANGED: &str = "changed";

/// Written twice by [`BucketCoordinator::check`], then deleted.
const CHECK: &str = "create-only-check";

/// Something different on every write.
pub(crate) fn nonce() -> Vec<u8> {
    hex::encode(rand::random::<[u8; 16]>()).into_bytes()
}

/// Open an OpenDAL operator under `dir` beside `repo`.
fn opendal_beside(repo: &RepoSpec, dir: &str, err_ctx: &str, with_retry: bool) -> Result<(opendal::Operator, String)> {
    let scheme = repo
        .repository
        .strip_prefix("opendal:")
        .with_context(|| err_ctx.to_string())?;
    let mut options = repo.options.clone();
    let root = repo.under_root(dir);
    _ = options.insert("root".into(), root.clone());
    let _guard = runtime().enter();
    let mut op = opendal::Operator::via_iter(scheme, options)
        .with_context(|| format!("opening the {scheme} location for {dir}"))?
        .layer(deadline());
    if with_retry {
        op = op.layer(RetryLayer::new().with_jitter());
    }
    Ok((op, root))
}

async fn clear_dir(op: &opendal::Operator, list_ctx: &str, del_ctx: &str) -> Result<()> {
    for entry in op.list("/").await.with_context(|| list_ctx.to_string())? {
        if !entry.path().ends_with('/') {
            op.delete(entry.path()).await.with_context(|| del_ctx.to_string())?;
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
    op: opendal::Operator,
    root: String,
}

impl Links {
    /// # Errors
    ///
    /// If `repo` isn't in a bucket, or its options don't make an operator.
    pub fn beside(repo: &RepoSpec) -> Result<Self> {
        let (op, root) = opendal_beside(repo, LINKS, "a web link needs the repository in a bucket", true)?;
        Ok(Self { op, root })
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
        _ = runtime()
            .block_on(self.op.write(&name, sealed))
            .context("leaving the web link")?;
        Ok(name)
    }

    /// Where a browser reads the link named `name` without the key, for
    /// `valid` and no longer: an address the storage signs.
    ///
    /// # Errors
    ///
    /// If this storage can't sign one.
    pub fn address(&self, name: &str, valid: Duration) -> Result<String> {
        let signed = runtime()
            .block_on(self.op.presign_read(name, valid))
            .context("this storage can't make an address a browser reads without the key")?;
        Ok(signed.uri().to_string())
    }

    /// Take one back. One that's already gone is no error.
    ///
    /// # Errors
    ///
    /// If the storage can't be reached.
    pub fn remove(&self, name: &str) -> Result<()> {
        runtime()
            .block_on(self.op.delete(name))
            .context("removing the web link")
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
        runtime().block_on(async {
            for entry in self.op.list("/").await.context("listing web links")? {
                if entry.path().ends_with('/') {
                    continue;
                }
                let last_mod = match entry.metadata().last_modified() {
                    Some(t) => Some(t),
                    None => match self.op.stat(entry.path()).await {
                        Ok(meta) => meta.last_modified(),
                        Err(e) if e.kind() == ErrorKind::NotFound => continue,
                        Err(e) => return Err(e).context("looking at a web link"),
                    },
                };
                let written: Option<std::time::SystemTime> = last_mod.map(Into::into);
                if written.is_none_or(|t| now.duration_since(t).is_ok_and(|d| d > age)) {
                    self.op.delete(entry.path()).await.context("removing a web link")?;
                }
            }
            Ok(())
        })
    }

    /// Take back every link left here: a command that was killed couldn't
    /// remove its own. Only one is ever wanted at a time.
    ///
    /// # Errors
    ///
    /// If the storage can't be reached.
    pub fn clear(&self) -> Result<()> {
        runtime().block_on(clear_dir(&self.op, "listing web links", "removing a web link"))
    }
}

/// Where a browser leaves files for the account's computers, beside the
/// repository (see [`crate::inbox`]).
const INBOX: &str = "omacloud-inbox";

enum InboxStore {
    Opendal(opendal::Operator),
    Gdrive(crate::gdrive::GdriveInbox),
}

/// The inbox in an account's storage: sealed files a browser or agent connector
/// put there, and a `changed` object it rewrites after each, so a computer
/// learns of one with a single read.
pub struct Inbox {
    store: InboxStore,
    prefix: String,
}

impl Inbox {
    /// # Errors
    ///
    /// If `repo` isn't at a remote provider, or its options don't make a client.
    pub fn beside(repo: &RepoSpec) -> Result<Self> {
        let prefix = repo.under_root(INBOX);
        if repo.is_gdrive() {
            let gdrive = crate::gdrive::GdriveInbox::new(repo, &prefix)?;
            return Ok(Self {
                store: InboxStore::Gdrive(gdrive),
                prefix,
            });
        }
        let (op, prefix) = opendal_beside(repo, INBOX, "uploads need the repository at a remote provider", true)?;
        Ok(Self {
            store: InboxStore::Opendal(op),
            prefix,
        })
    }

    /// The inbox's folder in the storage, as a browser or connector writes to it.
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
        match &self.store {
            InboxStore::Gdrive(g) => g.marker(),
            InboxStore::Opendal(op) => match runtime().block_on(op.read(CHANGED)) {
                Ok(buf) => Ok(Some(String::from_utf8_lossy(&buf.to_vec()).into_owned())),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e).context("reading the inbox's marker"),
            },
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
        match &self.store {
            InboxStore::Gdrive(g) => g.waiting(),
            InboxStore::Opendal(op) => runtime().block_on(async {
                let mut found = Vec::new();
                for entry in op.list("/").await.context("listing the inbox")? {
                    let name = entry.path().to_string();
                    if name.ends_with('/') || name == CHANGED {
                        continue;
                    }
                    let last_mod = match entry.metadata().last_modified() {
                        Some(t) => Some(t),
                        None => match op.stat(&name).await {
                            Ok(meta) => meta.last_modified(),
                            Err(e) if e.kind() == ErrorKind::NotFound => continue,
                            Err(e) => return Err(e).context("looking at an upload"),
                        },
                    };
                    let written = last_mod.map_or(u64::MAX, |t| {
                        u64::try_from(t.into_inner().as_second()).unwrap_or(u64::MAX)
                    });
                    found.push((name, written));
                }
                Ok(found)
            }),
        }
    }

    /// # Errors
    ///
    /// If the storage can't be reached or the file is gone.
    pub fn read(&self, name: &str) -> Result<Vec<u8>> {
        match &self.store {
            InboxStore::Gdrive(g) => g.read(name),
            InboxStore::Opendal(op) => Ok(runtime().block_on(op.read(name)).context("reading an upload")?.to_vec()),
        }
    }

    /// # Errors
    ///
    /// If the storage can't be reached.
    pub fn remove(&self, name: &str) -> Result<()> {
        match &self.store {
            InboxStore::Gdrive(g) => g.remove(name),
            InboxStore::Opendal(op) => runtime().block_on(op.delete(name)).context("removing an upload"),
        }
    }
}

/// Where a browser that stays signed in says so, beside the repository.
const BROWSERS: &str = "omacloud-browsers";

/// The browsers that keep an account's keys (a phone that stays signed in),
/// as each said so itself: a small sealed note under a name it chose, which
/// it writes over when it stops. The notes are what a person is shown; a
/// browser that keeps the keys and says nothing isn't among them, as nothing
/// could make it be.
pub struct Browsers {
    op: opendal::Operator,
    prefix: String,
}

impl Browsers {
    /// # Errors
    ///
    /// If `repo` isn't in a bucket, or its options don't make an operator.
    pub fn beside(repo: &RepoSpec) -> Result<Self> {
        let (op, prefix) = opendal_beside(
            repo,
            BROWSERS,
            "a browser stays signed in to an account in a bucket",
            true,
        )?;
        Ok(Self { op, prefix })
    }

    /// The notes' folder in the bucket, as a browser writes to it.
    #[must_use]
    pub fn prefix(&self) -> &str {
        self.prefix.trim_matches('/')
    }

    /// Each note's name with what it holds, sealed.
    ///
    /// # Errors
    ///
    /// If the storage can't be reached.
    pub fn notes(&self) -> Result<Vec<(String, Vec<u8>)>> {
        runtime().block_on(async {
            let mut found = Vec::new();
            for entry in self.op.list("/").await.context("listing browsers")? {
                let name = entry.path().to_string();
                if name.ends_with('/') {
                    continue;
                }
                match self.op.read(&name).await {
                    Ok(note) => found.push((name, note.to_vec())),
                    // gone between the listing and the read
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(e).context("reading a browser's note"),
                }
            }
            Ok(found)
        })
    }

    /// # Errors
    ///
    /// If the storage can't be reached.
    pub fn remove(&self, name: &str) -> Result<()> {
        runtime()
            .block_on(self.op.delete(name))
            .context("removing a browser's note")
    }

    /// Remove every note: after the account's keys changed, no browser that
    /// kept the old ones opens anything.
    ///
    /// # Errors
    ///
    /// If the storage can't be reached.
    pub fn clear(&self) -> Result<()> {
        runtime().block_on(clear_dir(&self.op, "listing browsers", "removing a browser's note"))
    }
}

/// Parallel reads when catching up on a long history.
const READERS: usize = 16;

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
            ) || e.downcast_ref::<opendal::Error>().is_some_and(|e| {
                // R2 answers a deleted key with a 401, which OpenDAL leaves
                // unclassified; a 403 comes here as PermissionDenied
                e.kind() == ErrorKind::PermissionDenied
                    || (e.kind() == ErrorKind::Unexpected && e.to_string().contains("status: 401"))
            })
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
        ) || e.downcast_ref::<opendal::Error>().is_some_and(|e| {
            e.is_temporary()
                || e.kind() == ErrorKind::RateLimited
                // a request that ran out of time ([`deadline`]), once the
                // retries gave up on it: OpenDAL gives that no kind of its own
                || e.to_string().contains("timeout reached")
        })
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
    /// Retries what the storage says to try again: reads, and writes that
    /// mean the same however often they land.
    op: Operator,
    /// Tries once, for create-only writes: one that landed with its answer
    /// lost would come back as taken, a race it didn't lose.
    once: Operator,
    /// The last seq seen per log; appends only add at the end, so finding
    /// the latest is probing forward from here.
    last: Mutex<HashMap<&'static str, u64>>,
    /// The change marker as last written here, until asked for.
    touched: Mutex<Option<String>>,
}

impl BucketCoordinator {
    /// Coordinate in an OpenDAL location: `scheme` (`s3`, `fs`, ...) with
    /// its options (`bucket`, `endpoint`, keys, `root`).
    ///
    /// # Errors
    ///
    /// If the options don't make an operator.
    pub fn new(scheme: &str, options: &BTreeMap<String, String>) -> Result<Self> {
        let _guard = runtime().enter();
        let once = opendal::Operator::via_iter(scheme, options.clone())
            .with_context(|| format!("opening the {scheme} location for coordination"))?
            .layer(deadline());
        let op = once.clone().layer(RetryLayer::new().with_jitter());
        Ok(Self {
            op: Operator::new(op)?,
            once: Operator::new(once)?,
            last: Mutex::new(HashMap::new()),
            touched: Mutex::new(None),
        })
    }

    /// Coordinate beside the repository `repo`: in its bucket (or `bucket`,
    /// with the same endpoint and key), under `omacloud-coordination`.
    ///
    /// # Errors
    ///
    /// If `repo` isn't in a bucket, or its options don't make an operator.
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
    fn write_new(&self, key: &str, bytes: Vec<u8>) -> opendal::Result<bool> {
        let mut pause = Duration::from_secs(1);
        loop {
            let opts = options::WriteOptions {
                if_not_exists: true,
                ..Default::default()
            };
            match self.once.write_options(key, bytes.clone(), opts) {
                Ok(_) => return Ok(true),
                Err(e) if matches!(e.kind(), ErrorKind::ConditionNotMatch | ErrorKind::AlreadyExists) => {
                    return Ok(false);
                }
                // turned down as too fast, so not written: safe to send again
                Err(e) if e.kind() == ErrorKind::RateLimited && pause <= Duration::from_secs(30) => {
                    std::thread::sleep(pause);
                    pause *= 2;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn key(kind: &str, seq: u64) -> String {
        format!("{kind}/{}", crate::head::seq_filename(seq))
    }

    fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        match self.op.read(key) {
            Ok(buf) => Ok(Some(serde_json::from_slice(&buf.to_vec())?)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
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
            self.touch();
        }
        Ok(written)
    }

    /// Write without telling idle devices: what only says where a device
    /// stands is no news to the others, and moving the marker would have each
    /// sync wake the rest in turn.
    fn put_quietly<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.op
            .write(key, serde_json::to_vec(value)?)
            .with_context(|| format!("writing {key}"))?;
        Ok(())
    }

    fn put<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.put_quietly(key, value)?;
        self.touch();
        Ok(())
    }

    /// Something was written: rewrite `changed` so idle devices look. A
    /// failure only delays them until their next full sync.
    fn touch(&self) {
        let mark = nonce();
        match self.op.write(CHANGED, mark.clone()) {
            Ok(_) => *self.touched.lock().unwrap() = String::from_utf8(mark).ok(),
            Err(e) => log::warn!("marking a change: {e}"),
        }
    }

    fn names(&self, dir: &str) -> Result<Vec<String>> {
        let entries = match self.op.list(&format!("{dir}/")) {
            Ok(e) => e,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("listing {dir}")),
        };
        Ok(entries
            .into_iter()
            .filter(|e| e.metadata().is_file())
            .map(|e| e.name().to_string())
            .collect())
    }

    /// The last seq in a log: listed once, then probed forward. A log is
    /// numbered from 1 without gaps (appends only add at the end), so an
    /// entry listed past the count is stray: anyone with the bucket key can
    /// write one, and it mustn't send a device reading up to it.
    fn last_seq(&self, kind: &'static str) -> Result<u64> {
        let known = self.last.lock().unwrap().get(kind).copied();
        let mut seq = match known {
            Some(s) => s,
            None => {
                let seqs: Vec<u64> = self
                    .names(kind)?
                    .iter()
                    .filter_map(|n| n.strip_suffix(".json")?.parse::<u64>().ok())
                    .collect();
                let last = seqs.iter().copied().max().unwrap_or(0);
                if last > seqs.len() as u64 {
                    bail!(
                        "the bucket's {kind} log has gaps: entry {last} among {} entries",
                        seqs.len()
                    );
                }
                last
            }
        };
        loop {
            match self.op.stat(&Self::key(kind, seq + 1)) {
                Ok(_) => seq += 1,
                Err(e) if e.kind() == ErrorKind::NotFound => break,
                Err(e) => return Err(e).context("looking for new entries"),
            }
        }
        let mut guard = self.last.lock().unwrap();
        let entry = guard.entry(kind).or_insert(0);
        if seq > *entry {
            *entry = seq;
        }
        Ok(*entry)
    }

    /// Entries after `after`, in order, read in parallel.
    fn after<T: DeserializeOwned + Send>(&self, kind: &'static str, after: u64) -> Result<Vec<T>> {
        let seqs: Vec<u64> = (after + 1..=self.last_seq(kind)?).collect();
        let read = |seq: u64| {
            self.get::<T>(&Self::key(kind, seq))?
                .with_context(|| format!("{kind} {seq} is missing"))
        };
        std::thread::scope(|scope| {
            let readers: Vec<_> = seqs
                .chunks(seqs.len().div_ceil(READERS).max(1))
                .map(|part| scope.spawn(|| part.iter().map(|&seq| read(seq)).collect::<Result<Vec<T>>>()))
                .collect();
            let mut out = Vec::with_capacity(seqs.len());
            for reader in readers {
                out.extend(reader.join().expect("a reader")?);
            }
            Ok(out)
        })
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
        // refuses a position that's taken
        let known = self.last.lock().unwrap().get(kind).copied();
        if known.map(|k| k + 1) != Some(seq) && self.last_seq(kind)? + 1 != seq {
            return Ok(false);
        }
        let ok = self.create(&Self::key(kind, seq), value)?;
        if ok {
            let mut guard = self.last.lock().unwrap();
            let entry = guard.entry(kind).or_insert(0);
            if seq > *entry {
                *entry = seq;
            }
        }
        Ok(ok)
    }
}

impl Coordinator for BucketCoordinator {
    /// Whether the key reaches the bucket and the bucket refuses to create
    /// an object twice, which everything here relies on: [`NoCreateOnly`] if
    /// it overwrites, otherwise what the storage said.
    fn check(&self) -> Result<()> {
        // storage that can't do it says so as an error
        let write = || match self.write_new(CHECK, nonce()) {
            Err(e) if e.kind() == ErrorKind::Unsupported => Err(anyhow::Error::new(NoCreateOnly)),
            other => other.context("writing to the storage"),
        };
        // one left by a try that stopped halfway would look like a refusal
        self.op.delete(CHECK).context("reaching the storage")?;
        anyhow::ensure!(write()?, NoCreateOnly);
        let second = write();
        let deleted = self.op.delete(CHECK);
        anyhow::ensure!(!second?, NoCreateOnly);
        deleted.context("deleting from the storage")?;
        Ok(())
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
        self.latest("keys")
    }
    fn key_record(&self, seq: u64) -> Result<Option<crate::bucket_key::KeyRecord>> {
        self.get(&Self::key("keys", seq))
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
        self.op
            .delete(&format!("requests/{device}.json"))
            .context("removing a join request")?;
        self.touch();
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
        match self.op.read(CHANGED) {
            Ok(buf) => Ok(Some(String::from_utf8_lossy(&buf.to_vec()).into_owned())),
            // nothing written since devices started marking changes
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Some(String::new())),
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
        let skewed = anyhow::Error::new(
            opendal::Error::new(ErrorKind::PermissionDenied, "S3Error { code: \"RequestTimeTooSkewed\", message: \"The difference between the request time and the server's time is too large.\" }"),
        )
        .context("listing devices");
        assert!(clock_wrong(&skewed));
        assert!(!key_refused(&skewed));
        // a deleted key is still that
        let refused = anyhow::Error::new(opendal::Error::new(
            ErrorKind::PermissionDenied,
            "S3Error { code: \"AccessDenied\" }",
        ));
        assert!(key_refused(&refused));
        assert!(!clock_wrong(&refused));
    }

    /// A request that ran out of time is the storage out of reach, as the
    /// daemon and the CLI word it, even after the retries gave it up.
    #[test]
    fn a_request_out_of_time_is_the_storage_out_of_reach() {
        let gave_up = opendal::Error::new(ErrorKind::Unexpected, "io operation timeout reached").set_persistent();
        assert!(unreachable(&anyhow::Error::new(gave_up).context("listing devices")));
        let other = opendal::Error::new(ErrorKind::Unexpected, "something else").set_persistent();
        assert!(!unreachable(&anyhow::Error::new(other)));
    }

    #[test]
    fn refused_and_unreachable_by_kind() {
        let err = |e: opendal::Error| anyhow::Error::new(e).context("reading the anchor");
        let denied = err(opendal::Error::new(ErrorKind::PermissionDenied, "403"));
        assert!(key_refused(&denied) && !unreachable(&denied));
        // as R2 answers a key that was deleted
        let unauthorized =
            err(opendal::Error::new(ErrorKind::Unexpected, "").with_context("response", "Parts { status: 401, .. }"));
        assert!(key_refused(&unauthorized) && !unreachable(&unauthorized));
        assert!(!key_refused(&err(opendal::Error::new(
            ErrorKind::Unexpected,
            "status: 500"
        ))));
        let busy = err(opendal::Error::new(ErrorKind::RateLimited, "429"));
        assert!(unreachable(&busy) && !key_refused(&busy));
        let down = err(opendal::Error::new(ErrorKind::Unexpected, "503").set_temporary());
        assert!(unreachable(&down));
        assert!(!unreachable(&err(opendal::Error::new(ErrorKind::NotFound, "404"))));
    }
}
