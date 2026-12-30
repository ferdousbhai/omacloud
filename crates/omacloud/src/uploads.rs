//! Taking in what a browser uploaded (see `omacloud_core::inbox`): the daemon
//! looks at the inbox's marker once a minute, and when it moved, opens each
//! file waiting, checks it, and saves it into the synced folder. The file
//! watcher then sees a new file, and the next sync carries it like any other.

use std::{
    collections::HashSet,
    fmt, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use log::{info, warn};
use omacloud_core::{Engine, Inbox, RepoSpec, inbox};

/// Deterministic safety/policy rejection of a browser inbox action (symlink
/// traversal/target, outside-root path, recursive rename). Dropped immediately
/// rather than retried for [`KEEP_BAD`].
#[derive(Debug)]
struct RejectError(String);

impl fmt::Display for RejectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RejectError {}

fn reject(msg: impl Into<String>) -> anyhow::Error {
    RejectError(msg.into()).into()
}

fn is_rejected(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<RejectError>())
}

trait InboxQueue {
    fn waiting(&self) -> Result<Vec<(String, u64)>>;
    fn read(&self, name: &str) -> Result<Vec<u8>>;
    fn remove(&self, name: &str) -> Result<()>;
}

impl InboxQueue for Inbox {
    fn waiting(&self) -> Result<Vec<(String, u64)>> {
        Inbox::waiting(self)
    }

    fn read(&self, name: &str) -> Result<Vec<u8>> {
        Inbox::read(self, name)
    }

    fn remove(&self, name: &str) -> Result<()> {
        Inbox::remove(self, name)
    }
}

/// Idle inbox polling starts at 1 minute and backs off exponentially to 15 minutes
/// (browser uploads also touch coordination's `changed` marker to wake the daemon sooner).
const IDLE_MIN: Duration = Duration::from_secs(60);
const IDLE_MAX: Duration = Duration::from_secs(900);

/// How often to re-check right after a browser upload or action arrives (multi-file phone batches).
const FAST_LOOK: Duration = Duration::from_secs(5);
const FAST_WINDOW: Duration = Duration::from_secs(120);

/// Exponential idle backoff from `base` up to `max` after consecutive empty polls.
fn idle_backoff(base: Duration, max: Duration, idle_polls: u32) -> Duration {
    let shift = idle_polls.saturating_sub(1).min(10);
    base.saturating_mul(1u32 << shift).min(max)
}

/// How long a file that fails its checks is left before it's removed: a key
/// rotation under way can make a good one unreadable for a while.
const KEEP_BAD: u64 = 24 * 3600;

pub struct Uploads {
    inbox: Inbox,
    /// Starting idle interval between inbox marker checks (1m at default `--poll 10`).
    base_look: Duration,
    /// Maximum idle interval between inbox marker checks (15m at default `--poll 10`).
    max_look: Duration,
    /// Consecutive polls that found no browser activity (drives exponential backoff).
    idle_polls: u32,
    /// The marker as last acted on; the outer `None` before the first look.
    seen: Option<Option<String>>,
    /// Inbox entry names left for another computer under this `(marker, folders)` pair,
    /// so we don't re-download them while nothing changed.
    skipped_for: Option<(Option<String>, Vec<String>)>,
    skipped: HashSet<String>,
    looked: Option<Instant>,
    /// Last time browser activity arrived, to poll faster for follow-up files.
    active_until: Option<Instant>,
}

impl Uploads {
    /// For an account at a provider; `None` for one kept in a folder.
    /// Starts at 1 minute (backing off to 15 minutes when idle) at the daemon's
    /// default `--poll 10`, and scales down with a faster poll for tests.
    pub fn new(repo: &RepoSpec, poll: Duration) -> Option<Self> {
        let base_look = if poll >= Duration::from_secs(10) {
            IDLE_MIN
        } else {
            poll.saturating_mul(2).clamp(Duration::from_secs(1), IDLE_MIN)
        };
        let max_look = base_look.saturating_mul(15).clamp(base_look, IDLE_MAX);
        repo.is_remote()
            .then(|| Inbox::beside(repo).ok())
            .flatten()
            .map(|inbox| Self {
                inbox,
                base_look,
                max_look,
                idle_polls: 0,
                seen: None,
                skipped_for: None,
                skipped: HashSet::new(),
                looked: None,
                active_until: None,
            })
    }

    fn current_interval(&self, now: Instant) -> Duration {
        if self.active_until.is_some_and(|until| now < until) {
            self.base_look.min(FAST_LOOK)
        } else {
            idle_backoff(self.base_look, self.max_look, self.idle_polls)
        }
    }

    /// Force an inbox check on the next pass (e.g. coordination's `changed` moved or the computer woke).
    pub fn wake(&mut self) {
        self.looked = None;
    }

    /// How soon the daemon should next wake to check the inbox (5s during active upload batches,
    /// backing off from 1m up to 15m while idle).
    pub fn next_wait(&self) -> Duration {
        let now = Instant::now();
        let interval = self.current_interval(now);
        match self.looked {
            Some(t) => interval
                .saturating_sub(now.saturating_duration_since(t))
                .max(Duration::from_secs(1)),
            None => interval,
        }
    }

    /// Take in what's waiting, if it's time to look and something changed.
    /// `folders` are the names of the folders of `root` this computer syncs.
    /// Returns the relative paths of files newly taken in.
    /// A failure is only logged: the next look tries again.
    pub fn take_in(&mut self, engine: &mut Engine, root: &Path, folders: &[String]) -> Vec<PathBuf> {
        let now = Instant::now();
        let interval = self.current_interval(now);
        if self.looked.is_some_and(|t| now.saturating_duration_since(t) < interval) {
            return Vec::new();
        }
        self.looked = Some(now);
        let marker = match self.inbox.marker() {
            Ok(marker) => marker,
            Err(e) => {
                warn!("looking at the inbox: {e:#}");
                self.idle_polls = self.idle_polls.saturating_add(1);
                return Vec::new();
            }
        };
        let key = (marker.clone(), folders.to_vec());
        if self.skipped_for.as_ref() != Some(&key) {
            self.skipped.clear();
            self.skipped_for = Some(key);
        }
        if self.seen.as_ref() == Some(&marker) {
            self.idle_polls = self.idle_polls.saturating_add(1);
            return Vec::new();
        }
        // nothing was ever uploaded: nothing to list
        if marker.is_none() {
            self.seen = Some(marker);
            self.idle_polls = self.idle_polls.saturating_add(1);
            return Vec::new();
        }
        match self.take_all(engine, root) {
            // only when all of it went through (or is accounted for): what's left is tried again
            Ok((done, acted, taken)) => {
                if done {
                    self.seen = Some(marker);
                }
                if acted {
                    self.idle_polls = 0;
                    self.active_until = Some(Instant::now() + FAST_WINDOW);
                } else {
                    self.idle_polls = self.idle_polls.saturating_add(1);
                }
                taken
            }
            Err(e) => {
                warn!("taking in uploads: {e:#}");
                self.idle_polls = self.idle_polls.saturating_add(1);
                Vec::new()
            }
        }
    }

