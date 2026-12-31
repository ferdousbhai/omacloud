//! Live sync of one folder through a restic repository.
//!
//! A device keeps `base`: the head its folder matched after its last sync.
//! One cycle:
//!   1. Verify the coordinator's head (see [`crate::head`]).
//!   2. If the head moved past `base`, diff the two snapshot trees by tree id
//!      (equal subtrees are skipped) and apply the remote changes to disk.
//!      Paths changed on both sides keep both versions: the older one becomes
//!      `name.sync-conflict-<date>-<time>-<device>.ext`; a change beats a
//!      delete. Then `base` moves to the head.
//!   3. Local changes are the candidate paths (from the watcher, or a full
//!      rescan) whose size, mtime or link target differ from `base`. Files a
//!      pull wrote carry the snapshot's mtime, so they aren't echoed back.
//!   4. Push them with `splice_tree` onto `base`, sign the next head and append
//!      it. If another device appended first, go around again; blobs already
//!      uploaded are reused.
//!
//! Regular files, directories and symlinks are synced, empty directories
//! too.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    fs::{self, File},
    io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, anyhow, bail};
use ed25519_dalek::SigningKey;
use log::{debug, info, trace, warn};
use rustic_core::{
    CheckOptions, DataId, Id, LimitOption, PruneOptions, SnapshotOptions, TreeEdit, TreeId,
    jiff::{self, Timestamp, tz::TimeZone},
    repofile::{ConfigFile, Metadata, Node, NodeType, SnapshotFile},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    base_cache::{BaseTreeCache, CachedNode, walk_cached_dir},
    devices::{Action, DeviceChain, JoinRequest, public_hex, random_secret},
    epoch::{EpochChain, EpochError, EpochRecord, EpochSecret, Grant},
    git_bundles::Step,
    head::{Coordinator, Head, HeadTracker, write_atomic, write_private},
    ignore::{Ignores, TEMP_PREFIX},
    merged::{self, Concern, Group, Item, PREFIX as MERGED},
    repo::{Repo, RepoSpec, copy_snapshots, hex, snapshot_hex},
    settings::{self, MACHINES, Manifest, PREFIX as SETTINGS},
};

/// Go's `os.ModeDir`, as restic stores directory modes.
const GO_MODE_DIR: u32 = 0x8000_0000;
/// Per-sync bound on push/retry rounds (head CAS races or files changing
/// during upload). Exhausting it returns [`SyncIncomplete`] with remaining
/// local changes still queued in `pending`.
const MAX_ROUNDS: usize = 8;
/// A file modified this recently may still be rewritten within the same
/// timestamp tick, invisibly to a size and mtime check: see [`racy_window`].
const RACY_WINDOW: Duration = Duration::from_secs(2);
/// The same where mtimes keep fractions of a second: Linux stamps them from
/// a clock that moves on every 1 to 10 ms.
const RACY_WINDOW_FINE: Duration = Duration::from_millis(20);
/// Where a file goes in a pull's queue: small before big, then by folder,
/// then newest first.
type PullOrder = (bool, u8, std::cmp::Reverse<Option<Timestamp>>);

/// A write into an app that failed again is tried after this, twice as
/// long each time it fails again, up to [`MAX_RETRY`] (seconds).
const RETRY: u64 = 30;
const MAX_RETRY: u64 = 3600;

/// How often [`Engine::look_at_apps`] looks at most.
const APPS_LOOK: Duration = Duration::from_secs(60);

/// Where each computer's record of settled conflicts lives under
/// [`MERGED`], one file per computer.
const CONFLICTS: &str = "conflicts";

/// One edit made on two computers that a merge settled.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Settled {
    /// When, in seconds since the epoch.
    at: u64,
    /// The document, like `chromium/Default/bookmarks.json`.
    doc: String,
    text: String,
}

/// What came of writing a merged document into its app.
enum Applied {
    /// Nothing to write, or not now.
    Nothing,
    Done,
    /// Written but for a part the app can't take yet, and why.
    Held(String),
}

/// Whether a merged document holds changes for its app here: pending, and
/// not just what was written last time with the app as it was then.
fn waits(s: &SettingsSetup, g: &dyn Group, doc: &str, mirror: &Value, applied: Option<&Value>) -> bool {
    if !g.pending(doc, mirror, applied) {
        return false;
    }
    let tried = merged::read(&s.merged.join("tried").join(g.name()).join(doc))
        .ok()
        .flatten();
    tried.is_none_or(|t| t.get("mirror") != Some(mirror) || t.get("applied") != Some(applied.unwrap_or(&Value::Null)))
}

/// Every computer's settled conflicts of the last week, oldest first.
fn settled(dir: &Path) -> Vec<Settled> {
    let now = unix_now();
    let mut out: Vec<Settled> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| merged::read(&e.path()).ok().flatten())
        .filter_map(|v| serde_json::from_value::<Vec<Settled>>(v).ok())
        .flatten()
        .filter(|c| now.saturating_sub(c.at) < 7 * 86_400)
        .collect();
    out.sort_by_key(|c| c.at);
    out
}

/// Settings backups kept: the newest this many, one per second in which a
/// pull replaced or deleted settings.
const KEEP_BACKUPS: usize = 100;

/// How recently a device must have synced to stay the elected tidier.
/// Shorter than [`crate::VERSIONS_KEPT`] (30 days) so a powered-off computer
/// stops blocking active ones from tidying.
const TIDIER_ACTIVE: Duration = Duration::from_secs(48 * 3600);

/// If un-thinned or expired non-standing snapshots older than this remain,
/// another active member steps in even when the lowest-key member synced
/// recently (e.g., woke briefly without finishing tidy, or runs an older binary).
const TIDIER_OVERDUE: Duration = Duration::from_secs(72 * 3600);

/// Orphan snapshots (no head names them, e.g. from a crashed push) older than
/// this are dropped on tidy/compact; younger ones stay in case a push is in flight.
const ORPHAN_SNAPSHOT_GRACE: Duration = Duration::from_secs(24 * 3600);

/// Heads younger than this are not deleted while any valid member still stands
/// below them, matching `ORPHAN_SNAPSHOT_GRACE` and `keep_pack`.
const HEAD_FORGET_GRACE: Duration = Duration::from_secs(24 * 3600);

/// Orphaned heads (snapshot already gone, safe to drop) threshold at which
/// any member cleans them from coordination even when it isn't the elected tidier.
const OVERDUE_ORPHAN_HEADS: usize = 500;

/// Maximum heads deleted per `forget_heads` batch so cleaning a large legacy
/// backlog persists local history progress incrementally if interrupted.
const FORGET_HEADS_CHUNK: usize = 500;

/// Files larger than this come after all the smaller ones in a pull.
const BIG_FILE: u64 = 1 << 20;
/// Concurrent fetches during a pull; they wait on the network, not the CPU.
const PULL_THREADS: usize = 32;
/// Of those, how many may fetch a file over [`BIG_FILE`]: each holds several
/// of its blobs in memory, and 32 of them held well over a gigabyte.
const BIG_PULLS: usize = 4;

/// What a device needs to sync one folder.
#[derive(Debug, Clone)]
pub struct Setup {
    /// This device's name, recorded in snapshots and conflict copies.
    pub device: String,
    /// The folder to keep in sync.
    pub folder: PathBuf,
    /// The account's first repository; later epochs live beside it.
    pub repo: RepoSpec,
    /// This device's signing key.
    pub signing: SigningKey,
    /// The account root public key (hex) this device pins.
    pub root: String,
    /// Where to keep sync state between runs; `None` keeps it in memory.
    pub state_path: Option<PathBuf>,
    /// Settings sync on this device, if on.
    pub settings: Option<SettingsSetup>,
    /// Sync chosen folders of home (`folder` is then home), as iCloud syncs
    /// Desktop and Documents; `None` syncs all of `folder`.
    pub folders: Option<Folders>,
    /// Where each computer's choices of what syncs are kept locally (see
    /// [`Engine::record_choices`]); `None` doesn't publish them.
    pub choices: Option<PathBuf>,
}

/// Which top-level folders of home sync. The account's list is every folder
/// in its history plus the ones added here; a device can skip some.
#[derive(Debug, Clone, Default)]
pub struct Folders {
    /// Folders this device adds to the account, like `Documents`.
    pub add: BTreeSet<String>,
    /// Folders this device doesn't sync.
    pub skip: BTreeSet<String>,
    /// What a folder is called here, where that differs from its name in
    /// the account: the account says `Documents`, a German machine keeps it
    /// in `Dokumente` (from its XDG user dirs).
    pub local_names: BTreeMap<String, String>,
    /// Subfolders this device leaves out, by their path in the account
    /// (`Documents/Notes`).
    pub exclude: BTreeSet<String>,
    /// Folders holding a [`HELD_MARKER`] (`.nosync`) that this device
    /// explicitly chose to sync anyway (`Documents/Notes`, `iCloud Drive`),
    /// by path in the account. Per computer: other computers with `.nosync`
    /// still leave them out unless they opt in too.
    pub include_held: BTreeSet<String>,
}

/// Settings sync for a device (see [`crate::settings`]).
#[derive(Debug, Clone)]
pub struct SettingsSetup {
    /// The home directory the manifest's paths are relative to.
    pub home: PathBuf,
    pub manifest: Manifest,
    /// Where earlier versions of settings go before a pull replaces them,
    /// and where held remote versions wait for `resolve`.
    pub backups: PathBuf,
    /// Where each device's package list lives locally (see
    /// [`Engine::update_package_list`]).
    pub packages: PathBuf,
    /// Where each device's sealed secrets bundle lives locally (see
    /// [`crate::secrets`]).
    pub secrets: PathBuf,
    /// Where merged documents live locally (see [`crate::merged`]): the
    /// synced copies in `synced`, what the apps held in `applied`.
    pub merged: PathBuf,
    /// Apps whose settings sync as merged documents: Chromium, Wi-Fi.
    pub groups: Vec<Arc<dyn Group>>,
    /// Omarchy's own copies of what it puts in `~/.config`
    /// (`$OMARCHY_PATH/config`): where a setting started on every computer,
    /// before any of them synced it.
    pub defaults: Option<PathBuf>,
}

/// Where package lists live in the synced tree, one file per device.
pub const PACKAGES: &str = ".omacloud/packages";

/// How [`State::away`] names a group of settings left out: no folder of the
/// account starts with a dot.
const GROUP_LEFT_OUT: &str = ".settings group ";

/// Where sealed secrets bundles live in the synced tree, one per device.
pub const SECRETS: &str = ".omacloud/secrets";

/// Where each computer says what syncs on it, one `<device key>.json` each.
pub const CHOICES: &str = ".omacloud/choices";

/// Settings sync on this device, as `omacloud status --scope settings` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsStatus {
    pub on: bool,
    /// Why it stands down, if it does.
    pub dormant: Option<String>,
    /// Settings changed on both sides that didn't merge, waiting for
    /// `resolve`: path relative to home.
    pub held: Vec<PathBuf>,
    /// This computer's own settings files, kept under its name and never
    /// applied on another: path relative to home.
    pub own: Vec<PathBuf>,
    /// Each group of settings and how it stands here.
    pub groups: Vec<Item>,
}

/// The outcome of [`Engine::rotate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rotated {
    pub epoch: u64,
    /// Snapshots copied into the new repository.
    pub snapshots: usize,
    /// Files of the old repository that couldn't be deleted; deleting them
    /// is retried about daily.
    pub left: usize,
}

/// Why this device may not sync.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Membership {
    #[error("this device is not approved yet: approve it from another device")]
    NotApproved,
    #[error("this device was removed from the account")]
    Revoked,
}

/// The head the folder matched after the last sync.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Base {
    pub seq: u64,
    pub snapshot: String,
    pub tree: String,
}

/// An epoch repository initialized (or about to be initialized) by an
/// in-progress [`Engine::rotate`], persisted so retries resume into the same
/// repository instead of wedging future rotations.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PendingEpoch {
    pub epoch: u64,
    pub password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<rustic_core::repofile::MasterKey>,
}

/// What a device persists between runs.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct State {
    pub base: Option<Base>,
    pub heads: HeadTracker,
    /// The verified device chain, pinned to the account root.
    pub devices: DeviceChain,
    /// The verified epoch records (repository keys and rotations).
    #[serde(default)]
    pub epochs: EpochChain,
    /// This device's key for the epoch it syncs in.
    #[serde(default)]
    pub secret: Option<(u64, EpochSecret)>,
    /// The repository's config as last read, under [`RepoSpec::mark`] for
    /// where and with what key: a sync opens with it instead of listing and
    /// reading the config file again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_config: Option<(String, ConfigFile)>,
    /// The top-level account folders in `base.tree` (`(tree_hex, names)`),
    /// cached so `load_folders` doesn't open the repository and index just to
    /// list them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_folders: Option<(String, BTreeSet<String>)>,
    /// Settings changed on both sides that didn't merge: tree path to the
    /// parked remote version. Held back from pushing until resolved.
    #[serde(default)]
    pub held: BTreeMap<PathBuf, PathBuf>,
    /// Paths whose size and mtime can't be trusted to show a change: file
    /// timestamps are coarse, so another write within the same tick can
    /// leave both unchanged (git's "racy" index entries). These are compared
    /// by content until their mtime is safely in the past.
    #[serde(default)]
    pub racy: BTreeSet<PathBuf>,
    /// Old repository epochs not fully deleted after a rotation: some of
    /// their files couldn't be deleted. Deletion is retried about daily.
    #[serde(default)]
    pub leftover: BTreeSet<u64>,
    /// When deleting leftovers was last tried, in seconds since the epoch.
    #[serde(default)]
    pub cleaned_at: u64,
    /// When this device last finished a sync with nothing left to push, in
    /// seconds since the epoch.
    #[serde(default)]
    pub synced_at: u64,
    /// The head this device last told the coordinator it synced.
    #[serde(default)]
    pub told_synced: u64,
    /// Where the coordinator's logs ended at the last sync (see
    /// [`Coordinator::look_ahead`]): a log only grows at its end, so the
    /// next sync looks on from there instead of listing it whole.
    #[serde(default)]
    pub logs: BTreeMap<String, u64>,
    /// What `base` has that was left out here as of the last sync: folders,
    /// subfolders and settings. One that comes back was out of step with
    /// `base` while it was away.
    #[serde(default)]
    pub away: BTreeSet<String>,
    /// Folders removed from the cloud: they stay on disk, and out of sync,
    /// until one comes back to the account.
    #[serde(default)]
    pub dropped: BTreeSet<String>,
    /// An epoch rotation whose head may have landed before its epoch record did:
    /// kept until `append_epoch` completes so a partial failure never loses the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_rotation: Option<EpochRecord>,
    /// An epoch repository initialized by an in-progress `rotate()` before its
    /// head and `EpochRecord` landed, so retries resume instead of wedging `init`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_epoch: Option<PendingEpoch>,
    /// Timestamps (Unix seconds) of recent (<24h) heads whose snapshots were
    /// dropped early by `compact`, so repeated `compact` calls still observe
    /// [`HEAD_FORGET_GRACE`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub kept_head_times: BTreeMap<u64, i64>,
}

/// What a bucket key change means for this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyChange {
    /// Nothing past what it has seen.
    None,
    /// It joined after change `.0`, with a key at least as new.
    CaughtUp(u64),
    /// Change `.0`: switch to this key.
    Switch(u64, crate::bucket_key::Credentials),
}

/// A file pushed more than this many times in [`NOISY_WINDOW`] is noisy: no
/// one edits a file that often, so something keeps rewriting it (a log, a
/// cache, an app's state).
pub const NOISY_PUSHES: usize = 10;
pub const NOISY_WINDOW: Duration = Duration::from_secs(3600);
/// A noisy file goes up at most this often; the rest of what changed goes
/// up as it always does.
pub const NOISY_EVERY: Duration = Duration::from_secs(1800);
/// Quiet this long, a noisy file is an ordinary one again.
pub const NOISY_CALM: Duration = Duration::from_secs(3600);

/// A file found noisy here, as `Engine::noisy` tells it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Noisy {
    /// As the account names it (`Documents/x`, `.settings/...`).
    pub path: PathBuf,
    /// Where it is on this computer.
    pub on_disk: Option<PathBuf>,
    /// Since when, in seconds since the epoch.
    pub since: u64,
    /// Pushes of it in the hour before it was found.
    pub pushes: usize,
}

struct NoisyState {
    since: u64,
    pushes: usize,
    last_push: Instant,
    last_change: Instant,
    /// changed, and held until its turn
    waiting: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Paths pushed (puts and deletes).
    pub pushed: usize,
    /// Remote changes applied or merged.
    pub pulled: usize,
    /// Paths changed on both sides; each left a conflict copy.
    pub conflicts: usize,
    /// Pushes lost to another device and retried.
    pub retries: usize,
}

impl std::ops::AddAssign for Stats {
    fn add_assign(&mut self, o: Self) {
        self.pushed += o.pushed;
        self.pulled += o.pulled;
        self.conflicts += o.conflicts;
        self.retries += o.retries;
    }
}

/// Live transfer progress during a sync pass, for UI and bar status.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SyncProgress {
    /// Current phase: `"scanning"`, `"pushing"`, or `"pulling"`.
    pub phase: String,
    /// Relative path of the file currently being transferred, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed_bps: Option<u64>,
}

/// Callback invoked as sync progresses through scanning, pulling, and pushing.
pub type ProgressCallback = Arc<dyn Fn(&SyncProgress) + Send + Sync>;

/// Files another device's push put on this one, see [`Engine::take_arrived`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Arrived {
    /// The device that pushed the last of them.
    pub from: String,
    /// Each file's path in the synced folder, as written here.
    pub files: Vec<PathBuf>,
}

/// One version of a path, see [`Engine::versions`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub seq: u64,
    pub time: Timestamp,
    pub device: String,
    /// `None` where the version is a deletion.
    pub size: Option<u64>,
}

/// A file deleted and not made again since, see [`Engine::deleted`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deleted {
    pub path: PathBuf,
    /// The head that deleted it.
    pub seq: u64,
    pub time: Timestamp,
    pub device: String,
    /// The last head that had it, the version to restore.
    pub last: u64,
    pub size: u64,
}

/// A local change found against `base`.
#[derive(Debug)]
enum Local {
    Put { node: Box<Node>, source: Option<PathBuf> },
    Delete,
}

/// A racy or rejoining file whose size and mtime matched `base-tree.bin`,
/// requiring content-blob verification against `repo`.
struct UnsureFile {
    path: PathBuf,
    full: PathBuf,
    node: Box<Node>,
    mtime: SystemTime,
}

/// A warm opened repository held briefly across retries and burst pushes.
struct OpenedRepo {
    epoch: u64,
    seq: Option<u64>,
    repo: Repo,
    last_used: Instant,
}

/// Read-only view shared across parallel top-level folder rescan threads.
struct RescanCtx<'a> {
    folder: &'a Path,
    folders: Option<&'a Folders>,
    held: &'a BTreeSet<String>,
    ignores: &'a Ignores,
    racy: &'a BTreeSet<PathBuf>,
    held_settings: &'a BTreeMap<PathBuf, PathBuf>,
    rejoining: &'a BTreeSet<String>,
}

impl RescanCtx<'_> {
    fn on_disk(&self, path: &Path) -> PathBuf {
        let mut parts = path.components();
        let local = self.folders.and_then(|f| {
            let first = parts.next()?.as_os_str().to_str()?;
            f.local_names.get(first)
        });
        match local {
            Some(name) => self.folder.join(name).join(parts.as_path()),
            None => self.folder.join(path),
        }
    }

    fn excluded_user_path(&self, path: &Path, is_dir: bool) -> bool {
        self.folders
            .is_some_and(|f| f.exclude.iter().any(|x| path.starts_with(x)))
            || self.held.iter().any(|x| path.starts_with(x))
            || self.ignores.is_ignored(path, is_dir)
    }

    fn queue_base_node(&self, path: &Path, node: &CachedNode, out: &mut BTreeSet<PathBuf>) {
        if self.excluded_user_path(path, node.is_dir()) {
            return;
        }
        if let Some(sub) = node.children() {
            if walk_cached_dir(sub, path, &|p, d| self.excluded_user_path(p, d), out) {
                _ = out.insert(path.to_path_buf());
            }
        } else {
            _ = out.insert(path.to_path_buf());
        }
    }

    fn rescan_dir(
        &self,
        disk_dir: &Path,
        rel: &mut PathBuf,
        base_nodes: Option<&BTreeMap<String, CachedNode>>,
        out: &mut BTreeSet<PathBuf>,
    ) -> Result<()> {
        let mut disk_children = 0usize;
        let mut matched_in_base = 0usize;
        let has_exclude = self.folders.is_some_and(|f| !f.exclude.is_empty());
        let has_held = !self.held.is_empty();
        let at_root = rel.as_os_str().is_empty();
        for e in fs::read_dir(disk_dir)? {
            let e = e?;
            let file_name = e.file_name();
            let ft = e.file_type()?;
            let is_dir = ft.is_dir();
            if at_root && file_name == OsStr::new(".omacloud") {
                continue;
            }
            rel.push(&file_name);
            let ignored = (has_exclude
                && self
                    .folders
                    .is_some_and(|f| f.exclude.iter().any(|x| rel.starts_with(x))))
                || (has_held && self.held.iter().any(|x| rel.starts_with(x)))
                || self.ignores.is_entry_ignored(rel, &file_name, is_dir);
            if ignored {
                rel.pop();
                continue;
            }
            disk_children += 1;
            let (base_node, exact_utf8) = match (base_nodes, file_name.to_str()) {
                (Some(bn), Some(s)) => (bn.get(s), true),
                (Some(bn), None) => (bn.get(&*file_name.to_string_lossy()), false),
                (None, _) => (None, true),
            };
            if base_node.is_some() && exact_utf8 {
                matched_in_base += 1;
            }
            if is_dir {
                let child_base = match base_node {
                    Some(b) if b.is_dir() => b.children(),
                    Some(_) => {
                        _ = out.insert(rel.clone());
                        None
                    }
                    None => None,
                };
                self.rescan_dir(&disk_dir.join(&file_name), rel, child_base, out)?;
            } else if ft.is_file() {
                let unchanged = if let Some(b) = base_node
                    && b.is_file()
                    && exact_utf8
                    && !self.racy.contains(rel.as_path())
                    && !self.held_settings.contains_key(rel.as_path())
                    && (self.rejoining.is_empty() || !self.rejoining.iter().any(|n| rel.starts_with(n)))
                {
                    e.metadata().ok().is_some_and(|m| {
                        m.is_file()
                            && b.size == m.len()
                            && m.modified().ok().and_then(|t| Timestamp::try_from(t).ok()) == b.mtime
                            && b.mode.is_none_or(|bm| (bm & 0o777) == (m.mode() & 0o777))
                    })
                } else {
                    false
                };
                if !unchanged {
                    _ = out.insert(rel.clone());
                }
            } else if ft.is_symlink() {
                let unchanged = if let Some(b) = base_node
                    && let Some(base_target) = b.symlink_target()
                    && exact_utf8
                    && !self.held_settings.contains_key(rel.as_path())
                    && (self.rejoining.is_empty() || !self.rejoining.iter().any(|n| rel.starts_with(n)))
                {
                    fs::read_link(disk_dir.join(&file_name))
                        .ok()
                        .is_some_and(|t| t.as_path() == base_target)
                } else {
                    false
                };
                if !unchanged {
                    _ = out.insert(rel.clone());
                }
            } else {
                _ = out.insert(rel.clone());
            }
            rel.pop();
        }
        if disk_children == 0 && !rel.as_os_str().is_empty() {
            let base_empty = base_nodes.is_some_and(BTreeMap::is_empty);
            if !base_empty {
                _ = out.insert(rel.clone());
            }
        }
        if let Some(bn) = base_nodes
            && matched_in_base < bn.len()
        {
            for (name, bnode) in bn {
                if rel.as_os_str().is_empty() && name == ".omacloud" {
                    continue;
                }
                if fs::symlink_metadata(disk_dir.join(name)).is_err() {
                    rel.push(name);
                    self.queue_base_node(rel, bnode, out);
                    rel.pop();
                }
            }
        }
        Ok(())
    }
}

/// Asked to take out of the cloud a folder that isn't there.
#[derive(Debug, thiserror::Error)]
#[error("the cloud has no folder {0}")]
pub struct NoCloudFolder(pub String);

/// A sync ran out of rounds with local changes still waiting to be pushed
/// (other computers kept winning the head, or local files kept changing
/// during upload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "couldn't finish pushing local changes after {MAX_ROUNDS} rounds \
     (other computers or local files kept changing); try again"
)]
pub struct SyncIncomplete {
    pub stats: Stats,
}

pub struct Engine {
    device: String,
    folder: PathBuf,
    repo: RepoSpec,
    signing: SigningKey,
    coord: Arc<dyn Coordinator>,
    state: State,
    state_path: Option<PathBuf>,
    /// Last observed `(mtime, len, ino)` of `state_path`, so taking the lock
    /// beside it reloads state written by another process even when the lock
    /// wasn't contended.
    state_stamp: Option<(SystemTime, u64, u64)>,
    /// The lock beside the state is held, by [`Self::alone`]: a sync inside
    /// doesn't take it again.
    holding: bool,
    pending: BTreeSet<PathBuf>,
    rescan: bool,
    /// How much more the storage takes, when it has a size (storage at
    /// Omacloud): what changed here waits while it wouldn't fit, and others'
    /// changes still come in. `None`: no limit.
    room: Option<u64>,
    /// The room as the storage last said, before what went up since.
    room_said: Option<u64>,
    /// The last sync held back what changed here for want of room.
    short: bool,
    /// When each path went up, within the last [`NOISY_WINDOW`].
    pushed: HashMap<PathBuf, std::collections::VecDeque<Instant>>,
    /// Files that change all the time, each held to a push every
    /// [`NOISY_EVERY`]; and those newly found so, to tell about once.
    noisy: BTreeMap<PathBuf, NoisyState>,
    newly_noisy: Vec<PathBuf>,
    /// [`NOISY_EVERY`] and [`NOISY_CALM`], shorter in tests
    noisy_every: Duration,
    noisy_calm: Duration,
    /// The heads still kept as verified here, oldest first, up to the
    /// latest this computer knows; empty until read. What's shown of it is
    /// what [`Self::vouched_for`] lets through. Heads are written once
    /// and never change, so the ones a sync fetched or pushed are added
    /// here and never fetched again: read whole, a long history cost a
    /// request per head each time `versions` ran or the daemon tidied. Kept
    /// beside the state, so a restart needs it no more than a sync does.
    history: Vec<Head>,
    /// `(known.seq, known.sig, devices.len())` that `self.history` was last
    /// verified against in memory, so repeated history queries don't re-verify
    /// every Ed25519 signature when nothing moved.
    history_verified: Option<(u64, String, u64)>,
    ignore_rules: Vec<String>,
    ignores: Ignores,
    /// Stamp of `.omacloudignore` when `ignores` was last built (`None` means not yet loaded with stamp).
    ignores_stamp: Option<Option<(SystemTime, u64, u64)>>,
    /// Conflict copy names claimed during the current pull.
    reserved: BTreeSet<PathBuf>,
    settings: Option<SettingsSetup>,
    /// Why settings sync stands down right now, if it does.
    dormant: Option<String>,
    /// Sync the apps' merged documents now (at start, or an app now
    /// allows writing what waits).
    merged_dirty: bool,
    /// An app wrote a file that may change its documents, and when the last
    /// look for that was: see [`Engine::look_at_apps`].
    apps_touched: BTreeSet<String>,
    apps_looked: Option<Instant>,
    /// Merged documents with a part held back at the last write.
    held_docs: BTreeMap<PathBuf, Value>,
    /// The groups due a look this sync, as they were before it looked.
    due_now: BTreeSet<String>,
    /// Files pulls wrote here since [`Engine::take_arrived`] was last asked.
    arrived: Arrived,
    folders: Option<Folders>,
    /// See [`Setup::choices`].
    choices: Option<PathBuf>,
    /// The folders syncing here, when syncing chosen folders of home:
    /// the account's, less the skipped ones.
    synced: BTreeSet<String>,
    /// Folders another program keeps in sync here, so they stay on this
    /// computer: see [`HELD_MARKER`].
    held: BTreeSet<String>,
    /// Warm repository handle kept briefly across retry rounds and burst pushes.
    opened: Option<OpenedRepo>,
    /// Disposable in-memory / `base-tree.bin` stat-cache keyed by `base.tree`.
    base_cache: Option<Arc<BaseTreeCache>>,
    /// Number of cold `open_repo()` calls on this `Engine` instance (for tests).
    repo_opens: usize,
    /// Optional progress callback notified during scanning, pulling, and pushing.
    progress: Option<ProgressCallback>,
}

/// A file that keeps its folder on this computer, left out as a subfolder
/// left out with `omacloud choose <subfolder> off` is: what another sync keeps
/// (iCloud's Notes and Reminders, `~/iCloud Drive`) puts it in its folder
/// while it does, and Omacloud takes the folder in, losing nothing, once it
/// is gone. Only a folder of home or one directly in it is looked at.
pub const HELD_MARKER: &str = ".nosync";

/// One row for AI agents: the files of Codex and pi that sync without their
/// machine-only parts are agents' settings too, so they get no row of their
/// own. In sync, nothing is said of them; trouble shows on the AI agents row.
fn fold_agents(items: &mut Vec<Item>) {
    let own = |i: &Item| i.group == "agents" && !i.scope.is_empty();
    let Some(at) = items.iter().position(own) else {
        return;
    };
    let Some(row) = items.iter().position(|i| i.group == "agents" && i.scope.is_empty()) else {
        return;
    };
    let part = items.remove(at);
    let row = &mut items[if at < row { row - 1 } else { row }];
    row.not_synced.extend(part.not_synced);
    // only links, left as they are: nothing more to say
    if part.state == "unavailable" {
        return;
    }
    // only what needs saying: waiting, a write that failed, edits settled
    let (_, news) = part.detail.split_once("; ").unwrap_or_default();
    let said = match (part.state.as_str(), news) {
        ("waiting", _) => "waiting to apply",
        (_, "") => return,
        (_, news) => news,
    };
    row.detail.push_str(&format!("; {}: {said}", part.title));
    if row.state == "synced" {
        row.state = part.state;
    }
}

impl Engine {
    /// Set up a device. State is loaded from `setup.state_path` when it
    /// exists and saved there after every sync.
    ///
    /// # Errors
    ///
    /// If the state file exists but can't be read, or was made for a
    /// different account root.
    pub fn new(setup: Setup, coord: Arc<dyn Coordinator>) -> Result<Self> {
        let Setup {
            device,
            folder,
            repo,
            signing,
            root,
            state_path,
            settings,
            folders,
            choices,
        } = setup;
        let root = root.as_str();
        let state: State = match state_path.as_deref().map(fs::read) {
            Some(Ok(bytes)) => serde_json::from_slice(&bytes).context("reading sync state")?,
            Some(Err(e)) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => State {
                devices: DeviceChain::new(root),
                ..State::default()
            },
        };
        let state_stamp = state_path.as_deref().and_then(file_stamp);
        anyhow::ensure!(state.devices.root == root, "sync state belongs to another account root");
        Ok(Self {
            device,
            folder,
            repo,
            signing,
            coord,
            state,
            state_path,
            state_stamp,
            holding: false,
            pending: BTreeSet::new(),
            rescan: true,
            room: None,
            room_said: None,
            short: false,
            history: Vec::new(),
            history_verified: None,
            pushed: HashMap::new(),
            noisy: BTreeMap::new(),
            newly_noisy: Vec::new(),
            noisy_every: NOISY_EVERY,
            noisy_calm: NOISY_CALM,
            ignore_rules: Vec::new(),
            ignores: Ignores::defaults(),
            ignores_stamp: None,
            reserved: BTreeSet::new(),
            settings,
            dormant: None,
            merged_dirty: true,
            apps_touched: BTreeSet::new(),
            apps_looked: None,
            held_docs: BTreeMap::new(),
            due_now: BTreeSet::new(),
            arrived: Arrived::default(),
            held: BTreeSet::new(),
            synced: folders
                .as_ref()
                .map(|f| f.add.difference(&f.skip).cloned().collect())
                .unwrap_or_default(),
            folders,
            choices,
            opened: None,
            base_cache: None,
            repo_opens: 0,
            progress: None,
        })
    }

    /// Install or clear a progress callback notified during sync phases.
    pub fn set_progress(&mut self, cb: Option<ProgressCallback>) {
        self.progress = cb;
    }

