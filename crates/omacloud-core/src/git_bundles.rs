//! Replicate per-folder `.git/` commit history across devices via atomic
//! `.git-bundles/<device>.bundle` files inside synced folders.
//!
//! Raw `.git/` directories stay ignored per computer so mutable `.git/index`,
//! lockfiles, and packfiles never collide across concurrent devices. Instead,
//! each device exports a single compressed bundle when its `HEAD` moves, and
//! peers fetch/fast-forward (or in-memory `merge-tree` merge) from other
//! devices' bundles after pulling — preserving client-side E2EE and surviving
//! `restore-machine` without any plaintext cloud Git remote.

use std::{
    ffi::OsStr,
    fs,
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    process::{Command, Output, Stdio},
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result, bail};
use log::{debug, warn};

use crate::ignore::TEMP_PREFIX;

/// Directory inside a Git working tree holding per-device E2EE bundle files.
pub const BUNDLES_DIR: &str = ".git-bundles";

const BUNDLED_HEAD_STAMP: &str = "omacloud-bundled-head";
const IMPORTED_DIR: &str = "omacloud-imported";
const MERGE_IDENT: (&str, &str) = ("Omacloud", "omacloud@localhost");

/// Compute a safe filename stem (`<stem>.bundle`) for this device.
#[must_use]
pub fn bundle_stem(device_name: &str, key_hex: &str, disambiguate: bool) -> String {
    let clean: String = device_name
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    let short_key = &key_hex[..key_hex.len().min(8)];
    if clean.is_empty() {
        short_key.to_string()
    } else if disambiguate {
        format!("{clean}-{short_key}")
    } else {
        clean
    }
}

/// Whether `rel` (relative to the synced root) is a commit/ref change inside a
/// `.git/` directory (`HEAD`, `packed-refs`, or `refs/**`), returning the repo's
/// relative root directory when it is. Ignore `.git/index` and lockfiles so
/// read-only `git status` commands never wake the sync loop.
#[must_use]
pub fn git_ref_repo_parent(rel: &Path) -> Option<PathBuf> {
    let mut prefix = PathBuf::new();
    let mut comps = rel.components();
    while let Some(c) = comps.next() {
        if c.as_os_str() == OsStr::new(".git") {
            let rest: PathBuf = comps.collect();
            let s = rest.to_string_lossy();
            if s.ends_with(".lock") {
                return None;
            }
            if rest == Path::new("HEAD") || rest == Path::new("packed-refs") || rest.starts_with("refs") {
                return Some(prefix);
            }
            return None;
        }
        if matches!(c, Component::Normal(_)) {
            prefix.push(c.as_os_str());
        } else {
            return None;
        }
    }
    None
}

