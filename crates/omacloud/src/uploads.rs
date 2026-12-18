//! Taking in what a browser uploaded (see `omacloud_core::inbox`): the daemon
//! looks at the inbox's marker once a minute, and when it moved, opens each
//! file waiting, checks it, and saves it into the synced folder. The file
//! watcher then sees a new file, and the next sync carries it like any other.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use log::{info, warn};
use omacloud_core::{Engine, Inbox, RepoSpec, inbox};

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
        let waiting = self.inbox.waiting()?;
        if waiting.is_empty() {
            return Ok((true, false, Vec::new()));
        }
        // who is in the account now decides whose word counts
        _ = engine.refresh_devices()?;
        let (_, secret, _) = engine.repository()?;
        let master = serde_json::to_vec(&secret.key)?;
        let reader = omacloud_web::Reader::with_key(&master)
            .map_err(anyhow::Error::msg)
            .context("the repository's key didn't open")?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let mut done = true;
        let mut acted = false;
        let mut taken = Vec::new();
        for (name, written) in waiting {
            if self.skipped.contains(&name) {
                continue;
            }
            let opened = self
                .inbox
                .read(&name)
                .and_then(|sealed| reader.unseal(&sealed).map_err(anyhow::Error::msg))
                .and_then(|plain| inbox::open_item(&plain, written, |device| engine.is_member(device)));
            let item = match opened {
                Ok(item) => item,
                Err(e) => {
                    warn!("an upload was turned away: {e:#}");
                    if now.saturating_sub(written) > KEEP_BAD {
                        self.inbox.remove(&name)?;
                    } else {
                        // a key rotation in progress may make this readable on a later look
                        done = false;
                    }
                    continue;
                }
            };
            match item {
                inbox::InboxItem::Upload(upload) => {
                    // a folder or subfolder this computer doesn't sync is another computer's to take
                    if !engine.accepts_upload(&upload.path) {
                        _ = self.skipped.insert(name);
                        continue;
                    }
                    let dest = engine.on_disk(&upload.path);
                    let to = save(root, &dest, &upload)?;
                    info!("took in {} from a browser", to.display());
                    let rel = to.strip_prefix(root).unwrap_or(&upload.path).to_path_buf();
                    taken.push(rel);
                    acted = true;
                    self.inbox.remove(&name)?;
                }
                inbox::InboxItem::Mkdir { path } => {
                    if !engine.accepts_upload(&path) {
                        _ = self.skipped.insert(name);
                        continue;
                    }
                    let dest = engine.on_disk(&path);
                    make_dir(root, &dest)?;
                    info!("created folder {} from a browser", dest.display());
                    _ = engine.notice([dest]);
                    acted = true;
                    self.inbox.remove(&name)?;
                }
                inbox::InboxItem::Delete { path } => {
                    if !engine.accepts_upload(&path) {
                        _ = self.skipped.insert(name);
                        continue;
                    }
                    let dest = engine.on_disk(&path);
                    delete_safe(root, &dest)?;
                    info!("deleted {} from a browser", dest.display());
                    _ = engine.notice([dest]);
                    acted = true;
                    self.inbox.remove(&name)?;
                }
                inbox::InboxItem::Rename { from, to } => {
                    if !engine.accepts_upload(&from) || !engine.accepts_upload(&to) {
                        _ = self.skipped.insert(name);
                        continue;
                    }
                    let src = engine.on_disk(&from);
                    let dst = engine.on_disk(&to);
                    let landed = rename_safe(root, &src, &dst)?;
                    info!("renamed {} -> {} from a browser", src.display(), landed.display());
                    _ = engine.notice([src, landed]);
                    acted = true;
                    self.inbox.remove(&name)?;
                }
            }
        }
        Ok((done, acted, taken))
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
    let rel = target
        .strip_prefix(root)
        .with_context(|| format!("upload target {} is outside {}", target.display(), root.display()))?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            bail!("refusing to save upload through symlink {}", cur.display());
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
            bail!("refusing to overwrite symlink {}", to.display());
        }
        if meta.is_dir() {
            to = free_name(&to);
        } else if let Ok(there) = fs::read(&to) {
            if there == upload.content {
                return Ok(to);
            }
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

/// Remove a file or directory under `root`, refusing symlinks anywhere in the path.
fn delete_safe(root: &Path, dest: &Path) -> Result<()> {
    reject_symlinks(root, dest)?;
    let Ok(meta) = fs::symlink_metadata(dest) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() {
        bail!("refusing to delete symlink {}", dest.display());
    }
    if meta.is_dir() {
        fs::remove_dir_all(dest).with_context(|| format!("removing {}", dest.display()))?;
    } else {
        fs::remove_file(dest).with_context(|| format!("removing {}", dest.display()))?;
    }
    Ok(())
}

/// Rename a file or directory under `root` without following symlinks or overwriting an existing target.
fn rename_safe(root: &Path, src: &Path, dst: &Path) -> Result<PathBuf> {
    reject_symlinks(root, src)?;
    reject_symlinks(root, dst)?;
    if fs::symlink_metadata(src).is_err() {
        return Ok(dst.to_path_buf());
    }
    let mut to = dst.to_path_buf();
    if fs::symlink_metadata(&to).is_ok() {
        to = free_name(&to);
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    reject_symlinks(root, &to)?;
    fs::rename(src, &to).with_context(|| format!("renaming {} -> {}", src.display(), to.display()))?;
    Ok(to)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // Rename avoids overwriting existing b.txt
        let landed = rename_safe(root, &root.join("Work/Notes/a.txt"), &root.join("Work/Notes/b.txt")).unwrap();
        assert_eq!(landed, root.join("Work/Notes/b (2).txt"));
        assert_eq!(fs::read_to_string(root.join("Work/Notes/b.txt")).unwrap(), "beta");
        assert_eq!(fs::read_to_string(&landed).unwrap(), "alpha");

        delete_safe(root, &landed).unwrap();
        assert!(!landed.exists());

        // Symlink escapes must be refused for mkdir, rename, and delete
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep.txt"), "safe").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("Work/Link")).unwrap();
        assert!(make_dir(root, &root.join("Work/Link/sub")).is_err());
        assert!(delete_safe(root, &root.join("Work/Link/keep.txt")).is_err());
        assert!(delete_safe(root, &root.join("Work/Link")).is_err());
        assert!(outside.path().join("keep.txt").exists());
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
}