    /// Unix timestamp of the last completed sync (0 if never synced).
    #[must_use]
    pub fn synced_at(&self) -> u64 {
        self.state.synced_at
    }

    fn emit_progress(&self, p: &SyncProgress) {
        if let Some(cb) = &self.progress {
            cb(p);
        }
    }

    /// Publish a new bucket key for an account in a bucket, sealed to every
    /// member and the root; returns its number. The old key must still work:
    /// the record is stored with it.
    ///
    /// # Errors
    ///
    /// If this device isn't a member, or another change landed at the same
    /// time.
    pub fn change_bucket_key(&mut self, creds: &crate::bucket_key::Credentials) -> Result<u64> {
        self.refresh_devices()?;
        let seq = self.coord.latest_key_record()?.map_or(0, |r| r.seq) + 1;
        let record = crate::bucket_key::KeyRecord::new(&self.signing, seq, &self.state.devices, creds)?;
        anyhow::ensure!(
            self.coord.append_key_record(&record)?,
            "another computer changed the bucket key at the same time; look again"
        );
        self.ack_bucket_key(seq)?;
        Ok(seq)
    }

    /// `creds` signed here and sealed to the members and the root as this
    /// computer last knew them, for the site that runs the storage to keep:
    /// it asks the storage nothing, so it works with a key that's refused.
    ///
    /// # Errors
    ///
    /// If this device isn't a member.
    pub fn seal_bucket_key(&self, creds: &crate::bucket_key::Credentials) -> Result<crate::bucket_key::KeyRecord> {
        crate::bucket_key::KeyRecord::new(&self.signing, 0, &self.state.devices, creds)
    }

    /// The key in a record [`Self::seal_bucket_key`] made on a member, also
    /// without asking the storage.
    ///
    /// # Errors
    ///
    /// If it doesn't verify against the members this computer knows, or
    /// wasn't sealed to it.
    pub fn open_bucket_key(&self, record: &crate::bucket_key::KeyRecord) -> Result<crate::bucket_key::Credentials> {
        record.verify_current(&self.state.devices)?;
        record.open(&self.signing)
    }

    /// What the account's latest bucket key change, past `seen`, means here.
    ///
    /// # Errors
    ///
    /// If its record doesn't verify, or wasn't sealed to this device although
    /// it was a member then (it was removed before the change).
    pub fn key_change_since(&mut self, seen: u64) -> Result<KeyChange> {
        let Some(record) = self.coord.latest_key_record()?.filter(|r| r.seq > seen) else {
            return Ok(KeyChange::None);
        };
        self.refresh_devices()?;
        // Verify every key record from 1.max(seen) through record.seq so a revoked
        // device cannot slip two consecutive backdated records past a 1-step check.
        let mut prev_devices = 0u64;
        for seq in seen.max(1)..=record.seq {
            let rec = if seq == record.seq {
                record.clone()
            } else {
                self.coord
                    .key_record(seq)?
                    .ok_or_else(|| anyhow!("bucket key record {seq} is missing"))?
            };
            anyhow::ensure!(
                rec.seq == seq,
                "bucket key record {} is stored at position {seq}",
                rec.seq
            );
            rec.verify(&self.state.devices)?;
            anyhow::ensure!(
                rec.devices >= prev_devices,
                "bucket key record {} names an older device list than the one before it",
                rec.seq
            );
            prev_devices = rec.devices;
        }
        // A signer that is already revoked cannot backdate seq 1 before a head we've verified.
        if !self.state.devices.is_valid_at(&record.signer, self.state.devices.len())
            && self
                .state
                .heads
                .known
                .as_ref()
                .is_some_and(|h| record.devices < h.devices)
        {
            bail!(
                "bucket key record {} names an older device list than the account's history",
                record.seq
            );
        }
        let me = self.device_key();
        let then = self.state.devices.members_at(record.devices);
        if !record.keys.contains_key(&me) && !then.valid.contains_key(&me) && !then.revoked.contains_key(&me) {
            return Ok(KeyChange::CaughtUp(record.seq));
        }
        // Never switch credentials on a record signed by an already-revoked device.
        record.verify_current(&self.state.devices)?;
        Ok(KeyChange::Switch(record.seq, record.open(&self.signing)?))
    }

    /// Say this device switched to key change `seq`.
    ///
    /// # Errors
    ///
    /// If the acknowledgment can't be stored.
    pub fn ack_bucket_key(&self, seq: u64) -> Result<()> {
        self.coord.ack_key(seq, &self.device_key())
    }

    /// The latest key change, and which members switched to it.
    ///
    /// # Errors
    ///
    /// On coordinator errors.
    pub fn bucket_key_status(&self) -> Result<Option<(u64, Vec<String>)>> {
        let Some(record) = self.coord.latest_key_record()? else {
            return Ok(None);
        };
        Ok(Some((record.seq, self.coord.key_acks(record.seq)?)))
    }

    /// Change which folders sync here (after `omacloud choose` edited the
    /// config); takes effect on the next sync.
    pub fn set_folders(
        &mut self,
        add: BTreeSet<String>,
        skip: BTreeSet<String>,
        exclude: BTreeSet<String>,
        include_held: BTreeSet<String>,
    ) {
        if let Some(f) = self.folders.as_mut() {
            f.add = add;
            f.skip = skip;
            f.exclude = exclude;
            f.include_held = include_held;
            // dropped folders go now; new ones come with the next refresh
            self.synced.retain(|n| !f.skip.contains(n));
            self.held = self.find_held();
        }
    }

    /// The folders of home syncing on this device, when syncing chosen
    /// folders; a watcher watches each.
    #[must_use]
    pub fn synced_folders(&self) -> Vec<PathBuf> {
        self.synced.iter().map(|n| self.on_disk(Path::new(n))).collect()
    }

    /// The folders syncing here: account name, and where it is here.
    /// Top-level folders held out by another sync ([`HELD_MARKER`]) are left out.
    #[must_use]
    pub fn folder_list(&self) -> Vec<(String, PathBuf)> {
        self.synced
            .iter()
            .filter(|n| !self.held.contains(*n))
            .map(|n| (n.clone(), self.on_disk(Path::new(n))))
            .collect()
    }

    /// Folders currently held out by another sync ([`HELD_MARKER`]) on this
    /// computer, by path in the account.
    #[must_use]
    pub fn held_folders(&self) -> &BTreeSet<String> {
        &self.held
    }

    /// Whether `load_folders` can answer from cached state without opening the
    /// repository.
    #[must_use]
    pub fn has_cached_folders(&self) -> bool {
        self.folders.is_none()
            || self.state.base.as_ref().is_none_or(|base| {
                self.state
                    .account_folders
                    .as_ref()
                    .is_some_and(|(tree, _)| *tree == base.tree)
            })
    }

    /// Read the account's folders from the last synced version, without
    /// syncing; [`Engine::synced_folders`] then lists them all.
    ///
    /// # Errors
    ///
    /// If the repository can't be opened.
    pub fn load_folders(&mut self) -> Result<()> {
        if self.folders.is_none() {
            return Ok(());
        }
        if let Some(base_tree_hex) = self.state.base.as_ref().map(|b| b.tree.clone()) {
            if let Some((tree, folders)) = &self.state.account_folders
                && *tree == base_tree_hex
            {
                let folders = folders.clone();
                self.apply_synced(&folders);
            } else if let Some(cache) = self.load_cached_base_tree(&base_tree_hex) {
                let folders = cache.account_folders();
                self.state.account_folders = Some((base_tree_hex, folders.clone()));
                self.apply_synced(&folders);
            } else {
                let repo = self.open_repo()?;
                let base_id = self.base_tree()?;
                let trees = Trees::new(&repo);
                let folders = account_folders_in(&trees, base_id)?;
                self.state.account_folders = Some((base_tree_hex, folders.clone()));
                self.apply_synced(&folders);
                let epoch = self.secret()?.0;
                let known = self.state.heads.known.as_ref().map(|h| h.seq);
                self.park_repo(epoch, known, repo);
            }
        }
        self.held = self.find_held();
        Ok(())
    }

    /// Release the warm repository handle (and drop the in-memory base-tree
    /// cache when a `base-tree.bin` copy exists on disk) so idle RSS stays low.
    pub fn close_repo(&mut self) {
        self.opened = None;
        if self.base_tree_cache_path().is_some() {
            self.base_cache = None;
        }
    }

    /// How long the warm repository handle has been idle, if one is open.
    #[must_use]
    pub fn repo_idle_for(&self) -> Option<Duration> {
        self.opened.as_ref().map(|o| o.last_used.elapsed())
    }

    /// Drop the warm repository handle if it has been idle for at least
    /// `max_idle`. Returns whether a warm handle was released.
    pub fn trim_idle_repo(&mut self, max_idle: Duration) -> bool {
        if self.opened.as_ref().is_some_and(|o| o.last_used.elapsed() >= max_idle) {
            self.close_repo();
            true
        } else {
            false
        }
    }

    /// Number of cold `open_repo()` calls on this `Engine` instance.
    #[doc(hidden)]
    #[must_use]
    pub fn repo_opens(&self) -> usize {
        self.repo_opens
    }

    /// Whether a warm repository handle is currently cached in memory.
    #[doc(hidden)]
    #[must_use]
    pub fn has_open_repo(&self) -> bool {
        self.opened.is_some()
    }