    /// Returns `(all_accounted_for, any_browser_action_applied, newly_saved_relative_paths)`.
    fn take_all(&mut self, engine: &mut Engine, root: &Path) -> Result<(bool, bool, Vec<PathBuf>)> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        take_all_from(&self.inbox, &mut self.skipped, engine, root, now)
    }
}

enum ItemOutcome {
    Skipped,
    Applied { acted: bool, saved_rel: Option<PathBuf> },
}

fn apply_item(item: inbox::InboxItem, engine: &mut Engine, root: &Path) -> Result<ItemOutcome> {
    match item {
        inbox::InboxItem::Upload(upload) => {
            // a folder or subfolder this computer doesn't sync is another computer's to take
            if !engine.accepts_upload_path(&upload.path, false) {
                return Ok(ItemOutcome::Skipped);
            }
            let dest = engine.on_disk(&upload.path);
            let to = save(root, &dest, &upload)?;
            info!("took in {} from a browser", to.display());
            let rel = to.strip_prefix(root).unwrap_or(&upload.path).to_path_buf();
            Ok(ItemOutcome::Applied {
                acted: true,
                saved_rel: Some(rel),
            })
        }
        inbox::InboxItem::Mkdir { path } => {
            if !engine.accepts_upload_path(&path, true) {
                return Ok(ItemOutcome::Skipped);
            }
            let dest = engine.on_disk(&path);
            make_dir(root, &dest)?;
            info!("created folder {} from a browser", dest.display());
            _ = engine.notice([dest]);
            Ok(ItemOutcome::Applied {
                acted: true,
                saved_rel: None,
            })
        }
        inbox::InboxItem::Delete { path } => {
            let dest = engine.on_disk(&path);
            let accepted = match fs::symlink_metadata(&dest) {
                Ok(meta) => engine.accepts_upload_path(&path, meta.is_dir()),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    engine.accepts_upload_path(&path, false) || engine.accepts_upload_path(&path, true)
                }
                Err(e) => return Err(e).with_context(|| format!("inspecting {}", dest.display())),
            };
            if !accepted {
                return Ok(ItemOutcome::Skipped);
            }
            let mut touched = Vec::new();
            _ = delete_subtree(root, &path, &dest, engine, &mut touched)?;
            let acted = !touched.is_empty();
            if acted {
                info!("deleted {} from a browser", dest.display());
                _ = engine.notice(touched);
            }
            Ok(ItemOutcome::Applied { acted, saved_rel: None })
        }
        inbox::InboxItem::Rename { from, to } => {
            if from == to || to.starts_with(&from) {
                return Err(reject(format!(
                    "ignoring invalid browser rename {} -> {}",
                    from.display(),
                    to.display()
                )));
            }
            let src = engine.on_disk(&from);
            let dst = engine.on_disk(&to);
            let accepted = match fs::symlink_metadata(&src) {
                Ok(meta) => {
                    let is_dir = meta.is_dir();
                    engine.accepts_upload_path(&from, is_dir) && engine.accepts_upload_path(&to, is_dir)
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    (engine.accepts_upload_path(&from, false) || engine.accepts_upload_path(&from, true))
                        && (engine.accepts_upload_path(&to, false) || engine.accepts_upload_path(&to, true))
                }
                Err(e) => return Err(e).with_context(|| format!("inspecting {}", src.display())),
            };
            if !accepted {
                return Ok(ItemOutcome::Skipped);
            }
            let mut touched = Vec::new();
            let landed = rename_subtree(root, &from, &src, &to, &dst, engine, &mut touched)?;
            let acted = if let Some(landed) = landed {
                info!("renamed {} -> {} from a browser", src.display(), landed.display());
                _ = engine.notice(touched);
                true
            } else {
                false
            };
            Ok(ItemOutcome::Applied { acted, saved_rel: None })
        }
    }
}

/// Process every waiting inbox item independently so one failing or rejected
/// item never wedges subsequent browser uploads or actions.
fn take_all_from(
    inbox: &impl InboxQueue,
    skipped: &mut HashSet<String>,
    engine: &mut Engine,
    root: &Path,
    now: u64,
) -> Result<(bool, bool, Vec<PathBuf>)> {
    let waiting = inbox.waiting()?;
    if waiting.is_empty() {
        return Ok((true, false, Vec::new()));
    }
    // who is in the account now decides whose word counts
    _ = engine.refresh_devices()?;
    engine.refresh_upload_policy()?;
    let (_, secret, _) = engine.repository()?;
    let master = serde_json::to_vec(&secret.key)?;
    let reader = omacloud_web::Reader::with_key(&master)
        .map_err(anyhow::Error::msg)
        .context("the repository's key didn't open")?;
    let mut done = true;
    let mut acted = false;
    let mut taken = Vec::new();
    for (name, written) in waiting {
        if skipped.contains(&name) {
            continue;
        }
        let opened = inbox
            .read(&name)
            .and_then(|sealed| reader.unseal(&sealed).map_err(anyhow::Error::msg))
            .and_then(|plain| inbox::open_item(&plain, written, |device| engine.is_member(device)));
        let item = match opened {
            Ok(item) => item,
            Err(e) => {
                warn!("an upload was turned away: {e:#}");
                if now.saturating_sub(written) > KEEP_BAD {
                    if let Err(rm_err) = inbox.remove(&name) {
                        warn!("removing expired inbox item {name}: {rm_err:#}");
                        done = false;
                    }
                } else {
                    // a key rotation in progress may make this readable on a later look
                    done = false;
                }
                continue;
            }
        };
        match apply_item(item, engine, root) {
            Ok(ItemOutcome::Skipped) => {
                _ = skipped.insert(name);
            }
            Ok(ItemOutcome::Applied {
                acted: item_acted,
                saved_rel,
            }) => {
                if let Some(rel) = saved_rel {
                    taken.push(rel);
                }
                acted |= item_acted;
                if let Err(rm_err) = inbox.remove(&name) {
                    warn!("removing applied inbox item {name}: {rm_err:#}");
                    done = false;
                }
            }
            Err(e) if is_rejected(&e) => {
                warn!("dropping rejected browser action {name}: {e:#}");
                if let Err(rm_err) = inbox.remove(&name) {
                    warn!("removing rejected inbox item {name}: {rm_err:#}");
                    done = false;
                }
            }
            Err(e) => {
                warn!("applying browser action {name}: {e:#}");
                if now.saturating_sub(written) > KEEP_BAD {
                    if let Err(rm_err) = inbox.remove(&name) {
                        warn!("removing expired inbox item {name}: {rm_err:#}");
                        done = false;
                    }
                } else {
                    done = false;
                }
            }
        }
    }
    Ok((done, acted, taken))
}