fn git_cmd(repo_root: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("LC_ALL", "C.UTF-8")
        .arg("-C")
        .arg(repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn run_git(repo_root: &Path, args: &[&OsStr]) -> Result<Option<Output>> {
    let mut cmd = git_cmd(repo_root);
    cmd.args(args);
    match cmd.output() {
        Ok(out) => Ok(Some(out)),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            debug!("git binary not installed; skipping git bundle sync");
            Ok(None)
        }
        Err(e) => Err(e).context("spawning git"),
    }
}

fn ensure_info_exclude(git_dir: &Path) {
    let info_dir = git_dir.join("info");
    if fs::create_dir_all(&info_dir).is_err() {
        return;
    }
    let exclude_path = info_dir.join("exclude");
    let existing = fs::read_to_string(&exclude_path).unwrap_or_default();
    let mut additions = String::new();
    for rule in [".git-bundles/", "*.nosync", ".~omacloud-*"] {
        if !existing.lines().any(|l| l.trim() == rule) {
            if !existing.is_empty() && !existing.ends_with('\n') && additions.is_empty() {
                additions.push('\n');
            }
            additions.push_str(rule);
            additions.push('\n');
        }
    }
    if !additions.is_empty() {
        _ = fs::write(&exclude_path, format!("{existing}{additions}"));
    }
}

fn is_hex_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Read `HEAD` OID without spawning `git` in the common loose/packed-ref case.
fn resolve_head_fast(repo_root: &Path, git_dir: &Path) -> Result<Option<(Option<String>, String)>> {
    let Ok(head_raw) = fs::read_to_string(git_dir.join("HEAD")) else {
        return Ok(None);
    };
    let head = head_raw.trim();
    if let Some(sym) = head.strip_prefix("ref:").map(str::trim) {
        let branch = sym.strip_prefix("refs/heads/").map(str::to_string);
        let loose = git_dir.join(sym);
        if let Ok(oid_raw) = fs::read_to_string(&loose) {
            let oid = oid_raw.trim();
            if is_hex_oid(oid) {
                return Ok(Some((branch, oid.to_string())));
            }
        }
        if let Ok(packed) = fs::read_to_string(git_dir.join("packed-refs")) {
            for line in packed.lines() {
                if line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                if let Some((oid, rname)) = line.split_once(' ')
                    && rname.trim() == sym
                    && is_hex_oid(oid)
                {
                    return Ok(Some((branch, oid.to_string())));
                }
            }
        }
        // Unborn branch (`git init` with no commits yet).
        return Ok(None);
    }
    if is_hex_oid(head) {
        return Ok(Some((None, head.to_string())));
    }
    let Some(out) = run_git(
        repo_root,
        &[
            OsStr::new("rev-parse"),
            OsStr::new("--verify"),
            OsStr::new("--quiet"),
            OsStr::new("HEAD"),
        ],
    )?
    else {
        return Ok(None);
    };
    if !out.status.success() {
        return Ok(None);
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(is_hex_oid(&oid).then_some((None, oid)))
}

/// Export `<repo_root>/.git-bundles/<stem>.bundle` when `<repo_root>/.git`'s
/// `HEAD` moved since the last export. Returns the bundle path when written.
pub fn capture_repo(repo_root: &Path, stem: &str) -> Result<Option<PathBuf>> {
    let git_dir = repo_root.join(".git");
    if !fs::symlink_metadata(&git_dir).is_ok_and(|m| m.is_dir()) {
        return Ok(None);
    }
    ensure_info_exclude(&git_dir);
    let Some((_, head_oid)) = resolve_head_fast(repo_root, &git_dir)? else {
        return Ok(None);
    };
    let bundles_dir = repo_root.join(BUNDLES_DIR);
    let bundle_file = format!("{stem}.bundle");
    let bundle_path = bundles_dir.join(&bundle_file);
    let stamp_path = git_dir.join(BUNDLED_HEAD_STAMP);
    if bundle_path.is_file()
        && fs::read_to_string(&stamp_path)
            .ok()
            .is_some_and(|s| s.trim() == head_oid)
    {
        return Ok(None);
    }
    fs::create_dir_all(&bundles_dir).context("creating .git-bundles")?;
    let tmp_name = format!("{TEMP_PREFIX}{stem}-{}.bundle", std::process::id());
    let tmp_path = bundles_dir.join(tmp_name);
    let args = [
        OsStr::new("bundle"),
        OsStr::new("create"),
        tmp_path.as_os_str(),
        OsStr::new("--all"),
        OsStr::new("--quiet"),
    ];
    let Some(out) = run_git(repo_root, &args)? else {
        return Ok(None);
    };
    if !out.status.success() {
        _ = fs::remove_file(&tmp_path);
        bail!(
            "git bundle create in {}: {}",
            repo_root.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    fs::rename(&tmp_path, &bundle_path).context("renaming git bundle into place")?;
    _ = fs::write(&stamp_path, format!("{head_oid}\n"));
    Ok(Some(bundle_path))
}

fn bundle_stamp(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some(format!("{}:{}:{mtime}", meta.len(), meta.ino()))
}

fn is_ancestor(repo_root: &Path, anc: &str, desc: &str) -> Result<bool> {
    let args = [
        OsStr::new("merge-base"),
        OsStr::new("--is-ancestor"),
        OsStr::new(anc),
        OsStr::new(desc),
    ];
    Ok(run_git(repo_root, &args)?.is_some_and(|o| o.status.success()))
}

fn resolve_ref(repo_root: &Path, refname: &str) -> Result<Option<String>> {
    let args = [
        OsStr::new("rev-parse"),
        OsStr::new("--verify"),
        OsStr::new("--quiet"),
        OsStr::new(refname),
    ];
    let Some(out) = run_git(repo_root, &args)? else {
        return Ok(None);
    };
    if !out.status.success() {
        return Ok(None);
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(is_hex_oid(&oid).then_some(oid))
}

fn list_bundle_files(bundles_dir: &Path) -> Vec<(String, PathBuf, u128)> {
    let Ok(entries) = fs::read_dir(bundles_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with(TEMP_PREFIX) || name_str.starts_with('.') {
            continue;
        }
        let Some(stem) = name_str.strip_suffix(".bundle") else {
            continue;
        };
        if stem.is_empty()
            || !stem
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            continue;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let mtime = fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        out.push((stem.to_string(), path, mtime));
    }
    out.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    out
}

/// Import peer `.git-bundles/*.bundle` files into `<repo_root>/.git` after a
/// pull (including initializing `.git/` on a fresh or restored machine without
/// touching working-tree files). Returns `true` if `.git/` was created or updated.
pub fn apply_repo(repo_root: &Path, own_stem: &str) -> Result<bool> {
    let bundles_dir = repo_root.join(BUNDLES_DIR);
    if !fs::symlink_metadata(&bundles_dir).is_ok_and(|m| m.is_dir()) {
        return Ok(false);
    }
    let bundles = list_bundle_files(&bundles_dir);
    if bundles.is_empty() {
        return Ok(false);
    }

    let git_dir = repo_root.join(".git");
    let mut changed = false;

    if !git_dir.exists() {
        let Some(init) = run_git(
            repo_root,
            &[
                OsStr::new("init"),
                OsStr::new("--quiet"),
                OsStr::new("--template="),
                OsStr::new("--initial-branch=main"),
            ],
        )?
        else {
            return Ok(false);
        };
        if !init.status.success() {
            bail!(
                "git init in {}: {}",
                repo_root.display(),
                String::from_utf8_lossy(&init.stderr).trim()
            );
        }
        ensure_info_exclude(&git_dir);
        // Seed local branches from the newest bundle first.
        let (_, newest_path, _) = &bundles[bundles.len() - 1];
        let fetch_heads = [
            OsStr::new("fetch"),
            OsStr::new("--quiet"),
            OsStr::new("--no-tags"),
            OsStr::new("--update-head-ok"),
            newest_path.as_os_str(),
            OsStr::new("+refs/heads/*:refs/heads/*"),
        ];
        if let Some(out) = run_git(repo_root, &fetch_heads)?
            && !out.status.success()
        {
            warn!(
                "seeding git history from {}: {}",
                newest_path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
            return Ok(false);
        }
        let target_branch = if resolve_ref(repo_root, "refs/heads/main")?.is_some() {
            Some("refs/heads/main".to_string())
        } else {
            run_git(
                repo_root,
                &[
                    OsStr::new("for-each-ref"),
                    OsStr::new("--count=1"),
                    OsStr::new("--format=%(refname)"),
                    OsStr::new("refs/heads/"),
                ],
            )?
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
        };
        if let Some(branch_ref) = target_branch {
            _ = run_git(
                repo_root,
                &[OsStr::new("symbolic-ref"), OsStr::new("HEAD"), OsStr::new(&branch_ref)],
            )?;
            _ = run_git(repo_root, &[OsStr::new("read-tree"), OsStr::new("HEAD")])?;
        }
        changed = true;
    } else if !fs::symlink_metadata(&git_dir).is_ok_and(|m| m.is_dir()) {
        return Ok(false);
    } else {
        ensure_info_exclude(&git_dir);
    }

    let imported_dir = git_dir.join(IMPORTED_DIR);
    _ = fs::create_dir_all(&imported_dir);

    for (stem, bundle_path, _) in &bundles {
        if stem == own_stem && !changed {
            continue;
        }
        let Some(stamp) = bundle_stamp(bundle_path) else {
            continue;
        };
        let stamp_file = imported_dir.join(format!("{stem}.stamp"));
        if fs::read_to_string(&stamp_file).ok().as_deref() == Some(stamp.as_str()) {
            continue;
        }
        let refspec = format!("+refs/heads/*:refs/remotes/omacloud/{stem}/*");
        let fetch_args = [
            OsStr::new("fetch"),
            OsStr::new("--quiet"),
            OsStr::new("--no-tags"),
            bundle_path.as_os_str(),
            OsStr::new(&refspec),
        ];
        let Some(fetch_out) = run_git(repo_root, &fetch_args)? else {
            return Ok(changed);
        };
        if !fetch_out.status.success() {
            warn!(
                "fetching git bundle {}: {}",
                bundle_path.display(),
                String::from_utf8_lossy(&fetch_out.stderr).trim()
            );
            continue;
        }

        let head_info = resolve_head_fast(repo_root, &git_dir)?;
        let branch = head_info
            .as_ref()
            .and_then(|(b, _)| b.clone())
            .unwrap_or_else(|| "main".to_string());
        let peer_ref = format!("refs/remotes/omacloud/{stem}/{branch}");
        if let Some(peer_oid) = resolve_ref(repo_root, &peer_ref)? {
            match head_info.as_ref().map(|(_, oid)| oid.as_str()) {
                None => {
                    let local_ref = format!("refs/heads/{branch}");
                    _ = run_git(
                        repo_root,
                        &[OsStr::new("update-ref"), OsStr::new(&local_ref), OsStr::new(&peer_oid)],
                    )?;
                    _ = run_git(repo_root, &[OsStr::new("read-tree"), OsStr::new("HEAD")])?;
                    changed = true;
                }
                Some(local_oid) if local_oid == peer_oid => {}
                Some(local_oid) => {
                    if is_ancestor(repo_root, &peer_oid, local_oid)? {
                        // Already contains peer's history.
                    } else if is_ancestor(repo_root, local_oid, &peer_oid)? {
                        // Pure fast-forward: update branch ref and index without touching working tree.
                        _ = run_git(
                            repo_root,
                            &[OsStr::new("update-ref"), OsStr::new("HEAD"), OsStr::new(&peer_oid)],
                        )?;
                        _ = run_git(repo_root, &[OsStr::new("read-tree"), OsStr::new("HEAD")])?;
                        changed = true;
                    } else if let Some(merged_oid) = try_in_memory_merge(repo_root, local_oid, &peer_oid, stem)? {
                        _ = run_git(
                            repo_root,
                            &[OsStr::new("update-ref"), OsStr::new("HEAD"), OsStr::new(&merged_oid)],
                        )?;
                        _ = run_git(repo_root, &[OsStr::new("read-tree"), OsStr::new("HEAD")])?;
                        changed = true;
                    }
                }
            }
        }
        _ = fs::write(&stamp_file, stamp);
    }

    if changed
        && stem_matches_own(&bundles, own_stem)
        && let Some((_, head_oid)) = resolve_head_fast(repo_root, &git_dir)?
    {
        _ = fs::write(git_dir.join(BUNDLED_HEAD_STAMP), format!("{head_oid}\n"));
    }
    Ok(changed)
}

fn stem_matches_own(bundles: &[(String, PathBuf, u128)], own_stem: &str) -> bool {
    bundles.iter().any(|(s, _, _)| s == own_stem)
}

fn try_in_memory_merge(repo_root: &Path, local_oid: &str, peer_oid: &str, peer_stem: &str) -> Result<Option<String>> {
    let mt_args = [
        OsStr::new("merge-tree"),
        OsStr::new("--write-tree"),
        OsStr::new(local_oid),
        OsStr::new(peer_oid),
    ];
    let Some(mt_out) = run_git(repo_root, &mt_args)? else {
        return Ok(None);
    };
    if !mt_out.status.success() {
        debug!(
            "concurrent git commits in {} conflict at content level; keeping remote ref refs/remotes/omacloud/{peer_stem}/*",
            repo_root.display()
        );
        return Ok(None);
    }
    let tree_oid = String::from_utf8_lossy(&mt_out.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    if !is_hex_oid(&tree_oid) {
        return Ok(None);
    }
    let msg = format!("Merge synced history from {peer_stem}");
    let mut cmd = git_cmd(repo_root);
    cmd.env("GIT_AUTHOR_NAME", MERGE_IDENT.0)
        .env("GIT_AUTHOR_EMAIL", MERGE_IDENT.1)
        .env("GIT_COMMITTER_NAME", MERGE_IDENT.0)
        .env("GIT_COMMITTER_EMAIL", MERGE_IDENT.1)
        .args(["commit-tree", &tree_oid, "-p", local_oid, "-p", peer_oid, "-m", &msg]);
    let out = cmd.output().context("running git commit-tree")?;
    if !out.status.success() {
        return Ok(None);
    }
    let commit_oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(is_hex_oid(&commit_oid).then_some(commit_oid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_commit_file(dir: &Path, file: &str, content: &str, msg: &str) {
        if !dir.join(".git").exists() {
            let out = git_cmd(dir)
                .args(["init", "--quiet", "--template=", "--initial-branch=main"])
                .output()
                .unwrap();
            assert!(out.status.success());
        }
        fs::write(dir.join(file), content).unwrap();
        let add = git_cmd(dir).args(["add", file]).output().unwrap();
        assert!(add.status.success());
        let commit = git_cmd(dir)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@localhost")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@localhost")
            .args(["commit", "--quiet", "-m", msg])
            .output()
            .unwrap();
        assert!(commit.status.success(), "{}", String::from_utf8_lossy(&commit.stderr));
    }

    fn log_subjects(dir: &Path) -> Vec<String> {
        let out = git_cmd(dir).args(["log", "--format=%s"]).output().unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn ref_change_filter_ignores_index_and_locks() {
        assert_eq!(
            git_ref_repo_parent(Path::new("Work/.git/HEAD")),
            Some(PathBuf::from("Work"))
        );
        assert_eq!(
            git_ref_repo_parent(Path::new("Documents/Notes/.git/refs/heads/main")),
            Some(PathBuf::from("Documents/Notes"))
        );
        assert_eq!(git_ref_repo_parent(Path::new(".git/packed-refs")), Some(PathBuf::new()));
        assert_eq!(git_ref_repo_parent(Path::new("Work/.git/index")), None);
        assert_eq!(git_ref_repo_parent(Path::new("Work/.git/refs/heads/main.lock")), None);
        assert_eq!(git_ref_repo_parent(Path::new("Work/README.md")), None);
    }

    #[test]
    fn bundle_seed_fast_forward_and_concurrent_merge() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dev_a = tmp.path().join("a");
        let dev_b = tmp.path().join("b");
        fs::create_dir_all(&dev_a)?;
        fs::create_dir_all(&dev_b)?;

        // 1. Device A initializes git and commits; capture exports a.bundle.
        git_commit_file(&dev_a, "README.md", "# Project\n", "Initial project notes");
        let bundle_a = capture_repo(&dev_a, "alarm")?.expect("bundle created");
        assert!(bundle_a.is_file());
        // Second capture with unchanged HEAD is a no-op.
        assert!(capture_repo(&dev_a, "alarm")?.is_none());

        // 2. Simulate Omacloud syncing README.md + .git-bundles/alarm.bundle to fresh Device B (no .git yet).
        fs::write(dev_b.join("README.md"), "# Project\n")?;
        fs::create_dir_all(dev_b.join(BUNDLES_DIR))?;
        fs::copy(&bundle_a, dev_b.join(BUNDLES_DIR).join("alarm.bundle"))?;

        assert!(apply_repo(&dev_b, "thinkpad")?);
        assert_eq!(log_subjects(&dev_b), vec!["Initial project notes"]);
        let st_b = git_cmd(&dev_b).args(["status", "--porcelain"]).output()?;
        assert_eq!(String::from_utf8_lossy(&st_b.stdout).trim(), "");

        // 3. Device B makes a commit -> fast-forwards Device A.
        git_commit_file(&dev_b, "README.md", "# Project\nUpdated\n", "Clarify scope");
        let bundle_b = capture_repo(&dev_b, "thinkpad")?.expect("b bundle");
        fs::write(dev_a.join("README.md"), "# Project\nUpdated\n")?;
        fs::copy(&bundle_b, dev_a.join(BUNDLES_DIR).join("thinkpad.bundle"))?;
        assert!(apply_repo(&dev_a, "alarm")?);
        assert_eq!(log_subjects(&dev_a), vec!["Clarify scope", "Initial project notes"]);

        // 4. Concurrent offline commits on disjoint files merge cleanly without touching working tree.
        git_commit_file(&dev_a, "a.md", "from alarm\n", "Decision on alarm");
        git_commit_file(&dev_b, "b.md", "from thinkpad\n", "Decision on thinkpad");
        let bundle_a2 = capture_repo(&dev_a, "alarm")?.expect("a2 bundle");
        let bundle_b2 = capture_repo(&dev_b, "thinkpad")?.expect("b2 bundle");

        fs::write(dev_a.join("b.md"), "from thinkpad\n")?;
        fs::copy(&bundle_b2, dev_a.join(BUNDLES_DIR).join("thinkpad.bundle"))?;
        assert!(apply_repo(&dev_a, "alarm")?);
        let subjects_a = log_subjects(&dev_a);
        assert!(subjects_a.iter().any(|s| s == "Decision on alarm"));
        assert!(subjects_a.iter().any(|s| s == "Decision on thinkpad"));
        let st_a = git_cmd(&dev_a).args(["status", "--porcelain"]).output()?;
        assert_eq!(String::from_utf8_lossy(&st_a.stdout).trim(), "");
        let _ = bundle_a2;
        Ok(())
    }
}