    /// What `base` has that's left out here: folders and subfolders this
    /// computer doesn't sync, and settings, when any are left out.
    fn left_out_from_cache(&self, cache: &BaseTreeCache) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        if let Some(f) = &self.folders {
            let folders = cache.account_folders();
            out.extend(folders.difference(&self.synced).cloned());
            out.extend(f.exclude.iter().cloned());
        }
        out.extend(self.held.iter().cloned());
        match self.settings_on() {
            Some(s) => {
                out.extend(s.manifest.skipped().iter().map(|g| format!("{GROUP_LEFT_OUT}{g}")));
                // a shared file kept here: shared again, it is compared afresh
                out.extend(
                    s.manifest
                        .chosen()
                        .map(|p| Path::new(SETTINGS).join(p).to_string_lossy().into_owned()),
                );
            }
            None => out.extend([SETTINGS.to_string(), MERGED.to_string()]),
        }
        out
    }

    fn note_away_from_cache(&mut self, cache: &BaseTreeCache) {
        self.state.away = self.left_out_from_cache(cache);
    }

    /// What's back that `base` has: `base` moved on without it while it was
    /// away, so it says nothing about what's on disk. Look at everything, to
    /// find what differs.
    fn find_rejoining_from_cache(&mut self, cache: &BaseTreeCache) -> BTreeSet<String> {
        let now = self.left_out_from_cache(cache);
        let mut back = BTreeSet::new();
        // what's back is looked for on disk too, in the cloud or not: a
        // folder another sync kept here may never have gone up
        self.rescan |= self.state.away.difference(&now).next().is_some();
        for name in self.state.away.difference(&now) {
            // a group's files aren't apart in the tree: all settings come back
            // through the same rules, and what didn't change is no difference
            let names = if name.starts_with(GROUP_LEFT_OUT) {
                vec![SETTINGS, MERGED]
            } else {
                vec![name.as_str()]
            };
            for name in names {
                if cache.lookup(Path::new(name)).is_some() {
                    info!("{name} is back: taking in what changed while it was away");
                    _ = back.insert(name.to_string());
                }
            }
        }
        self.rescan |= !back.is_empty();
        back
    }

    /// Take a folder of the account out of the cloud: it leaves the latest
    /// version, every computer stops syncing it and keeps its files, and its
    /// history goes as versions age out.
    ///
    /// # Errors
    ///
    /// If the account has no such folder, or on storage errors.
    pub fn remove_from_cloud(&mut self, name: &str) -> Result<()> {
        self.alone(|e| e.remove_from_cloud_alone(name))
    }

    fn remove_from_cloud_alone(&mut self, name: &str) -> Result<()> {
        let path = PathBuf::from(name);
        let found = self.delete_from_latest(|repo, base| present(repo, base, &path))?;
        if found.is_none() {
            bail!(NoCloudFolder(name.to_string()));
        }
        _ = self.state.dropped.insert(name.to_string());
        _ = self.synced.remove(name);
        self.save_state()
    }

    /// Push the deletes `pick` makes from the latest version (none: nothing
    /// to delete), after a sync, again while other computers win the push.
    /// Returns how many there were.
    fn delete_from_latest(
        &mut self,
        pick: impl Fn(&Repo, Option<TreeId>) -> Result<BTreeMap<PathBuf, Local>>,
    ) -> Result<Option<usize>> {
        for _ in 0..MAX_ROUNDS {
            self.sync()?;
            let mut repo = self.latest_repo()?;
            let gone = pick(&repo, self.base_tree()?)?;
            if gone.is_empty() {
                let epoch = self.secret()?.0;
                let seq = self.state.heads.known.as_ref().map(|h| h.seq);
                self.park_repo(epoch, seq, repo);
                return Ok(None);
            }
            let n = gone.len();
            if self.push(&mut repo, gone)?.is_some() {
                let new_base = self.base_tree()?;
                {
                    let trees = Trees::new(&repo);
                    self.update_base_cache(&trees, new_base)?;
                }
                let epoch = self.secret()?.0;
                let seq = self.state.heads.known.as_ref().map(|h| h.seq);
                self.park_repo(epoch, seq, repo);
                self.save_state()?;
                return Ok(Some(n));
            }
        }
        bail!("other computers kept syncing: try again")
    }

    /// Sync a folder removed from the cloud again.
    ///
    /// # Errors
    ///
    /// If the state can't be saved.
    pub fn take_back(&mut self, name: &str) -> Result<()> {
        self.alone(|e| {
            _ = e.state.dropped.remove(name);
            e.save_state()
        })
    }

    /// The folders removed from the cloud that stay on this computer.
    #[must_use]
    pub fn dropped_folders(&self) -> &BTreeSet<String> {
        &self.state.dropped
    }

    /// Every folder in the account (in `cache`) and added here, less the
    /// skipped ones.
    fn refresh_synced_from_cache(&mut self, cache: &BaseTreeCache) {
        if self.folders.is_none() {
            return;
        }
        let folders = cache.account_folders();
        if !cache.tree_id.is_empty() && self.state.base.as_ref().is_some_and(|b| b.tree == cache.tree_id) {
            self.state.account_folders = Some((cache.tree_id.clone(), folders.clone()));
        }
        self.apply_synced(&folders);
    }

    fn apply_synced(&mut self, folders: &BTreeSet<String>) {
        let Some(f) = &self.folders else {
            return;
        };
        let mut names: BTreeSet<String> = f.add.union(folders).cloned().collect();
        for name in &f.skip {
            _ = names.remove(name);
        }
        // removed from the cloud: back only when the account has it again
        self.state.dropped.retain(|name| !folders.contains(name));
        for name in &self.state.dropped {
            _ = names.remove(name);
        }
        if names != self.synced {
            for new in names.difference(&self.synced) {
                info!("syncing folder {new}");
                // pick up what's already there
                _ = self.pending.insert(PathBuf::from(new));
            }
            self.synced = names;
        }
    }

    /// The folders holding a [`HELD_MARKER`]: a synced folder of home (or,
    /// syncing one folder, one in it), or a folder directly in one, unless
    /// this device explicitly opted to sync it anyway (`include_held`).
    fn find_held(&self) -> BTreeSet<String> {
        let allowed = |path: &str| self.folders.as_ref().is_some_and(|f| f.include_held.contains(path));
        let marked = |dir: &Path| dir.join(HELD_MARKER).is_file();
        let dirs_in = |dir: &Path| -> Vec<String> {
            let Ok(entries) = fs::read_dir(dir) else {
                return Vec::new();
            };
            entries
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        };
        let tops: Vec<String> = if self.folders.is_some() {
            self.synced.iter().cloned().collect()
        } else {
            dirs_in(&self.folder)
        };
        let mut out = BTreeSet::new();
        for top in tops {
            let dir = self.on_disk(Path::new(&top));
            if marked(&dir) && !allowed(&top) {
                _ = out.insert(top);
                continue;
            }
            for sub in dirs_in(&dir) {
                let rel = format!("{top}/{sub}");
                if marked(&dir.join(&sub)) && !allowed(&rel) {
                    _ = out.insert(rel);
                }
            }
        }
        if out != self.held {
            info!("kept on this computer by another sync: {out:?}");
        }
        out
    }

    /// Where a path of the synced folder lives on disk: under the folder,
    /// with a synced folder's account name turned into its name here.
    #[must_use]
    pub fn on_disk(&self, path: &Path) -> PathBuf {
        let mut parts = path.components();
        let local = self.folders.as_ref().and_then(|f| {
            let first = parts.next()?.as_os_str().to_str()?;
            f.local_names.get(first)
        });
        match local {
            Some(name) => self.folder.join(name).join(parts.as_path()),
            None => self.folder.join(path),
        }
    }

    /// Where a setting (`rest`, relative to home) lives in the synced tree:
    /// with the shared settings, or with this computer's own.
    #[must_use]
    pub fn setting_path(&self, rest: &Path) -> PathBuf {
        match &self.settings {
            Some(s) if s.manifest.is_machine(rest) => self.own_machine().join(rest),
            _ => Path::new(SETTINGS).join(rest),
        }
    }

    /// A setting's path under home, from its path in the synced tree: a
    /// shared one, or one of this computer's own.
    fn home_rest<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.strip_prefix(SETTINGS)
            .ok()
            .or_else(|| path.strip_prefix(self.own_machine()).ok())
    }

    /// The synced path for a path on disk under the folder, if it is one:
    /// the reverse of [`Self::on_disk`].
    #[must_use]
    fn synced_path(&self, rel: &Path) -> Option<PathBuf> {
        self.account_path(rel).filter(|p| self.syncs(p))
    }

    /// The account's name for a path on disk under the folder, whether or
    /// not its folder syncs here (a folder named in another language has
    /// its account name).
    #[must_use]
    pub fn account_path(&self, rel: &Path) -> Option<PathBuf> {
        let Some(f) = &self.folders else {
            return Some(rel.to_path_buf());
        };
        let mut parts = rel.components();
        let first = parts.next()?.as_os_str().to_str()?;
        let name = f
            .local_names
            .iter()
            .find(|(_, local)| *local == first)
            .map_or(first, |(name, _)| name.as_str());
        // joining an empty rest would leave a trailing slash
        let rest = parts.as_path();
        Some(if rest.as_os_str().is_empty() {
            PathBuf::from(name)
        } else {
            Path::new(name).join(rest)
        })
    }

    /// Whether a synced path's folder syncs here.
    #[must_use]
    pub fn syncs(&self, path: &Path) -> bool {
        self.folders.is_none()
            || path
                .components()
                .next()
                .and_then(|c| c.as_os_str().to_str())
                .is_some_and(|n| self.synced.contains(n))
    }

    /// Whether a browser/agent upload at `path` should be taken in here (within
    /// synced folders, not a top-level folder root, no hidden component, and
    /// neither excluded, held by another sync, nor ignored).
    #[must_use]
    pub fn accepts_upload(&self, path: &Path) -> bool {
        self.accepts_upload_path(path, false)
    }

    /// Like [`Self::accepts_upload`], taking whether `path` is a directory so
    /// directory-only ignore rules (ending in `/`) are checked accurately.
    #[must_use]
    pub fn accepts_upload_path(&self, path: &Path, is_dir: bool) -> bool {
        if !(is_plain_rel(path)
            && !path
                .components()
                .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
            && !self.is_folder_root(path)
            && self.syncs(path)
            && !self
                .folders
                .as_ref()
                .is_some_and(|f| f.exclude.iter().any(|x| path.starts_with(x)))
            && !self.held.iter().any(|x| path.starts_with(x))
            && !self.ignores.is_ignored(path, is_dir))
        {
            return false;
        }
        let disk = self.on_disk(path);
        disk.strip_prefix(&self.folder)
            .ok()
            .filter(|rel| *rel != path)
            .is_none_or(|rel| !self.ignores.is_ignored(rel, is_dir))
    }

    /// Refresh `.omacloudignore`, synced folder choices, held paths, and the
    /// cached `base` snapshot tree before applying browser/agent inbox actions.
    ///
    /// # Errors
    ///
    /// If `.omacloudignore` cannot be read or the cached base tree cannot be loaded.
    pub fn refresh_upload_policy(&mut self) -> Result<()> {
        let ig_stamp = file_stamp(&self.folder.join(crate::ignore::FOLDER_FILE));
        if self.ignores_stamp != Some(ig_stamp) {
            self.ignores = Ignores::load(&self.folder, &self.ignore_rules)?;
            self.ignores_stamp = Some(ig_stamp);
        }
        let mut lazy_repo: Option<Repo> = None;
        let cache = self.ensure_base_cache(&mut lazy_repo)?;
        self.refresh_synced_from_cache(&cache);
        self.held = self.find_held();
        Ok(())
    }

    /// Whether `path` was a directory in the last synced (`base`) snapshot, and
    /// whether that directory had no children in `base`.
    #[must_use]
    pub fn base_dir_state(&self, path: &Path) -> Option<bool> {
        let node = self.base_cache.as_ref()?.lookup(path)?;
        node.is_dir().then(|| node.children().is_none_or(BTreeMap::is_empty))
    }

    /// Whether the on-disk regular file at `full` (account path `path`) was
    /// present in the last synced (`base`) snapshot and has not changed locally.
    ///
    /// # Errors
    ///
    /// If a racy file cannot be verified against the repository.
    pub fn base_file_unchanged(&mut self, path: &Path, full: &Path, meta: &fs::Metadata) -> Result<bool> {
        if !meta.is_file() {
            return Ok(false);
        }
        let Some(cache) = self.base_cache.as_ref() else {
            return Ok(false);
        };
        let Some(base) = cache.lookup(path) else {
            return Ok(false);
        };
        let mtime = meta.modified().ok().and_then(|t| Timestamp::try_from(t).ok());
        if !(base.is_file()
            && base.size == meta.len()
            && base.mtime == mtime
            && base.mode.is_none_or(|bm| (bm & 0o777) == (meta.mode() & 0o777)))
        {
            return Ok(false);
        }
        if !self.state.racy.contains(path) {
            return Ok(true);
        }
        // Within the racy mtime window, confirm bytes against the base snapshot
        // so a same-second local edit is never treated as unchanged.
        let repo = self.latest_repo()?;
        let trees = Trees::new(&repo);
        let Some(base_node) = trees.lookup(self.base_tree()?, path)?.filter(Node::is_file) else {
            return Ok(false);
        };
        file_matches(&repo, full, &base_node)
    }

    /// A synced folder itself (`Documents`), as opposed to what's in it.
    fn is_folder_root(&self, path: &Path) -> bool {
        self.folders.is_some() && path.components().count() == 1 && !path.starts_with(".omacloud")
    }

    /// Extra ignore rules (gitignore syntax), on top of the defaults and the
    /// folder's `.omacloudignore`.
    pub fn set_ignore_rules(&mut self, rules: Vec<String>) {
        self.ignore_rules = rules;
        self.ignores_stamp = None;
    }

    /// This device's public key (hex).
    #[must_use]
    pub fn device_key(&self) -> String {
        public_hex(&self.signing)
    }

    /// Where this computer's own settings live in the synced tree: under
    /// its key, which no other computer shares (names can repeat).
    fn own_machine(&self) -> PathBuf {
        Path::new(MACHINES).join(self.device_key())
    }

    /// This device's word for a browser session's key (see [`crate::inbox`]).
    #[must_use]
    pub fn endorse_upload_key(&self, key: &str, until: u64) -> crate::inbox::Endorsement {
        crate::inbox::Endorsement::new(&self.signing, key, until)
    }

    /// Whether a device is in the account, by the chain as last verified.
    #[must_use]
    pub fn is_member(&self, device: &str) -> bool {
        self.state.devices.members().valid.contains_key(device)
    }

    /// Fetch and verify the device chain.
    ///
    /// # Errors
    ///
    /// A [`crate::devices::DeviceError`] if the coordinator misbehaves.
    pub fn refresh_devices(&mut self) -> Result<&DeviceChain> {
        // saved only while no sync here runs, never waiting for one: it
        // advances them itself, and this saving the state as read before it
        // would undo that sync
        let saved = self.locked(false, |e| {
            e.state.devices.advance(e.coord.as_ref())?;
            e.save_state()
        })?;
        if saved.is_none() {
            self.state.devices.advance(self.coord.as_ref())?;
        }
        Ok(&self.state.devices)
    }

    /// The coordinator's change marker, if it keeps one (see
    /// [`Coordinator::marker`]).
    ///
    /// # Errors
    ///
    /// If the coordinator can't be reached.
    pub fn remote_marker(&self) -> Result<Option<String>> {
        self.coord.marker()
    }

    /// How much more the storage takes, in bytes (`None`: no limit), as it
    /// says. While the files that changed here hold more, a sync brings in
    /// what the other computers changed and pushes nothing, and what changed
    /// here stays pending; each push takes what it sent off the room left.
    /// The same figure again hasn't caught up with those pushes, so the room
    /// left stays as counted here.
    pub fn set_room(&mut self, room: Option<u64>) {
        if room != self.room_said {
            self.room_said = room;
            self.room = room;
        }
    }

    /// Whether the last sync held back what changed here for want of room.
    #[must_use]
    pub fn short_of_room(&self) -> bool {
        self.short
    }

    /// The change marker as this computer's last sync left it, told once:
    /// while the storage's still reads so, nobody else wrote since.
    #[must_use]
    pub fn take_own_marker(&mut self) -> Option<String> {
        self.coord.own_marker()
    }

    /// Keep back from `local` the noisy files whose turn hasn't come: they
    /// wait, out of what's pending, until [`Engine::noisy_due`].
    fn hold_noisy(&mut self, local: &mut BTreeMap<PathBuf, Local>) {
        local.retain(|path, _| match self.noisy.get_mut(path) {
            Some(n) if n.last_push.elapsed() < self.noisy_every => {
                n.waiting = true;
                false
            }
            _ => true,
        });
        for path in self.noisy.iter().filter(|(_, n)| n.waiting).map(|(p, _)| p) {
            _ = self.pending.remove(path);
        }
    }

    /// `paths` went up: count them, and find which are noisy.
    fn note_pushed(&mut self, paths: &[PathBuf]) {
        let now = Instant::now();
        for path in paths {
            let times = self.pushed.entry(path.clone()).or_default();
            times.push_back(now);
            match self.noisy.get_mut(path) {
                Some(n) => {
                    n.last_push = now;
                    n.waiting = false;
                }
                None if times.len() > NOISY_PUSHES => {
                    let since = unix_now();
                    _ = self.noisy.insert(
                        path.clone(),
                        NoisyState {
                            since,
                            pushes: times.len(),
                            last_push: now,
                            last_change: now,
                            waiting: false,
                        },
                    );
                    self.newly_noisy.push(path.clone());
                    warn!(
                        "{} changed {} times in an hour: from now on it goes up at most every {} minutes",
                        path.display(),
                        times.len(),
                        self.noisy_every.as_secs() / 60
                    );
                }
                None => {}
            }
        }
        self.pushed.retain(|_, times| {
            while times.front().is_some_and(|t| t.elapsed() >= NOISY_WINDOW) {
                _ = times.pop_front();
            }
            !times.is_empty()
        });
    }

    /// Noisy files whose turn came go back to what's pending; those quiet
    /// for [`NOISY_CALM`] are ordinary again. Whether any went back.
    pub fn noisy_due(&mut self) -> bool {
        let mut due = false;
        for (path, n) in &mut self.noisy {
            if n.waiting && n.last_push.elapsed() >= self.noisy_every {
                n.waiting = false;
                _ = self.pending.insert(path.clone());
                due = true;
            }
        }
        self.noisy.retain(|_, n| {
            n.waiting || n.last_change.elapsed() < self.noisy_calm || n.last_push.elapsed() < self.noisy_calm
        });
        due
    }

    /// How long until a held noisy file's turn, if one waits.
    #[must_use]
    pub fn next_noisy_due(&self) -> Option<Duration> {
        self.noisy
            .values()
            .filter(|n| n.waiting)
            .map(|n| self.noisy_every.saturating_sub(n.last_push.elapsed()))
            .min()
    }

    /// How long a noisy file waits between pushes, and how long it stays
    /// noisy once quiet: for tests, which can't wait half an hour.
    #[doc(hidden)]
    pub fn set_noisy_timing(&mut self, every: Duration, calm: Duration) {
        self.noisy_every = every;
        self.noisy_calm = calm;
    }

    /// The files noisy here now.
    #[must_use]
    pub fn noisy(&self) -> Vec<Noisy> {
        self.noisy
            .iter()
            .map(|(path, n)| Noisy {
                path: path.clone(),
                on_disk: self.local(path),
                since: n.since,
                pushes: n.pushes,
            })
            .collect()
    }

    /// The files found noisy since last asked, to tell about once.
    pub fn take_newly_noisy(&mut self) -> Vec<Noisy> {
        let new = std::mem::take(&mut self.newly_noisy);
        self.noisy().into_iter().filter(|n| new.contains(&n.path)).collect()
    }

    /// Local changes noticed and not pushed yet.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        // with settings sync off or standing down, no app waits for a sync
        !self.pending.is_empty() || (self.merged_dirty && self.settings_on().is_some())
    }

    /// Join requests waiting for approval.
    ///
    /// # Errors
    ///
    /// If the coordinator can't be reached.
    pub fn requests(&self) -> Result<Vec<JoinRequest>> {
        self.coord.requests()
    }

    /// Add a device to the account, signed by this device. Compare the
    /// device's fingerprint with the one it shows before approving.
    ///
    /// # Errors
    ///
    /// If this device isn't a member, or the entry can't be appended.
    pub fn approve(&mut self, req: &JoinRequest) -> Result<()> {
        self.alone(|e| e.approve_alone(req))
    }

    fn approve_alone(&mut self, req: &JoinRequest) -> Result<()> {
        self.refresh_devices()?;
        self.check_membership()?;
        anyhow::ensure!(req.signed(), "the join request is not signed by the device it names");
        // the joining device pins whatever root the coordinator showed it; a
        // different root here means it was shown someone else's account
        anyhow::ensure!(
            req.root == self.state.devices.root,
            "the joining device was shown a different account (root {}); don't approve it",
            crate::devices::fingerprint(&req.root)
        );
        self.ensure_key()?;
        if !self.state.devices.members().valid.contains_key(&req.device) {
            let action = Action::Add {
                device: req.device.clone(),
                name: req.name.clone(),
            };
            self.state.devices.append(self.coord.as_ref(), &self.signing, action)?;
        }
        let (epoch, secret) = self.secret()?;
        let grant = Grant::new(&self.signing, epoch, &req.device, &secret)?;
        self.coord.put_grant(&grant)?;
        self.coord.remove_request(&req.device)?;
        self.save_state()
    }

    fn secret(&self) -> Result<(u64, EpochSecret)> {
        self.state
            .secret
            .clone()
            .ok_or_else(|| EpochError::NoKey { epoch: 0 }.into())
    }

    /// The repository this device currently syncs with: location, secret
    /// and epoch.
    ///
    /// # Errors
    ///
    /// If this device has no repository key yet.
    pub fn repository(&self) -> Result<(RepoSpec, EpochSecret, u64)> {
        let (epoch, secret) = self.secret()?;
        anyhow::ensure!(
            !self.repo.repository.is_empty(),
            "this computer doesn't know where the repository is; set it up with --repo"
        );
        Ok((self.repo.for_epoch(epoch), secret, epoch))
    }

    /// The warm repository handle, if no head came since: a writer's index
    /// lands before its head, so one read since this head was known covers it.
    /// Otherwise opened again.
    fn latest_repo(&mut self) -> Result<Repo> {
        let latest = (self.secret()?.0, self.state.heads.known.as_ref().map(|h| h.seq));
        match self.opened.take() {
            Some(opened) if (opened.epoch, opened.seq) == latest => Ok(opened.repo),
            _ => self.open_repo(),
        }
    }

    fn park_repo(&mut self, epoch: u64, seq: Option<u64>, repo: Repo) {
        self.opened = Some(OpenedRepo {
            epoch,
            seq,
            repo,
            last_used: Instant::now(),
        });
    }

    /// Open the repository, with its config as kept from the last time if
    /// it's the same repository and key; one read afresh is kept.
    fn open_repo(&mut self) -> Result<Repo> {
        self.repo_opens += 1;
        let (spec, secret, _) = self.repository()?;
        let mark = spec.mark(&secret.key)?;
        let kept = self.state.repo_config.as_ref().filter(|(m, _)| *m == mark);
        let fresh = kept.is_none();
        let repo = spec.open_known(&secret.key, kept.map(|(_, config)| config.clone()))?;
        if fresh {
            self.state.repo_config = Some((mark, repo.config().clone()));
        }
        Ok(repo)
    }

    /// Where the disposable local `base-tree.bin` stat-cache lives beside `state.json`.
    fn base_tree_cache_path(&self) -> Option<PathBuf> {
        self.state_path.as_ref().map(|p| {
            if p.file_name() == Some(OsStr::new("state.json")) {
                p.with_file_name("base-tree.bin")
            } else {
                p.with_extension("base-tree.bin")
            }
        })
    }

    /// Try loading `base-tree.bin` for `base_tree_hex` without opening `repo`.
    fn load_cached_base_tree(&mut self, base_tree_hex: &str) -> Option<Arc<BaseTreeCache>> {
        if let Some(cached) = self.base_cache.as_ref().filter(|c| c.matches(base_tree_hex)) {
            return Some(Arc::clone(cached));
        }
        let path = self.base_tree_cache_path()?;
        let loaded = BaseTreeCache::load_file(&path, base_tree_hex)?;
        let arc = Arc::new(loaded);
        self.base_cache = Some(Arc::clone(&arc));
        Some(arc)
    }

    /// Return a `BaseTreeCache` matching `self.state.base`, opening `repo` into
    /// `repo_slot` ONLY on cache miss / tree-ID mismatch / corruption.
    fn ensure_base_cache(&mut self, repo_slot: &mut Option<Repo>) -> Result<Arc<BaseTreeCache>> {
        let Some(base_tree_hex) = self.state.base.as_ref().map(|b| b.tree.clone()) else {
            let empty = match self.base_cache.as_ref().filter(|c| c.matches("")) {
                Some(c) => Arc::clone(c),
                None => {
                    let c = Arc::new(BaseTreeCache::empty());
                    self.base_cache = Some(Arc::clone(&c));
                    c
                }
            };
            return Ok(empty);
        };
        if let Some(hit) = self.load_cached_base_tree(&base_tree_hex) {
            return Ok(hit);
        }
        if repo_slot.is_none() {
            *repo_slot = Some(self.latest_repo()?);
        }
        let base_id = self.base_tree()?;
        let repo = repo_slot.as_ref().expect("opened above");
        let trees = Trees::new(repo);
        self.update_base_cache(&trees, base_id)?;
        Ok(Arc::clone(self.base_cache.as_ref().expect("updated above")))
    }

    /// Incrementally update `self.base_cache` and persist `base-tree.bin` (`0600`)
    /// from an already-open `Trees`, reusing unchanged subtrees in O(1).
    fn update_base_cache(&mut self, trees: &Trees<'_>, new_tree_id: Option<TreeId>) -> Result<()> {
        let new_hex = new_tree_id.as_ref().map_or_else(String::new, |id| hex(id));
        let prev = self.base_cache.take().and_then(|a| Arc::try_unwrap(a).ok());
        let updated = BaseTreeCache::update_from(prev, new_tree_id, new_hex, &|id| trees.nodes_opt(id))?;
        if let Some(path) = self.base_tree_cache_path()
            && let Err(e) = updated.save_file(&path)
        {
            debug!("saving {}: {e:#}", path.display());
        }
        self.base_cache = Some(Arc::new(updated));
        Ok(())
    }

    /// Verify the epoch records and hold the latest epoch's key. On moving
    /// to a new epoch, the base snapshot is carried over by the record's map.
    fn ensure_key(&mut self) -> Result<()> {
        self.state.epochs.advance(self.coord.as_ref(), &self.state.devices)?;
        let latest = self.state.epochs.current();
        let cleared_pending = self
            .state
            .pending_epoch
            .as_ref()
            .is_some_and(|p| latest.is_some_and(|e| e >= p.epoch));
        if cleared_pending {
            self.state.pending_epoch = None;
        }
        if latest.is_some()
            && let Some((epoch, _)) = &self.state.secret
            && Some(*epoch) == latest
        {
            if cleared_pending {
                self.save_state()?;
            }
            return Ok(());
        }
        let (epoch, secret) = self
            .state
            .epochs
            .secret(self.coord.as_ref(), &self.state.devices, &self.signing)?;
        let from = self.state.secret.as_ref().map_or(0, |s| s.0);
        if let Some(base) = self.state.base.as_mut()
            && let Some(id) = self.state.epochs.map(&base.snapshot, from, epoch)
        {
            base.snapshot = id;
        }
        if from != epoch {
            info!("now syncing in repository epoch {epoch}");
            self.opened = None;
        }
        self.state.secret = Some((epoch, secret));
        self.save_state()
    }

    /// Remove a device from the account. Its heads from before stay valid;
    /// it can't sign new ones. (It keeps the repository key it already has:
    /// rotating that is separate.)
    ///
    /// # Errors
    ///
    /// If this device isn't a member, `device` isn't one, or the entry can't
    /// be appended.
    pub fn revoke(&mut self, device: &str) -> Result<()> {
        self.alone(|e| e.revoke_alone(device))
    }

    fn revoke_alone(&mut self, device: &str) -> Result<()> {
        self.refresh_devices()?;
        let action = Action::Revoke {
            device: device.to_string(),
        };
        self.state.devices.append(self.coord.as_ref(), &self.signing, action)?;
        self.save_state()
    }

    /// Take a computer's own settings out of the latest version, once it is
    /// removed: they stay in the history as long as versions are kept, for
    /// `restore-machine --replacing`. Returns whether there were any.
    ///
    /// # Errors
    ///
    /// On storage errors, or when other computers keep winning the push.
    pub fn forget_machine(&mut self, key: &str) -> Result<bool> {
        let path = Path::new(MACHINES).join(key);
        Ok(self
            .delete_from_latest(|repo, base| present(repo, base, &path))?
            .is_some())
    }

    /// Make the latest version hold only this computer's own settings: a
    /// copy of a file it now shares or leaves out goes (it stays in the
    /// history), so a computer taking its place doesn't bring it back.
    /// What a group left out here has is left alone. Returns how many went.
    ///
    /// # Errors
    ///
    /// On storage errors, or when other computers keep winning the push.
    pub fn tidy_own(&mut self) -> Result<usize> {
        self.alone(Self::tidy_own_alone)
    }

    fn tidy_own_alone(&mut self) -> Result<usize> {
        let Some(manifest) = self.settings.as_ref().map(|s| s.manifest.clone()) else {
            return Ok(0);
        };
        let own = self.own_machine();
        let gone = self.delete_from_latest(|repo, base| {
            Ok(files_under(repo, base, &own)?
                .into_iter()
                .filter(|rest| !manifest.is_machine(rest) && !manifest.skipped().contains(settings::group_of(rest)))
                .map(|rest| (own.join(rest), Local::Delete))
                .collect())
        })?;
        Ok(gone.unwrap_or(0))
    }

    /// Move to a new repository with a new key, so devices removed so far
    /// lose access: copy every snapshot across, start the new epoch with a
    /// head, publish the key sealed to each member and the root, check the
    /// new repository, then delete the old one.
    ///
    /// Everything is uploaded again, so this takes as long as a first sync.
    ///
    /// # Errors
    ///
    /// If this device isn't a member, another device rotated at the same
    /// time, or any step fails. The old repository is only deleted once the
    /// new one is in place and checked.
    pub fn rotate(&mut self) -> Result<Rotated> {
        self.alone(Self::rotate_alone)
    }

    /// Open or initialize `new_spec` for `epoch`, resuming any previously
    /// persisted `pending_epoch` so an interrupted `rotate()` never wedges
    /// future rotations.
    fn prepare_rotation_repo(&mut self, new_spec: &RepoSpec, epoch: u64) -> Result<EpochSecret> {
        if self.state.pending_epoch.as_ref().is_some_and(|p| p.epoch != epoch) {
            self.state.pending_epoch = None;
            self.save_state()?;
        }
        if let Some(pending) = self.state.pending_epoch.clone() {
            let existing = match pending.key {
                Some(key) if new_spec.open_ids(&key).is_ok() => {
                    return Ok(EpochSecret {
                        password: pending.password,
                        key,
                    });
                }
                None => open_epoch_with_password(new_spec, &pending.password).ok(),
                Some(_) => None,
            };
            let key = match existing {
                Some(key) => key,
                None => new_spec
                    .init(&pending.password)
                    .context("creating the next epoch's repository")?,
            };
            self.state.pending_epoch = Some(PendingEpoch {
                epoch,
                password: pending.password.clone(),
                key: Some(key.clone()),
            });
            self.save_state()?;
            return Ok(EpochSecret {
                password: pending.password,
                key,
            });
        }
        let password = random_secret();
        self.state.pending_epoch = Some(PendingEpoch {
            epoch,
            password: password.clone(),
            key: None,
        });
        self.save_state()?;
        let key = new_spec
            .init(&password)
            .context("creating the next epoch's repository")?;
        self.state.pending_epoch = Some(PendingEpoch {
            epoch,
            password: password.clone(),
            key: Some(key.clone()),
        });
        self.save_state()?;
        Ok(EpochSecret { password, key })
    }

    fn rotate_alone(&mut self) -> Result<Rotated> {
        self.sync()?; // up to date, a member, holding the current key
        let (old_epoch, old_secret) = self.secret()?;
        let epoch = old_epoch + 1;
        let base = self.repo.clone();
        let old_spec = base.for_epoch(old_epoch);
        let new_spec = base.for_epoch(epoch);
        let secret = self.prepare_rotation_repo(&new_spec, epoch)?;

        // copy, then claim the next head; if another device pushed in the
        // meantime, copy what it added and try again
        let mut map = BTreeMap::new();
        let attempt = (|| -> Result<(u64, u64, EpochRecord)> {
            for _ in 0..MAX_ROUNDS {
                self.state.devices.advance(self.coord.as_ref())?;
                let head = self
                    .advance_heads()?
                    .context("nothing synced yet: there is nothing to rotate")?;
                anyhow::ensure!(
                    head.epoch == old_epoch,
                    "another device rotated the key at the same time"
                );
                let src = old_spec.open(&old_secret.key)?;
                // the versions still kept; older ones went with tidying
                let kept: BTreeSet<String> = src.get_all_snapshots()?.iter().map(|s| snapshot_hex(&s.id)).collect();
                let ids: Vec<String> = self
                    .verified_history()?
                    .iter()
                    .filter_map(|h| self.state.epochs.map(&h.snapshot, h.epoch, old_epoch))
                    .filter(|id| !map.contains_key(id) && kept.contains(id))
                    .collect();
                map.extend(copy_snapshots(&src, &new_spec, &secret.key, &ids)?);
                let current = self
                    .state
                    .epochs
                    .map(&head.snapshot, head.epoch, old_epoch)
                    .and_then(|id| map.get(&id).cloned())
                    .context("latest snapshot missing from the copy")?;
                let next = Head::next_in(&self.signing, Some(&head), &current, self.state.devices.len(), epoch);
                let record = EpochRecord::next(
                    &self.signing,
                    self.state.epochs.records.last(),
                    next.seq,
                    &self.state.devices,
                    &secret,
                    map.clone(),
                )?;
                // Persist the pending epoch record before writing the head so an interruption
                // between `append(head)` and `append_epoch(record)` can recover on retry.
                self.state.pending_rotation = Some(record.clone());
                self.save_state()?;
                if self.coord.append_rotation(&next, &record)? {
                    self.accept_own_head(&next)?;
                    self.state.pending_rotation = None;
                    self.state.pending_epoch = None;
                    return Ok((head.seq, next.seq, record));
                }
                self.state.pending_rotation = None;
                self.save_state()?;
            }
            bail!("other computers kept pushing during key rotation; try again")
        })();
        let (prev_seq, next_seq, record) = match attempt {
            Ok(landed) => landed,
            Err(e) => {
                let head_res = self.coord.head();
                let epoch_res = self.coord.epoch_head();
                let published = head_res
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .is_some_and(|h| h.epoch >= epoch)
                    || epoch_res
                        .as_ref()
                        .ok()
                        .and_then(Option::as_ref)
                        .is_some_and(|r| r.epoch >= epoch);
                let confirmed_unpublished = head_res
                    .as_ref()
                    .is_ok_and(|h| h.as_ref().is_none_or(|h| h.epoch < epoch))
                    && epoch_res
                        .as_ref()
                        .is_ok_and(|r| r.as_ref().is_none_or(|r| r.epoch < epoch));
                if published {
                    // `epoch` already landed on the coordinator: drop `pending_epoch`
                    // without touching the live repository.
                    self.state.pending_epoch = None;
                    _ = self.save_state();
                } else if confirmed_unpublished {
                    self.state.pending_rotation = None;
                    if self.state_path.is_none() {
                        // Without persistent state a future retry can't resume, and we
                        // confirmed `epoch` was not published, so remove the unused repo.
                        _ = new_spec.destroy();
                        self.state.pending_epoch = None;
                    } else {
                        _ = self.save_state();
                    }
                }
                return Err(e);
            }
        };

        self.state.epochs.push(record, &self.state.devices)?;
        if let Some(base) = self.state.base.as_mut()
            && let Some(id) = map.get(&base.snapshot)
        {
            base.snapshot = id.clone();
            if base.seq == prev_seq {
                base.seq = next_seq;
            }
        }
        self.state.secret = Some((epoch, secret.clone()));
        self.opened = None;
        self.save_state()?;

        // the old repository goes only once the new one checks out
        new_spec.open(&secret.key)?.check(CheckOptions::default())?.is_ok()?;
        let left = match old_spec.destroy() {
            Ok(left) => left,
            Err(e) => {
                warn!("deleting repository epoch {old_epoch} failed ({e:#}); will retry later");
                _ = self.state.leftover.insert(old_epoch);
                self.state.cleaned_at = unix_now();
                self.save_state()?;
                return Err(e);
            }
        };
        if left > 0 {
            warn!(
                "{left} files of repository epoch {old_epoch} couldn't be deleted; \
                 deleting them is retried later"
            );
            _ = self.state.leftover.insert(old_epoch);
            self.state.cleaned_at = unix_now();
            self.save_state()?;
        }
        info!("rotated to repository epoch {epoch}: {} snapshots", map.len());
        Ok(Rotated {
            epoch,
            snapshots: map.len(),
            left,
        })
    }

    /// Try again to delete old epochs whose files couldn't all be deleted,
    /// about once a day. Best effort: failures only log.
    fn clean_leftovers(&mut self) {
        const EVERY: u64 = 24 * 60 * 60;
        let now = unix_now();
        if self.state.leftover.is_empty() || now.saturating_sub(self.state.cleaned_at) < EVERY {
            return;
        }
        self.state.cleaned_at = now;
        for epoch in std::mem::take(&mut self.state.leftover) {
            match self.repo.for_epoch(epoch).destroy() {
                Ok(0) => {
                    info!("deleted leftover repository epoch {epoch}");
                }
                Ok(left) => {
                    debug!("{left} files of repository epoch {epoch} still couldn't be deleted");
                    _ = self.state.leftover.insert(epoch);
                }
                Err(e) => {
                    warn!("deleting leftover repository epoch {epoch}: {e:#}");
                    _ = self.state.leftover.insert(epoch);
                }
            }
        }
        if let Err(e) = self.save_state() {
            warn!("saving sync state: {e:#}");
        }
    }

    fn check_membership(&self) -> Result<()> {
        let me = self.device_key();
        let members = self.state.devices.members();
        if members.valid.contains_key(&me) {
            return Ok(());
        }
        if members.revoked.contains_key(&me) {
            bail!(Membership::Revoked);
        }
        bail!(Membership::NotApproved)
    }

    #[must_use]
    pub fn state(&self) -> &State {
        &self.state
    }

    #[must_use]
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    fn settings_on(&self) -> Option<&SettingsSetup> {
        self.settings.as_ref().filter(|_| self.dormant.is_none())
    }

    /// Where a tree path lives on disk: settings under home, everything else
    /// in the folder. `None` for settings while settings sync is off.
    fn local(&self, path: &Path) -> Option<PathBuf> {
        if path.components().next() == Some(Component::Normal(OsStr::new(".omacloud"))) {
            if let Ok(name) = path.strip_prefix(PACKAGES) {
                return self.settings.as_ref().map(|s| s.packages.join(name));
            }
            if let Ok(name) = path.strip_prefix(SECRETS) {
                return self.settings.as_ref().map(|s| s.secrets.join(name));
            }
            if let Ok(name) = path.strip_prefix(CHOICES) {
                return self.choices.as_ref().map(|d| d.join(name));
            }
            if let Ok(rest) = path.strip_prefix(MERGED) {
                return self.settings_on().map(|s| s.merged.join("synced").join(rest));
            }
            // this computer's own settings are in home; others' stay in the cloud
            if path.starts_with(MACHINES) {
                let rest = path.strip_prefix(self.own_machine()).ok()?;
                return self.settings_on().map(|s| s.home.join(rest));
            }
            if let Ok(rest) = path.strip_prefix(SETTINGS) {
                return self.settings_on().map(|s| s.home.join(rest));
            }
        }
        Some(self.on_disk(path))
    }

    /// Whether a tree path is out of sync's reach: ignored in the folder,
    /// reserved, or a setting outside the manifest's shared tier.
    fn excluded(&self, path: &Path, is_dir: bool) -> bool {
        let mut comps = path.components();
        let Some(Component::Normal(first)) = comps.next() else {
            return true;
        };
        if !comps.all(|c| matches!(c, Component::Normal(_))) {
            return true;
        }
        if first == OsStr::new(".omacloud") {
            // package lists: one file per device, whatever the dotfiles do
            if let Ok(name) = path.strip_prefix(PACKAGES) {
                return self.settings.is_none()
                    || is_dir
                    || name.components().count() != 1
                    || name.extension().is_none_or(|e| e != "txt");
            }
            // what each computer chose to sync, likewise
            if let Ok(name) = path.strip_prefix(CHOICES) {
                return self.choices.is_none()
                    || is_dir
                    || name.components().count() != 1
                    || name.extension().is_none_or(|e| e != "json");
            }
            // sealed secrets bundles, likewise
            if let Ok(name) = path.strip_prefix(SECRETS) {
                return self.settings.is_none()
                    || is_dir
                    || name.components().count() != 1
                    || name.extension().is_none_or(|e| e != "sealed");
            }
            // merged documents: `<group>/.../<doc>.json`
            if let Ok(rest) = path.strip_prefix(MERGED) {
                return self.settings_on().is_none()
                    || is_dir
                    || rest.components().count() < 2
                    || rest.extension().is_none_or(|e| e != "json");
            }
            // each computer's own settings: only this one's, as the manifest
            // names them; another computer's are kept for it, never written here
            if let Ok(rest) = path.strip_prefix(MACHINES) {
                return self.settings_on().is_none_or(|s| {
                    is_dir
                        || rest
                            .strip_prefix(self.device_key())
                            .ok()
                            .filter(|r| !r.as_os_str().is_empty())
                            .is_none_or(|r| !s.manifest.is_machine(r) || settings::via_link(&s.home, r))
                });
            }
            if let Ok(rest) = path.strip_prefix(SETTINGS) {
                // settings are files the manifest shares; directories under
                // home are never managed
                return self
                    .settings_on()
                    .is_none_or(|s| is_dir || !s.manifest.is_shared(rest) || s.manifest.through_link(&s.home, rest));
            }
            return true;
        }
        (self.folders.is_some() && !self.synced.contains(&*first.to_string_lossy()))
            || self
                .folders
                .as_ref()
                .is_some_and(|f| f.exclude.iter().any(|x| path.starts_with(x)))
            || self.held.iter().any(|x| path.starts_with(x))
            || self.ignores.is_ignored(path, is_dir)
    }

    /// Record this device's package list (see `omacloud restore --packages`), if it
    /// changed. It syncs with the next sync.
    ///
    /// # Errors
    ///
    /// If settings sync is off, or the file can't be written.
    pub fn update_package_list(&mut self, list: &str) -> Result<bool> {
        let s = self.settings.as_ref().ok_or_else(|| anyhow!("settings sync is off"))?;
        anyhow::ensure!(is_single_name(&self.device), "invalid device name `{}`", self.device);
        let name = format!("{}.txt", self.device);
        let dest = s.packages.join(&name);
        if fs::read_to_string(&dest).is_ok_and(|old| old == list) {
            return Ok(false);
        }
        fs::create_dir_all(&s.packages)?;
        write_atomic(&dest, list.as_bytes(), Some(0o644), false)?;
        _ = self.pending.insert(Path::new(PACKAGES).join(name));
        Ok(true)
    }

    /// Record what syncs on this computer, for the others to show; it syncs
    /// with the next sync, when it changed.
    ///
    /// # Errors
    ///
    /// If the file can't be written.
    pub fn record_choices(&mut self, choices: &Value) -> Result<()> {
        let Some(dir) = self.choices.clone() else {
            return Ok(());
        };
        let name = format!("{}.json", self.device_key());
        let dest = dir.join(&name);
        let text = serde_json::to_string_pretty(choices)? + "\n";
        let changed = fs::read_to_string(&dest).ok().is_none_or(|old| old != text);
        if changed {
            fs::create_dir_all(&dir)?;
            replace_file(&dest, text.as_bytes())?;
        }
        // or written by `omacloud choose` since the last sync finished: that
        // run's engine is gone, so this one pushes it
        let since = || {
            fs::metadata(&dest)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .is_some_and(|t| t.as_secs() >= self.state.synced_at)
        };
        if changed || since() {
            _ = self.pending.insert(Path::new(CHOICES).join(name));
        }
        Ok(())
    }

    /// What each computer recorded as syncing on it (see
    /// [`Engine::record_choices`]), by device key, as of the last sync.
    #[must_use]
    pub fn choices(&self) -> BTreeMap<String, Value> {
        let Some(dir) = &self.choices else {
            return BTreeMap::new();
        };
        let Ok(entries) = fs::read_dir(dir) else {
            return BTreeMap::new();
        };
        entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let key = name.strip_suffix(".json")?.to_string();
                let value = serde_json::from_slice(&fs::read(e.path()).ok()?).ok()?;
                Some((key, value))
            })
            .collect()
    }

    /// Store this device's sealed secrets bundle; it syncs with the next
    /// sync, replacing the one saved before.
    ///
    /// # Errors
    ///
    /// If settings sync is off, or the file can't be written.
    pub fn put_secrets(&mut self, sealed: &[u8]) -> Result<()> {
        let s = self.settings.as_ref().ok_or_else(|| anyhow!("settings sync is off"))?;
        anyhow::ensure!(is_single_name(&self.device), "invalid device name `{}`", self.device);
        let name = format!("{}.sealed", self.device);
        fs::create_dir_all(&s.secrets)?;
        write_private(&s.secrets.join(&name), sealed)?;
        _ = self.pending.insert(Path::new(SECRETS).join(name));
        Ok(())
    }

    /// The devices with a secrets bundle, as of the last sync.
    #[must_use]
    pub fn secrets_devices(&self) -> Vec<String> {
        let Some(s) = self.settings.as_ref() else {
            return Vec::new();
        };
        let mut out: Vec<String> = fs::read_dir(&s.secrets)
            .map(|it| {
                it.flatten()
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        name.strip_suffix(".sealed")
                            .filter(|n| !n.starts_with('.'))
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }

    /// `device`'s sealed secrets bundle, as of the last sync.
    ///
    /// # Errors
    ///
    /// If settings sync is off or there is no bundle from `device`.
    pub fn secrets_of(&self, device: &str) -> Result<Vec<u8>> {
        let s = self.settings.as_ref().ok_or_else(|| anyhow!("settings sync is off"))?;
        anyhow::ensure!(is_single_name(device), "invalid device name `{device}`");
        fs::read(s.secrets.join(format!("{device}.sealed"))).with_context(|| format!("no secrets bundle from {device}"))
    }

    /// Settings currently held for conflict resolution (in-memory only, no disk/nmcli I/O).
    #[must_use]
    pub fn held_settings(&self) -> Vec<PathBuf> {
        self.state
            .held
            .keys()
            .filter_map(|p| self.home_rest(p).map(Path::to_path_buf))
            .collect()
    }

    /// A readable unified diff between this computer's file and the parked remote version
    /// for a held setting conflict (`rel` relative to home).
    #[must_use]
    pub fn held_diff(&self, rel: &Path) -> Option<String> {
        let own = self.setting_path(rel);
        let tree_path = if self.state.held.contains_key(&own) {
            own
        } else {
            let shared = Path::new(SETTINGS).join(rel);
            if self.state.held.contains_key(&shared) {
                shared
            } else {
                self.own_machine().join(rel)
            }
        };
        let parked = self.state.held.get(&tree_path)?;
        let local_path = self.local(&tree_path)?;
        let read_capped = |p: &Path| -> Option<String> {
            let bytes = fs::read(p).ok()?;
            if bytes.len() > 64 * 1024 || bytes.contains(&0) {
                return None;
            }
            String::from_utf8(bytes).ok()
        };
        let mine = read_capped(&local_path)?;
        let theirs = read_capped(parked)?;
        Some(unified_diff(&mine, &theirs))
    }

    /// This computer's own settings files (manifest scan only, no group/nmcli I/O).
    #[must_use]
    pub fn own_settings(&self) -> Vec<PathBuf> {
        let dormant = self.settings.as_ref().and_then(|s| s.manifest.dormant(&s.home));
        match (&self.settings, &dormant) {
            (Some(s), None) => s.manifest.machine_files(&s.home),
            _ => Vec::new(),
        }
    }

    /// Settings sync on this device.
    #[must_use]
    pub fn settings_status(&self) -> SettingsStatus {
        let dormant = self.settings.as_ref().and_then(|s| s.manifest.dormant(&s.home));
        let held = self.held_settings();
        let groups = match (&self.settings, &dormant) {
            (Some(s), None) => self.groups_status(s, &held),
            _ => Vec::new(),
        };
        let own = match (&self.settings, &dormant) {
            (Some(s), None) => s.manifest.machine_files(&s.home),
            _ => Vec::new(),
        };
        SettingsStatus {
            on: self.settings.is_some(),
            dormant,
            held,
            own,
            groups,
        }
    }

    /// The shell's and apps' setting files, then each merged group.
    fn groups_status(&self, s: &SettingsSetup, held: &[PathBuf]) -> Vec<Item> {
        let files = s.manifest.shared_files(&s.home);
        let linked = s.manifest.linked(&s.home);
        let mut out = Vec::new();
        for (group, title, what) in [
            (
                "shell",
                "Shell and dotfiles",
                "bash, fish, git, Neovim, herdr and the like",
            ),
            (
                "agents",
                "AI agents",
                "Claude Code, Codex, opencode and others: settings, instructions, skills",
            ),
            (
                "apps",
                "Desktop and apps",
                "Hyprland bindings, look and feel, terminals",
            ),
        ] {
            let n = files.iter().filter(|p| settings::group_of(p) == group).count();
            let h = held.iter().filter(|p| settings::group_of(p) == group).count();
            out.push(Item {
                group: group.into(),
                title: title.into(),
                state: if h > 0 { "conflict" } else { "synced" }.into(),
                detail: if h > 0 {
                    format!("{h} changed here and on another computer: choose which to keep")
                } else {
                    format!("{n} file{} ({what})", if n == 1 { "" } else { "s" })
                },
                install: Vec::new(),
                not_synced: linked
                    .iter()
                    .filter(|p| settings::group_of(p) == group)
                    .map(|p| format!("~/{}: a link, left as it is", p.display()))
                    .collect(),
                scope: String::new(),
            });
        }
        let mut failed: Vec<(String, String)> = Vec::new();
        for g in &s.groups {
            let mut waiting = Vec::new();
            for doc in g.docs() {
                let rel = Path::new(g.name()).join(&doc);
                let copies = merged::read(&s.merged.join("synced").join(&rel))
                    .and_then(|mirror| Ok((mirror, merged::read(&s.merged.join("applied").join(&rel))?)));
                let (mirror, applied) = match copies {
                    Ok((Some(mirror), applied)) => (mirror, applied),
                    Ok((None, _)) => continue,
                    Err(e) => {
                        failed.push((rel.to_string_lossy().into_owned(), format!("{e:#}")));
                        continue;
                    }
                };
                let failure = merged::read(&s.merged.join("failed").join(&rel))
                    .ok()
                    .flatten()
                    .filter(|f| f.get("mirror") == Some(&mirror))
                    .and_then(|f| f.get("error").and_then(Value::as_str).map(str::to_string));
                if let Some(error) = failure {
                    failed.push((rel.to_string_lossy().into_owned(), error));
                } else if waits(s, g.as_ref(), &doc, &mirror, applied.as_ref()) {
                    let why = g.busy(&doc).unwrap_or_else(|| "next sync".into());
                    waiting.push((doc, why));
                } else if let Some(refused) = merged::read(&s.merged.join("tried").join(&rel))
                    .ok()
                    .flatten()
                    .and_then(|t| t.get("refused").and_then(Value::as_str).map(str::to_string))
                    .filter(|_| g.pending(&doc, &mirror, applied.as_ref()))
                {
                    waiting.push((doc, format!("refused: {refused}")));
                }
            }
            out.extend(g.status(&s.merged.join("synced").join(g.name()), &waiting));
        }
        // writes that keep failing for now: said, with the error
        for i in out.iter_mut().filter(|i| !i.scope.is_empty()) {
            for (doc, error) in failed.iter().filter(|(d, _)| d.starts_with(&i.scope)) {
                i.state = "failed".into();
                let what = doc.rsplit('/').next().unwrap_or(doc).trim_end_matches(".json");
                i.detail
                    .push_str(&format!("; {what} couldn't sync: {error} (trying again)"));
            }
        }
        // edits made on two computers that a merge settled lately, on any
        // computer: the one whose edit gave way sees it too
        let settled = settled(&s.merged.join("synced").join(CONFLICTS));
        for i in out.iter_mut().filter(|i| !i.scope.is_empty()) {
            let mine: Vec<&Settled> = settled.iter().filter(|c| c.doc.starts_with(&i.scope)).collect();
            let Some(latest) = mine.last() else { continue };
            if matches!(i.state.as_str(), "synced" | "new") {
                i.state = "settled".into();
            }
            i.detail.push_str(&format!(
                "; {} edit{} made on two computers settled this week (latest: {})",
                mine.len(),
                if mine.len() == 1 { "" } else { "s" },
                latest.text
            ));
        }
        fold_agents(&mut out);
        // nothing has synced yet: nothing is in sync
        if self.state.synced_at == 0 {
            for i in out.iter_mut().filter(|i| i.state == "synced") {
                i.state = "new".into();
            }
        }
        out
    }

    /// Read each merged group's documents from its app, and merge what
    /// changed here into the synced copy, which the next push sends.
    fn capture_merged(&mut self) {
        self.merged_dirty = false;
        let Some(s) = self.settings_on().cloned() else {
            return;
        };
        self.apps_touched.clear();
        let due = self.due_now.clone();
        for g in s.groups.iter().filter(|g| due.contains(g.name())) {
            for doc in g.docs() {
                if let Err(e) = self.capture_doc(&s, g.as_ref(), &doc) {
                    warn!("reading {} {doc}: {e:#}", g.name());
                }
            }
        }
    }

    /// Look at the apps after they wrote files that may matter, at most
    /// once a minute (Chromium rewrites `Preferences` constantly): a
    /// document that changed is pushed, and what waited for an app to
    /// allow writing (Chromium closed) syncs now. A look costs no network.
    pub fn look_at_apps(&mut self) {
        if self.apps_touched.is_empty() || self.apps_looked.is_some_and(|t| t.elapsed() < APPS_LOOK) {
            return;
        }
        self.apps_looked = Some(Instant::now());
        self.refresh_dormant();
        let Some(s) = self.settings_on().cloned() else {
            return;
        };
        // only the apps whose files changed (Wi-Fi's look costs a call to
        // NetworkManager per network; it waits for a sync)
        let touched = std::mem::take(&mut self.apps_touched);
        for g in s.groups.iter().filter(|g| touched.contains(g.name())) {
            for doc in g.docs() {
                if let Err(e) = self.capture_doc(&s, g.as_ref(), &doc) {
                    warn!("reading {} {doc}: {e:#}", g.name());
                }
                let rel = Path::new(g.name()).join(&doc);
                // one that can't be read was said just above
                let mirror = merged::read(&s.merged.join("synced").join(&rel)).ok().flatten();
                let applied = merged::read(&s.merged.join("applied").join(&rel)).ok().flatten();
                if mirror.is_some_and(|m| waits(&s, g.as_ref(), &doc, &m, applied.as_ref())) && g.busy(&doc).is_none() {
                    self.merged_dirty = true;
                }
            }
        }
    }

    /// Capture one document; a change here merges into the synced copy.
    /// Returns what the app holds now, `None` if it can't be read now.
    fn capture_doc(&mut self, s: &SettingsSetup, g: &dyn Group, doc: &str) -> Result<Option<Value>> {
        let rel = Path::new(g.name()).join(doc);
        let (mirror_path, applied_path) = (s.merged.join("synced").join(&rel), s.merged.join("applied").join(&rel));
        let applied = merged::read(&applied_path)?;
        let Some(now) = g.capture(doc, applied.as_ref())? else {
            return Ok(None);
        };
        if applied.as_ref() == Some(&now) {
            return Ok(Some(now));
        }
        let mirror = merged::read(&mirror_path)?;
        let next = match &mirror {
            None => now.clone(),
            Some(m) => {
                let r = g.merge(doc, applied.as_ref(), &now, m);
                self.record_conflicts(s, &rel, &r.conflicts);
                r.value
            }
        };
        if mirror.as_ref() != Some(&next) {
            debug!("{} {doc} changed here", g.name());
            merged::write(&mirror_path, &next)?;
            _ = self.pending.insert(Path::new(MERGED).join(&rel));
        }
        merged::write(&applied_path, &now)?;
        Ok(Some(now))
    }

    /// Write what came from other computers into each app that isn't busy;
    /// the rest waits for a later sync. The app is read afresh first, and
    /// anything changed there since the last look merges in rather than
    /// being overwritten; a document that can't be read now isn't written.
    fn apply_merged(&mut self) {
        let Some(s) = self.settings_on().cloned() else {
            return;
        };
        let mut tried = false;
        for g in &s.groups {
            for doc in g.docs() {
                match self.apply_doc(&s, g.as_ref(), &doc) {
                    Ok(Applied::Nothing) => {}
                    Ok(Applied::Done) => {
                        tried = true;
                        info!("{} {doc}: applied changes from other computers", g.name());
                    }
                    Ok(Applied::Held(why)) => debug!("{} {doc}: part waits ({why})", g.name()),
                    Err(e) => {
                        tried = true;
                        warn!("applying {} {doc}: {e:#}", g.name());
                    }
                }
            }
        }
        // a write that failed may have backed something up too
        if tried {
            // their own history: never pushes dotfile backups out
            _ = prune_history(&s.merged.join("backups/history"), KEEP_BACKUPS);
        }
    }

    fn own_bundle_stem(&self) -> String {
        let own_key = self.device_key();
        let dup = self
            .state
            .devices
            .members()
            .valid
            .iter()
            .any(|(k, name)| k != &own_key && name == &self.device);
        crate::git_bundles::bundle_stem(&self.device, &own_key, dup)
    }

    fn refresh_ignores_and_held(&mut self) {
        let ig_stamp = file_stamp(&self.folder.join(crate::ignore::FOLDER_FILE));
        if self.ignores_stamp != Some(ig_stamp)
            && let Ok(ig) = Ignores::load(&self.folder, &self.ignore_rules)
        {
            self.ignores = ig;
            self.ignores_stamp = Some(ig_stamp);
        }
        self.held = self.find_held();
    }

    fn git_bundle_roots(&self) -> Vec<(PathBuf, PathBuf)> {
        let mut out = Vec::new();
        let push_children = |acct_parent: &Path, disk_parent: &Path, out: &mut Vec<(PathBuf, PathBuf)>| {
            let Ok(entries) = fs::read_dir(disk_parent) else {
                return;
            };
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                let rel = if acct_parent.as_os_str().is_empty() {
                    PathBuf::from(&name)
                } else {
                    acct_parent.join(&name)
                };
                if !self.excluded(&rel, true) {
                    out.push((rel, disk_parent.join(&name)));
                }
            }
        };

        if self.folders.is_none() {
            out.push((PathBuf::new(), self.folder.clone()));
            push_children(Path::new(""), &self.folder, &mut out);
        } else {
            for top in &self.synced {
                let rel_top = Path::new(top);
                if !self.excluded(rel_top, true) {
                    let disk_top = self.on_disk(rel_top);
                    out.push((rel_top.to_path_buf(), disk_top.clone()));
                    push_children(rel_top, &disk_top, &mut out);
                } else if self.held.contains(top) {
                    let disk_top = self.on_disk(rel_top);
                    push_children(rel_top, &disk_top, &mut out);
                }
            }
        }
        out
    }

    fn capture_git_repo_at(&mut self, acct_rel: &Path) -> bool {
        self.refresh_ignores_and_held();
        let stem = self.own_bundle_stem();
        let disk = if acct_rel.as_os_str().is_empty() {
            self.folder.clone()
        } else {
            self.on_disk(acct_rel)
        };
        let captured = crate::git_bundles::capture_repo(&disk, &stem);
        crate::git_bundles::note_problem(&disk, Step::Capture, captured.as_ref().err());
        match captured {
            Ok(Some(bundle_disk)) => {
                if let Ok(rel_disk) = bundle_disk.strip_prefix(&self.folder)
                    && let Some(acct_bundle) = self.synced_path(rel_disk)
                {
                    _ = self.pending.insert(acct_bundle);
                    return true;
                }
                false
            }
            Ok(None) => false,
            Err(e) => {
                warn!("capturing git bundle in {}: {e:#}", disk.display());
                false
            }
        }
    }

    fn capture_git_bundles(&mut self) {
        self.refresh_ignores_and_held();
        let stem = self.own_bundle_stem();
        for (_, disk) in self.git_bundle_roots() {
            let captured = crate::git_bundles::capture_repo(&disk, &stem);
            crate::git_bundles::note_problem(&disk, Step::Capture, captured.as_ref().err());
            match captured {
                Ok(Some(bundle_disk)) => {
                    if let Ok(rel_disk) = bundle_disk.strip_prefix(&self.folder)
                        && let Some(acct_bundle) = self.synced_path(rel_disk)
                    {
                        _ = self.pending.insert(acct_bundle);
                    }
                }
                Ok(None) => {}
                Err(e) => warn!("capturing git bundle in {}: {e:#}", disk.display()),
            }
        }
    }

    /// The synced repositories whose Git history the last sync could not
    /// carry, each with why.
    pub fn git_problems(&mut self) -> Vec<(PathBuf, String)> {
        self.refresh_ignores_and_held();
        let roots = self.git_bundle_roots();
        roots
            .into_iter()
            .flat_map(|(_, disk)| {
                let problems = crate::git_bundles::problems(&disk);
                problems.into_iter().map(move |p| (disk.clone(), p))
            })
            .collect()
    }

    fn apply_git_bundles(&mut self) {
        self.refresh_ignores_and_held();
        let stem = self.own_bundle_stem();
        for (_, disk) in self.git_bundle_roots() {
            let applied = crate::git_bundles::apply_repo(&disk, &stem);
            crate::git_bundles::note_problem(&disk, Step::Apply, applied.as_ref().err());
            if let Err(e) = applied {
                warn!("applying git bundles in {}: {e:#}", disk.display());
            }
        }
    }

    fn apply_doc(&mut self, s: &SettingsSetup, g: &dyn Group, doc: &str) -> Result<Applied> {
        let rel = Path::new(g.name()).join(doc);
        let (mirror_path, applied_path) = (s.merged.join("synced").join(&rel), s.merged.join("applied").join(&rel));
        let initial_mirror = merged::read(&mirror_path)?;
        // a part held back (a network in use) is tried again when the app
        // is due a look, or at once when something newer came
        if let Some(held) = self.held_docs.get(&rel)
            && !self.due_now.contains(g.name())
            && initial_mirror.as_ref() == Some(held)
        {
            return Ok(Applied::Nothing);
        }
        let initial_applied = merged::read(&applied_path)?;
        // a write that failed waits longer each time, while nothing changes
        let failed_path = s.merged.join("failed").join(&rel);
        if let Ok(Some(f)) = merged::read(&failed_path)
            && f.get("mirror") == initial_mirror.as_ref()
            && f.get("applied") == Some(initial_applied.as_ref().unwrap_or(&Value::Null))
            && f.get("next").and_then(Value::as_u64).is_some_and(|n| unix_now() < n)
        {
            return Ok(Applied::Nothing);
        }
        let waits =
            |mirror: Option<&Value>, applied: Option<&Value>| mirror.is_some_and(|m| waits(s, g, doc, m, applied));
        if !waits(initial_mirror.as_ref(), initial_applied.as_ref()) {
            return Ok(Applied::Nothing);
        }
        if let Some(why) = g.busy(doc) {
            debug!("{} {doc}: changes wait ({why})", g.name());
            return Ok(Applied::Nothing);
        }
        g.forget();
        if self.capture_doc(s, g, doc)?.is_none() {
            debug!("{} {doc}: not readable now; changes wait", g.name());
            return Ok(Applied::Nothing);
        }
        let (mirror, applied) = (merged::read(&mirror_path)?, merged::read(&applied_path)?);
        let Some(mirror) = mirror.filter(|m| waits(Some(m), applied.as_ref())) else {
            return Ok(Applied::Nothing);
        };
        let result = g.apply(doc, &mirror, applied.as_ref(), &s.merged.join("backups"));
        g.forget();
        let now = g.capture(doc, applied.as_ref())?;
        if let Some(now) = &now {
            merged::write(&applied_path, now)?;
        }
        let tried_path = s.merged.join("tried").join(&rel);
        let held = g.held(doc);
        if held.is_some() {
            _ = self.held_docs.insert(rel.clone(), mirror.clone());
        } else {
            _ = self.held_docs.remove(&rel);
        }
        match &result {
            Err(e) if e.downcast_ref::<merged::Refused>().is_none() => {
                let before = merged::read(&failed_path)
                    .ok()
                    .flatten()
                    .filter(|f| f.get("mirror") == Some(&mirror));
                let attempts = before
                    .and_then(|f| f.get("attempts").and_then(Value::as_u64))
                    .unwrap_or(0)
                    + 1;
                // once at the next sync (Chromium may just have opened),
                // then longer each time
                let wait = match attempts {
                    1 => 0,
                    n => (RETRY << (n - 2).min(8)).min(MAX_RETRY),
                };
                merged::write(
                    &failed_path,
                    &serde_json::json!({
                        "mirror": mirror, "applied": now.clone().unwrap_or(Value::Null),
                        "attempts": attempts, "next": unix_now() + wait, "error": format!("{e:#}"),
                    }),
                )?;
            }
            _ => _ = fs::remove_file(&failed_path),
        }
        match (&result, held) {
            // something waits for the app (a network in use): never
            // recorded, so it goes through once it can
            (_, Some(why)) => {
                _ = fs::remove_file(&tried_path);
                result.map(|()| Applied::Held(why))
            }
            // what the app took of it: the same again is never written
            // again (an engine Chromium keeps as the default, a network
            // this computer can't take) until something changes
            (Ok(()), None) => {
                merged::write(&tried_path, &serde_json::json!({ "mirror": mirror, "applied": now }))?;
                Ok(Applied::Done)
            }
            // the app said no (NetworkManager turned a change down):
            // likewise; anything else (Chromium opened meanwhile, a full
            // disk) is tried again
            (Err(e), None) => {
                if let Some(r) = e.downcast_ref::<merged::Refused>() {
                    merged::write(
                        &tried_path,
                        &serde_json::json!({ "mirror": mirror, "applied": now, "refused": r.to_string() }),
                    )?;
                }
                result.map(|()| Applied::Done)
            }
        }
    }

    /// Edits made on two computers that a merge settled: in a log beside the
    /// backups, and in this computer's record in the synced tree, which
    /// every computer's status reads (the daemon's log says only how many).
    fn record_conflicts(&mut self, s: &SettingsSetup, rel: &Path, lines: &[String]) {
        if lines.is_empty() {
            return;
        }
        info!(
            "{}: {} edit(s) made on two computers settled, this computer's kept",
            rel.display(),
            lines.len()
        );
        let lines: Vec<String> = lines.iter().map(|l| l.replace(merged::ME, &self.device)).collect();
        let stamp = Timestamp::now()
            .to_zoned(TimeZone::system())
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string();
        let log = s.merged.join("conflicts.log");
        let written = private_dirs(&s.merged, &s.merged).and_then(|()| {
            let mut f = fs::OpenOptions::new().create(true).append(true).open(&log)?;
            for l in &lines {
                writeln!(f, "{stamp} {}: {l}", rel.display())?;
            }
            Ok(())
        });
        // the record that syncs: retained for the version window (no count cap,
        // so a burst in one group never undercounts or evicts another group's notices)
        let name = Path::new(CONFLICTS).join(format!("{}.json", self.device));
        let path = s.merged.join("synced").join(&name);
        let now = unix_now();
        let kept = merged::read(&path).and_then(|v| {
            Ok(v.map(serde_json::from_value::<Vec<Settled>>)
                .transpose()?
                .unwrap_or_default())
        });
        let mut record = match kept {
            Ok(record) => record,
            Err(e) => {
                warn!("this computer's record of merge conflicts is left as it is: {e:#}");
                return;
            }
        };
        record.retain(|c| now.saturating_sub(c.at) < crate::VERSIONS_KEPT.as_secs());
        record.extend(lines.iter().map(|l| Settled {
            at: now,
            doc: rel.to_string_lossy().into_owned(),
            text: l.clone(),
        }));
        let synced = serde_json::to_value(&record)
            .map_err(anyhow::Error::from)
            .and_then(|v| merged::write(&path, &v));
        if let Err(e) = written {
            warn!("recording merge conflicts log failed: {e:#}");
        }
        if let Err(e) = synced {
            warn!("recording synced merge conflicts failed: {e:#}");
        }
        _ = self.pending.insert(Path::new(MERGED).join(name));
    }

    /// Directories a watcher should watch for settings, and whether
    /// recursively (a manifest's `**` entry) or not.
    #[must_use]
    pub fn settings_watch_dirs(&self) -> Vec<(PathBuf, bool)> {
        self.settings_on()
            .map(|s| {
                let mut dirs = s.manifest.watch_dirs(&s.home);
                dirs.extend(s.groups.iter().flat_map(|g| g.watch_dirs()).map(|d| (d, false)));
                dirs
            })
            .unwrap_or_default()
    }

    /// Settle a setting that changed on both sides: keep this device's
    /// version, or take the other one. `path` is relative to home.
    ///
    /// # Errors
    ///
    /// If the setting isn't held, or files can't be written.
    pub fn resolve_setting(&mut self, path: &Path, keep_remote: bool) -> Result<()> {
        self.alone(|e| e.resolve_setting_alone(path, keep_remote))
    }

    fn resolve_setting_alone(&mut self, path: &Path, keep_remote: bool) -> Result<()> {
        let own = self.setting_path(path);
        let tree_path = if self.state.held.contains_key(&own) {
            own
        } else {
            Path::new(SETTINGS).join(path)
        };
        let parked = self
            .state
            .held
            .remove(&tree_path)
            .ok_or_else(|| anyhow!("{} is not waiting to be resolved", path.display()))?;
        if keep_remote {
            let dest = self.local(&tree_path).ok_or_else(|| anyhow!("settings sync is off"))?;
            self.back_up(&tree_path)?;
            fs::create_dir_all(dest.parent().ok_or_else(|| anyhow!("bad path"))?)?;
            replace_file(&dest, &fs::read(&parked)?)?;
        }
        _ = fs::remove_file(&parked);
        // where it syncs now: shared, or this computer's own if each keeps
        // its own (the other computers' version then stays shared)
        _ = self.pending.insert(self.setting_path(path));
        self.save_state()
    }

    /// The latest version holding the own settings of a computer named
    /// `from` (another one): its seq and the folder. A computer removed
    /// from the account left them only in the history.
    fn find_machine(&mut self, from: &str) -> Result<Option<(u64, PathBuf, BTreeSet<PathBuf>)>> {
        self.refresh_devices()?;
        let me = self.device_key();
        let members = self.state.devices.members();
        let named = |m: &BTreeMap<String, String>| -> Vec<String> {
            m.iter()
                .filter(|(k, name)| *name == from && **k != me)
                .map(|(k, _)| k.clone())
                .collect()
        };
        let (current, removed) = (named(&members.valid), named(&members.revoked));
        let heads = self.verified_history()?;
        let repo = self.latest_repo()?;
        // a member's own are as the latest version has them, gone or not; a
        // removed computer's are in the history only
        let history = self.kept_history(&repo, &heads)?;
        let latest: Vec<_> = history.last().cloned().into_iter().collect();
        let searches = [(current, latest), (removed, history)];
        for (keys, history) in searches {
            for (head, snap) in history.into_iter().rev() {
                for key in &keys {
                    let theirs = Path::new(MACHINES).join(key);
                    let files = files_under(&repo, Some(snap.tree), &theirs)?;
                    if !files.is_empty() {
                        return Ok(Some((head.seq, theirs, files)));
                    }
                }
            }
        }
        Ok(None)
    }

    /// The files the computer named `from` backed up only that sync here
    /// (relative to home): this computer must choose them backed up only
    /// before taking its place (see [`Engine::take_machine_files`]).
    ///
    /// # Errors
    ///
    /// On repository errors, or with settings sync off.
    pub fn files_to_back_up_for(&mut self, from: &str) -> Result<Vec<PathBuf>> {
        let manifest = self
            .settings_on()
            .ok_or_else(|| anyhow!("settings sync is off"))?
            .manifest
            .clone();
        let Some((_, _, files)) = self.find_machine(from)? else {
            return Ok(Vec::new());
        };
        Ok(files
            .into_iter()
            .filter(|p| manifest.can_keep(p) && !manifest.is_machine(p))
            .collect())
    }

    /// Bring the own settings of the computer named `from` here, for a
    /// computer taking its place: each one this computer's manifest has as
    /// its own is written into home as it was last (what was here is backed
    /// up first), then syncs as this computer's. Keep shared files first
    /// (see [`Engine::files_to_back_up_for`]), so none is pushed as shared.
    /// Returns the files taken, relative to home.
    ///
    /// # Errors
    ///
    /// On repository or I/O errors, or with settings sync off.
    pub fn take_machine_files(&mut self, from: &str) -> Result<Vec<PathBuf>> {
        let s = self.settings_on().ok_or_else(|| anyhow!("settings sync is off"))?;
        let (home, manifest) = (s.home.clone(), s.manifest.clone());
        let Some((seq, theirs, files)) = self.find_machine(from)? else {
            return Ok(Vec::new());
        };
        let mut taken = Vec::new();
        for rest in files {
            if !manifest.is_machine(&rest) || settings::via_link(&home, &rest) {
                continue;
            }
            self.back_up(&Path::new(SETTINGS).join(&rest))?;
            self.restore_version(&theirs.join(&rest), seq, &home.join(&rest))?;
            _ = self.pending.insert(self.setting_path(&rest));
            taken.push(rest);
        }
        Ok(taken)
    }

    /// Copy a setting aside before a pull replaces or deletes it.
    fn back_up(&self, path: &Path) -> Result<()> {
        let (Some(s), Some(rest)) = (self.settings_on(), self.home_rest(path)) else {
            return Ok(());
        };
        let src = s.home.join(rest);
        if !src.is_file() {
            return Ok(());
        }
        let stamp = Timestamp::now()
            .to_zoned(TimeZone::system())
            .strftime("%Y%m%d-%H%M%S")
            .to_string();
        let history = s.backups.join("history");
        let dest = history.join(stamp).join(rest);
        private_dirs(&s.backups, dest.parent().ok_or_else(|| anyhow!("bad path"))?)?;
        fs::copy(&src, &dest)?;
        prune_history(&history, KEEP_BACKUPS)
    }

    /// Mark paths as possibly changed: absolute under the folder or (for
    /// settings) under home, or relative to the folder.
    /// Returns whether any of them matters: a path that syncs, or an app's
    /// file worth a look. The rest (a browser's journals, say) need nothing,
    /// not even a look at the storage.
    pub fn notice(&mut self, paths: impl IntoIterator<Item = PathBuf>) -> bool {
        let mut relevant = false;
        for p in paths {
            let concern = self.settings_on().and_then(|s| {
                s.groups
                    .iter()
                    .map(|g| (g.name().to_string(), g.concerns(&p)))
                    .find(|(_, c)| *c != Concern::No)
            });
            if let Some((group, concern)) = concern {
                relevant = true;
                _ = self.apps_touched.insert(group);
                if concern == Concern::Now {
                    // a look now, whenever the last one was
                    self.apps_looked = None;
                }
                continue;
            }
            // (home can be both the folder and where settings live)
            let rel = if let Some(rel) = p.strip_prefix(&self.folder).ok().and_then(|rel| self.synced_path(rel)) {
                rel
            } else if let Some(rest) = self.settings_on().and_then(|s| p.strip_prefix(&s.home).ok()) {
                self.setting_path(rest)
            } else {
                p
            };
            if let Some(repo_rel) = crate::git_bundles::git_ref_repo_parent(&rel) {
                let allowed = (repo_rel.as_os_str().is_empty() && self.folders.is_none())
                    || (!repo_rel.as_os_str().is_empty() && !self.excluded(&repo_rel, true));
                if allowed && self.capture_git_repo_at(&repo_rel) {
                    relevant = true;
                }
                continue;
            }
            if rel.as_os_str().is_empty() || rel.is_absolute() || self.excluded(&rel, false) {
                continue;
            }
            // a noisy file waits its turn quietly: nothing to look at now
            if let Some(n) = self.noisy.get_mut(&rel) {
                n.last_change = Instant::now();
                if n.last_push.elapsed() < self.noisy_every {
                    n.waiting = true;
                    continue;
                }
            }
            relevant = true;
            _ = self.pending.insert(rel);
        }
        relevant
    }

    /// Compare every local and every synced path on the next sync, to catch
    /// changes made while no watcher was running. Set on startup.
    pub fn request_rescan(&mut self) {
        self.rescan = true;
    }

    /// The files other devices' pushes wrote here since this was last asked,
    /// for telling the person at this one. `None` when there were none.
    pub fn take_arrived(&mut self) -> Option<Arrived> {
        let arrived = std::mem::take(&mut self.arrived);
        (!arrived.files.is_empty()).then_some(arrived)
    }

    /// Run one sync cycle.
    ///
    /// # Errors
    ///
    /// On I/O and repository errors, when the coordinator serves a history
    /// this device can't verify (see [`crate::head::HeadError`]), and with
    /// [`SyncIncomplete`] if local changes remain unpushed after the per-sync
    /// round bound.
    pub fn sync(&mut self) -> Result<Stats> {
        self.alone(Self::sync_alone)
    }

    /// Pull only internal `.omacloud/` settings, merged configs, package lists,
    /// choices, and sealed secrets from the latest head without walking or
    /// downloading user home folders, and without advancing `state.base`.
    ///
    /// Used by `omacloud restore --machine` so desktop config and packages restore
    /// in seconds while the background daemon streams large home folders after.
    ///
    /// # Errors
    ///
    /// On storage, verification, or disk errors.
    pub fn pull_settings_first(&mut self) -> Result<usize> {
        self.alone(Self::pull_settings_first_alone)
    }

    fn pull_settings_first_alone(&mut self) -> Result<usize> {
        self.clean_leftovers();
        self.refresh_dormant();
        self.state.logs = self.coord.look_ahead(&self.state.logs)?;
        let head = self.read_account();
        self.coord.look_again();
        let Some(head) = head? else {
            return Ok(0);
        };
        let epoch = self.secret()?.0;
        if head.epoch > epoch {
            bail!(EpochError::Pending { epoch: head.epoch });
        }
        let repo = self.latest_repo()?;
        let trees = Trees::new(&repo);
        let id = self
            .snapshot_now(&head)
            .ok_or_else(|| anyhow!("snapshot of head {} is not in this epoch", head.seq))?;
        let snap = repo
            .get_snapshots(&[id.as_str()])?
            .pop()
            .ok_or_else(|| anyhow!("snapshot {id} of head {} missing", head.seq))?;
        if snapshot_hex(&snap.id) != id {
            bail!("snapshot {} does not match head {}", snapshot_hex(&snap.id), head.seq);
        }
        let base_tree = self.base_tree()?;
        let dot = Path::new(".omacloud");
        let base_dot = trees.lookup(base_tree, dot)?.and_then(|n| n.subtree);
        let head_dot = trees.lookup(Some(snap.tree), dot)?.and_then(|n| n.subtree);
        let mut remote = BTreeMap::new();
        let read = |tid: Option<TreeId>| trees.nodes_opt(tid);
        diff_trees(&read, base_dot, head_dot, dot, &mut remote)?;

        let mut local = BTreeMap::new();
        let mut to_check: Vec<(PathBuf, PathBuf, &Node)> = Vec::new();
        for (path, rnode) in &remote {
            let Some(r) = rnode.as_ref() else { continue };
            if !r.is_file() {
                continue;
            }
            if let Some(full) = self.local(path)
                && let Ok(meta) = fs::symlink_metadata(&full)
                && meta.is_file()
            {
                let mut node = Node::new(
                    path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                    NodeType::File,
                    Metadata::default(),
                    None,
                    None,
                );
                node.meta.size = meta.len();
                _ = local.insert(
                    path.clone(),
                    Local::Put {
                        node: Box::new(node),
                        source: None,
                    },
                );
                if meta.len() == r.meta.size {
                    to_check.push((path.clone(), full, r));
                }
            }
        }
        let checked = each_at_once(&to_check, |(_, full, r)| file_matches(&repo, full, r))?;
        let same: BTreeSet<PathBuf> = to_check
            .into_iter()
            .zip(checked)
            .filter(|(_, matched)| *matched)
            .map(|((path, ..), _)| path)
            .collect();

        let (mut deletes, mut writes) = (Vec::new(), Vec::new());
        let mut stats = Stats::default();
        for (path, rnode) in remote {
            let is_dir = rnode.as_ref().is_some_and(Node::is_dir);
            if self.excluded(&path, is_dir)
                || rnode
                    .as_ref()
                    .is_some_and(|n| matches!(n.node_type, NodeType::Symlink { .. }))
            {
                continue;
            }
            if is_setting(&path) || path.starts_with(MERGED) {
                self.pull_setting(
                    &repo,
                    &trees,
                    base_tree,
                    path,
                    rnode,
                    &mut local,
                    &same,
                    &mut writes,
                    &mut deletes,
                    &mut stats,
                )?;
            } else if let Some(r) = rnode
                && !same.contains(&path)
            {
                writes.push((path, r));
            }
        }

        let pulled = writes.len();
        if !writes.is_empty() {
            let _ = self.write_all(&repo, &trees, &writes)?;
            self.reserved.clear();
        }
        self.apply_merged();
        if !writes.is_empty()
            && let Some(s) = self.settings_on()
        {
            sync_filesystem(&s.home)?;
        }
        // Save any held-conflict bookkeeping without advancing `state.base`, so the
        // next full sync still pulls all home folders cleanly.
        self.save_state()?;
        self.park_repo(epoch, Some(head.seq), repo);
        Ok(pulled)
    }

    fn sync_alone(&mut self) -> Result<Stats> {
        self.clean_leftovers();
        self.refresh_dormant();
        // asked once, before this sync's look makes the answer no
        self.due_now = self
            .settings_on()
            .map(|s| {
                s.groups
                    .iter()
                    .filter(|g| g.due())
                    .map(|g| g.name().to_string())
                    .collect()
            })
            .unwrap_or_default();
        self.capture_merged();
        self.capture_git_bundles();
        let (stats, incomplete) = self.sync_rounds()?;
        self.apply_merged();
        self.apply_git_bundles();
        self.tell_synced();
        if incomplete {
            bail!(SyncIncomplete { stats });
        }
        Ok(stats)
    }

    /// Run `f` alone on this computer: holding a lock beside the state until
    /// it returns, so no sync or other change to the state runs meanwhile
    /// (a sync inside `f` doesn't take it again). The daemon and a command run
    /// by hand, both pulling into the same folder, each took the files the
    /// other had just written for changes made here and kept them as conflict
    /// copies; and one saving the state it had read before the other's sync
    /// undid that sync. One that waited starts from the state the other left.
    fn alone<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.locked(true, f)?.context("waited for the lock")
    }

    /// [`Self::alone`], or `Ok(None)` at once, without running `f`, when
    /// `wait` is false and another sync on this computer holds the lock.
    fn locked<T>(&mut self, wait: bool, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<Option<T>> {
        let Some(path) = self.state_path.clone().filter(|_| !self.holding) else {
            return f(self).map(Some);
        };
        let Some(_lock) = self.lock(&path, wait)? else {
            return Ok(None);
        };
        self.holding = true;
        let out = f(self);
        self.holding = false;
        out.map(Some)
    }

    /// Take the lock beside the state at `path` (`None` when it's taken and
    /// `wait` is false), and reload the state if another process wrote it.
    fn lock(&mut self, path: &Path, wait: bool) -> Result<Option<fs::File>> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            fs::create_dir_all(dir)?;
        }
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) if !wait => return Ok(None),
            Err(fs::TryLockError::WouldBlock) => {
                info!("waiting for another sync on this computer to finish");
                lock.lock()?;
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        // Reload state whenever another process wrote state_path since our last read/save,
        // even if the lock wasn't contended when we arrived.
        let disk_stamp = file_stamp(path);
        if disk_stamp.is_some() && disk_stamp != self.state_stamp {
            let bytes = fs::read(path).context("reading sync state")?;
            let state: State = serde_json::from_slice(&bytes).context("reading sync state")?;
            anyhow::ensure!(
                state.devices.root == self.state.devices.root,
                "sync state belongs to another account root"
            );
            self.state = state;
            self.state_stamp = disk_stamp;
            // and the history and warm handles that process may have superseded
            self.history.clear();
            self.opened = None;
            self.base_cache = None;
        }
        Ok(Some(lock))
    }

    /// Tell the coordinator the head this device stands on, when it moved,
    /// so tidying keeps that version. Best effort: a failure only logs, and
    /// the next sync tries again.
    fn tell_synced(&mut self) {
        let Some(seq) = self.state.base.as_ref().map(|b| b.seq) else {
            return;
        };
        if seq == self.state.told_synced {
            return;
        }
        match self.coord.set_synced(&self.device_key(), seq) {
            Ok(()) => {
                self.state.told_synced = seq;
                _ = self.save_state();
            }
            Err(e) => debug!("telling the coordinator what this device synced: {e:#}"),
        }
    }

    fn refresh_dormant(&mut self) {
        let dormant = self.settings.as_ref().and_then(|s| s.manifest.dormant(&s.home));
        if dormant != self.dormant {
            match &dormant {
                Some(why) => warn!("settings sync stands down: {why}"),
                None if self.settings.is_some() => info!("settings sync is on"),
                None => {}
            }
            self.dormant = dormant;
        }
    }

    /// The account's devices, keys and latest head, verified.
    fn read_account(&mut self) -> Result<Option<Head>> {
        // head first, then the index: a writer's index lands before its
        // head, so this index covers every blob the head needs
        self.state.devices.advance(self.coord.as_ref())?;
        self.check_membership()?;
        // Resume any rotation interrupted between `append(head)` and `append_epoch(record)`.
        if let Some(pending) = self.state.pending_rotation.clone() {
            if self.coord.head()?.is_some_and(|h| h.epoch >= pending.epoch) {
                _ = self.coord.append_epoch(&pending)?;
            }
            self.state.pending_rotation = None;
            self.save_state()?;
        }
        self.ensure_key()?;
        self.advance_heads()
    }

    /// Bring the head tracker up to the latest head, keeping the heads it
    /// fetched with the history.
    fn advance_heads(&mut self) -> Result<Option<Head>> {
        let before = self.state.heads.known.clone();
        let floor = self.state.epochs.head_floor();
        let fetched = self
            .state
            .heads
            .catch_up_at(self.coord.as_ref(), &self.state.devices, floor)?;
        self.keep_history(before.as_ref(), &fetched);
        Ok(self.state.heads.known.clone())
    }

    /// Verify a head this computer appended and remember it, with the history.
    fn accept_own_head(&mut self, head: &Head) -> Result<()> {
        let before = self.state.heads.known.clone();
        self.state.heads.accept_own(head, &self.state.devices)?;
        self.keep_history(before.as_ref(), std::slice::from_ref(head));
        Ok(())
    }

    fn sync_rounds(&mut self) -> Result<(Stats, bool)> {
        let mut stats = Stats::default();
        for _ in 0..MAX_ROUNDS {
            // the folder's rules file syncs too, so reread it when it changed
            let ig_stamp = file_stamp(&self.folder.join(crate::ignore::FOLDER_FILE));
            if self.ignores_stamp != Some(ig_stamp) {
                self.ignores = Ignores::load(&self.folder, &self.ignore_rules)?;
                self.ignores_stamp = Some(ig_stamp);
            }
            self.refresh_dormant();
            self.state.logs = self.coord.look_ahead(&self.state.logs)?;
            let head = self.read_account();
            // reads after the sync's own look for themselves
            self.coord.look_again();
            let head = head?;
            let epoch = self.secret()?.0;
            if let Some(h) = head.as_ref().filter(|h| h.epoch > epoch) {
                // a rotation's head lands before its key record
                bail!(EpochError::Pending { epoch: h.epoch });
            }
            let head_seq = head.as_ref().map(|h| h.seq);
            let base_seq = self.state.base.as_ref().map(|b| b.seq);
            let head_moved = head_seq != base_seq;
            // Verify storage config once whenever location, credentials, or key changed.
            let config_known = self
                .repository()
                .ok()
                .and_then(|(spec, secret, _)| spec.mark(&secret.key).ok())
                .is_some_and(|mark| self.state.repo_config.as_ref().is_some_and(|(m, _)| *m == mark));

            // Serve rescans and local-change detection from `base-tree.bin` first,
            // opening `repo` lazily only when there is actual work to do.
            let mut lazy_repo: Option<Repo> = None;
            let cache = self.ensure_base_cache(&mut lazy_repo)?;
            self.refresh_synced_from_cache(&cache);
            self.held = self.find_held();
            let rejoining = self.find_rejoining_from_cache(&cache);
            let scanning = self.rescan || !self.pending.is_empty();
            if scanning {
                self.emit_progress(&SyncProgress {
                    phase: "scanning".into(),
                    ..SyncProgress::default()
                });
            }
            if std::mem::take(&mut self.rescan) {
                self.queue_rescan_from_cache(&cache, &rejoining)?;
            }
            // a held noisy file is a local change all the same: a pull must
            // see it, or another computer's change would write over it
            for (path, _) in self.noisy.iter().filter(|(_, n)| n.waiting) {
                _ = self.pending.insert(path.clone());
            }
            let (mut local, unsure) = self.local_changes_from_cache(&cache, &rejoining)?;

            // When nothing moved remotely, storage config is already verified, and
            // nothing needs content verification, hold back waiting noisy files right
            // here so idle ticks never open `repo`.
            if config_known && !head_moved && unsure.is_empty() && rejoining.is_empty() {
                self.hold_noisy(&mut local);
                if local.is_empty() {
                    self.note_away_from_cache(&cache);
                    drop(cache);
                    self.short = false;
                    self.pending.clear();
                    self.state.synced_at = unix_now();
                    // the device chain may have moved even when no files did
                    self.save_state()?;
                    if let Some(repo) = lazy_repo {
                        self.park_repo(epoch, head_seq, repo);
                    }
                    return Ok((stats, false));
                }
            }

            // Release our temporary Arc before any incremental `update_base_cache`
            // so `Arc::try_unwrap` moves unchanged subtrees in O(1).
            if !head_moved && rejoining.is_empty() {
                self.note_away_from_cache(&cache);
            }
            drop(cache);

            // Lazily open `repo` only now that we have remote changes, local changes,
            // racy/rejoining verifications, or rejoining paths.
            let mut repo = match lazy_repo {
                Some(r) => r,
                None => self.latest_repo()?,
            };
            if !unsure.is_empty() {
                let trees = Trees::new(&repo);
                self.resolve_unsure(&repo, &trees, unsure, &mut local)?;
            }

            if head_moved || !rejoining.is_empty() {
                let head = head.ok_or_else(|| anyhow!("base without a head"))?;
                // Only paths still local after the pull or newly queued by it
                // need re-checking against the new base (not the whole rescan).
                let old_pending = std::mem::take(&mut self.pending);
                {
                    let trees = Trees::new(&repo);
                    if let Err(e) = self.pull(&repo, &trees, &head, &mut local, &rejoining, &mut stats) {
                        self.pending.extend(old_pending);
                        return Err(e);
                    }
                    let new_base = self.base_tree()?;
                    self.update_base_cache(&trees, new_base)?;
                }
                let updated_cache = Arc::clone(self.base_cache.as_ref().expect("updated after pull"));
                self.note_away_from_cache(&updated_cache);
                self.pending.extend(local.into_keys());
                self.save_state()?;
                // now, not only when the sync ends well: the version this
                // computer stands on must be kept even if the rest fails
                self.tell_synced();
                local = if self.pending.is_empty() {
                    BTreeMap::new()
                } else {
                    let (mut post_local, post_unsure) =
                        self.local_changes_from_cache(&updated_cache, &BTreeSet::new())?;
                    if !post_unsure.is_empty() {
                        let trees = Trees::new(&repo);
                        self.resolve_unsure(&repo, &trees, post_unsure, &mut post_local)?;
                    }
                    post_local
                };
                drop(updated_cache);
            }
            // only now: a pull must see every local change, a noisy file's
            // too, or it would write over it
            self.hold_noisy(&mut local);

            if local.is_empty() {
                self.short = false;
                self.pending.clear();
                self.state.synced_at = unix_now();
                // the device chain may have moved even when no files did
                self.save_state()?;
                let cur_seq = self.state.heads.known.as_ref().map(|h| h.seq);
                self.park_repo(epoch, cur_seq, repo);
                return Ok((stats, false));
            }
            // what goes up is about the files' own size: less once
            // compressed and deduplicated, a little more for the records
            let adding: u64 = local
                .values()
                .map(|change| match change {
                    Local::Put { node, source: Some(_) } => node.meta.size,
                    _ => 0,
                })
                .sum();
            let mut deferred = BTreeMap::new();
            let mut push_adding = adding;
            if let Some(room) = self.room
                && adding > room
            {
                // Never deadlock deletions, settings, or small files behind one oversized file.
                let mut push_now = BTreeMap::new();
                let mut files = Vec::new();
                for (path, change) in local {
                    match &change {
                        Local::Delete | Local::Put { source: None, .. } => {
                            _ = push_now.insert(path, change);
                        }
                        Local::Put { node, source: Some(_) } => {
                            files.push((!path.starts_with(".omacloud"), node.meta.size, path, change));
                        }
                    }
                }
                files.sort_by_key(|(is_user_file, size, _, _)| (*is_user_file, *size));
                let mut used = 0u64;
                for (_, size, path, change) in files {
                    if used.saturating_add(size) <= room {
                        used = used.saturating_add(size);
                        _ = push_now.insert(path, change);
                    } else {
                        _ = deferred.insert(path, change);
                    }
                }
                local = push_now;
                push_adding = used;
                self.short = !deferred.is_empty();
                if local.is_empty() {
                    // nothing fits yet: wait for room
                    self.pending.extend(deferred.into_keys());
                    self.save_state()?;
                    let cur_seq = self.state.heads.known.as_ref().map(|h| h.seq);
                    self.park_repo(epoch, cur_seq, repo);
                    return Ok((stats, false));
                }
            } else {
                self.short = false;
            }
            let going: Vec<PathBuf> = local.keys().cloned().collect();
            match self.push(&mut repo, local)? {
                Some((pushed, moved)) => {
                    let new_base = self.base_tree()?;
                    {
                        let trees = Trees::new(&repo);
                        self.update_base_cache(&trees, new_base)?;
                    }
                    let new_seq = self.state.heads.known.as_ref().map(|h| h.seq);
                    self.park_repo(epoch, new_seq, repo);
                    stats.pushed += pushed;
                    self.room = self.room.map(|room| room.saturating_sub(push_adding));
                    self.note_pushed(&going);
                    self.pending = moved;
                    let has_deferred = !deferred.is_empty();
                    self.pending.extend(deferred.into_keys());
                    if self.pending.is_empty() || has_deferred {
                        self.state.synced_at = unix_now();
                        self.save_state()?;
                        return Ok((stats, false));
                    }
                    self.save_state()?;
                    debug!("{} files changed during upload, pushing again", self.pending.len());
                }
                None => {
                    self.pending.extend(deferred.into_keys());
                    stats.retries += 1;
                }
            }
        }
        Ok((stats, true))
    }

    /// Let versions older than `keep` go, and thin those within it: every
    /// one from the last day stays, then the last of each hour for a week,
    /// then the last of each day ([`thinned`]). The newest before the window
    /// stays too (the state the window opens on), with the latest, and the
    /// one each member computer last synced. The data only the
    /// others used is marked for deletion, and deleted by a later tidy if
    /// nothing took it up again: rustic's lock-free prune, safe beside other
    /// computers syncing. One computer of an account tidies, from `watch`,
    /// so two prune at once only as that choice moves: the member with the
    /// lowest device key among those standing on a version made within the
    /// window (the lowest of all when none is: then nobody pushed, and
    /// nothing new waits to go). Returns how many versions went, or `None`
    /// when another computer is the one to tidy.
    ///
    /// # Errors
    ///
    /// On repository errors.
    pub fn tidy(&mut self, keep: Duration) -> Result<Option<usize>> {
        self.tidy_as(keep, false, false)
    }

    /// Reclaim storage immediately on explicit user request: drops snapshots
    /// older than `keep` (still preserving the latest version and every
    /// member computer's current synced head) and prunes unused packs now.
    ///
    /// # Errors
    ///
    /// On repository errors.
    pub fn compact(&mut self, keep: Duration) -> Result<usize> {
        Ok(self.tidy_as(keep, true, true)?.unwrap_or(0))
    }

    /// [`Self::tidy`], deleting unused data at once rather than marking it:
    /// for tests, where nothing else syncs meanwhile.
    ///
    /// # Errors
    ///
    /// On repository errors.
    #[doc(hidden)]
    pub fn tidy_at_once(&mut self, keep: Duration) -> Result<Option<usize>> {
        self.tidy_as(keep, true, false)
    }

    fn tidy_as(&mut self, keep: Duration, at_once: bool, force_here: bool) -> Result<Option<usize>> {
        self.alone(|e| e.tidy_as_alone(keep, at_once, force_here))
    }

    fn tidy_as_alone(&mut self, keep: Duration, at_once: bool, force_here: bool) -> Result<Option<usize>> {
        self.state.devices.advance(self.coord.as_ref())?;
        let me = self.device_key();
        let members = self.state.devices.members().valid;
        let heads = self.verified_history()?;
        // the version each member stands on: an error here keeps them all
        let synced = self.coord.synced()?;
        let standing_on: BTreeMap<String, String> = synced
            .iter()
            .filter(|(device, _)| members.contains_key(*device))
            .filter_map(|(device, &seq)| {
                Some((device.clone(), self.snapshot_now(heads.iter().find(|h| h.seq == seq)?)?))
            })
            .collect();
        self.opened = None;
        let repo = self.open_repo()?;
        let snaps = repo.get_all_snapshots()?;
        let now = Timestamp::now();
        let cutoff = now - jiff::SignedDuration::try_from(keep)?;
        let snap_times: BTreeMap<String, Timestamp> = snaps
            .iter()
            .map(|s| (snapshot_hex(&s.id), s.time.timestamp()))
            .collect();
        // the member with the lowest key among those that synced recently
        // tidies: a computer powered off for days (or never removed) stops
        // blocking active ones instead of stalling cleanup for the full window
        let tidier_cutoff = now - jiff::SignedDuration::try_from(keep.min(TIDIER_ACTIVE))?;
        let tidier = choose_tidier(&members, &standing_on, &snap_times, tidier_cutoff);
        // the versions the members stand on stay, so a computer away for
        // months picks up where it left off
        let mut standing: BTreeSet<String> = standing_on.into_values().collect();
        standing.extend(self.state.base.as_ref().map(|b| b.snapshot.clone()));
        // kept: the latest version, and the one the window opens on, in the
        // history's order (a computer's clock may be off). A snapshot a push
        // left behind (it lost the race for its head) is neither, and goes
        // once it's old
        let old: BTreeSet<String> = snaps
            .iter()
            .filter(|s| s.time.timestamp() < cutoff)
            .map(|s| snapshot_hex(&s.id))
            .collect();
        let named: Vec<String> = heads.iter().rev().filter_map(|h| self.snapshot_now(h)).collect();
        standing.extend(named.first().cloned());
        if !keep.is_zero() {
            standing.extend(named.iter().find(|id| old.contains(*id)).cloned());
        }
        // inside the window, older versions thin out: every one from the
        // last day, then the last of each hour for a week, then of each day
        let place: BTreeMap<&String, usize> = named.iter().rev().enumerate().map(|(i, id)| (id, i)).collect();
        let dated: Vec<(String, i64, Option<usize>)> = snaps
            .iter()
            .map(|s| {
                let id = snapshot_hex(&s.id);
                let at = place.get(&id).copied();
                (id, s.time.timestamp().as_second(), at)
            })
            .collect();
        let thin = thinned(&dated, now.as_second(), cutoff.as_second());
        let orphan_cutoff = now - jiff::SignedDuration::try_from(ORPHAN_SNAPSHOT_GRACE)?;
        let orphans: BTreeSet<String> = snaps
            .iter()
            .filter_map(|s| {
                let id = snapshot_hex(&s.id);
                (!place.contains_key(&id) && s.time.timestamp() < orphan_cutoff).then_some(id)
            })
            .collect();
        let tidier_overdue = has_overdue_snapshots(&snap_times, &old, &thin, &orphans, &standing, now, keep)?;
        if !force_here && tidier != Some(&me) && !tidier_overdue {
            // the tidier deletes the heads of versions gone; this history
            // lets them go too, and clears a large orphan backlog left behind
            // by an older tidier before `forget_heads`
            let kept = snaps.iter().map(|s| snapshot_hex(&s.id)).collect();
            let gone = self.heads_let_go(&self.history, &synced, &kept, &snap_times, now);
            if gone.len() >= OVERDUE_ORPHAN_HEADS {
                self.forget_heads_chunked(&gone);
            } else {
                self.forget_history(&gone);
            }
            return Ok(None);
        }
        let gone: Vec<_> = snaps
            .iter()
            .filter(|s| {
                let id = snapshot_hex(&s.id);
                (old.contains(&id) || thin.contains(&id) || orphans.contains(&id)) && !standing.contains(&id)
            })
            .map(|s| s.id)
            .collect();
        if !gone.is_empty() {
            repo.delete_snapshots(&gone)?;
            info!(
                "let {} versions go: older than {} days, or thinned to one an hour after a day and one a day after a week",
                gone.len(),
                keep.as_secs() / 86_400
            );
        }
        let kept: BTreeSet<String> = snaps
            .iter()
            .filter(|s| !gone.contains(&s.id))
            .map(|s| snapshot_hex(&s.id))
            .collect();
        // Remember timestamps of recent (<24h) heads whose snapshots are being
        // deleted early (e.g. `compact(Duration::ZERO)`) so repeat compacts
        // still honor HEAD_FORGET_GRACE.
        let grace_cutoff_sec = jiff::SignedDuration::try_from(HEAD_FORGET_GRACE)
            .map(|d| (now - d).as_second())
            .unwrap_or_else(|_| now.as_second());
        let before_times = self.state.kept_head_times.clone();
        self.state.kept_head_times.retain(|_, &mut ts| ts >= grace_cutoff_sec);
        for h in &self.history {
            if let Some(id) = self.snapshot_now(h)
                && !kept.contains(&id)
                && let Some(&t) = snap_times.get(&id)
                && t.as_second() >= grace_cutoff_sec
            {
                _ = self.state.kept_head_times.insert(h.seq, t.as_second());
            }
        }
        let forgotten = self.heads_let_go(&self.history, &synced, &kept, &snap_times, now);
        for &seq in &forgotten {
            _ = self.state.kept_head_times.remove(&seq);
        }
        if self.state.kept_head_times != before_times {
            self.save_state()?;
        }
        if !forgotten.is_empty() {
            self.forget_heads_chunked(&forgotten);
        }
        // Packs written in the last day may belong to a push still underway;
        // marked packs wait one day before deletion so active peers' cached
        // indexes stay valid. `fast_repack` copies ciphertext directly without
        // decrypt/re-encrypt, and Padmé-padded packs are freshly padded on save.
        let repo = if gone.is_empty() { repo } else { self.open_repo()? };
        let opts = if at_once {
            PruneOptions::default()
                .instant_delete(true)
                .fast_repack(true)
                .max_unused(LimitOption::Percentage(0))
                .max_repack(LimitOption::Unlimited)
        } else {
            PruneOptions::default()
                .fast_repack(true)
                .keep_pack(jiff::Span::new().hours(24))
                .keep_delete(jiff::Span::new().hours(24))
        };
        let plan = repo.prune_plan(&opts)?;
        repo.prune(&opts, plan)?;
        Ok(Some(gone.len()))
    }

    /// The heads of `history` whose versions aren't `kept` (let go now, or
    /// before), or that nothing vouches for ([`Self::vouched_for`]).
    ///
    /// When the latest head is signed by a current member, waking devices can
    /// cross tidy gaps (docs/design.md, Coordination), so heads below
    /// `min(synced)` can go immediately and older ones above it go once past
    /// [`HEAD_FORGET_GRACE`] — while always keeping every valid member's
    /// `synced + 1` slot so an in-flight push cannot reuse a deleted head slot.
    /// When a removed device signed the tip, keep everything at or above
    /// `min(synced)` until a current member pushes next.
    fn heads_let_go(
        &self,
        history: &[Head],
        synced: &BTreeMap<String, u64>,
        kept: &BTreeSet<String>,
        snap_times: &BTreeMap<String, Timestamp>,
        now: Timestamp,
    ) -> Vec<u64> {
        let Some(tip) = history.last() else {
            return Vec::new();
        };
        let latest = tip.seq;
        let members = self.state.devices.members().valid;
        let min_synced = members
            .keys()
            .map(|d| synced.get(d).copied().unwrap_or(0))
            .min()
            .unwrap_or(0)
            .min(latest);
        let tip_is_member = self.state.devices.is_valid_at(&tip.device, self.state.devices.len());
        let floor = if tip_is_member { latest } else { min_synced };
        let protected_next: BTreeSet<u64> = if tip_is_member {
            members
                .keys()
                .map(|d| synced.get(d).copied().unwrap_or(0).saturating_add(1))
                .collect()
        } else {
            BTreeSet::new()
        };
        let grace_cutoff = jiff::SignedDuration::try_from(HEAD_FORGET_GRACE)
            .map(|d| now - d)
            .unwrap_or(now);
        // Any head at or after the earliest <24h snapshot (ignoring wildly
        // future-skewed clocks) is also <24h old, even if an earlier compact
        // already deleted its snapshot from `snap_times`.
        let max_clock = now + jiff::SignedDuration::from_mins(5);
        let head_time = |h: &Head| -> Option<Timestamp> {
            self.snapshot_now(h)
                .and_then(|id| snap_times.get(&id).copied())
                .or_else(|| {
                    self.state
                        .kept_head_times
                        .get(&h.seq)
                        .and_then(|&sec| Timestamp::from_second(sec).ok())
                })
        };
        let recent_floor = history
            .iter()
            .find(|h| head_time(h).is_some_and(|t| t >= grace_cutoff && t <= max_clock))
            .map_or(latest, |h| h.seq);
        let vouched: BTreeSet<u64> = self.vouched_for(history).iter().map(|h| h.seq).collect();
        history
            .iter()
            .filter(|h| h.seq < floor)
            .filter(|h| {
                if h.seq < min_synced {
                    return true;
                }
                if protected_next.contains(&h.seq) || h.seq >= recent_floor {
                    return false;
                }
                !head_time(h).is_some_and(|t| t >= grace_cutoff)
            })
            .filter(|h| !vouched.contains(&h.seq) || self.snapshot_now(h).is_none_or(|id| !kept.contains(&id)))
            .map(|h| h.seq)
            .collect()
    }

    fn forget_heads_chunked(&mut self, seqs: &[u64]) {
        // best effort: the next tidy tries any remaining chunks again
        for chunk in seqs.chunks(FORGET_HEADS_CHUNK) {
            match self.coord.forget_heads(chunk) {
                Ok(()) => self.forget_history(chunk),
                Err(e) => {
                    warn!("deleting the heads of versions let go: {e:#}");
                    break;
                }
            }
        }
    }

    fn forget_history(&mut self, seqs: &[u64]) {
        if !seqs.is_empty() {
            debug!("forgetting {} heads of versions let go", seqs.len());
            self.history.retain(|h| seqs.binary_search(&h.seq).is_err());
            self.write_history();
        }
    }

    /// Every version of `path` in the folder's history, oldest first: one
    /// entry per head where the path's content, link target or mode changed.
    /// The history is verified the same way a sync verifies it.
    ///
    /// # Errors
    ///
    /// On repository errors, or a history that fails verification.
    pub fn versions(&mut self, path: &Path) -> Result<Vec<Version>> {
        let heads = self.verified_history()?;
        let repo = self.latest_repo()?;
        let trees = Trees::new(&repo);
        let mut out: Vec<Version> = Vec::new();
        let mut last: Option<Node> = None;
        for (head, snap) in self.kept_history(&repo, &heads)? {
            let mut next_last: Option<Option<Node>> = None;
            trees.with_lookup(Some(snap.tree), path, |found| {
                let node = found.filter(|n| is_leaf(n));
                let changed = match (&last, node) {
                    (None, None) => false,
                    (Some(a), Some(b)) => {
                        a.content != b.content || a.node_type != b.node_type || a.meta.mode != b.meta.mode
                    }
                    _ => true,
                };
                if changed {
                    out.push(Version {
                        seq: head.seq,
                        time: snap.time.timestamp(),
                        device: snap.hostname.clone(),
                        size: node.map(|n| n.meta.size),
                    });
                    next_last = Some(node.cloned());
                }
            })?;
            if let Some(updated) = next_last {
                last = updated;
            }
        }
        Ok(out)
    }

    /// Files deleted at `since` or later and not made again since, newest
    /// deletion first. Omacloud's own files (settings, package lists,
    /// secrets) are left out.
    ///
    /// # Errors
    ///
    /// On repository errors, or a history that fails verification.
    pub fn deleted(&mut self, since: Timestamp) -> Result<Vec<Deleted>> {
        let heads = self.verified_history()?;
        let repo = self.latest_repo()?;
        let history: Vec<_> = self
            .kept_history(&repo, &heads)?
            .into_iter()
            .map(|(h, snap)| (h.seq, snap))
            .collect();
        let trees = Trees::new(&repo);
        let read = |id: Option<TreeId>| trees.nodes_opt(id);
        let mut gone: BTreeMap<PathBuf, Deleted> = BTreeMap::new();
        for pair in history.windows(2) {
            let ((last, before), (seq, after)) = (&pair[0], &pair[1]);
            if after.time.timestamp() < since {
                continue;
            }
            let after_time = after.time.timestamp();
            let mut removed: Vec<(PathBuf, u64, Option<Vec<DataId>>)> = Vec::new();
            let mut added_contents: BTreeSet<Vec<DataId>> = BTreeSet::new();
            diff_deleted(
                &read,
                Some(before.tree),
                Some(after.tree),
                Path::new(""),
                &mut |path, removed_size, content| match removed_size {
                    None => {
                        _ = gone.remove(&path);
                        if let Some(blobs) = content
                            && !blobs.is_empty()
                        {
                            _ = added_contents.insert(blobs.to_vec());
                        }
                    }
                    Some(size) => {
                        removed.push((path, size, content.map(<[DataId]>::to_vec)));
                    }
                },
            )?;
            for (path, size, content) in removed {
                // Pure renames/moves carry the exact non-empty content blobs to a new path
                // in the same transition and should not clutter Recently Deleted.
                if size > 0
                    && content
                        .as_ref()
                        .is_some_and(|blobs| !blobs.is_empty() && added_contents.contains(blobs))
                {
                    continue;
                }
                _ = gone.insert(
                    path.clone(),
                    Deleted {
                        path,
                        seq: *seq,
                        time: after_time,
                        device: after.hostname.clone(),
                        last: *last,
                        size,
                    },
                );
            }
        }
        let mut out: Vec<Deleted> = gone.into_values().collect();
        out.sort_by(|a, b| b.seq.cmp(&a.seq).then_with(|| a.path.cmp(&b.path)));
        Ok(out)
    }

    /// Write `path` as it was at head `seq` to `dest`, outside the synced
    /// folder or inside it (then it syncs like any new file).
    ///
    /// # Errors
    ///
    /// If the head or the path at that head doesn't exist, or on I/O errors.
    pub fn restore_version(&mut self, path: &Path, seq: u64, dest: &Path) -> Result<()> {
        let heads = self.verified_history()?;
        let Some(head) = heads.iter().find(|h| h.seq == seq) else {
            // tidying deletes the heads of the versions it lets go
            if heads.last().is_some_and(|l| seq < l.seq) {
                bail!("version {seq} is older than versions are kept");
            }
            bail!("no head {seq}");
        };
        let repo = self.latest_repo()?;
        // Fetch just this head's snapshot directly instead of listing and
        // decrypting every snapshot in the repository; fall back to
        // `kept_history` only on error so missing vs I/O errors stay exact.
        let snap = match self.snapshot_now(head).and_then(|id| {
            repo.get_snapshots(&[id.as_str()])
                .ok()?
                .pop()
                .filter(|s| snapshot_hex(&s.id) == id)
        }) {
            Some(snap) => snap,
            None => {
                self.kept_history(&repo, std::slice::from_ref(head))?
                    .pop()
                    .ok_or_else(|| anyhow!("version {seq} is older than versions are kept"))?
                    .1
            }
        };
        let node = Trees::new(&repo)
            .lookup(Some(snap.tree), path)?
            .filter(|n| n.is_file())
            .ok_or_else(|| anyhow!("{} is not a file at head {seq}", path.display()))?;
        // written aside (sync passes it by) and moved over at once: a
        // download that fails or is half done never stands in for the file
        let dir = dest
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        let name = dest
            .file_name()
            .ok_or_else(|| anyhow!("{} is no file name", dest.display()))?;
        let tmp = dir.join(format!(
            "{TEMP_PREFIX}{}-{}-{:016x}",
            name.to_string_lossy(),
            std::process::id(),
            rand::random::<u64>()
        ));
        let written = (|| -> Result<()> {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            repo.dump(&node, &mut f)?;
            if let Some(mode) = node.meta.mode {
                f.set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
            }
            f.sync_all()?;
            Ok(fs::rename(&tmp, dest)?)
        })();
        if written.is_err() {
            _ = fs::remove_file(&tmp);
        }
        written
    }

    /// Each of `heads` whose snapshot is still kept, with it, in order:
    /// [`Engine::tidy`] lets old ones go.
    fn kept_history(&self, repo: &Repo, heads: &[Head]) -> Result<Vec<(Head, SnapshotFile)>> {
        let all: BTreeMap<String, SnapshotFile> = repo
            .get_all_snapshots()?
            .into_iter()
            .map(|s| (snapshot_hex(&s.id), s))
            .collect();
        Ok(heads
            .iter()
            .filter_map(|h| Some((h.clone(), all.get(&self.snapshot_now(h)?)?.clone())))
            .collect())
    }

    /// The id in the current epoch of the snapshot `head` names.
    fn snapshot_now(&self, head: &Head) -> Option<String> {
        let now = self.state.secret.as_ref()?.0;
        self.state.epochs.map(&head.snapshot, head.epoch, now)
    }

    /// The heads still kept, verified, up to the latest this computer
    /// knows: those kept here, and what came after them, fetched. All of it
    /// is checked again, which costs no request.
    fn verified_history(&mut self) -> Result<Vec<Head>> {
        if !self.state.logs.is_empty() {
            let logs = self.coord.look_ahead(&self.state.logs)?;
            if !logs.is_empty() {
                self.state.logs = logs;
            }
        }
        let res = self.verified_history_inner();
        self.coord.look_again();
        res
    }

    fn verified_history_inner(&mut self) -> Result<Vec<Head>> {
        self.state.devices.advance(self.coord.as_ref())?;
        self.ensure_key()?;
        let Some(known) = self.advance_heads()? else {
            return Ok(Vec::new());
        };
        if self.history.is_empty() {
            self.history = self.read_history();
        }
        let mut heads = std::mem::take(&mut self.history);
        let was_verified = self.history_verified.take();
        // what's past it comes through the tracker
        heads.retain(|h| h.seq <= known.seq);
        let from = heads.last().map_or(0, |h| h.seq);
        let mut fetched = from < known.seq;
        let stamp = (known.seq, known.sig.clone(), self.state.devices.len());
        let already_ok = !fetched && was_verified.as_ref() == Some(&stamp) && heads.last() == Some(&known);
        if !already_ok {
            let new = if fetched {
                self.coord.since(from)
            } else {
                Ok(Vec::new())
            };
            let checked = new.and_then(|new| {
                heads.extend(new.into_iter().filter(|h| h.seq <= known.seq));
                self.check_history(&heads, &known)
            });
            // what was kept here isn't this chain (another account at this
            // path, or a file gone wrong): read it whole, as before
            if checked.is_err() && from > 0 {
                heads = self.coord.since(0)?;
                heads.retain(|h| h.seq <= known.seq);
                self.check_history(&heads, &known)?;
                fetched = true;
            } else {
                checked?;
            }
        }
        self.history = heads;
        self.history_verified = Some(stamp);
        if fetched {
            self.write_history();
        }
        Ok(self.vouched_for(&self.history))
    }

    /// The heads of `history` that stand on more than their own signature:
    /// linked by hash to a later one that does, or signed by a member now.
    /// In a gap tidying left, a computer removed since, keeping its key,
    /// could put a head of its own (docs/design.md, Coordination).
    fn vouched_for(&self, history: &[Head]) -> Vec<Head> {
        let now = self.state.devices.len();
        let mut out: Vec<Head> = Vec::with_capacity(history.len());
        for h in history.iter().rev() {
            // `check_kept` checked the link where one directly follows another
            let linked = out.last().is_none_or(|next| next.seq == h.seq + 1);
            if linked || self.state.devices.is_valid_at(&h.device, now) {
                out.push(h.clone());
            }
        }
        out.reverse();
        out
    }

    /// That each of `heads` is signed by a member as of its place and
    /// follows the one before ([`crate::head::check_kept`]: tidying deletes
    /// heads), ending on the head this computer verified as the latest.
    fn check_history(&self, heads: &[Head], known: &Head) -> Result<()> {
        crate::head::check_chain(None, heads, &self.state.devices, false)?;
        anyhow::ensure!(heads.last() == Some(known), "the history isn't this account's chain");
        Ok(())
    }

    /// Add `new`, the heads verified after `before`, to the history, so
    /// they're never fetched again: when they go on from where it ends, or
    /// are all there is (after none). Otherwise [`Self::verified_history`]
    /// fetches what it lacks.
    fn keep_history(&mut self, before: Option<&Head>, new: &[Head]) {
        if new.is_empty() {
            return;
        }
        if before.is_none() {
            self.history = new.to_vec();
            self.history_verified = None;
            self.write_history();
            return;
        }
        if self.history.is_empty() {
            self.history = self.read_history();
        }
        if self.history.last() == before {
            self.history.extend_from_slice(new);
            self.history_verified = None;
            self.append_history(new);
        }
    }

    fn history_path(&self) -> Option<PathBuf> {
        self.state_path.as_ref().map(|p| p.with_extension("heads.jsonl"))
    }

    /// The history kept beside the state, one head a line; empty if there's
    /// none. A line that doesn't read is left out: what's read is checked
    /// before it's trusted.
    fn read_history(&self) -> Vec<Head> {
        let Some(text) = self.history_path().and_then(|p| fs::read_to_string(p).ok()) else {
            return Vec::new();
        };
        let mut heads: Vec<Head> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        // two processes may have added the same heads
        heads.sort_by_key(|h| h.seq);
        heads.dedup();
        heads
    }

    fn history_lines(heads: &[Head]) -> String {
        heads
            .iter()
            .filter_map(|h| serde_json::to_string(h).ok())
            .map(|l| l + "\n")
            .collect()
    }

    /// Keep the history beside the state, whole. Failing only costs the
    /// next look the requests it saves.
    fn write_history(&self) {
        if let Some(path) = self.history_path() {
            if let Err(e) = write_private(&path, Self::history_lines(&self.history).as_bytes()) {
                debug!("keeping the history here: {e:#}");
            }
            // as it was kept before, one JSON array
            _ = fs::remove_file(path.with_extension("json"));
        }
    }

    /// Add `new` to the history beside the state. Only to a file that's
    /// there: begun anew, it would pass for a whole one.
    fn append_history(&self, new: &[Head]) {
        if let Some(path) = self.history_path() {
            let added = fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .and_then(|mut f| f.write_all(Self::history_lines(new).as_bytes()));
            if let Err(e) = added {
                debug!("keeping the history here: {e:#}");
            }
        }
    }

    fn save_state(&mut self) -> Result<()> {
        if let Some(path) = &self.state_path {
            write_private(path, &serde_json::to_vec_pretty(&self.state)?)?;
            self.state_stamp = file_stamp(path);
        }
        Ok(())
    }

    fn base_tree(&self) -> Result<Option<TreeId>> {
        self.state
            .base
            .as_ref()
            .map(|b| Ok(TreeId::from(b.tree.parse::<Id>()?)))
            .transpose()
    }

    fn queue_rescan_from_cache(&mut self, cache: &BaseTreeCache, rejoining: &BTreeSet<String>) -> Result<()> {
        let base_root = &cache.root;
        let ctx = RescanCtx {
            folder: &self.folder,
            folders: self.folders.as_ref(),
            held: &self.held,
            ignores: &self.ignores,
            racy: &self.state.racy,
            held_settings: &self.state.held,
            rejoining,
        };
        let mut paths = BTreeSet::new();
        if self.folders.is_some() {
            // Walk top-level synced folders in parallel against `base-tree.bin` so
            // provably unchanged regular files and symlinks aren't queued or hashed.
            let synced: Vec<String> = self.synced.iter().cloned().collect();
            let scan_one = |name: &str| -> Result<BTreeSet<PathBuf>> {
                let mut local_out = BTreeSet::new();
                let dir = ctx.on_disk(Path::new(name));
                let base_entry = base_root.get(name);
                if !dir.is_dir() {
                    if let Some(node) = base_entry {
                        ctx.queue_base_node(Path::new(name), node, &mut local_out);
                    }
                    return Ok(local_out);
                }
                let mut rel = PathBuf::from(name);
                if ctx.excluded_user_path(&rel, true) {
                    return Ok(local_out);
                }
                let base_dir = match base_entry {
                    Some(n) if n.is_dir() => n.children(),
                    Some(_) => {
                        _ = local_out.insert(rel.clone());
                        None
                    }
                    None => None,
                };
                ctx.rescan_dir(&dir, &mut rel, base_dir, &mut local_out)?;
                Ok(local_out)
            };
            let workers = std::thread::available_parallelism()
                .map_or(4, std::num::NonZeroUsize::get)
                .min(8)
                .min(synced.len());
            if workers <= 1 {
                for name in &synced {
                    paths.extend(scan_one(name)?);
                }
            } else {
                use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
                let next = AtomicUsize::new(0);
                let results = std::thread::scope(|scope| -> Result<Vec<BTreeSet<PathBuf>>> {
                    let handles: Vec<_> = (0..workers)
                        .map(|_| {
                            scope.spawn(|| -> Result<BTreeSet<PathBuf>> {
                                let mut part = BTreeSet::new();
                                loop {
                                    let idx = next.fetch_add(1, Relaxed);
                                    let Some(name) = synced.get(idx) else {
                                        return Ok(part);
                                    };
                                    part.extend(scan_one(name)?);
                                }
                            })
                        })
                        .collect();
                    let mut out = Vec::with_capacity(workers);
                    for h in handles {
                        out.push(h.join().expect("rescan worker")?);
                    }
                    Ok(out)
                })?;
                for part in results {
                    paths.extend(part);
                }
            }
            if let Some(node) = base_root.get(".omacloud") {
                self.queue_base_node_from_cache(Path::new(".omacloud"), node, &mut paths);
            }
        } else {
            let mut rel = PathBuf::new();
            let base_dir = if self.state.base.is_some() {
                Some(base_root)
            } else {
                None
            };
            ctx.rescan_dir(&self.folder, &mut rel, base_dir, &mut paths)?;
            if let Some(node) = base_root.get(".omacloud") {
                self.queue_base_node_from_cache(Path::new(".omacloud"), node, &mut paths);
            }
        }
        if let Some(s) = self.settings_on() {
            paths.extend(
                s.manifest
                    .shared_files(&s.home)
                    .into_iter()
                    .map(|p| Path::new(SETTINGS).join(p)),
            );
            let own = self.own_machine();
            paths.extend(s.manifest.machine_files(&s.home).into_iter().map(|p| own.join(p)));
            let mut docs = BTreeSet::new();
            let synced = s.merged.join("synced");
            if synced.is_dir() {
                walk_local(&synced, Path::new(""), &|_: &Path, _| false, &mut docs)?;
            }
            paths.extend(docs.into_iter().map(|p| Path::new(MERGED).join(p)));
        }
        self.pending.extend(paths);
        Ok(())
    }

    fn queue_base_node_from_cache(&self, path: &Path, node: &CachedNode, out: &mut BTreeSet<PathBuf>) {
        let skip = |p: &Path, d: bool| self.excluded(p, d);
        let settings_dir = node.is_dir()
            && [SETTINGS, PACKAGES, SECRETS, MERGED, MACHINES, CHOICES]
                .iter()
                .any(|p| Path::new(p).starts_with(path) || path.starts_with(p));
        if !settings_dir && skip(path, node.is_dir()) {
            return;
        }
        if let Some(sub) = node.children() {
            if walk_cached_dir(sub, path, &skip, out) {
                _ = out.insert(path.to_path_buf());
            }
        } else {
            _ = out.insert(path.to_path_buf());
        }
    }

    fn has_excluded_descendant(&self, prefix: &Path, node: &CachedNode) -> bool {
        let Some(children) = node.children() else {
            return false;
        };
        for (name, child) in children {
            let child_path = prefix.join(name);
            if self.excluded(&child_path, child.is_dir()) || self.has_excluded_descendant(&child_path, child) {
                return true;
            }
        }
        false
    }

    /// What changed here since `base`, computed purely against `BaseTreeCache`
    /// without opening `repo`. Racy or rejoining files whose size and mtime
    /// matched `base` are returned in `unsure` for lazy content-blob verification.
    fn local_changes_from_cache(
        &self,
        cache: &BaseTreeCache,
        rejoining: &BTreeSet<String>,
    ) -> Result<(BTreeMap<PathBuf, Local>, Vec<UnsureFile>)> {
        let mut out = BTreeMap::new();
        let mut unsure = Vec::new();
        let mut queue: Vec<PathBuf> = self.pending.iter().cloned().collect();
        let mut seen = HashSet::with_capacity(queue.len());
        while let Some(path) = queue.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            // settings waiting for `resolve` stay out of pushes
            if self.state.held.contains_key(&path) {
                continue;
            }
            let Some(full) = self.local(&path) else {
                continue;
            };
            let meta = match fs::symlink_metadata(&full) {
                Ok(m) => Some(m),
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => None,
                Err(e) => return Err(e).with_context(|| format!("stat {}", full.display())),
            };
            let Some(meta) = meta else {
                let Some(base_node) = cache.lookup(&path) else {
                    continue;
                };
                if base_node.is_dir() {
                    let settings_dir = is_internal_dir(&path);
                    if !settings_dir && self.excluded(&path, true) {
                        continue;
                    }
                    if let Some(children) = base_node.children()
                        && !children.is_empty()
                    {
                        // Expand into non-excluded children so a directory delete
                        // never wipes excluded/held/ignored cloud descendants and
                        // concurrent remote edits to one child don't drop sibling deletes.
                        if !self.is_folder_root(&path)
                            && let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
                        {
                            queue.push(parent.to_path_buf());
                        }
                        for (name, child) in children {
                            let child_path = path.join(name);
                            let child_settings_dir = child.is_dir() && is_internal_dir(&child_path);
                            if child_settings_dir || !self.excluded(&child_path, child.is_dir()) {
                                queue.push(child_path);
                            }
                        }
                        continue;
                    }
                    if settings_dir || self.is_folder_root(&path) {
                        continue;
                    }
                } else if self.excluded(&path, false) || self.is_folder_root(&path) {
                    continue;
                }
                // the folder it was in may now be empty, and stays
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    queue.push(parent.to_path_buf());
                }
                _ = out.insert(path, Local::Delete);
                continue;
            };
            let is_dir = meta.is_dir();
            if self.excluded(&path, is_dir) {
                continue;
            }
            if is_dir {
                let (was_non_dir, base_empty) = match cache.lookup(&path) {
                    None => (false, false),
                    Some(n) if !n.is_dir() => (true, false),
                    Some(n) => (false, n.children().is_none_or(BTreeMap::is_empty)),
                };
                // a directory in place of a file or link replaces it
                if was_non_dir {
                    _ = out.insert(path.clone(), Local::Delete);
                }
                let mut children = 0;
                for e in fs::read_dir(&full)? {
                    let e = e?;
                    let rel = path.join(e.file_name());
                    if !self.excluded(&rel, e.file_type()?.is_dir()) {
                        children += 1;
                    }
                    queue.push(rel);
                }
                // an empty directory syncs as one, unless the base already
                // has it empty
                if children == 0 && !base_empty {
                    let name = path.file_name().ok_or_else(|| anyhow!("bad path"))?;
                    let mtime = Timestamp::try_from(meta.modified()?)?;
                    let mut dir_meta = node_meta(&meta, mtime);
                    dir_meta.mode = Some(GO_MODE_DIR | (meta.mode() & 0o777));
                    let node = Node::new_node(name, NodeType::Dir, dir_meta);
                    _ = out.insert(
                        path,
                        Local::Put {
                            node: Box::new(node),
                            source: None,
                        },
                    );
                }
                continue;
            }
            let name = path.file_name().ok_or_else(|| anyhow!("bad path"))?;
            let mtime = Timestamp::try_from(meta.modified()?)?;
            if cache
                .lookup(&path)
                .is_some_and(|b| b.is_dir() && self.has_excluded_descendant(&path, b))
            {
                warn!(
                    "{} has excluded cloud descendants; not replacing directory with a non-directory",
                    path.display()
                );
                continue;
            }
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&full)?;
                let same = cache
                    .lookup(&path)
                    .and_then(CachedNode::symlink_target)
                    .is_some_and(|t| t == target.as_path());
                if !same {
                    let node = Node::new_node(name, NodeType::from_link(&target), node_meta(&meta, mtime));
                    _ = out.insert(
                        path,
                        Local::Put {
                            node: Box::new(node),
                            source: None,
                        },
                    );
                }
            } else if meta.is_file() {
                // a big or binary file below a `**` entry stays put
                if let (Some(s), Ok(rest)) = (self.settings_on(), path.strip_prefix(SETTINGS))
                    && !s.manifest.admits(rest, &full)
                {
                    continue;
                }
                let matched_base = cache.lookup(&path).is_some_and(|b| {
                    b.is_file()
                        && b.size == meta.len()
                        && b.mtime == Some(mtime)
                        && b.mode.is_none_or(|bm| (bm & 0o777) == (meta.mode() & 0o777))
                });
                if matched_base {
                    let need_check = self.state.racy.contains(&path)
                        || (!rejoining.is_empty() && rejoining.iter().any(|n| path.starts_with(n)));
                    if need_check {
                        let node = Box::new(Node::new_node(name, NodeType::File, node_meta(&meta, mtime)));
                        unsure.push(UnsureFile {
                            path,
                            full,
                            node,
                            mtime: meta.modified()?,
                        });
                    }
                } else {
                    let node = Box::new(Node::new_node(name, NodeType::File, node_meta(&meta, mtime)));
                    _ = out.insert(
                        path,
                        Local::Put {
                            node,
                            source: Some(full),
                        },
                    );
                }
            }
            // sockets, fifos and devices are not synced
        }
        Ok((out, unsure))
    }

    /// Compare `unsure` (racy / rejoining) files by content blob hashes against `repo`.
    fn resolve_unsure(
        &mut self,
        repo: &Repo,
        trees: &Trees<'_>,
        unsure: Vec<UnsureFile>,
        out: &mut BTreeMap<PathBuf, Local>,
    ) -> Result<()> {
        let base_tree = self.base_tree()?;
        let mut to_check = Vec::with_capacity(unsure.len());
        for u in unsure {
            if let Some(base_node) = trees.lookup(base_tree, &u.path)? {
                to_check.push((u, base_node));
            } else {
                _ = out.insert(
                    u.path,
                    Local::Put {
                        node: u.node,
                        source: Some(u.full),
                    },
                );
            }
        }
        // the time first: a write after the reads begin gets a later mtime,
        // once the mtime is a tick behind it
        let looked = SystemTime::now();
        let same = each_at_once(&to_check, |(u, b)| file_matches(repo, &u.full, b))?;
        for ((u, _), same) in to_check.into_iter().zip(same) {
            if !same {
                _ = out.insert(
                    u.path,
                    Local::Put {
                        node: u.node,
                        source: Some(u.full),
                    },
                );
            } else if looked
                .duration_since(u.mtime)
                .is_ok_and(|age| age > racy_window(u.mtime))
            {
                // any later write gets a later mtime: stat is enough again
                _ = self.state.racy.remove(&u.path);
            }
        }
        Ok(())
    }

    fn pull(
        &mut self,
        repo: &Repo,
        trees: &Trees<'_>,
        head: &Head,
        local: &mut BTreeMap<PathBuf, Local>,
        rejoining: &BTreeSet<String>,
        stats: &mut Stats,
    ) -> Result<()> {
        let is_rejoining = |path: &Path| rejoining.iter().any(|name| path.starts_with(name));
        let id = self
            .snapshot_now(head)
            .ok_or_else(|| anyhow!("snapshot of head {} is not in this epoch", head.seq))?;
        let snap = repo
            .get_snapshots(&[id.as_str()])?
            .pop()
            .ok_or_else(|| anyhow!("snapshot {id} of head {} missing", head.seq))?;
        if snapshot_hex(&snap.id) != id {
            bail!("snapshot {} does not match head {}", snapshot_hex(&snap.id), head.seq);
        }
        // a folder gone from the account altogether was removed from the
        // cloud, which is no delete of what's here
        let mut new_folders: Option<BTreeSet<String>> = None;
        if self.folders.is_some() {
            let (was, is) = (
                account_folders_in(trees, self.base_tree()?)?,
                account_folders_in(trees, Some(snap.tree))?,
            );
            for name in was.difference(&is) {
                info!("{name} was removed from the cloud: it stays here, and stops syncing");
                _ = self.state.dropped.insert(name.clone());
            }
            local.retain(|p, _| {
                !p.components()
                    .next()
                    .is_some_and(|c| self.state.dropped.contains(&*c.as_os_str().to_string_lossy()))
            });
            // a folder another device added syncs here too (unless `.nosync` holds it here)
            self.apply_synced(&is);
            new_folders = Some(is);
        }
        self.held = self.find_held();
        let mut remote = BTreeMap::new();
        let read = |id: Option<TreeId>| trees.nodes_opt(id);
        diff_trees(&read, self.base_tree()?, Some(snap.tree), Path::new(""), &mut remote)?;
        // a folder coming back meets the account as a new computer does: what
        // differs from the head is no edit made here, so it goes through the
        // same rules as one changed on both sides, and nothing is overwritten
        for path in local.keys().filter(|p| is_rejoining(p)) {
            if !remote.contains_key(path)
                && let Some(node) = trees.lookup(Some(snap.tree), path)?
            {
                _ = remote.insert(path.clone(), Some(node));
            }
        }
        info!(
            "pull head {}: {} changes from {}",
            head.seq,
            remote.len(),
            snap.hostname
        );

        // the same bytes on both sides (a pull cut off before its state was
        // saved, files copied here before this computer joined) are no
        // conflict: each local file is hashed, side by side, and nothing
        // downloaded
        let both: Vec<(&PathBuf, PathBuf, &Node, &Node)> = remote
            .iter()
            .filter_map(|(path, r)| match (local.get(path), r) {
                (Some(Local::Put { node: l, .. }), Some(r)) => Some((path, self.local(path)?, &**l, r)),
                _ => None,
            })
            .collect();
        let found = each_at_once(&both, |(_, full, l, r)| same_content(repo, full, l, r))?;
        let same: BTreeSet<PathBuf> = both
            .iter()
            .zip(found)
            .filter(|(_, same)| *same)
            .map(|((path, ..), _)| (*path).clone())
            .collect();
        let base_tree = self.base_tree()?;
        let (mut deletes, mut writes) = (Vec::new(), Vec::new());
        for (path, rnode) in remote {
            let is_dir = rnode.as_ref().is_some_and(Node::is_dir);
            if self.excluded(&path, is_dir)
                || (path.starts_with(".omacloud")
                    && rnode
                        .as_ref()
                        .is_some_and(|n| matches!(n.node_type, NodeType::Symlink { .. })))
            {
                continue;
            }
            stats.pulled += 1;
            if is_setting(&path) || path.starts_with(MERGED) {
                // back after being left out: what differs has no shared past
                let base = if is_rejoining(&path) { None } else { base_tree };
                self.pull_setting(
                    repo,
                    trees,
                    base,
                    path,
                    rnode,
                    local,
                    &same,
                    &mut writes,
                    &mut deletes,
                    stats,
                )?;
                continue;
            }
            let mine = local.get(&path);
            trace!(
                "{} pull {}: {} remote={} local={}",
                self.device,
                head.seq,
                path.display(),
                describe(rnode.as_ref()),
                match mine {
                    None => "unchanged".to_string(),
                    Some(Local::Delete) => "deleted".to_string(),
                    Some(Local::Put { node, .. }) => describe(Some(node)),
                }
            );
            match (mine, rnode) {
                (None, None) => deletes.push(path),
                (None, Some(r)) => writes.push((path, r)),
                (Some(Local::Delete), None) => _ = local.remove(&path),
                // a change beats a delete
                (Some(Local::Put { .. }), None) => {}
                (Some(Local::Delete), Some(r)) => {
                    _ = local.remove(&path);
                    writes.push((path, r));
                }
                // both made the same empty directory: nothing to decide
                (Some(Local::Put { node: l, .. }), Some(r)) if l.is_dir() && r.is_dir() => {
                    _ = local.remove(&path);
                    writes.push((path, r));
                }
                (Some(Local::Put { node: l, .. }), Some(r)) => {
                    if same.contains(&path) {
                        _ = local.remove(&path);
                        self.adopt_metadata(&path, &r)?;
                        continue;
                    }
                    if path.starts_with(".omacloud") {
                        // Internal `.omacloud/{packages,secrets,choices}` files live in data
                        // dirs, never as conflict copies in the synced folder: last-writer-wins.
                        let local_wins = (l.meta.mtime, &self.device) > (r.meta.mtime, &snap.hostname);
                        if local_wins {
                            _ = self.state.racy.insert(path.clone());
                        } else {
                            _ = local.remove(&path);
                            writes.push((path, r));
                        }
                        continue;
                    }
                    stats.conflicts += 1;
                    let local_wins = (l.meta.mtime, &self.device) > (r.meta.mtime, &snap.hostname);
                    if local_wins {
                        // the kept version may match the new base by size and
                        // mtime alone, so make sure it's compared by content
                        _ = self.state.racy.insert(path.clone());
                        let copy = self.free_conflict_name(&path, r.meta.mtime, &snap.hostname);
                        writes.push((copy, r));
                    } else {
                        let device = self.device.clone();
                        let copy = self.free_conflict_name(&path, l.meta.mtime, &device);
                        fs::rename(self.on_disk(&path), self.on_disk(&copy))?;
                        // (settings never get here: they merge instead)
                        _ = self.pending.insert(copy);
                        _ = local.remove(&path);
                        writes.push((path, r));
                    }
                }
            }
        }
        // Before deleting removed paths, satisfy renames/moves locally from
        // the deleted paths whose on-disk bytes already match the incoming
        // content blobs: instant O(1) moves with zero remote bytes downloaded.
        // Still run `self.remove` for all `deletes` afterward so empty parent
        // directories of moved files are pruned cleanly (`NotFound` is ignored).
        let moved_writes = self.apply_local_moves(repo, trees, base_tree, &deletes, &writes)?;
        // deepest first, so directories empty out before they're removed and
        // a directory replaced by a file is gone before the file is written
        for path in deletes.iter().rev() {
            trees.with_lookup(base_tree, path, |base| self.remove(path, base))??;
        }
        let writes_to_fetch: Vec<(PathBuf, Node)> = writes
            .iter()
            .enumerate()
            .filter(|(i, _)| !moved_writes.contains(i))
            .map(|(_, item)| item.clone())
            .collect();
        stats.conflicts += self.write_all(repo, trees, &writes_to_fetch)?;
        self.reserved.clear(); // the copies exist on disk now
        // what a person would call new files: not internal `.omacloud/` files, not folders, not pure local moves
        let files = writes_to_fetch
            .iter()
            .filter(|(path, node)| !node.is_dir() && !path.starts_with(".omacloud"))
            .map(|(path, _)| path.clone());
        self.arrived.files.extend(files);
        if !self.arrived.files.is_empty() {
            self.arrived.from.clone_from(&snap.hostname);
        }
        for (path, _) in &writes {
            // conflict copies are new here; push them like any local file
            if path.to_string_lossy().contains(".sync-conflict-") {
                _ = self.pending.insert(path.clone());
            }
        }
        // one flush for the whole pull, before the new base is recorded: if
        // the machine dies first, the old base makes the next sync redo it
        if !writes.is_empty() || !deletes.is_empty() {
            sync_filesystem(&self.folder)?;
            if let Some(s) = self.settings_on() {
                let same_dev =
                    fs::metadata(&s.home).ok().map(|m| m.dev()) == fs::metadata(&self.folder).ok().map(|m| m.dev());
                if !same_dev {
                    sync_filesystem(&s.home)?;
                }
            }
        }
        let tree_hex = hex(&snap.tree);
        self.state.account_folders = new_folders.map(|f| (tree_hex.clone(), f));
        self.state.base = Some(Base {
            seq: head.seq,
            snapshot: id,
            tree: tree_hex,
        });
        Ok(())
    }

    /// A remote change to a setting. Changed on both sides: a three way merge
    /// against the base; if the changes overlap, the local file stays and the
    /// remote version is parked, held back until `resolve`. Without a base
    /// (computers meeting for the first time), a version that is the other
    /// with lines added is taken, the replaced one kept in the backups: the
    /// usual difference there is a line an installer or a person appended. No conflict
    /// copies: apps load their config directories by pattern, and a copy
    /// could be loaded as live config.
    #[allow(clippy::too_many_arguments)]
    fn pull_setting(
        &mut self,
        repo: &Repo,
        trees: &Trees<'_>,
        base_tree: Option<TreeId>,
        path: PathBuf,
        rnode: Option<Node>,
        local: &mut BTreeMap<PathBuf, Local>,
        same: &BTreeSet<PathBuf>,
        writes: &mut Vec<(PathBuf, Node)>,
        deletes: &mut Vec<PathBuf>,
        stats: &mut Stats,
    ) -> Result<()> {
        let held = self.state.held.contains_key(&path);
        let dump = |n: &Node| -> Result<Vec<u8>> {
            let mut out = Vec::new();
            repo.dump(n, &mut out)?;
            Ok(out)
        };
        match (local.get(&path), rnode) {
            (None, None) if !held => deletes.push(path),
            (None, Some(r)) if !held => writes.push((path, r)),
            // held, and changed again remotely: park the newer version
            (None, Some(r)) => self.park(&path, &dump(&r)?)?,
            // held, and deleted remotely: this device's version stands
            (None, None) => {
                if let Some(parked) = self.state.held.remove(&path) {
                    _ = fs::remove_file(parked);
                }
                _ = self.pending.insert(path);
            }
            (Some(Local::Delete), None) => _ = local.remove(&path),
            (Some(Local::Put { .. }), None) => {}
            (Some(Local::Delete), Some(r)) => {
                _ = local.remove(&path);
                writes.push((path, r));
            }
            (Some(Local::Put { .. }), Some(r)) => {
                if same.contains(&path) {
                    _ = local.remove(&path);
                    self.adopt_metadata(&path, &r)?;
                    return Ok(());
                }
                let dest = self.local(&path).ok_or_else(|| anyhow!("settings sync is off"))?;
                let base = trees.lookup(base_tree, &path)?.filter(Node::is_file);
                let ancestor = match &base {
                    Some(b) => dump(b)?,
                    None => self.omarchy_default(&path).unwrap_or_default(),
                };
                let (ours, theirs) = (fs::read(&dest)?, dump(&r)?);
                _ = local.remove(&path);
                if path.starts_with(MERGED) {
                    return self.merge_doc(&path, &dest, &ancestor, &ours, &theirs);
                }
                if let Some(merged) = settings::merge(&ancestor, &ours, &theirs) {
                    self.back_up(&path)?;
                    replace_file(&dest, &merged)?;
                    if merged == theirs {
                        // nothing of this side's left to send
                        info!("{} took another computer's changes", path.display());
                        self.adopt_metadata(&path, &r)?;
                    } else {
                        info!("merged {} with another computer's changes", path.display());
                        _ = self.pending.insert(path);
                    }
                } else if base.is_none() && settings::holds_lines(&theirs, &ours) {
                    info!(
                        "{} here only lacked lines the account's version has; took that one",
                        path.display()
                    );
                    self.back_up(&path)?;
                    replace_file(&dest, &theirs)?;
                    self.adopt_metadata(&path, &r)?;
                } else if base.is_none() && settings::holds_lines(&ours, &theirs) {
                    info!(
                        "{} on the account only lacked lines this version has; sending this one",
                        path.display()
                    );
                    _ = self.pending.insert(path);
                } else {
                    stats.conflicts += 1;
                    warn!(
                        "{} changed here and on another device; kept this version, the other waits for `omacloud conflicts resolve`",
                        path.display()
                    );
                    self.park(&path, &theirs)?;
                }
            }
        }
        Ok(())
    }

    /// Omarchy's own copy of a setting it puts in `~/.config`: when nothing
    /// synced it before, what both sides started from, so a copy left as
    /// Omarchy made it takes another computer's edits.
    fn omarchy_default(&self, path: &Path) -> Option<Vec<u8>> {
        let rest = self.home_rest(path)?.strip_prefix(".config").ok()?;
        fs::read(self.settings.as_ref()?.defaults.as_ref()?.join(rest)).ok()
    }

    /// A merged document changed here and elsewhere: its group merges it,
    /// which always settles (see [`merged::merge_map`]).
    fn merge_doc(&mut self, path: &Path, dest: &Path, ancestor: &[u8], ours: &[u8], theirs: &[u8]) -> Result<()> {
        let s = self
            .settings_on()
            .cloned()
            .ok_or_else(|| anyhow!("settings sync is off"))?;
        let rel = path.strip_prefix(MERGED)?.to_path_buf();
        let mut parts = rel.components();
        let name = parts.next().map(|c| c.as_os_str().to_string_lossy().into_owned());
        let doc = parts.as_path().to_string_lossy().into_owned();
        let parse = |b: &[u8]| serde_json::from_slice::<serde_json::Value>(b).ok();
        let group = s.groups.iter().find(|g| Some(g.name()) == name.as_deref());
        let merged = match (group, parse(ours), parse(theirs)) {
            (Some(g), Some(o), Some(t)) => {
                let r = g.merge(&doc, parse(ancestor).as_ref(), &o, &t);
                self.record_conflicts(&s, &rel, &r.conflicts);
                r.value
            }
            // one side isn't readable: the other stands
            (_, Some(o), None) => o,
            (_, _, Some(t)) => t,
            (_, None, None) => return Ok(()),
        };
        info!("merged {} with another computer's changes", path.display());
        merged::write(dest, &merged)?;
        _ = self.pending.insert(path.to_path_buf());
        Ok(())
    }

    /// Keep another device's version of a held setting for `resolve`.
    fn park(&mut self, path: &Path, content: &[u8]) -> Result<()> {
        let (Some(s), Some(rest)) = (self.settings.as_ref(), self.home_rest(path)) else {
            return Ok(());
        };
        let parked = s.backups.join("held").join(rest);
        private_dirs(&s.backups, parked.parent().ok_or_else(|| anyhow!("bad path"))?)?;
        write_private(&parked, content)?;
        _ = self.state.held.insert(path.to_path_buf(), parked);
        Ok(())
    }

    /// Returns the number of paths pushed and the files that changed while
    /// uploading, or `None` if another device took the next head first.
    fn push(&mut self, repo: &mut Repo, local: BTreeMap<PathBuf, Local>) -> Result<Option<(usize, BTreeSet<PathBuf>)>> {
        let count = local.len();
        for (path, change) in &local {
            let what = match change {
                Local::Delete => "delete".to_string(),
                Local::Put { node, .. } => describe(Some(node)),
            };
            trace!(
                "{} push onto {:?}: {} {what}",
                self.device,
                self.state.base.as_ref().map(|b| b.seq),
                path.display()
            );
        }
        // a folder emptied stays in the account: only `remove_from_cloud`
        // takes one out, which is how other computers tell the two apart
        let mut kept = Vec::new();
        let mut next_folders: Option<BTreeSet<String>> = None;
        if self.folders.is_some() {
            let trees = Trees::new(repo);
            let mut folders = account_folders_in(&trees, self.base_tree()?)?;
            for (path, change) in &local {
                let mut comps = path.components();
                let Some(Component::Normal(first)) = comps.next() else {
                    continue;
                };
                let top = first.to_string_lossy();
                if top.starts_with('.') {
                    continue;
                }
                let has_child = comps.next().is_some();
                match change {
                    Local::Put { node, .. } if has_child || node.is_dir() => {
                        _ = folders.insert(top.into_owned());
                    }
                    Local::Delete if !has_child => {
                        _ = folders.remove(&*top);
                    }
                    _ => {}
                }
            }
            next_folders = Some(folders);

            let emptying: BTreeSet<PathBuf> = local
                .iter()
                .filter(|(p, change)| matches!(change, Local::Delete) && p.components().count() > 1)
                .filter_map(|(p, _)| p.components().next().map(|c| PathBuf::from(c.as_os_str())))
                .filter(|root| !local.contains_key(root))
                .collect();
            for root in emptying {
                if let Some(mut node) = trees.lookup(self.base_tree()?, &root)?.filter(Node::is_dir) {
                    node.subtree = None;
                    kept.push((root, TreeEdit::Put(node)));
                }
            }
        }
        let mut sent = Vec::new();
        let files_total: u64 = local
            .values()
            .filter(|c| matches!(c, Local::Put { source: Some(_), .. }))
            .count() as u64;
        let bytes_total: u64 = local
            .values()
            .map(|c| match c {
                Local::Put { node, source: Some(_) } => node.meta.size,
                _ => 0,
            })
            .sum();
        let push_progress = self.progress.as_ref().filter(|_| files_total > 0).map(|cb| {
            let state = Arc::new(PushProgress {
                cb: Arc::clone(cb),
                started: Instant::now(),
                files_total,
                bytes_total,
                files_done: std::sync::atomic::AtomicU64::new(0),
                bytes_done: std::sync::atomic::AtomicU64::new(0),
                last_cb_ms: std::sync::atomic::AtomicU64::new(0),
            });
            state.emit(None, true);
            state
        });
        let edits: Vec<(PathBuf, TreeEdit)> = local
            .into_iter()
            .map(|(path, change)| {
                let edit = match change {
                    Local::Delete => TreeEdit::Delete,
                    Local::Put { node, source: None } => TreeEdit::Put(*node),
                    Local::Put {
                        node,
                        source: Some(src),
                    } => {
                        sent.push((path.clone(), node.meta.size, node.meta.mtime));
                        let reader: Box<dyn Read + Send> = match &push_progress {
                            Some(prog) => Box::new(ProgressReader {
                                inner: LazyFile::new(src),
                                label: path.display().to_string(),
                                progress: Arc::clone(prog),
                                finished: false,
                            }),
                            None => Box::new(LazyFile::new(src)),
                        };
                        TreeEdit::PutFile { node: *node, reader }
                    }
                };
                (path, edit)
            })
            .chain(kept)
            .collect();
        // files are read from here on
        let reading = SystemTime::now();
        let tree = repo.splice_tree_indexed(self.base_tree()?, edits)?;
        if let Some(prog) = &push_progress {
            prog.emit(None, true);
        }

        let mut snap = SnapshotOptions::default()
            .host(Some(self.device.clone()))
            .to_snapshot()?;
        snap.tree = tree;
        snap.paths = self.folder.to_string_lossy().parse()?;
        let snap_id = repo.save_snapshot(&snap)?;
        let id = snapshot_hex(&snap_id);

        let head = Head::next_in(
            &self.signing,
            self.state.heads.known.as_ref(),
            &id,
            self.state.devices.len(),
            self.secret()?.0,
        );
        if !self.coord.append(&head)? {
            debug!("head {} taken by another device, retrying", head.seq);
            if let Err(e) = repo.delete_snapshots(&[snap_id]) {
                debug!("removing superseded snapshot {id}: {e:#}");
            }
            return Ok(None);
        }
        self.accept_own_head(&head)?;
        let tree_hex = hex(&tree);
        self.state.account_folders = next_folders.map(|f| (tree_hex.clone(), f));
        self.state.base = Some(Base {
            seq: head.seq,
            snapshot: id,
            tree: tree_hex,
        });
        info!("pushed head {}: {count} changes", head.seq);

        // a file written during upload may have mixed contents: send it again
        let mut moved = BTreeSet::new();
        for (path, size, mtime) in sent {
            _ = self.state.racy.remove(&path);
            let now = self.local(&path).and_then(|p| fs::symlink_metadata(p).ok());
            let same = now.is_some_and(|m| {
                m.len() == size && m.modified().ok().and_then(|t| Timestamp::try_from(t).ok()) == mtime
            });
            if !same {
                _ = moved.insert(path);
            } else if mtime.is_some_and(|m| {
                let m = SystemTime::from(m);
                // a write after the read in the same tick as the one before
                // leaves size and mtime as they were
                reading.duration_since(m).map_or(true, |age| age <= racy_window(m))
            }) {
                _ = self.state.racy.insert(path);
            }
        }
        Ok(Some((count, moved)))
    }

    /// Delete `path` here, unless it changed since `base` (the node it was).
    fn remove(&mut self, path: &Path, base: Option<&Node>) -> Result<()> {
        let Some(dest) = self.local(path) else {
            return Ok(());
        };
        // Documents stays, even emptied: it's a place, not a synced file
        if self.is_folder_root(path) {
            return Ok(());
        }
        let is_dir = fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir());
        if !is_dir && changed_since(&dest, base) {
            // saved after this cycle looked: a change beats a delete
            info!("{} changed here: kept, not deleted", path.display());
            _ = self.pending.insert(path.to_path_buf());
            return Ok(());
        }
        if path.starts_with(".omacloud") && !is_setting(path) {
            match fs::remove_file(&dest) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => return Ok(()),
            }
        }
        if is_setting(path) {
            // a setting goes to history first, and home's directories stay
            self.back_up(path)?;
            match fs::remove_file(&dest) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => return Ok(()),
            }
        }
        if is_dir {
            // only an empty directory is removed; anything in it stays
            _ = fs::remove_dir(&dest);
        } else {
            match fs::remove_file(&dest) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("removing {}", dest.display()));
                }
                _ => {}
            }
        }
        let mut dir = dest.parent();
        let top = |d: &Path| self.folders.is_some() && d.parent() == Some(self.folder.as_path());
        while let Some(d) = dir.filter(|d| *d != self.folder && !top(d)) {
            if fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
        Ok(())
    }

    /// A conflict copy name for `path` that nothing on disk or planned in
    /// this pull uses yet. Names have one second resolution, so two versions
    /// losing within a second would otherwise overwrite each other's copy.
    fn free_conflict_name(&mut self, path: &Path, mtime: Option<Timestamp>, device: &str) -> PathBuf {
        let mut n = 0;
        loop {
            let name = conflict_name(path, mtime, device, n);
            let taken =
                self.reserved.contains(&name) || self.local(&name).is_some_and(|p| fs::symlink_metadata(p).is_ok());
            if !taken {
                _ = self.reserved.insert(name.clone());
                return name;
            }
            n += 1;
        }
    }

    /// Make room for `path`: anything in the way that isn't a directory
    /// moves aside as a conflict copy, and the parent directories exist.
    fn prepare_write(&mut self, path: &Path, node: &Node, created_dirs: &mut HashSet<PathBuf>) -> Result<()> {
        let dest = self.local(path).ok_or_else(|| anyhow!("settings sync is off"))?;
        let parent = dest.parent().ok_or_else(|| anyhow!("bad path"))?;
        if path.starts_with(".omacloud") {
            self.back_up(path)?;
            if !created_dirs.contains(parent) {
                fs::create_dir_all(parent)?;
                _ = created_dirs.insert(parent.to_path_buf());
            }
            return Ok(());
        }
        if !created_dirs.contains(parent) {
            let mut prefix = PathBuf::new();
            for c in path.parent().into_iter().flat_map(Path::components) {
                prefix.push(c);
                self.move_aside_unless_dir(&prefix)?;
            }
            fs::create_dir_all(parent)?;
            _ = created_dirs.insert(parent.to_path_buf());
        }
        let in_the_way =
            fs::symlink_metadata(&dest).is_ok_and(|m| if node.is_dir() { !m.is_dir() } else { m.is_dir() });
        if in_the_way {
            let device = self.device.clone();
            let copy = self.free_conflict_name(path, None, &device);
            fs::rename(&dest, self.on_disk(&copy))?;
            _ = self.pending.insert(copy);
        }
        Ok(())
    }

    /// Satisfy renamed/moved files locally from paths about to be deleted,
    /// verifying content blob hashes against the local file before reusing it.
    /// Returns the indices in `writes` that were satisfied locally.
    fn apply_local_moves(
        &mut self,
        repo: &Repo,
        trees: &Trees<'_>,
        base_tree: Option<TreeId>,
        deletes: &[PathBuf],
        writes: &[(PathBuf, Node)],
    ) -> Result<HashSet<usize>> {
        let mut satisfied = HashSet::new();
        let mut consumed = HashSet::new();
        if deletes.is_empty() || writes.is_empty() {
            return Ok(satisfied);
        }
        // Index non-empty regular files in `deletes` by their restic blob list.
        let mut sources: BTreeMap<Vec<DataId>, Vec<(PathBuf, PathBuf, Node)>> = BTreeMap::new();
        for del in deletes {
            if del.starts_with(".omacloud") {
                continue;
            }
            let Some(src_disk) = self.local(del) else {
                continue;
            };
            let Some(base_node) = trees.lookup(base_tree, del)? else {
                continue;
            };
            if !base_node.is_file() || base_node.meta.size == 0 {
                continue;
            }
            let Some(blobs) = base_node.content.as_ref().filter(|b| !b.is_empty()) else {
                continue;
            };
            if fs::symlink_metadata(&src_disk).is_ok_and(|m| m.is_file()) && !changed_since(&src_disk, Some(&base_node))
            {
                sources
                    .entry(blobs.clone())
                    .or_default()
                    .push((del.clone(), src_disk, base_node));
            }
        }
        if sources.is_empty() {
            return Ok(satisfied);
        }
        // Count how many writes want each content list so 1:1 renames can use
        // O(1) `fs::rename` while 1:N copies use `fs::copy`.
        let mut demand: BTreeMap<&[DataId], usize> = BTreeMap::new();
        for (path, node) in writes {
            if !path.starts_with(".omacloud")
                && node.is_file()
                && node.meta.size > 0
                && let Some(blobs) = node.content.as_deref().filter(|b| !b.is_empty())
                && sources.contains_key(blobs)
            {
                *demand.entry(blobs).or_default() += 1;
            }
        }
        if demand.is_empty() {
            return Ok(satisfied);
        }
        let mut created_dirs = HashSet::new();
        let mut verified: HashSet<PathBuf> = HashSet::new();
        for (idx, (path, node)) in writes.iter().enumerate() {
            if path.starts_with(".omacloud") || !node.is_file() || node.meta.size == 0 {
                continue;
            }
            let Some(blobs) = node.content.as_deref().filter(|b| !b.is_empty()) else {
                continue;
            };
            let Some(cands) = sources.get(blobs) else {
                continue;
            };
            // Skip edge cases where the destination collides with an ancestor/descendant delete.
            if deletes.iter().any(|d| path.starts_with(d) || d.starts_with(path)) {
                continue;
            }
            let Some(dest) = self.local(path) else {
                continue;
            };
            let base_dest = trees.lookup(base_tree, path)?;
            if changed_since(&dest, base_dest.as_ref()) {
                continue;
            }
            let Some((src_rel, src_disk, _)) = cands.iter().find(|(rel, _, _)| !consumed.contains(rel)) else {
                continue;
            };
            if !verified.contains(src_disk) {
                if !file_matches(repo, src_disk, node)? {
                    continue;
                }
                _ = verified.insert(src_disk.clone());
            }
            self.prepare_write(path, node, &mut created_dirs)?;
            let parent = dest.parent().ok_or_else(|| anyhow!("bad path"))?;
            let name = dest
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| node.name().to_string_lossy().into_owned());
            let tmp = parent.join(format!(
                "{TEMP_PREFIX}{name}-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            let can_rename = demand.get(blobs).copied().unwrap_or(0) == 1;
            let moved_in_place = if can_rename && fs::rename(src_disk, &tmp).is_ok() {
                true
            } else {
                if fs::copy(src_disk, &tmp).is_err() {
                    _ = fs::remove_file(&tmp);
                    continue;
                }
                false
            };
            let apply_meta = (|| -> Result<()> {
                let f = File::open(&tmp)?;
                let mode = node.meta.mode.map_or(0o644, |m| m & 0o777);
                f.set_permissions(fs::Permissions::from_mode(mode))?;
                if let Some(mtime) = node.meta.mtime {
                    f.set_modified(SystemTime::from(mtime))?;
                }
                Ok(())
            })();
            if apply_meta.is_err() || fs::rename(&tmp, &dest).is_err() {
                if moved_in_place {
                    _ = fs::rename(&tmp, src_disk);
                } else {
                    _ = fs::remove_file(&tmp);
                }
                continue;
            }
            if moved_in_place {
                _ = consumed.insert(src_rel.clone());
            }
            _ = satisfied.insert(idx);
            debug!("reused local file {} -> {}", src_rel.display(), path.display());
        }
        Ok(satisfied)
    }

    /// Write every node, fetching contents concurrently: each file is at
    /// least one request to the repository, and in sequence a pull of many
    /// small files over a slow link would take minutes. Returns how many
    /// paths were saved here meanwhile and kept (see [`changed_since`]).
    fn write_all(&mut self, repo: &Repo, trees: &Trees<'_>, writes: &[(PathBuf, Node)]) -> Result<usize> {
        let mut created_dirs = HashSet::new();
        for (path, node) in writes {
            self.prepare_write(path, node, &mut created_dirs)?;
        }
        // what a person reaches for first arrives first: small files before
        // large, documents before pictures, newest first. A new machine is
        // usable while its photos still stream in.
        let base_tree = self.base_tree()?;
        let mut dests = Vec::with_capacity(writes.len());
        for (path, node) in writes {
            let Some(dest) = self.local(path) else {
                continue;
            };
            let order: PullOrder = (
                node.meta.size > BIG_FILE,
                self.folder_rank(path),
                std::cmp::Reverse(node.meta.mtime),
            );
            let base = trees.lookup(base_tree, path)?;
            dests.push((path, dest, node, base, order));
        }
        dests.sort_by_key(|d| d.4);
        // the big files come last; only the first few threads go on to them
        let small = dests.partition_point(|d| !d.4.0);
        let total: u64 = dests.iter().map(|d| d.2.meta.size).sum();
        let (next, next_big) = (
            std::sync::atomic::AtomicUsize::new(0),
            std::sync::atomic::AtomicUsize::new(small),
        );
        let done_bytes = std::sync::atomic::AtomicU64::new(0);
        let done_files = std::sync::atomic::AtomicU64::new(0);
        let failed: Mutex<Option<anyhow::Error>> = Mutex::new(None);
        let kept: Mutex<Vec<(usize, PathBuf)>> = Mutex::new(Vec::new());
        let started = Instant::now();
        let last_report_ms = std::sync::atomic::AtomicU64::new(0);
        let last_cb_ms = std::sync::atomic::AtomicU64::new(0);
        let progress_cb = self.progress.as_ref();
        let total_files = dests.len() as u64;
        if let Some(cb) = progress_cb
            && total_files > 0
        {
            cb(&SyncProgress {
                phase: "pulling".into(),
                file: dests.first().map(|d| d.0.display().to_string()),
                files_done: 0,
                files_total: total_files,
                bytes_done: 0,
                bytes_total: total,
                speed_bps: None,
            });
        }
        std::thread::scope(|scope| {
            for t in 0..PULL_THREADS.min(dests.len()) {
                let (dests, next, next_big, done_bytes, done_files, failed, kept, last_report_ms, last_cb_ms) = (
                    &dests,
                    &next,
                    &next_big,
                    &done_bytes,
                    &done_files,
                    &failed,
                    &kept,
                    &last_report_ms,
                    &last_cb_ms,
                );
                scope.spawn(move || {
                    use std::sync::atomic::Ordering::Relaxed;
                    loop {
                        if failed.lock().unwrap().is_some() {
                            return;
                        }
                        let i = match next.fetch_add(1, Relaxed) {
                            i if i < small => i,
                            _ if t < BIG_PULLS => next_big.fetch_add(1, Relaxed),
                            _ => return,
                        };
                        let Some((rel, dest, node, base, _)) = dests.get(i) else {
                            return;
                        };
                        match write_file(dest, repo, node, base.as_ref()) {
                            Ok(None) => {}
                            Ok(Some(tmp)) => kept.lock().unwrap().push((i, tmp)),
                            Err(e) => {
                                _ = failed.lock().unwrap().get_or_insert(e);
                                return;
                            }
                        }
                        let done = done_bytes.fetch_add(node.meta.size, Relaxed) + node.meta.size;
                        let files_now = done_files.fetch_add(1, Relaxed) + 1;
                        let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        if let Some(cb) = progress_cb {
                            let prev_cb = last_cb_ms.load(Relaxed);
                            let at_end = files_now >= total_files;
                            if (at_end || now_ms.saturating_sub(prev_cb) >= 250)
                                && last_cb_ms.compare_exchange(prev_cb, now_ms, Relaxed, Relaxed).is_ok()
                            {
                                let speed_bps = (now_ms >= 200 && done > 0).then(|| done.saturating_mul(1000) / now_ms);
                                cb(&SyncProgress {
                                    phase: "pulling".into(),
                                    file: Some(rel.display().to_string()),
                                    files_done: files_now,
                                    files_total: total_files,
                                    bytes_done: done,
                                    bytes_total: total,
                                    speed_bps,
                                });
                            }
                        }
                        let prev_ms = last_report_ms.load(Relaxed);
                        if now_ms.saturating_sub(prev_ms) >= 5_000
                            && last_report_ms
                                .compare_exchange(prev_ms, now_ms, Relaxed, Relaxed)
                                .is_ok()
                        {
                            info!(
                                "pulling: {} of {} files, {} of {} MB",
                                files_now.min(total_files),
                                dests.len(),
                                done / 1_000_000,
                                total / 1_000_000
                            );
                        }
                    }
                });
            }
        });
        let kept = kept.into_inner().unwrap();
        if let Some(err) = failed.into_inner().unwrap() {
            for (_, tmp) in &kept {
                _ = fs::remove_file(tmp);
            }
            return Err(err);
        }
        // saved here during the pull: the new version lands beside it
        let mut conflicts = 0usize;
        for (i, tmp) in &kept {
            let (path, dest, node, _, _) = &dests[*i];
            if is_setting(path) {
                // no copies among settings: hold the other version instead
                warn!(
                    "{} changed here during a pull; kept this version, the other waits for `omacloud conflicts resolve`",
                    path.display()
                );
                if node.is_file() {
                    self.park(path, &fs::read(tmp)?)?;
                }
                _ = fs::remove_file(tmp);
                conflicts += 1;
                continue;
            }
            if path.starts_with(".omacloud") {
                // Internal `.omacloud/` state (merged/packages/choices/secrets) lives in data dirs,
                // never as user conflict copies in the synced folder.
                fs::rename(tmp, dest)?;
                continue;
            }
            let mtime = fs::symlink_metadata(dest)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| Timestamp::try_from(t).ok());
            let device = self.device.clone();
            let copy = self.free_conflict_name(path, mtime, &device);
            info!(
                "{} changed here during a pull; kept as {}",
                path.display(),
                copy.display()
            );
            match fs::rename(dest, self.on_disk(&copy)) {
                Ok(()) => {
                    _ = self.pending.insert(copy);
                    conflicts += 1;
                }
                // gone meanwhile: nothing to keep
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("moving {} aside", dest.display())),
            }
            fs::rename(tmp, dest)?;
        }
        Ok(conflicts)
    }

    /// Which folders come first in a pull: Desktop and Documents (and
    /// settings) before other folders, pictures, music and videos last.
    fn folder_rank(&self, path: &Path) -> u8 {
        if self.folders.is_none() || path.starts_with(".omacloud") {
            return 0;
        }
        match path.components().next().and_then(|c| c.as_os_str().to_str()) {
            Some("Desktop" | "Documents") => 0,
            Some("Pictures" | "Music" | "Videos") => 2,
            _ => 1,
        }
    }

    /// Give an identical local file the synced version's mtime and mode, so
    /// it matches the base and isn't pushed back.
    fn adopt_metadata(&self, path: &Path, node: &Node) -> Result<()> {
        let Some(full) = self.local(path) else {
            return Ok(());
        };
        if !node.is_file() {
            return Ok(());
        }
        // the owner sets mode and time through any handle: a read-only
        // file's too
        let f = File::open(&full)?;
        if let Some(mode) = node.meta.mode {
            f.set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
        }
        if let Some(mtime) = node.meta.mtime {
            f.set_modified(SystemTime::from(mtime))?;
        }
        Ok(())
    }

    fn move_aside_unless_dir(&mut self, rel: &Path) -> Result<()> {
        let full = self.on_disk(rel);
        match fs::symlink_metadata(&full) {
            Ok(m) if !m.is_dir() => {
                let device = self.device.clone();
                let copy = self.free_conflict_name(rel, None, &device);
                fs::rename(&full, self.on_disk(&copy))?;
                _ = self.pending.insert(copy);
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// Open an already-initialized epoch repository with its password to recover
/// the master key after an interruption during `rotate()`.
fn open_epoch_with_password(spec: &RepoSpec, password: &str) -> Result<rustic_core::repofile::MasterKey> {
    let mut options = spec.options.clone();
    _ = options.remove("bandwidth");
    if !spec.is_remote() {
        _ = options.remove("connections");
    }
    let backend = crate::storage::open_backend(&spec.repository, &options)?;
    let be = rustic_core::RepositoryBackends::new(backend, None);
    let repo = rustic_core::Repository::new(&rustic_core::RepositoryOptions::default(), &be)?
        .open(&rustic_core::Credentials::password(password))?;
    Ok(repo.key())
}

/// Whether what's at `full`, `local` as found there, is `remote`.
fn same_content(repo: &Repo, full: &Path, local: &Node, remote: &Node) -> Result<bool> {
    if let (NodeType::Symlink { .. }, NodeType::Symlink { .. }) = (&local.node_type, &remote.node_type) {
        return Ok(local.node_type.to_link() == remote.node_type.to_link());
    }
    if !(local.is_file() && remote.is_file()) || local.meta.size != remote.meta.size {
        return Ok(false);
    }
    file_matches(repo, full, remote)
}

/// `check` for each of `items`, on up to [`PULL_THREADS`] threads: reading
/// and hashing many files waits on the disk.
fn each_at_once<T: Sync>(items: &[T], check: impl Fn(&T) -> Result<bool> + Sync) -> Result<Vec<bool>> {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    let next = AtomicUsize::new(0);
    let mut out = vec![false; items.len()];
    std::thread::scope(|scope| -> Result<()> {
        let workers: Vec<_> = (0..PULL_THREADS.min(items.len()))
            .map(|_| {
                scope.spawn(|| -> Result<Vec<usize>> {
                    let mut yes = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Relaxed);
                        let Some(item) = items.get(i) else {
                            return Ok(yes);
                        };
                        if check(item)? {
                            yes.push(i);
                        }
                    }
                })
            })
            .collect();
        for w in workers {
            for i in w.join().expect("a check")? {
                out[i] = true;
            }
        }
        Ok(())
    })?;
    Ok(out)
}

/// How long after its mtime a file may still change unseen (see
/// [`State::racy`]): at least a tick of the clock that stamps it, up to two
/// seconds (FAT) where mtimes are whole seconds.
fn racy_window(mtime: SystemTime) -> Duration {
    let fine = mtime
        .duration_since(SystemTime::UNIX_EPOCH)
        .is_ok_and(|t| t.subsec_nanos() != 0);
    if fine { RACY_WINDOW_FINE } else { RACY_WINDOW }
}

/// Write `node` at `path` through a temp file renamed into place, with the
/// synced mtime and mode. The parent directory must exist. If what's at
/// `path` changed since `base` (the node it was), it stays, and the temp
/// file holding the new version is returned.
fn write_file(dest: &Path, repo: &Repo, node: &Node, base: Option<&Node>) -> Result<Option<PathBuf>> {
    let dest = dest.to_path_buf();
    if node.is_dir() {
        fs::create_dir_all(&dest)?;
        if let Some(mode) = node.meta.mode {
            fs::set_permissions(&dest, fs::Permissions::from_mode(mode & 0o777))?;
        }
        return Ok(None);
    }
    // already here, from a pull that was cut off or because the same file
    // was put here some other way (copied over before this folder synced):
    // the same content needs no rewrite and no conflict copy, only the
    // other computer's time and mode
    if node.is_file() && same_file_here(repo, &dest, node)? {
        return Ok(None);
    }
    let parent = dest.parent().ok_or_else(|| anyhow!("bad path"))?;
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| node.name().to_string_lossy().into_owned());
    let resumable =
        node.is_file() && node.meta.size > BIG_FILE && node.content.as_ref().is_some_and(|blobs| blobs.len() > 1);
    let tmp = if resumable {
        let digest = content_digest(node.content.as_deref().unwrap_or_default());
        parent.join(format!("{TEMP_PREFIX}part-{name}-{digest}"))
    } else {
        parent.join(format!(
            "{TEMP_PREFIX}{name}-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ))
    };
    let prep = (|| -> Result<()> {
        if let NodeType::Symlink { .. } = node.node_type {
            std::os::unix::fs::symlink(node.node_type.to_link(), &tmp)?;
        } else if resumable {
            let mut f = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&tmp)?;
            let blobs = node.content.as_deref().unwrap_or_default();
            let (matched_blobs, matched_bytes) = verified_prefix(repo, &mut f, blobs);
            f.set_len(matched_bytes)?;
            f.seek(SeekFrom::Start(matched_bytes))?;
            if matched_blobs < blobs.len() {
                let mut rem = node.clone();
                rem.content = Some(blobs[matched_blobs..].to_vec());
                if let Err(e) = repo.dump(&rem, &mut f) {
                    _ = f.flush();
                    return Err(e.into());
                }
            }
            let mode = node.meta.mode.map_or(0o644, |m| m & 0o777);
            if mode != 0o600 {
                f.set_permissions(fs::Permissions::from_mode(mode))?;
            }
            if let Some(mtime) = node.meta.mtime {
                f.set_modified(SystemTime::from(mtime))?;
            }
        } else {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            repo.dump(node, &mut f)?;
            let mode = node.meta.mode.map_or(0o644, |m| m & 0o777);
            if mode != 0o600 {
                f.set_permissions(fs::Permissions::from_mode(mode))?;
            }
            if let Some(mtime) = node.meta.mtime {
                f.set_modified(SystemTime::from(mtime))?;
            }
        }
        Ok(())
    })();
    if let Err(e) = prep {
        if !resumable {
            _ = fs::remove_file(&tmp);
        }
        return Err(e);
    }
    // checked last, as late as can be: a download can take a while
    if changed_since(&dest, base) {
        return Ok(Some(tmp));
    }
    if let Err(e) = fs::rename(&tmp, &dest) {
        if !resumable {
            _ = fs::remove_file(&tmp);
        }
        return Err(e.into());
    }
    Ok(None)
}

/// Short deterministic hex digest of a file's blob list for resumable `.part` naming.
fn content_digest(blobs: &[DataId]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for id in blobs {
        h.update(hex(id).as_bytes());
    }
    hex::encode(&h.finalize()[..6])
}

/// Count how many leading `blobs` are already intact in `file` so a large pull
/// can resume after an interruption instead of starting over from byte 0.
fn verified_prefix(repo: &Repo, file: &mut File, blobs: &[DataId]) -> (usize, u64) {
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return (0, 0);
    };
    if len == 0 || file.seek(SeekFrom::Start(0)).is_err() {
        return (0, 0);
    }
    let mut reader = io::BufReader::new(file);
    let mut matched = 0usize;
    let mut offset = 0u64;
    for id in blobs {
        let Ok(entry) = repo.get_index_entry(id) else {
            break;
        };
        let blob_len = u64::from(entry.data_length());
        if offset.saturating_add(blob_len) > len {
            break;
        }
        if !id.blob_matches_reader(blob_len, &mut reader) {
            break;
        }
        matched += 1;
        offset += blob_len;
    }
    (matched, offset)
}