/// Apply-time policy checked for every file and directory inside a browser
/// delete or rename target so excluded, ignored, local-only, or locally edited
/// entries are never deleted or moved into sync scope.
trait SubtreePolicy {
    fn accepts(&self, rel: &Path, is_dir: bool) -> bool;
    /// `Some(true)` if `rel` was an empty directory in `base`, `Some(false)` if
    /// it was a non-empty directory in `base`, or `None` if absent/not a dir.
    fn base_dir_state(&self, rel: &Path) -> Option<bool>;
    fn base_file_unchanged(&mut self, rel: &Path, full: &Path, meta: &fs::Metadata) -> Result<bool>;
}

impl SubtreePolicy for Engine {
    fn accepts(&self, rel: &Path, is_dir: bool) -> bool {
        self.accepts_upload_path(rel, is_dir)
    }

    fn base_dir_state(&self, rel: &Path) -> Option<bool> {
        Engine::base_dir_state(self, rel)
    }

    fn base_file_unchanged(&mut self, rel: &Path, full: &Path, meta: &fs::Metadata) -> Result<bool> {
        Engine::base_file_unchanged(self, rel, full, meta)
    }
}

/// A name beside `path` that nothing (including a broken symlink) has: `plan (2).md`.
fn free_name(path: &Path) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (2..)
        .map(|n| path.with_file_name(format!("{stem} ({n}){ext}")))
        .find(|p| fs::symlink_metadata(p).is_err())
        .unwrap_or_else(|| path.to_path_buf())
}

/// Reject any symlink between `root` and `target` so an upload can't write outside `root`.
fn reject_symlinks(root: &Path, target: &Path) -> Result<()> {
    let rel = target.strip_prefix(root).map_err(|_| {
        reject(format!(
            "upload target {} is outside {}",
            target.display(),
            root.display()
        ))
    })?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            return Err(reject(format!(
                "refusing browser action through symlink {}",
                cur.display()
            )));
        }
    }
    Ok(())
}

/// Save an upload at `dest` under `root`: where it was saved. It never goes
/// over a file that's there (unless it's the same file, taken in before).
fn save(root: &Path, dest: &Path, upload: &inbox::Upload) -> Result<PathBuf> {
    reject_symlinks(root, dest)?;
    let mut to = dest.to_path_buf();
    if let Ok(meta) = fs::symlink_metadata(&to) {
        if meta.file_type().is_symlink() {
            return Err(reject(format!("refusing to overwrite symlink {}", to.display())));
        }
        if meta.is_file() {
            match fs::read(&to) {
                Ok(there) if there == upload.content => return Ok(to),
                Ok(_) | Err(_) => to = free_name(&to),
            }
        } else {
            to = free_name(&to);
        }
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    reject_symlinks(root, &to)?;
    // whole under another name first (one that stays on this computer): a sync never sees half of it
    let part = to.with_file_name(format!(
        ".{}.part.nosync",
        to.file_name().unwrap_or_default().to_string_lossy()
    ));
    let write_res = (|| -> Result<()> {
        fs::write(&part, &upload.content)?;
        if let Some(mtime) = upload.mtime {
            let file = fs::File::options().write(true).open(&part)?;
            _ = file.set_modified(UNIX_EPOCH + Duration::from_millis(mtime));
        }
        fs::rename(&part, &to).with_context(|| format!("saving {}", to.display()))?;
        Ok(())
    })();
    if write_res.is_err() {
        _ = fs::remove_file(&part);
    }
    write_res?;
    Ok(to)
}

/// Create a directory under `root`, refusing symlinks along the path.
fn make_dir(root: &Path, dest: &Path) -> Result<()> {
    reject_symlinks(root, dest)?;
    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))
}

/// Remove an approved file or synced subtree under `root`, revalidating every
/// entry against `policy` and `base` so excluded, ignored, hidden, symlinked,
/// local-only, and locally modified files are preserved.
fn delete_subtree(
    root: &Path,
    rel: &Path,
    dest: &Path,
    policy: &mut impl SubtreePolicy,
    touched: &mut Vec<PathBuf>,
) -> Result<bool> {
    reject_symlinks(root, dest)?;
    let Ok(meta) = fs::symlink_metadata(dest) else {
        return Ok(true);
    };
    if meta.file_type().is_symlink() {
        return Err(reject(format!("refusing to delete symlink {}", dest.display())));
    }
    delete_subtree_entry(rel, dest, &meta, policy, touched)
}