/// Whether what's at `path` is no longer what the base recorded (`base`, or
/// nothing): saved after this cycle looked for local changes. A pull must
/// not replace or delete it. Nothing there is no change worth keeping.
fn changed_since(path: &Path, base: Option<&Node>) -> bool {
    let Ok(m) = fs::symlink_metadata(path) else {
        return false;
    };
    let Some(b) = base else {
        return true;
    };
    if m.file_type().is_symlink() {
        !matches!(b.node_type, NodeType::Symlink { .. })
            || fs::read_link(path).map_or(true, |t| t.as_path() != b.node_type.to_link())
    } else if m.is_file() {
        let mtime = m.modified().ok().and_then(|t| Timestamp::try_from(t).ok());
        !(b.is_file()
            && b.meta.size == m.len()
            && b.meta.mtime == mtime
            && b.meta.mode.is_none_or(|bm| (bm & 0o777) == (m.mode() & 0o777)))
    } else {
        !(m.is_dir() && b.is_dir())
    }
}

/// Replace the file at `path` with `content` the way an editor saves: a temp
/// file beside it, flushed, renamed over it. A crash leaves the old version
/// or the new one, never half of one. Keeps the file's mode, and writes
/// through a symlink to where it points.
fn replace_file(path: &Path, content: &[u8]) -> Result<()> {
    let path = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => fs::canonicalize(path)?,
        _ => path.to_path_buf(),
    };
    let mode = fs::metadata(&path).ok().map(|m| m.permissions().mode() & 0o7777);
    write_atomic(&path, content, Some(mode.unwrap_or(0o644)), true)
}

/// Make `dir` and its parents under `root`, readable by this user alone:
/// settings backups and held versions can hold anything a setting does.
fn private_dirs(root: &Path, dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    // made by an earlier version, open to all
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Keep the newest `keep` backups in `history` (one directory each, named
/// by time) and delete the rest.
fn prune_history(history: &Path, keep: usize) -> Result<()> {
    let mut stamps: Vec<PathBuf> = fs::read_dir(history)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    stamps.sort();
    for old in &stamps[..stamps.len().saturating_sub(keep)] {
        fs::remove_dir_all(old).with_context(|| format!("pruning {}", old.display()))?;
    }
    Ok(())
}

/// Flush the filesystem holding `dir` to disk.
fn sync_filesystem(dir: &Path) -> Result<()> {
    use std::os::fd::AsRawFd;
    let d = File::open(dir)?;
    // SAFETY: syncfs on a descriptor we own for the duration of the call
    if unsafe { libc::syncfs(d.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error()).context("syncfs");
    }
    Ok(())
}

/// Whether the file at `path` holds exactly the content of `node`.
fn file_matches(repo: &Repo, path: &Path, node: &Node) -> Result<bool> {
    content_matches(repo, &File::open(path)?, node)
}

/// Whether `file` holds exactly the content of `node`, read here and never
/// downloaded: cut where the node's blobs end (their lengths are in the
/// index), each part's SHA-256 must be the blob's id, as restic names a blob
/// by the hash of what it holds. A blob the index doesn't know is a
/// difference: a doubt never makes two files the same.
fn content_matches(repo: &Repo, file: &File, node: &Node) -> Result<bool> {
    let blobs: Option<Vec<(Id, u64)>> = node
        .content
        .iter()
        .flatten()
        .map(|id| {
            let entry = repo.get_index_entry(id).ok()?;
            Some((**id, u64::from(entry.data_length())))
        })
        .collect();
    let Some(blobs) = blobs else {
        return Ok(false);
    };
    Ok(holds_blobs(io::BufReader::new(file), &blobs)?)
}

/// Whether `r` is these blobs, by id and length, one after another and
/// nothing more.
fn holds_blobs(mut r: impl Read, blobs: &[(Id, u64)]) -> io::Result<bool> {
    for (id, len) in blobs {
        if !id.blob_matches_reader(*len, &mut r) {
            return Ok(false);
        }
    }
    Ok(r.read(&mut [0u8; 1])? == 0)
}

/// Whether the file at `path` already holds `node`'s content; if so it takes
/// the node's mode and time. All through one handle, and only if nothing
/// saved over it meanwhile: a save landing now must keep its own time, or
/// it would look unchanged and never sync. Best effort, and without writing
/// to it (it may be read-only): a mode or time that doesn't stick only
/// means the same content is sent again, which costs nothing.
fn same_file_here(repo: &Repo, path: &Path, node: &Node) -> Result<bool> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // a regular file before opening it, and opened without waiting: opening
    // a named pipe would wait for a writer that never comes
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return Ok(false);
    }
    let Ok(file) = File::options().read(true).custom_flags(libc::O_NONBLOCK).open(path) else {
        return Ok(false);
    };
    let before = file.metadata()?;
    if !before.is_file() || before.len() != node.meta.size || !content_matches(repo, &file, node)? {
        return Ok(false);
    }
    let after = file.metadata()?;
    let unchanged = after.len() == before.len()
        && after.modified().ok() == before.modified().ok()
        && fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.dev() == before.dev() && m.ino() == before.ino());
    if !unchanged {
        return Ok(false);
    }
    if let Some(mode) = node.meta.mode {
        _ = file.set_permissions(fs::Permissions::from_mode(mode & 0o777));
    }
    if let Some(mtime) = node.meta.mtime {
        _ = file.set_modified(SystemTime::from(mtime));
    }
    Ok(true)
}