fn delete_subtree_entry(
    rel: &Path,
    dest: &Path,
    meta: &fs::Metadata,
    policy: &mut impl SubtreePolicy,
    touched: &mut Vec<PathBuf>,
) -> Result<bool> {
    if !policy.accepts(rel, meta.is_dir()) {
        return Ok(false);
    }
    if meta.is_file() {
        if !policy.base_file_unchanged(rel, dest, meta)? {
            info!(
                "preserving local or modified file {} during browser delete",
                dest.display()
            );
            return Ok(false);
        }
        match fs::remove_file(dest) {
            Ok(()) => {
                touched.push(dest.to_path_buf());
                return Ok(true);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(e).with_context(|| format!("removing {}", dest.display())),
        }
    }
    if !meta.is_dir() {
        return Ok(false);
    }
    let mut all_removed = true;
    for entry in fs::read_dir(dest).with_context(|| format!("reading {}", dest.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let child_disk = dest.join(&name);
        let child_rel = rel.join(&name);
        let Ok(child_meta) = fs::symlink_metadata(&child_disk) else {
            continue;
        };
        if child_meta.file_type().is_symlink() || !policy.accepts(&child_rel, child_meta.is_dir()) {
            all_removed = false;
            continue;
        }
        if !delete_subtree_entry(&child_rel, &child_disk, &child_meta, policy, touched)? {
            all_removed = false;
        }
    }
    if all_removed && policy.base_dir_state(rel).is_some() {
        match fs::remove_dir(dest) {
            Ok(()) => {
                touched.push(dest.to_path_buf());
                return Ok(true);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => return Ok(false),
            Err(e) => return Err(e).with_context(|| format!("removing {}", dest.display())),
        }
    }
    Ok(false)
}

/// Rename an approved file or synced subtree under `root`, revalidating both
/// source and destination paths for every entry so excluded, ignored, hidden,
/// symlinked, local-only, and locally modified files stay in place and never
/// move into sync scope.
fn rename_subtree(
    root: &Path,
    from_rel: &Path,
    src: &Path,
    to_rel: &Path,
    dst: &Path,
    policy: &mut impl SubtreePolicy,
    touched: &mut Vec<PathBuf>,
) -> Result<Option<PathBuf>> {
    if from_rel == to_rel || to_rel.starts_with(from_rel) {
        return Err(reject(format!(
            "refusing recursive rename {} -> {}",
            from_rel.display(),
            to_rel.display()
        )));
    }
    reject_symlinks(root, src)?;
    reject_symlinks(root, dst)?;
    let Ok(meta) = fs::symlink_metadata(src) else {
        return Ok(None);
    };
    if meta.file_type().is_symlink() {
        return Err(reject(format!("refusing to rename symlink {}", src.display())));
    }
    if !policy.accepts(from_rel, meta.is_dir()) || !policy.accepts(to_rel, meta.is_dir()) {
        return Ok(None);
    }
    if meta.is_file() {
        if !policy.base_file_unchanged(from_rel, src, &meta)? {
            info!(
                "preserving local or modified file {} during browser rename",
                src.display()
            );
            return Ok(None);
        }
        let Some(landed) = move_approved_file(root, src, to_rel, dst, policy)? else {
            return Ok(None);
        };
        touched.push(src.to_path_buf());
        touched.push(landed.clone());
        return Ok(Some(landed));
    }
    if !meta.is_dir() {
        return Ok(None);
    }
    let (dst_root, to_root_rel) = match pick_rename_target(dst, to_rel, true, policy) {
        Some(pair) => pair,
        None => return Ok(None),
    };
    reject_symlinks(root, &dst_root)?;
    let (moved_any, _) = rename_dir_entries(root, from_rel, src, &to_root_rel, &dst_root, policy, touched)?;
    Ok(moved_any.then_some(dst_root))
}

fn pick_rename_target(
    dst: &Path,
    to_rel: &Path,
    is_dir: bool,
    policy: &impl SubtreePolicy,
) -> Option<(PathBuf, PathBuf)> {
    let mut landed = dst.to_path_buf();
    let mut landed_rel = to_rel.to_path_buf();
    if fs::symlink_metadata(&landed).is_ok() {
        landed = free_name(&landed);
        let name = landed.file_name()?;
        landed_rel = to_rel.with_file_name(name);
    }
    policy.accepts(&landed_rel, is_dir).then_some((landed, landed_rel))
}

fn move_approved_file(
    root: &Path,
    src: &Path,
    to_rel: &Path,
    dst: &Path,
    policy: &impl SubtreePolicy,
) -> Result<Option<PathBuf>> {
    let Some((landed, _)) = pick_rename_target(dst, to_rel, false, policy) else {
        return Ok(None);
    };
    if let Some(parent) = landed.parent() {
        reject_symlinks(root, parent)?;
        fs::create_dir_all(parent)?;
    }
    reject_symlinks(root, &landed)?;
    fs::rename(src, &landed).with_context(|| format!("renaming {} -> {}", src.display(), landed.display()))?;
    Ok(Some(landed))
}

fn rename_dir_entries(
    root: &Path,
    from_rel: &Path,
    src: &Path,
    to_rel: &Path,
    dst: &Path,
    policy: &mut impl SubtreePolicy,
    touched: &mut Vec<PathBuf>,
) -> Result<(bool, bool)> {
    let mut moved_any = false;
    let mut all_cleared = true;
    for entry in fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let child_src = src.join(&name);
        let child_dst = dst.join(&name);
        let child_from_rel = from_rel.join(&name);
        let child_to_rel = to_rel.join(&name);
        let Ok(child_meta) = fs::symlink_metadata(&child_src) else {
            continue;
        };
        if child_meta.file_type().is_symlink()
            || !policy.accepts(&child_from_rel, child_meta.is_dir())
            || !policy.accepts(&child_to_rel, child_meta.is_dir())
        {
            all_cleared = false;
            continue;
        }
        if child_meta.is_dir() {
            let (sub_moved, sub_cleared) = rename_dir_entries(
                root,
                &child_from_rel,
                &child_src,
                &child_to_rel,
                &child_dst,
                policy,
                touched,
            )?;
            moved_any |= sub_moved;
            all_cleared &= sub_cleared;
        } else if child_meta.is_file() {
            if !policy.base_file_unchanged(&child_from_rel, &child_src, &child_meta)? {
                info!(
                    "preserving local or modified file {} during browser rename",
                    child_src.display()
                );
                all_cleared = false;
                continue;
            }
            if let Some(landed) = move_approved_file(root, &child_src, &child_to_rel, &child_dst, policy)? {
                touched.push(child_src);
                touched.push(landed);
                moved_any = true;
            } else {
                all_cleared = false;
            }
        } else {
            all_cleared = false;
        }
    }
    if !moved_any && all_cleared && policy.base_dir_state(from_rel) == Some(true) {
        make_dir(root, dst)?;
        touched.push(dst.to_path_buf());
        moved_any = true;
    }
    if moved_any && all_cleared && policy.base_dir_state(from_rel).is_some() {
        match fs::remove_dir(src) {
            Ok(()) => touched.push(src.to_path_buf()),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => all_cleared = false,
            Err(e) => return Err(e).with_context(|| format!("removing {}", src.display())),
        }
    }
    Ok((moved_any, all_cleared))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::Arc,
    };

    use omacloud_core::{DirCoordinator, Folders, Setup, account, head::load_or_create_key};

    use super::*;

    struct TestPolicy {
        excluded: HashSet<PathBuf>,
        base_files: HashSet<PathBuf>,
        base_dirs: BTreeMap<PathBuf, bool>,
        modified_files: HashSet<PathBuf>,
    }

    impl TestPolicy {
        fn all_synced(files: &[&str], dirs: &[(&str, bool)]) -> Self {
            Self {
                excluded: HashSet::new(),
                base_files: files.iter().map(PathBuf::from).collect(),
                base_dirs: dirs.iter().map(|(p, empty)| (PathBuf::from(p), *empty)).collect(),
                modified_files: HashSet::new(),
            }
        }
    }

    impl SubtreePolicy for TestPolicy {
        fn accepts(&self, rel: &Path, _is_dir: bool) -> bool {
            !rel.components()
                .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
                && !self.excluded.iter().any(|x| rel.starts_with(x))
        }

        fn base_dir_state(&self, rel: &Path) -> Option<bool> {
            self.base_dirs.get(rel).copied()
        }

        fn base_file_unchanged(&mut self, rel: &Path, _full: &Path, meta: &fs::Metadata) -> Result<bool> {
            Ok(meta.is_file() && self.base_files.contains(rel) && !self.modified_files.contains(rel))
        }
    }

    #[test]
    fn an_upload_is_saved_beside_never_over() {
        let dir = tempfile::tempdir().unwrap();
        let upload = |content: &[u8]| inbox::Upload {
            path: PathBuf::from("Work/plan.md"),
            mtime: Some(1_700_000_000_000),
            content: content.to_vec(),
        };
        assert_eq!(
            save(dir.path(), &dir.path().join("Work/plan.md"), &upload(b"one")).unwrap(),
            dir.path().join("Work/plan.md")
        );
        // the same file again (two computers took it in): still one
        assert_eq!(
            save(dir.path(), &dir.path().join("Work/plan.md"), &upload(b"one")).unwrap(),
            dir.path().join("Work/plan.md")
        );
        assert_eq!(
            save(dir.path(), &dir.path().join("Work/plan.md"), &upload(b"two")).unwrap(),
            dir.path().join("Work/plan (2).md")
        );
        assert_eq!(
            save(dir.path(), &dir.path().join("Work/plan.md"), &upload(b"three")).unwrap(),
            dir.path().join("Work/plan (3).md")
        );
        assert_eq!(fs::read(dir.path().join("Work/plan.md")).unwrap(), b"one");
        let changed = fs::metadata(dir.path().join("Work/plan.md"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(changed, UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        assert_eq!(fs::read_dir(dir.path().join("Work")).unwrap().count(), 3);

        // refuses to write through a symlink
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("Escape")).unwrap();
        let escaped = inbox::Upload {
            path: PathBuf::from("Escape/pwn.txt"),
            ..upload(b"bad")
        };
        assert!(save(dir.path(), &dir.path().join("Escape/pwn.txt"), &escaped).is_err());
        assert!(!outside.path().join("pwn.txt").exists());
    }

    #[test]
    fn browser_mkdir_rename_and_delete_are_safe_and_refuse_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        make_dir(root, &root.join("Work/Notes")).unwrap();
        assert!(root.join("Work/Notes").is_dir());

        fs::write(root.join("Work/Notes/a.txt"), "alpha").unwrap();
        fs::write(root.join("Work/Notes/b.txt"), "beta").unwrap();
        let mut policy = TestPolicy::all_synced(
            &["Work/Notes/a.txt", "Work/Notes/b.txt", "Work/Notes/b (2).txt"],
            &[("Work/Notes", false)],
        );
        let mut touched = Vec::new();
        // Rename avoids overwriting existing b.txt
        let landed = rename_subtree(
            root,
            Path::new("Work/Notes/a.txt"),
            &root.join("Work/Notes/a.txt"),
            Path::new("Work/Notes/b.txt"),
            &root.join("Work/Notes/b.txt"),
            &mut policy,
            &mut touched,
        )
        .unwrap()
        .unwrap();
        assert_eq!(landed, root.join("Work/Notes/b (2).txt"));
        assert_eq!(fs::read_to_string(root.join("Work/Notes/b.txt")).unwrap(), "beta");
        assert_eq!(fs::read_to_string(&landed).unwrap(), "alpha");

        delete_subtree(
            root,
            Path::new("Work/Notes/b (2).txt"),
            &landed,
            &mut policy,
            &mut touched,
        )
        .unwrap();
        assert!(!landed.exists());

        // Symlink escapes must be refused for mkdir, rename, and delete
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep.txt"), "safe").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("Work/Link")).unwrap();
        assert!(make_dir(root, &root.join("Work/Link/sub")).is_err());
        assert!(
            delete_subtree(
                root,
                Path::new("Work/Link/keep.txt"),
                &root.join("Work/Link/keep.txt"),
                &mut policy,
                &mut touched
            )
            .is_err()
        );
        assert!(
            delete_subtree(
                root,
                Path::new("Work/Link"),
                &root.join("Work/Link"),
                &mut policy,
                &mut touched
            )
            .is_err()
        );
        assert!(
            rename_subtree(
                root,
                Path::new("Work/Link"),
                &root.join("Work/Link"),
                Path::new("Work/MovedLink"),
                &root.join("Work/MovedLink"),
                &mut policy,
                &mut touched
            )
            .is_err()
        );
        assert!(outside.path().join("keep.txt").exists());
    }

    #[test]
    fn folder_delete_preserves_excluded_hidden_local_and_modified_entries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("outside.txt"), "safe").unwrap();

        fs::create_dir_all(root.join("Work/Project/Secrets")).unwrap();
        fs::create_dir_all(root.join("Work/Project/SyncedEmpty")).unwrap();
        fs::create_dir_all(root.join("Work/Project/LocalOnlyDir")).unwrap();
        fs::write(root.join("Work/Project/synced.txt"), "v1").unwrap();
        fs::write(root.join("Work/Project/edited.txt"), "local edit").unwrap();
        fs::write(root.join("Work/Project/local-only.txt"), "unsynced").unwrap();
        fs::write(root.join("Work/Project/.env"), "SECRET=1").unwrap();
        fs::write(root.join("Work/Project/Secrets/key.txt"), "private").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("Work/Project/link")).unwrap();

        let mut policy = TestPolicy::all_synced(
            &["Work/Project/synced.txt", "Work/Project/edited.txt"],
            &[("Work/Project", false), ("Work/Project/SyncedEmpty", true)],
        );
        _ = policy.excluded.insert(PathBuf::from("Work/Project/Secrets"));
        _ = policy.modified_files.insert(PathBuf::from("Work/Project/edited.txt"));

        let mut touched = Vec::new();
        let removed_root = delete_subtree(
            root,
            Path::new("Work/Project"),
            &root.join("Work/Project"),
            &mut policy,
            &mut touched,
        )
        .unwrap();
        assert!(!removed_root);
        // Only unmodified synced entries were removed
        assert!(!root.join("Work/Project/synced.txt").exists());
        assert!(!root.join("Work/Project/SyncedEmpty").exists());
        // Everything excluded, hidden, symlinked, local-only, or locally modified stays intact
        assert_eq!(
            fs::read_to_string(root.join("Work/Project/edited.txt")).unwrap(),
            "local edit"
        );
        assert_eq!(
            fs::read_to_string(root.join("Work/Project/local-only.txt")).unwrap(),
            "unsynced"
        );
        assert_eq!(fs::read_to_string(root.join("Work/Project/.env")).unwrap(), "SECRET=1");
        assert_eq!(
            fs::read_to_string(root.join("Work/Project/Secrets/key.txt")).unwrap(),
            "private"
        );
        assert!(root.join("Work/Project/LocalOnlyDir").is_dir());
        assert!(
            fs::symlink_metadata(root.join("Work/Project/link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(outside.path().join("outside.txt").exists());
    }

    #[test]
    fn folder_rename_never_moves_excluded_local_or_modified_entries_into_sync_scope() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("Work/Project/Secrets")).unwrap();
        fs::create_dir_all(root.join("Work/Project/SyncedEmpty")).unwrap();
        fs::write(root.join("Work/Project/synced.txt"), "v1").unwrap();
        fs::write(root.join("Work/Project/edited.txt"), "local edit").unwrap();
        fs::write(root.join("Work/Project/local-only.txt"), "unsynced").unwrap();
        fs::write(root.join("Work/Project/.env"), "SECRET=1").unwrap();
        fs::write(root.join("Work/Project/Secrets/key.txt"), "private").unwrap();

        let mut policy = TestPolicy::all_synced(
            &["Work/Project/synced.txt", "Work/Project/edited.txt"],
            &[("Work/Project", false), ("Work/Project/SyncedEmpty", true)],
        );
        _ = policy.excluded.insert(PathBuf::from("Work/Project/Secrets"));
        _ = policy.modified_files.insert(PathBuf::from("Work/Project/edited.txt"));

        let mut touched = Vec::new();
        let landed = rename_subtree(
            root,
            Path::new("Work/Project"),
            &root.join("Work/Project"),
            Path::new("Work/Archive"),
            &root.join("Work/Archive"),
            &mut policy,
            &mut touched,
        )
        .unwrap();
        assert_eq!(landed, Some(root.join("Work/Archive")));
        // Approved unmodified entries moved to Work/Archive
        assert_eq!(fs::read_to_string(root.join("Work/Archive/synced.txt")).unwrap(), "v1");
        assert!(root.join("Work/Archive/SyncedEmpty").is_dir());
        assert!(!root.join("Work/Project/synced.txt").exists());
        assert!(!root.join("Work/Project/SyncedEmpty").exists());
        // Excluded, hidden, local-only, and locally edited entries stayed at Work/Project
        assert!(!root.join("Work/Archive/Secrets").exists());
        assert!(!root.join("Work/Archive/.env").exists());
        assert!(!root.join("Work/Archive/local-only.txt").exists());
        assert!(!root.join("Work/Archive/edited.txt").exists());
        assert_eq!(
            fs::read_to_string(root.join("Work/Project/Secrets/key.txt")).unwrap(),
            "private"
        );
        assert_eq!(fs::read_to_string(root.join("Work/Project/.env")).unwrap(), "SECRET=1");
        assert_eq!(
            fs::read_to_string(root.join("Work/Project/local-only.txt")).unwrap(),
            "unsynced"
        );
        assert_eq!(
            fs::read_to_string(root.join("Work/Project/edited.txt")).unwrap(),
            "local edit"
        );

        // Recursive rename into self is refused
        assert!(
            rename_subtree(
                root,
                Path::new("Work/Archive"),
                &root.join("Work/Archive"),
                Path::new("Work/Archive/Nested"),
                &root.join("Work/Archive/Nested"),
                &mut policy,
                &mut touched
            )
            .is_err()
        );
    }

    #[test]
    fn engine_subtree_delete_and_rename_preserve_excluded_ignored_and_conflicting_files() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = RepoSpec {
            repository: tmp.path().join("repo").to_string_lossy().into_owned(),
            options: BTreeMap::new(),
        };
        let coord = Arc::new(DirCoordinator::new(tmp.path().join("coord")).unwrap());
        let key = load_or_create_key(&tmp.path().join("device.key")).unwrap();
        let created = account::create(coord.as_ref(), &repo, &key, "a").unwrap();

        let folder = tmp.path().join("home");
        fs::create_dir_all(folder.join("Work/Project/Secrets")).unwrap();
        fs::create_dir_all(folder.join("Work/DeleteMe/Secrets")).unwrap();
        fs::write(folder.join(".omacloudignore"), "Work/Project/local-only.ignore\n").unwrap();
        fs::write(folder.join("Work/Project/synced.txt"), "synced").unwrap();
        fs::write(folder.join("Work/Project/conflict.txt"), "v1").unwrap();
        fs::write(folder.join("Work/Project/Secrets/secret.txt"), "never-sync").unwrap();
        fs::write(folder.join("Work/Project/local-only.ignore"), "ignored").unwrap();
        fs::write(folder.join("Work/DeleteMe/synced.txt"), "delete-me").unwrap();
        fs::write(folder.join("Work/DeleteMe/Secrets/keep.txt"), "excluded-keep").unwrap();

        let mut exclude = BTreeSet::new();
        _ = exclude.insert("Work/Project/Secrets".to_string());
        _ = exclude.insert("Work/DeleteMe/Secrets".to_string());
        let folders = Folders {
            add: BTreeSet::from(["Work".to_string()]),
            skip: BTreeSet::new(),
            exclude,
            local_names: BTreeMap::new(),
            include_held: BTreeSet::new(),
        };
        let mut engine = Engine::new(
            Setup {
                device: "a".to_string(),
                folder: folder.clone(),
                repo,
                signing: key,
                root: created.root,
                state_path: Some(tmp.path().join("a.state.json")),
                settings: None,
                folders: Some(folders),
                choices: None,
            },
            coord,
        )
        .unwrap();
        _ = engine.sync().unwrap();

        // After snapshot: add a local-only file and modify a synced file locally
        fs::write(folder.join("Work/Project/untracked.txt"), "brand-new").unwrap();
        fs::write(folder.join("Work/Project/conflict.txt"), "v2-local-edit").unwrap();
        fs::write(folder.join("Work/DeleteMe/untracked.txt"), "keep-local").unwrap();

        engine.refresh_upload_policy().unwrap();
        assert!(!engine.accepts_upload_path(Path::new("Work/Project/Secrets/secret.txt"), false));
        assert!(!engine.accepts_upload_path(Path::new("Work/Project/local-only.ignore"), false));

        // Browser renames Work/Project -> Work/Archive
        let mut touched = Vec::new();
        let landed = rename_subtree(
            &folder,
            Path::new("Work/Project"),
            &folder.join("Work/Project"),
            Path::new("Work/Archive"),
            &folder.join("Work/Archive"),
            &mut engine,
            &mut touched,
        )
        .unwrap();
        assert_eq!(landed, Some(folder.join("Work/Archive")));
        assert_eq!(
            fs::read_to_string(folder.join("Work/Archive/synced.txt")).unwrap(),
            "synced"
        );
        assert!(!folder.join("Work/Project/synced.txt").exists());
        assert!(!folder.join("Work/Archive/Secrets").exists());
        assert!(!folder.join("Work/Archive/local-only.ignore").exists());
        assert!(!folder.join("Work/Archive/untracked.txt").exists());
        assert!(!folder.join("Work/Archive/conflict.txt").exists());
        assert_eq!(
            fs::read_to_string(folder.join("Work/Project/Secrets/secret.txt")).unwrap(),
            "never-sync"
        );
        assert_eq!(
            fs::read_to_string(folder.join("Work/Project/local-only.ignore")).unwrap(),
            "ignored"
        );
        assert_eq!(
            fs::read_to_string(folder.join("Work/Project/untracked.txt")).unwrap(),
            "brand-new"
        );
        assert_eq!(
            fs::read_to_string(folder.join("Work/Project/conflict.txt")).unwrap(),
            "v2-local-edit"
        );
        _ = engine.notice(touched);

        // Browser deletes Work/DeleteMe
        let mut del_touched = Vec::new();
        let removed = delete_subtree(
            &folder,
            Path::new("Work/DeleteMe"),
            &folder.join("Work/DeleteMe"),
            &mut engine,
            &mut del_touched,
        )
        .unwrap();
        assert!(!removed);
        assert!(!folder.join("Work/DeleteMe/synced.txt").exists());
        assert_eq!(
            fs::read_to_string(folder.join("Work/DeleteMe/Secrets/keep.txt")).unwrap(),
            "excluded-keep"
        );
        assert_eq!(
            fs::read_to_string(folder.join("Work/DeleteMe/untracked.txt")).unwrap(),
            "keep-local"
        );
        _ = engine.notice(del_touched);

        // Next sync commits the approved rename/delete without leaking excluded or ignored files
        _ = engine.sync().unwrap();
        engine.refresh_upload_policy().unwrap();
        assert!(engine.base_dir_state(Path::new("Work/Archive")).is_some());
        assert!(engine.base_dir_state(Path::new("Work/Archive/Secrets")).is_none());
        assert!(engine.base_dir_state(Path::new("Work/Project/Secrets")).is_none());
    }

    #[test]
    fn idle_inbox_polling_backs_off_from_1m_to_15m() {
        assert_eq!(idle_backoff(IDLE_MIN, IDLE_MAX, 0), Duration::from_secs(60));
        assert_eq!(idle_backoff(IDLE_MIN, IDLE_MAX, 1), Duration::from_secs(60));
        assert_eq!(idle_backoff(IDLE_MIN, IDLE_MAX, 2), Duration::from_secs(120));
        assert_eq!(idle_backoff(IDLE_MIN, IDLE_MAX, 3), Duration::from_secs(240));
        assert_eq!(idle_backoff(IDLE_MIN, IDLE_MAX, 4), Duration::from_secs(480));
        assert_eq!(idle_backoff(IDLE_MIN, IDLE_MAX, 5), Duration::from_secs(900));
        assert_eq!(idle_backoff(IDLE_MIN, IDLE_MAX, 50), Duration::from_secs(900));
    }

    #[test]
    fn save_never_hangs_on_fifo_and_never_overwrites_unreadable_file() {
        use std::ffi::CString;
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("Work");
        fs::create_dir_all(&work).unwrap();

        // 1. Named pipe (FIFO) at destination: must NOT open/read (which blocks forever) and must pick free_name.
        let fifo = work.join("pipe.txt");
        let c_fifo = CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: valid NUL-terminated path with mode 0600
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let upload = inbox::Upload {
            path: PathBuf::from("Work/pipe.txt"),
            mtime: None,
            content: b"from-browser".to_vec(),
        };
        let landed = save(dir.path(), &fifo, &upload).unwrap();
        assert_eq!(landed, work.join("pipe (2).txt"));
        assert_eq!(fs::read(&landed).unwrap(), b"from-browser");
        // FIFO itself stays intact.
        assert!(!fs::symlink_metadata(&fifo).unwrap().is_file());

        // 2. Unreadable 0000 regular file at destination: must pick free_name instead of overwriting it.
        let secret = work.join("locked.txt");
        fs::write(&secret, b"keep-me").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
        let upload2 = inbox::Upload {
            path: PathBuf::from("Work/locked.txt"),
            mtime: None,
            content: b"replacement".to_vec(),
        };
        let landed2 = save(dir.path(), &secret, &upload2).unwrap();
        // Restore permissions before asserting so cleanup and reads work.
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(landed2, work.join("locked (2).txt"));
        assert_eq!(fs::read(&secret).unwrap(), b"keep-me");
        assert_eq!(fs::read(&landed2).unwrap(), b"replacement");
    }

    #[test]
    fn take_all_handles_apply_errors_per_item_without_head_of_line_wedge() {
        use std::cell::RefCell;
        use std::os::unix::fs::PermissionsExt as _;

        struct FakeInbox {
            items: RefCell<Vec<(String, u64, Vec<u8>)>>,
        }

        impl InboxQueue for FakeInbox {
            fn waiting(&self) -> Result<Vec<(String, u64)>> {
                Ok(self.items.borrow().iter().map(|(n, w, _)| (n.clone(), *w)).collect())
            }
            fn read(&self, name: &str) -> Result<Vec<u8>> {
                self.items
                    .borrow()
                    .iter()
                    .find(|(n, _, _)| n == name)
                    .map(|(_, _, b)| b.clone())
                    .ok_or_else(|| anyhow::anyhow!("missing {name}"))
            }
            fn remove(&self, name: &str) -> Result<()> {
                self.items.borrow_mut().retain(|(n, _, _)| n != name);
                Ok(())
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let repo = RepoSpec {
            repository: tmp.path().join("repo").to_string_lossy().into_owned(),
            options: BTreeMap::new(),
        };
        let coord = Arc::new(DirCoordinator::new(tmp.path().join("coord")).unwrap());
        let key = load_or_create_key(&tmp.path().join("device.key")).unwrap();
        let created = account::create(coord.as_ref(), &repo, &key, "a").unwrap();

        let folder = tmp.path().join("home");
        fs::create_dir_all(folder.join("Work/Locked")).unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, folder.join("Work/Link")).unwrap();

        let folders = Folders {
            add: BTreeSet::from(["Work".to_string()]),
            skip: BTreeSet::new(),
            exclude: BTreeSet::new(),
            local_names: BTreeMap::new(),
            include_held: BTreeSet::new(),
        };
        let mut engine = Engine::new(
            Setup {
                device: "a".to_string(),
                folder: folder.clone(),
                repo,
                signing: key.clone(),
                root: created.root,
                state_path: Some(tmp.path().join("a.state.json")),
                settings: None,
                folders: Some(folders),
                choices: None,
            },
            coord,
        )
        .unwrap();
        _ = engine.sync().unwrap();

        let (_, secret, _) = engine.repository().unwrap();
        let master = serde_json::to_vec(&secret.key).unwrap();
        let reader = omacloud_web::Reader::with_key(&master).unwrap();
        let now = 2_000_000_000u64;
        let (seed, pub_hex) = inbox::session_key();
        let endorsement = serde_json::to_string(&inbox::Endorsement::new(&key, &pub_hex, now + 86_400)).unwrap();
        let seal_upload = |path: &str, content: &[u8], n: u8| -> Vec<u8> {
            omacloud_web::upload::make(&reader, &seed, &endorsement, path, 0, [n; 16], content).unwrap()
        };

        // Make Work/Locked read-only so uploading into it fails with EACCES (retryable error).
        fs::set_permissions(folder.join("Work/Locked"), fs::Permissions::from_mode(0o500)).unwrap();

        let queue = FakeInbox {
            items: RefCell::new(vec![
                // 1. Deterministic rejection (symlink escape): must be dropped immediately.
                ("01-symlink".into(), now, seal_upload("Work/Link/escape.txt", b"bad", 1)),
                // 2. Retryable apply error (read-only dir), recent: kept for retry, must NOT block #3!
                (
                    "02-retryable".into(),
                    now,
                    seal_upload("Work/Locked/fail.txt", b"wait", 2),
                ),
                // 3. Valid upload after both failures: must succeed in the same pass!
                ("03-good".into(), now, seal_upload("Work/good.txt", b"ok", 3)),
            ]),
        };
        let mut skipped = HashSet::new();
        let (done, acted, taken) = take_all_from(&queue, &mut skipped, &mut engine, &folder, now).unwrap();
        assert!(!done, "recent retryable item must keep done=false");
        assert!(acted);
        assert_eq!(taken, vec![PathBuf::from("Work/good.txt")]);
        assert_eq!(fs::read_to_string(folder.join("Work/good.txt")).unwrap(), "ok");
        assert!(!outside.join("escape.txt").exists());
        let remaining: Vec<String> = queue.items.borrow().iter().map(|(n, _, _)| n.clone()).collect();
        assert_eq!(remaining, vec!["02-retryable".to_string()]);

        // Once KEEP_BAD has elapsed, the stuck retryable item expires and is removed cleanly.
        let (done2, acted2, taken2) =
            take_all_from(&queue, &mut skipped, &mut engine, &folder, now + KEEP_BAD + 1).unwrap();
        // Restore permissions before assertions so tempdir cleanup succeeds.
        fs::set_permissions(folder.join("Work/Locked"), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(done2);
        assert!(!acted2);
        assert!(taken2.is_empty());
        assert!(queue.items.borrow().is_empty());
    }
}