fn describe(node: Option<&Node>) -> String {
    node.map_or_else(
        || "gone".to_string(),
        |n| format!("{}B@{:?}", n.meta.size, n.meta.mtime),
    )
}

fn node_meta(m: &fs::Metadata, mtime: Timestamp) -> Metadata {
    Metadata {
        mode: Some(m.mode() & 0o777),
        mtime: Some(mtime),
        uid: Some(m.uid()),
        gid: Some(m.gid()),
        size: if m.is_file() { m.len() } else { 0 },
        ..Metadata::default()
    }
}

/// Opens the file on first read, so a large push doesn't hold a descriptor
/// per file.
struct PushProgress {
    cb: ProgressCallback,
    started: Instant,
    files_total: u64,
    bytes_total: u64,
    files_done: std::sync::atomic::AtomicU64,
    bytes_done: std::sync::atomic::AtomicU64,
    last_cb_ms: std::sync::atomic::AtomicU64,
}

impl PushProgress {
    fn emit(&self, file: Option<&str>, force: bool) {
        use std::sync::atomic::Ordering::Relaxed;
        let now_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if !force {
            let prev = self.last_cb_ms.load(Relaxed);
            if now_ms.saturating_sub(prev) < 250
                || self
                    .last_cb_ms
                    .compare_exchange(prev, now_ms, Relaxed, Relaxed)
                    .is_err()
            {
                return;
            }
        } else {
            self.last_cb_ms.store(now_ms, Relaxed);
        }
        let bytes_done = self.bytes_done.load(Relaxed).min(self.bytes_total);
        let files_done = self.files_done.load(Relaxed).min(self.files_total);
        let speed_bps = (now_ms >= 200 && bytes_done > 0).then(|| bytes_done.saturating_mul(1000) / now_ms);
        (self.cb)(&SyncProgress {
            phase: "pushing".into(),
            file: file.map(str::to_string),
            files_done,
            files_total: self.files_total,
            bytes_done,
            bytes_total: self.bytes_total,
            speed_bps,
        });
    }
}

struct ProgressReader {
    inner: LazyFile,
    label: String,
    progress: Arc<PushProgress>,
    finished: bool,
}

impl Read for ProgressReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.progress
                .bytes_done
                .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
            self.progress.emit(Some(&self.label), false);
        } else if !self.finished {
            self.finished = true;
            self.progress
                .files_done
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.progress.emit(Some(&self.label), false);
        }
        Ok(n)
    }
}

/// Compact unified diff between two UTF-8 settings files (local vs remote).
fn unified_diff(mine: &str, theirs: &str) -> String {
    let a: Vec<&str> = mine.lines().collect();
    let b: Vec<&str> = theirs.lines().collect();
    let mut ops: Vec<(char, &str)> = Vec::new();
    if a.len().saturating_mul(b.len()) <= 400_000 {
        let (n, m) = (a.len(), b.len());
        let mut dp = vec![vec![0u32; m + 1]; n + 1];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i][j] = if a[i] == b[j] {
                    dp[i + 1][j + 1] + 1
                } else {
                    dp[i + 1][j].max(dp[i][j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n || j < m {
            if i < n && j < m && a[i] == b[j] {
                ops.push((' ', a[i]));
                i += 1;
                j += 1;
            } else if i < n && (j == m || dp[i + 1][j] >= dp[i][j + 1]) {
                ops.push(('-', a[i]));
                i += 1;
            } else {
                ops.push(('+', b[j]));
                j += 1;
            }
        }
    } else {
        for line in &a {
            ops.push(('-', line));
        }
        for line in &b {
            ops.push(('+', line));
        }
    }
    let changed: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, (tag, _))| (*tag != ' ').then_some(idx))
        .collect();
    if changed.is_empty() {
        return "Files are identical.".to_string();
    }
    let mut out = String::from("--- This computer\n+++ Other computer\n");
    let mut shown = vec![false; ops.len()];
    for idx in changed {
        let lo = idx.saturating_sub(2);
        let hi = (idx + 3).min(ops.len());
        for flag in &mut shown[lo..hi] {
            *flag = true;
        }
    }
    let mut skipping = false;
    for (idx, (tag, line)) in ops.iter().enumerate() {
        if shown[idx] {
            if skipping {
                out.push_str("...\n");
                skipping = false;
            }
            out.push(*tag);
            out.push(' ');
            out.push_str(line);
            out.push('\n');
        } else {
            skipping = true;
        }
    }
    out.trim_end().to_string()
}

struct LazyFile {
    path: PathBuf,
    file: Option<File>,
    done: bool,
}

impl LazyFile {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: None,
            done: false,
        }
    }
}

impl Read for LazyFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        if self.file.is_none() {
            let f = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&self.path)?;
            if !f.metadata()?.is_file() {
                return Err(io::Error::new(ErrorKind::InvalidInput, "not a regular file"));
            }
            self.file = Some(f);
        }
        let n = self.file.as_mut().unwrap().read(buf)?;
        if n == 0 {
            self.file = None; // done: release the descriptor
            self.done = true;
        }
        Ok(n)
    }
}

fn file_stamp(path: &Path) -> Option<(SystemTime, u64, u64)> {
    let m = fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len(), m.ino()))
}

fn is_plain_rel(path: &Path) -> bool {
    let mut comps = path.components();
    comps.next().is_some_and(|c| matches!(c, Component::Normal(_))) && comps.all(|c| matches!(c, Component::Normal(_)))
}

fn is_single_name(name: &str) -> bool {
    let mut comps = Path::new(name).components();
    !name.is_empty()
        && !name.contains('\0')
        && matches!(comps.next(), Some(Component::Normal(_)))
        && comps.next().is_none()
}

type TreeNodes = HashMap<String, Node>;

/// The account's folders in `tree`: its directories, less Omacloud's own.
fn account_folders_in(trees: &Trees<'_>, tree: Option<TreeId>) -> Result<BTreeSet<String>> {
    Ok(trees
        .nodes_opt(tree)?
        .iter()
        .filter(|(name, node)| node.is_dir() && !name.starts_with('.'))
        .map(|(name, _)| name.clone())
        .collect())
}

fn nodes(repo: &Repo, id: Option<TreeId>) -> Result<TreeNodes> {
    let Some(id) = id else {
        return Ok(TreeNodes::new());
    };
    let tree = repo.get_tree(&id)?;
    let mut out = TreeNodes::with_capacity(tree.nodes.len());
    for n in tree.nodes {
        let name = n.name().to_string_lossy().into_owned();
        anyhow::ensure!(is_single_name(&name), "unsafe node name `{name}` in snapshot tree");
        _ = out.insert(name, n);
    }
    Ok(out)
}

/// Trees read during one operation, each parsed once. Looking up many paths
/// in the same directories (a rescan) would otherwise reparse a directory's
/// tree for every file in it.
struct Trees<'r> {
    repo: &'r Repo,
    cache: RefCell<HashMap<TreeId, Rc<TreeNodes>>>,
    empty: Rc<TreeNodes>,
}

impl<'r> Trees<'r> {
    fn new(repo: &'r Repo) -> Self {
        Self {
            repo,
            cache: RefCell::new(HashMap::new()),
            empty: Rc::new(TreeNodes::new()),
        }
    }

    fn nodes(&self, id: TreeId) -> Result<Rc<TreeNodes>> {
        if let Some(n) = self.cache.borrow().get(&id) {
            return Ok(n.clone());
        }
        let n = Rc::new(nodes(self.repo, Some(id))?);
        _ = self.cache.borrow_mut().insert(id, n.clone());
        Ok(n)
    }

    fn nodes_opt(&self, id: Option<TreeId>) -> Result<Rc<TreeNodes>> {
        match id {
            Some(id) => self.nodes(id),
            None => Ok(self.empty.clone()),
        }
    }

    /// Borrow the node at `path` under `root` without cloning intermediate
    /// directory nodes or the target node itself.
    fn with_lookup<R>(&self, root: Option<TreeId>, path: &Path, f: impl FnOnce(Option<&Node>) -> R) -> Result<R> {
        let mut comps = path.components().peekable();
        let Some(first) = comps.next() else {
            return Ok(f(None));
        };
        let mut tree = root;
        let mut current = first;
        loop {
            let Some(id) = tree else {
                return Ok(f(None));
            };
            let dir = self.nodes(id)?;
            let name = current.as_os_str();
            let node = match name.to_str() {
                Some(s) => dir.get(s),
                None => dir.get(&*name.to_string_lossy()),
            };
            let Some(n) = node else {
                return Ok(f(None));
            };
            match comps.next() {
                None => return Ok(f(Some(n))),
                Some(next) => {
                    tree = n.subtree;
                    current = next;
                }
            }
        }
    }

    fn lookup(&self, root: Option<TreeId>, path: &Path) -> Result<Option<Node>> {
        self.with_lookup(root, path, |n| n.cloned())
    }
}

fn is_leaf(n: &Node) -> bool {
    n.is_file() || matches!(n.node_type, NodeType::Symlink { .. })
}

/// Return emptiness while the trees are already decoded; equal IDs need no reads.
fn diff_trees(
    read: &impl Fn(Option<TreeId>) -> Result<Rc<TreeNodes>>,
    a: Option<TreeId>,
    b: Option<TreeId>,
    prefix: &Path,
    out: &mut BTreeMap<PathBuf, Option<Node>>,
) -> Result<Option<(bool, bool)>> {
    if a == b {
        return Ok(None);
    }
    let (an, bn) = (read(a)?, read(b)?);
    let mut visit = |name: &str, x: Option<&Node>, y: Option<&Node>| -> Result<()> {
        let path = prefix.join(name);
        let x_dir = x.filter(|n| n.is_dir()).and_then(|n| n.subtree);
        let y_dir = y.filter(|n| n.is_dir()).and_then(|n| n.subtree);
        let empty = if x_dir.is_some() || y_dir.is_some() {
            diff_trees(read, x_dir, y_dir, &path, out)?
        } else {
            None
        };
        // empty directories are changes of their own
        let (x_is_dir, y_is_dir) = (x.is_some_and(Node::is_dir), y.is_some_and(Node::is_dir));
        if y_is_dir && (!x_is_dir || x_dir != y_dir) && empty.map_or(y_dir.is_none(), |(_, empty)| empty) {
            _ = out.insert(path.clone(), y.cloned());
        } else if x_is_dir && !y_is_dir && empty.map_or(x_dir.is_none(), |(empty, _)| empty) {
            _ = out.insert(path.clone(), None);
        }
        match (x.filter(|n| is_leaf(n)), y.filter(|n| is_leaf(n))) {
            (Some(_), None) => _ = out.insert(path, None),
            (x, Some(y))
                if x.is_none_or(|x| {
                    x.node_type != y.node_type
                        || x.content != y.content
                        || x.meta.mtime != y.meta.mtime
                        || x.meta.mode != y.meta.mode
                }) =>
            {
                _ = out.insert(path, Some(y.clone()));
            }
            _ => {}
        }
        Ok(())
    };
    for (name, x) in an.iter() {
        visit(name, Some(x), bn.get(name))?;
    }
    for (name, y) in bn.iter() {
        if !an.contains_key(name) {
            visit(name, None, Some(y))?;
        }
    }
    Ok(Some((an.is_empty(), bn.is_empty())))
}

/// Diff two trees for [`Engine::deleted`]: skips `.omacloud` at the root
/// without decoding it, clones no nodes, and reports either a created/changed
/// path (`None`) or a deleted leaf's size (`Some(size)`), along with the
/// leaf's content blob list when it is a regular file.
fn diff_deleted(
    read: &impl Fn(Option<TreeId>) -> Result<Rc<TreeNodes>>,
    a: Option<TreeId>,
    b: Option<TreeId>,
    prefix: &Path,
    on_event: &mut impl FnMut(PathBuf, Option<u64>, Option<&[DataId]>),
) -> Result<Option<(bool, bool)>> {
    if a == b {
        return Ok(None);
    }
    let (an, bn) = (read(a)?, read(b)?);
    let at_root = prefix.as_os_str().is_empty();
    let mut visit = |name: &str, x: Option<&Node>, y: Option<&Node>| -> Result<()> {
        if at_root && name == ".omacloud" {
            return Ok(());
        }
        let path = prefix.join(name);
        let x_dir = x.filter(|n| n.is_dir()).and_then(|n| n.subtree);
        let y_dir = y.filter(|n| n.is_dir()).and_then(|n| n.subtree);
        let empty = if x_dir.is_some() || y_dir.is_some() {
            diff_deleted(read, x_dir, y_dir, &path, on_event)?
        } else {
            None
        };
        let (x_is_dir, y_is_dir) = (x.is_some_and(Node::is_dir), y.is_some_and(Node::is_dir));
        let y_empty_dir =
            y_is_dir && (!x_is_dir || x_dir != y_dir) && empty.map_or(y_dir.is_none(), |(_, empty)| empty);
        match (x.filter(|n| is_leaf(n)), y.filter(|n| is_leaf(n))) {
            (Some(x), None) => on_event(path, Some(x.meta.size), x.content.as_deref()),
            (x, Some(y))
                if x.is_none_or(|x| {
                    x.node_type != y.node_type
                        || x.content != y.content
                        || x.meta.mtime != y.meta.mtime
                        || x.meta.mode != y.meta.mode
                }) =>
            {
                on_event(path, None, y.content.as_deref());
            }
            _ if y_empty_dir => on_event(path, None, None),
            _ => {}
        }
        Ok(())
    };
    for (name, x) in an.iter() {
        visit(name, Some(x), bn.get(name))?;
    }
    for (name, y) in bn.iter() {
        if !an.contains_key(name) {
            visit(name, None, Some(y))?;
        }
    }
    Ok(Some((an.is_empty(), bn.is_empty())))
}

fn walk_local(root: &Path, rel: &Path, skip: &dyn Fn(&Path, bool) -> bool, out: &mut BTreeSet<PathBuf>) -> Result<()> {
    let mut empty = true;
    for e in fs::read_dir(root.join(rel))? {
        let e = e?;
        let path = rel.join(e.file_name());
        let is_dir = e.file_type()?.is_dir();
        if skip(&path, is_dir) {
            continue;
        }
        empty = false;
        if is_dir {
            walk_local(root, &path, skip, out)?;
        } else {
            _ = out.insert(path);
        }
    }
    if empty && !rel.as_os_str().is_empty() {
        _ = out.insert(rel.to_path_buf());
    }
    Ok(())
}

/// Return whether the decoded tree is empty instead of reopening every child.
fn walk_tree_nodes(
    read: &impl Fn(Option<TreeId>) -> Result<Rc<TreeNodes>>,
    tree: Option<TreeId>,
    rel: &Path,
    skip: &dyn Fn(&Path, bool) -> bool,
    out: &mut BTreeSet<PathBuf>,
) -> Result<bool> {
    let children = read(tree)?;
    let empty = children.is_empty();
    for (name, node) in children.iter() {
        let path = rel.join(name);
        // settings directories are walked for the files in them
        let settings_dir = node.is_dir()
            && [SETTINGS, PACKAGES, SECRETS, MERGED, MACHINES, CHOICES]
                .iter()
                .any(|p| Path::new(p).starts_with(&path) || path.starts_with(p));
        if !settings_dir && skip(&path, node.is_dir()) {
            continue;
        }
        if node.is_dir() {
            if walk_tree_nodes(read, node.subtree, &path, skip, out)? {
                _ = out.insert(path);
            }
        } else {
            _ = out.insert(path);
        }
    }
    Ok(empty)
}

/// A delete of `path` if `tree` has it.
fn present(repo: &Repo, tree: Option<TreeId>, path: &Path) -> Result<BTreeMap<PathBuf, Local>> {
    let there = Trees::new(repo).with_lookup(tree, path, |n| n.is_some())?;
    Ok(there.then(|| (path.to_path_buf(), Local::Delete)).into_iter().collect())
}

/// The files below `dir` in `tree`, relative to it: none if it isn't there.
fn files_under(repo: &Repo, tree: Option<TreeId>, dir: &Path) -> Result<BTreeSet<PathBuf>> {
    let mut files = BTreeSet::new();
    let trees = Trees::new(repo);
    let sub = trees.with_lookup(tree, dir, |n| n.filter(|n| n.is_dir()).and_then(|n| n.subtree))?;
    if sub.is_some() {
        let read = |id: Option<TreeId>| trees.nodes_opt(id);
        _ = walk_tree_nodes(&read, sub, Path::new(""), &|_: &Path, _| false, &mut files)?;
    }
    Ok(files)
}

/// Whether a directory path is part of `.omacloud`'s internal settings/state tree.
fn is_internal_dir(path: &Path) -> bool {
    [SETTINGS, PACKAGES, SECRETS, MERGED, MACHINES, CHOICES]
        .iter()
        .any(|p| Path::new(p).starts_with(path) || path.starts_with(p))
}

/// A setting written into home (shared, or this computer's own), as
/// opposed to a file of the folder: backed up first, never a conflict copy.
fn is_setting(path: &Path) -> bool {
    path.starts_with(SETTINGS) || path.starts_with(MACHINES)
}

/// `notes.md` -> `notes.sync-conflict-20260928-104512-laptop.md`, Syncthing's
/// form. The time is the losing version's mtime, or now. `n > 0` makes the
/// name unique when that one is taken: `...-laptop-2.md`.
fn conflict_name(path: &Path, mtime: Option<Timestamp>, device: &str, n: u32) -> PathBuf {
    let device = if n == 0 {
        device.to_string()
    } else {
        format!("{device}-{}", n + 1)
    };
    let when = mtime
        .unwrap_or_else(Timestamp::now)
        .to_zoned(TimeZone::UTC)
        .strftime("%Y%m%d-%H%M%S");
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let name = match path.extension() {
        Some(ext) => format!("{stem}.sync-conflict-{when}-{device}.{}", ext.to_string_lossy()),
        None => format!("{stem}.sync-conflict-{when}-{device}"),
    };
    path.with_file_name(name)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Every version from the last [`ALL_FOR`] stays; then the last of each
/// hour until [`HOURLY_FOR`], then the last of each day.
const ALL_FOR: i64 = 24 * 3600;
const HOURLY_FOR: i64 = 7 * 24 * 3600;

/// Of `snaps` (id, time in seconds, place in the history if it has one),
/// those that thinning lets go: inside the window (from `cutoff` on), older
/// than a day, and not the last of their hour (within a week) or of their
/// day. The last is the latest in the history, a computer's clock being
/// what it is; one no head names (it lost the race for its head) ranks
/// below those that do, by its time.
fn thinned(snaps: &[(String, i64, Option<usize>)], now: i64, cutoff: i64) -> BTreeSet<String> {
    let mut last: BTreeMap<(bool, i64), (Option<usize>, i64, &String)> = BTreeMap::new();
    let mut thinnable = Vec::new();
    for (id, at, place) in snaps {
        let age = now - at;
        if *at < cutoff || age <= ALL_FOR {
            continue;
        }
        let bucket = if age <= HOURLY_FOR {
            (false, at.div_euclid(3600))
        } else {
            (true, at.div_euclid(86_400))
        };
        thinnable.push((id, bucket));
        let rank = (*place, *at, id);
        let kept = last.entry(bucket).or_insert(rank);
        if rank > *kept {
            *kept = rank;
        }
    }
    thinnable
        .into_iter()
        .filter(|(id, bucket)| last.get(bucket).is_none_or(|(_, _, kept)| kept != id))
        .map(|(id, _)| id.clone())
        .collect()
}

/// Pick the tidier: lowest-pubkey member whose standing snapshot is at least
/// `active_cutoff`, else lowest-pubkey member overall.
fn choose_tidier<'a, V>(
    members: &'a BTreeMap<String, V>,
    standing_on: &BTreeMap<String, String>,
    snap_times: &BTreeMap<String, Timestamp>,
    active_cutoff: Timestamp,
) -> Option<&'a String> {
    let active = |device: &String| {
        standing_on
            .get(device)
            .and_then(|id| snap_times.get(id))
            .is_some_and(|&t| t >= active_cutoff)
    };
    members.keys().find(|d| active(d)).or_else(|| members.keys().next())
}

/// Whether un-thinned or expired non-standing snapshots older than
/// [`TIDIER_OVERDUE`] remain, indicating the elected tidier missed cleanup.
fn has_overdue_snapshots(
    snap_times: &BTreeMap<String, Timestamp>,
    old: &BTreeSet<String>,
    thin: &BTreeSet<String>,
    orphans: &BTreeSet<String>,
    standing: &BTreeSet<String>,
    now: Timestamp,
    keep: Duration,
) -> Result<bool> {
    if keep < TIDIER_OVERDUE {
        return Ok(false);
    }
    let overdue_cutoff = now - jiff::SignedDuration::try_from(TIDIER_OVERDUE)?;
    Ok(snap_times.iter().any(|(id, &t)| {
        t < overdue_cutoff && (old.contains(id) || thin.contains(id) || orphans.contains(id)) && !standing.contains(id)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tidier_hands_off_when_lowest_key_member_is_offline_past_active_window() -> Result<()> {
        let now = Timestamp::from_second(1_800_000_000)?;
        let hours_ago = |h: i64| Timestamp::from_second(now.as_second() - h * 3600).unwrap();
        let members = BTreeMap::from([
            ("022c".to_string(), ()),
            ("33af".to_string(), ()),
            ("6054".to_string(), ()),
        ]);
        let standing_on = BTreeMap::from([
            ("022c".to_string(), "s-old".to_string()),
            ("33af".to_string(), "s-old".to_string()),
            ("6054".to_string(), "s-now".to_string()),
        ]);
        let active_cutoff = now - jiff::SignedDuration::try_from(TIDIER_ACTIVE)?;

        // Lowest-key member synced 7 days ago (< 30d retention, > 48h active):
        // active higher-key member takes over instead of stalling for 30 days.
        let times = BTreeMap::from([
            ("s-old".to_string(), hours_ago(7 * 24)),
            ("s-now".to_string(), hours_ago(1)),
        ]);
        assert_eq!(
            choose_tidier(&members, &standing_on, &times, active_cutoff).map(String::as_str),
            Some("6054")
        );

        // Once lowest-key member is active within 48h, it stays tidier.
        let both_active = BTreeMap::from([
            ("s-old".to_string(), hours_ago(12)),
            ("s-now".to_string(), hours_ago(1)),
        ]);
        assert_eq!(
            choose_tidier(&members, &standing_on, &both_active, active_cutoff).map(String::as_str),
            Some("022c")
        );

        // If nobody synced within 48h, fall back to lowest key overall.
        let all_idle = BTreeMap::from([
            ("s-old".to_string(), hours_ago(7 * 24)),
            ("s-now".to_string(), hours_ago(5 * 24)),
        ]);
        assert_eq!(
            choose_tidier(&members, &standing_on, &all_idle, active_cutoff).map(String::as_str),
            Some("022c")
        );

        // Overdue takeover: triggers past 72h for non-standing thinned/old snaps only.
        let old = BTreeSet::new();
        let thin = BTreeSet::from(["s-71h".to_string(), "s-73h".to_string()]);
        let snap_times = BTreeMap::from([
            ("s-71h".to_string(), hours_ago(71)),
            ("s-73h".to_string(), hours_ago(73)),
        ]);
        let orphans = BTreeSet::new();
        assert!(!has_overdue_snapshots(
            &snap_times,
            &old,
            &thin,
            &orphans,
            &BTreeSet::new(),
            now,
            Duration::ZERO
        )?);
        assert!(has_overdue_snapshots(
            &snap_times,
            &old,
            &thin,
            &orphans,
            &BTreeSet::new(),
            now,
            crate::VERSIONS_KEPT
        )?);
        // Standing snapshots never trigger overdue takeover.
        let standing = BTreeSet::from(["s-73h".to_string()]);
        assert!(!has_overdue_snapshots(
            &snap_times,
            &old,
            &thin,
            &orphans,
            &standing,
            now,
            crate::VERSIONS_KEPT
        )?);
        Ok(())
    }

    #[test]
    fn older_versions_thin_to_one_an_hour_then_one_a_day() {
        let hour = 3600;
        let day = 24 * hour;
        let now = 100 * day;
        let cutoff = now - 30 * day;
        let id = |n: &str| n.to_string();
        let snaps = vec![
            // within the last day: all stay
            (id("today-1"), now - 2 * hour, Some(50)),
            (id("today-2"), now - 3 * hour, Some(49)),
            // two days ago, the same hour: the later in the history stays
            (id("h-early"), now - 2 * day + 10, Some(40)),
            (id("h-late"), now - 2 * day + 20, Some(41)),
            // two days ago, another hour: alone, it stays
            (id("h-other"), now - 2 * day - 2 * hour, Some(39)),
            // ten days ago, the same day: one stays, the latest in the
            // history even with an earlier clock
            (id("d-a"), now - 10 * day + 100, Some(20)),
            (id("d-b"), now - 10 * day + 50, Some(21)),
            (id("d-c"), now - 10 * day + 200, None),
            // past the window: tidy's own rule, not this one
            (id("old"), now - 40 * day, Some(1)),
        ];
        let gone = thinned(&snaps, now, cutoff);
        assert_eq!(
            gone,
            ["h-early", "d-a", "d-c"]
                .into_iter()
                .map(String::from)
                .collect::<BTreeSet<_>>()
        );
    }

    #[test]
    fn tree_traversals_reuse_emptiness_and_skip_equal_subtrees() -> Result<()> {
        let id = |byte: u8| -> TreeId { TreeId::from(format!("{byte:02x}").repeat(32).parse::<Id>().unwrap()) };
        let root = id(1);
        let empty = id(2);
        let full = id(3);
        let node = |name: &str, kind| Node::new_node(std::ffi::OsStr::new(name), kind, Metadata::default());
        let mut directory = node("empty", NodeType::Dir);
        directory.subtree = Some(empty);
        let mut populated = node("full", NodeType::Dir);
        populated.subtree = Some(full);
        let trees = BTreeMap::from([
            (
                root,
                Rc::new(TreeNodes::from([
                    ("empty".into(), directory),
                    ("full".into(), populated),
                ])),
            ),
            (empty, Rc::new(TreeNodes::new())),
            (
                full,
                Rc::new(TreeNodes::from([("file".into(), node("file", NodeType::File))])),
            ),
        ]);
        let empty_tree = Rc::new(TreeNodes::new());
        let reads = RefCell::new(BTreeMap::<TreeId, usize>::new());
        let read = |id| -> Result<Rc<TreeNodes>> {
            match id {
                None => Ok(empty_tree.clone()),
                Some(id) => {
                    *reads.borrow_mut().entry(id).or_default() += 1;
                    Ok(trees[&id].clone())
                }
            }
        };
        let mut out = BTreeMap::new();
        diff_trees(&read, None, Some(root), Path::new(""), &mut out)?;
        assert_eq!(reads.borrow().values().copied().collect::<Vec<_>>(), [1, 1, 1]);
        assert!(out[Path::new("empty")].as_ref().unwrap().is_dir());
        assert!(out[Path::new("full/file")].as_ref().unwrap().is_file());
        assert!(!out.contains_key(Path::new("full")));
        reads.borrow_mut().clear();
        out.clear();
        diff_trees(&read, Some(root), None, Path::new(""), &mut out)?;
        assert_eq!(reads.borrow().values().copied().collect::<Vec<_>>(), [1, 1, 1]);
        assert!(out[Path::new("empty")].is_none());
        assert!(out[Path::new("full/file")].is_none());
        reads.borrow_mut().clear();
        out.clear();
        diff_trees(&read, Some(root), Some(root), Path::new(""), &mut out)?;
        assert!(reads.borrow().is_empty());
        assert!(out.is_empty());
        let mut paths = BTreeSet::new();
        walk_tree_nodes(&read, Some(root), Path::new(""), &|_, _| false, &mut paths)?;
        assert_eq!(reads.borrow().values().copied().collect::<Vec<_>>(), [1, 1, 1]);
        assert_eq!(
            paths,
            BTreeSet::from([PathBuf::from("empty"), PathBuf::from("full/file")])
        );
        reads.borrow_mut().clear();
        paths.clear();
        walk_tree_nodes(
            &read,
            Some(root),
            Path::new(""),
            &|p, _| p == Path::new("full"),
            &mut paths,
        )?;
        assert_eq!(reads.borrow().len(), 2);
        assert_eq!(paths, BTreeSet::from([PathBuf::from("empty")]));
        Ok(())
    }

    #[test]
    fn content_is_compared_blob_by_blob_by_hash() {
        use sha2::{Digest, Sha256};
        let parts: [&[u8]; 3] = [b"hello", b" wide", b" world"];
        let blobs: Vec<(Id, u64)> = parts
            .iter()
            .map(|p| (Id::new(Sha256::digest(p).into()), p.len() as u64))
            .collect();
        let holds = |file: &[u8], blobs: &[(Id, u64)]| holds_blobs(file, blobs).unwrap();
        assert!(holds(b"hello wide world", &blobs));
        assert!(holds(b"", &[]));
        assert!(!holds(b"x", &[]));
        // a byte changed in any blob, a file shorter or longer, the same
        // bytes cut elsewhere
        assert!(!holds(b"hello wide World", &blobs));
        assert!(!holds(b"hellO wide world", &blobs));
        assert!(!holds(b"hello wide worl", &blobs));
        assert!(!holds(b"hello wide world!", &blobs));
        let recut = [(blobs[0].0, 6), (blobs[1].0, 4), blobs[2]];
        assert!(!holds(b"hello wide world", &recut));
    }

    #[test]
    fn a_racy_window_is_a_tick_of_the_filesystems_clock() {
        let at = |secs, nanos| SystemTime::UNIX_EPOCH + Duration::new(secs, nanos);
        assert_eq!(racy_window(at(1_700_000_000, 123)), RACY_WINDOW_FINE);
        // whole seconds, as FAT keeps them
        assert_eq!(racy_window(at(1_700_000_000, 0)), RACY_WINDOW);
    }

    #[test]
    fn settings_history_keeps_the_newest() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        for s in 1..=5 {
            fs::create_dir_all(tmp.path().join(format!("20261007-00000{s}/.config")))?;
        }
        prune_history(tmp.path(), 3)?;
        let mut left: Vec<_> = fs::read_dir(tmp.path())?
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["20261007-000003", "20261007-000004", "20261007-000005"]);
        Ok(())
    }

    #[test]
    fn replacing_a_file_keeps_its_mode_and_symlink() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let real = tmp.path().join("real.conf");
        fs::write(&real, "old")?;
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640))?;
        let link = tmp.path().join("link.conf");
        std::os::unix::fs::symlink(&real, &link)?;
        replace_file(&link, b"new")?;
        assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
        assert_eq!(fs::read_to_string(&real)?, "new");
        assert_eq!(fs::metadata(&real)?.permissions().mode() & 0o777, 0o640);
        assert_eq!(fs::read_dir(tmp.path())?.count(), 2); // no temp file left
        Ok(())
    }

    #[test]
    fn diff_deleted_skips_omacloud_subtree_and_reports_deleted_leaf_sizes() -> Result<()> {
        let id = |byte: u8| -> TreeId { TreeId::from(format!("{byte:02x}").repeat(32).parse::<Id>().unwrap()) };
        let root_a = id(1);
        let root_b = id(2);
        let oma_a = id(3);
        let oma_b = id(4);
        let docs_a = id(5);
        let docs_b = id(6);
        let file = |name: &str, size: u64| {
            let m = Metadata {
                size,
                ..Metadata::default()
            };
            Node::new_node(OsStr::new(name), NodeType::File, m)
        };
        let dir = |name: &str, sub: TreeId| {
            let mut n = Node::new_node(OsStr::new(name), NodeType::Dir, Metadata::default());
            n.subtree = Some(sub);
            n
        };
        let trees = BTreeMap::from([
            (
                root_a,
                Rc::new(TreeNodes::from([
                    (".omacloud".into(), dir(".omacloud", oma_a)),
                    ("Documents".into(), dir("Documents", docs_a)),
                ])),
            ),
            (
                root_b,
                Rc::new(TreeNodes::from([
                    (".omacloud".into(), dir(".omacloud", oma_b)),
                    ("Documents".into(), dir("Documents", docs_b)),
                ])),
            ),
            (oma_a, Rc::new(TreeNodes::from([("s".into(), file("s", 10))]))),
            (oma_b, Rc::new(TreeNodes::new())),
            (
                docs_a,
                Rc::new(TreeNodes::from([("gone.txt".into(), file("gone.txt", 42))])),
            ),
            (
                docs_b,
                Rc::new(TreeNodes::from([("added.txt".into(), file("added.txt", 7))])),
            ),
        ]);
        let empty = Rc::new(TreeNodes::new());
        let reads = RefCell::new(BTreeSet::<TreeId>::new());
        let read = |tid: Option<TreeId>| -> Result<Rc<TreeNodes>> {
            match tid {
                None => Ok(empty.clone()),
                Some(tid) => {
                    _ = reads.borrow_mut().insert(tid);
                    Ok(trees[&tid].clone())
                }
            }
        };
        let mut events = BTreeMap::new();
        _ = diff_deleted(&read, Some(root_a), Some(root_b), Path::new(""), &mut |p, ev, _| {
            _ = events.insert(p, ev);
        })?;
        // `.omacloud` subtrees were never read
        assert!(!reads.borrow().contains(&oma_a));
        assert!(!reads.borrow().contains(&oma_b));
        assert_eq!(events.get(Path::new("Documents/gone.txt")), Some(&Some(42)));
        assert_eq!(events.get(Path::new("Documents/added.txt")), Some(&None));
        Ok(())
    }

    #[test]
    fn unified_diff_formats_added_removed_and_unchanged_lines() {
        let diff = unified_diff("a\nb\nc\n", "a\nB\nc\nd\n");
        assert!(diff.contains("--- This computer\n+++ Other computer\n"));
        assert!(diff.contains("- b\n"));
        assert!(diff.contains("+ B\n"));
        assert!(diff.ends_with("+ d"));
        assert_eq!(unified_diff("same\n", "same\n"), "Files are identical.");
    }

    #[test]
    fn changed_since_detects_mode_only_chmod() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("run.sh");
        fs::write(&path, "#!/bin/sh\necho hi\n")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        let meta = fs::symlink_metadata(&path)?;
        let mtime = Timestamp::try_from(meta.modified()?)?;
        let base = Node::new_node(OsStr::new("run.sh"), NodeType::File, node_meta(&meta, mtime));
        assert!(!changed_since(&path, Some(&base)));

        // chmod +x leaves size and mtime unchanged, but changes mode.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        assert!(changed_since(&path, Some(&base)));

        // Restoring original mode makes it unchanged again.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(!changed_since(&path, Some(&base)));
        Ok(())
    }
}
