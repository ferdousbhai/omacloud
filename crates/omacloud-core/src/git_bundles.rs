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
const GC_CONFIGURED_STAMP: &str = "omacloud-gc-configured";
const IMPORTED_DIR: &str = "omacloud-imported";

/// The two halves of a repository's history sync, each with its last problem
/// kept in `.git/` for `status`.
#[derive(Clone, Copy)]
pub enum Step {
    Capture,
    Apply,
}

impl Step {
    const fn file(self) -> &'static str {
        match self {
            Self::Capture => "omacloud-capture-problem",
            Self::Apply => "omacloud-apply-problem",
        }
    }
}

/// Keep what stopped `step` in the repository for [`problems`], or forget it
/// once it went through.
pub fn note_problem(repo_root: &Path, step: Step, problem: Option<&anyhow::Error>) {
    let file = repo_root.join(".git").join(step.file());
    let noted = match problem {
        Some(e) => fs::write(&file, format!("{e:#}\n")),
        None => fs::remove_file(&file),
    };
    if let Err(e) = noted
        && !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
    {
        warn!("noting in {}: {e}", file.display());
    }
}

/// What stopped the last captures and imports of this repository's history.
#[must_use]
pub fn problems(repo_root: &Path) -> Vec<String> {
    [Step::Capture, Step::Apply]
        .iter()
        .filter_map(|step| fs::read_to_string(repo_root.join(".git").join(step.file())).ok())
        .map(|text| text.trim().to_string())
        .collect()
}
const MERGE_IDENT: (&str, &str) = ("Omacloud", "omacloud@localhost");
const MAX_BUNDLE_BLOB_BYTES: u64 = 1_048_576;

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

/// [`run_git`], where a command git refuses is an error.
fn git_done(repo_root: &Path, args: &[&OsStr]) -> Result<()> {
    if let Some(out) = run_git(repo_root, args)?
        && !out.status.success()
    {
        bail!(
            "git {}: {}",
            args[0].to_string_lossy(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

const BINARY_EXCLUDE_MARKER: &str = "# omacloud-binary-excludes";
const BINARY_EXCLUDE_GLOBS: &[&str] = &[
    "*.[pP][nN][gG]",
    "*.[jJ][pP][gG]",
    "*.[jJ][pP][eE][gG]",
    "*.[gG][iI][fF]",
    "*.[wW][eE][bB][pP]",
    "*.[hH][eE][iI][cC]",
    "*.[aA][vV][iI][fF]",
    "*.[iI][cC][oO]",
    "*.[mM][pP]3",
    "*.[mM]4[aA]",
    "*.[wW][aA][vV]",
    "*.[fF][lL][aA][cC]",
    "*.[oO][gG][gG]",
    "*.[oO][pP][uU][sS]",
    "*.[mM][pP]4",
    "*.[mM][oO][vV]",
    "*.[mM][kK][vV]",
    "*.[wW][eE][bB][mM]",
    "*.[aA][vV][iI]",
    "*.[pP][dD][fF]",
    "*.[zZ][iI][pP]",
    "*.[tT][aA][rR]",
    "*.[gG][zZ]",
    "*.[tT][gG][zZ]",
    "*.[xX][zZ]",
    "*.[zZ][sS][tT]",
    "*.7[zZ]",
    "*.[dD][mM][gG]",
    "*.[iI][sS][oO]",
    "*.[dD][oO][cC][xX]",
    "*.[xX][lL][sS][xX]",
    "*.[pP][pP][tT][xX]",
    "*.[sS][qQ][lL][iI][tT][eE]*",
    "*.[dD][bB]",
    "*.[pP][aA][rR][qQ][uU][eE][tT]",
    "*.[gG][gG][uU][fF]",
    "*.[oO][nN][nN][xX]",
    "*.[sS][aA][fF][eE][tT][eE][nN][sS][oO][rR][sS]",
    "*.[wW][aA][sS][mM]",
];

const PRE_COMMIT_HOOK: &str = "#!/bin/sh\n\
# Installed by Omacloud: keep >256 KB and binary blobs out of Git bundles.\n\
# Large/binary assets sync directly via Omacloud R2 snapshots (GIT_ALLOW_LARGE=1 overrides).\n\
[ \"${GIT_ALLOW_LARGE:-0}\" = \"1\" ] && exit 0\n\
\n\
git diff --cached --name-only --diff-filter=ACM -z | xargs -0 sh -c '\n\
rc=0\n\
tab=$(printf \"\\t\")\n\
for f in \"$@\"; do\n\
  size=$(git cat-file -s \":$f\" 2>/dev/null || echo 0)\n\
  if [ \"$size\" -gt 262144 ]; then\n\
    printf \"omacloud pre-commit: %s is %s bytes (> 262144); large/binary assets sync via Omacloud R2 snapshots (set GIT_ALLOW_LARGE=1 to override)\\n\" \"$f\" \"$size\" >&2\n\
    rc=1\n\
    continue\n\
  fi\n\
  case $(git diff --cached --numstat -- \"$f\") in\n\
    \"-${tab}-${tab}\"*) \n\
      printf \"omacloud pre-commit: %s is binary; large/binary assets sync via Omacloud R2 snapshots (set GIT_ALLOW_LARGE=1 to override)\\n\" \"$f\" >&2\n\
      rc=1\n\
      ;;\n\
  esac\n\
done\n\
exit \"$rc\"\n\
' sh\n";

fn ensure_info_exclude(git_dir: &Path, text_only: bool) {
    let info_dir = git_dir.join("info");
    if fs::create_dir_all(&info_dir).is_err() {
        return;
    }
    let exclude_path = info_dir.join("exclude");
    let existing = fs::read_to_string(&exclude_path).unwrap_or_default();
    let has_line = |rule: &str| existing.lines().any(|l| l.trim() == rule);
    let mut additions = String::new();
    let mut push_line = |line: &str| {
        if !existing.is_empty() && !existing.ends_with('\n') && additions.is_empty() {
            additions.push('\n');
        }
        additions.push_str(line);
        additions.push('\n');
    };
    for rule in [".git-bundles/", "*.nosync", ".~omacloud-*"] {
        if !has_line(rule) {
            push_line(rule);
        }
    }
    let mut wrote_marker = has_line(BINARY_EXCLUDE_MARKER);
    for rule in BINARY_EXCLUDE_GLOBS {
        if text_only && !has_line(rule) {
            if !wrote_marker {
                push_line(BINARY_EXCLUDE_MARKER);
                wrote_marker = true;
            }
            push_line(rule);
        }
    }
    if !additions.is_empty() {
        _ = fs::write(&exclude_path, format!("{existing}{additions}"));
    }
}

fn ensure_pre_commit_hook(git_dir: &Path) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let hooks_dir = git_dir.join("hooks");
    if fs::create_dir_all(&hooks_dir).is_err() {
        return;
    }
    let hook_path = hooks_dir.join("pre-commit");
    if fs::symlink_metadata(&hook_path).is_ok() {
        return;
    }
    if let Ok(mut file) = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(&hook_path)
    {
        _ = file.write_all(PRE_COMMIT_HOOK.as_bytes());
    }
}

fn ensure_repo_hygiene(repo_root: &Path, git_dir: &Path) {
    // a repository with a remote is a code checkout with rules of its own: its images belong in it
    let text_only = !fs::read_to_string(git_dir.join("config")).is_ok_and(|c| c.contains("[remote "));
    ensure_info_exclude(git_dir, text_only);
    if !text_only {
        return;
    }
    ensure_pre_commit_hook(git_dir);
    let stamp = git_dir.join(GC_CONFIGURED_STAMP);
    if stamp.is_file() {
        return;
    }
    let settings = [
        ("gc.auto", "256"),
        ("gc.autoPackLimit", "4"),
        ("gc.pruneExpire", "7.days.ago"),
        ("gc.reflogExpire", "30.days.ago"),
    ];
    for (key, val) in settings {
        let args = [
            OsStr::new("config"),
            OsStr::new("--local"),
            OsStr::new(key),
            OsStr::new(val),
        ];
        let Ok(Some(out)) = run_git(repo_root, &args) else {
            return;
        };
        if !out.status.success() {
            return;
        }
    }
    _ = fs::write(stamp, "1\n");
}

fn check_no_large_blobs(repo_root: &Path, prev_oid: Option<&str>) -> Result<()> {
    use std::io::Write as _;

    let mut rev_args = vec![
        OsStr::new("rev-list"),
        OsStr::new("--objects"),
        OsStr::new("--branches"),
        OsStr::new("--tags"),
        OsStr::new("HEAD"),
    ];
    let prev_owned;
    if let Some(prev) = prev_oid
        && is_hex_oid(prev)
        && resolve_ref(repo_root, &format!("{prev}^{{commit}}"))?.is_some()
    {
        prev_owned = prev.to_string();
        rev_args.push(OsStr::new("--not"));
        rev_args.push(OsStr::new(&prev_owned));
    }
    let Some(rev_out) = run_git(repo_root, &rev_args)? else {
        return Ok(());
    };
    if !rev_out.status.success() {
        bail!(
            "git rev-list failed: {}",
            String::from_utf8_lossy(&rev_out.stderr).trim()
        );
    }

    let mut cat = git_cmd(repo_root);
    cat.arg("cat-file")
        .arg("--batch-check=%(objecttype) %(objectsize) %(rest)")
        .stdin(Stdio::piped());
    let mut child = match cat.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context("spawning git cat-file"),
    };
    // written from its own thread: with both pipes full, git and this would wait on each other
    let mut stdin = child.stdin.take().context("git cat-file has no stdin")?;
    let out = std::thread::scope(|s| {
        s.spawn(move || _ = stdin.write_all(&rev_out.stdout));
        child.wait_with_output()
    })
    .context("waiting for git cat-file")?;
    if !out.status.success() {
        bail!("git cat-file failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.splitn(3, ' ');
        let Some(kind) = parts.next() else { continue };
        let Some(size_str) = parts.next() else { continue };
        if kind == "blob"
            && let Ok(size) = size_str.parse::<u64>()
            && size > MAX_BUNDLE_BLOB_BYTES
        {
            let name = parts.next().unwrap_or("<blob>").trim();
            bail!(
                "refusing to bundle {}: contains blob > 1 MiB ({name}, {size} bytes; sync large assets via Omacloud R2 snapshots, not Git)",
                repo_root.display()
            );
        }
    }
    Ok(())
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
    ensure_repo_hygiene(repo_root, &git_dir);
    let Some((_, head_oid)) = resolve_head_fast(repo_root, &git_dir)? else {
        return Ok(None);
    };
    let bundles_dir = repo_root.join(BUNDLES_DIR);
    let bundle_file = format!("{stem}.bundle");
    let bundle_path = bundles_dir.join(&bundle_file);
    let stamp_path = git_dir.join(BUNDLED_HEAD_STAMP);
    let prev_oid = bundle_path
        .is_file()
        .then(|| fs::read_to_string(&stamp_path).ok())
        .flatten()
        .map(|s| s.trim().to_string());
    if prev_oid.as_deref() == Some(head_oid.as_str()) {
        return Ok(None);
    }
    check_no_large_blobs(repo_root, prev_oid.as_deref())?;
    fs::create_dir_all(&bundles_dir).context("creating .git-bundles")?;
    let tmp_name = format!("{TEMP_PREFIX}{stem}-{}.bundle", std::process::id());
    let tmp_path = bundles_dir.join(tmp_name);
    let args = [
        OsStr::new("bundle"),
        OsStr::new("create"),
        tmp_path.as_os_str(),
        OsStr::new("--branches"),
        OsStr::new("--tags"),
        OsStr::new("HEAD"),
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
    let _ = run_git(
        repo_root,
        &[OsStr::new("gc"), OsStr::new("--auto"), OsStr::new("--quiet")],
    );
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
        ensure_repo_hygiene(repo_root, &git_dir);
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
            git_done(
                repo_root,
                &[OsStr::new("symbolic-ref"), OsStr::new("HEAD"), OsStr::new(&branch_ref)],
            )?;
            git_done(repo_root, &[OsStr::new("read-tree"), OsStr::new("HEAD")])?;
        }
        changed = true;
    } else if !fs::symlink_metadata(&git_dir).is_ok_and(|m| m.is_dir()) {
        return Ok(false);
    } else {
        ensure_repo_hygiene(repo_root, &git_dir);
    }

    let imported_dir = git_dir.join(IMPORTED_DIR);
    _ = fs::create_dir_all(&imported_dir);

    let mut problems = Vec::new();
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
        match import_bundle(repo_root, &git_dir, bundle_path, stem) {
            // no git here
            Ok(None) => return Ok(changed),
            Ok(Some(moved)) => {
                changed |= moved;
                _ = fs::write(&stamp_file, stamp);
            }
            // not stamped: tried again at the next sync
            Err(e) => problems.push(format!("{e:#}")),
        }
    }

    if changed
        && stem_matches_own(&bundles, own_stem)
        && let Some((_, head_oid)) = resolve_head_fast(repo_root, &git_dir)?
    {
        _ = fs::write(git_dir.join(BUNDLED_HEAD_STAMP), format!("{head_oid}\n"));
    }
    if !problems.is_empty() {
        bail!("{}", problems.join("; "));
    }
    Ok(changed)
}

/// Fetch one bundle and bring the current branch up to it. Whether the branch
/// moved, `None` without git; history that can't be joined is an error.
fn import_bundle(repo_root: &Path, git_dir: &Path, bundle_path: &Path, stem: &str) -> Result<Option<bool>> {
    let refspec = format!("+refs/heads/*:refs/remotes/omacloud/{stem}/*");
    let fetch_args = [
        OsStr::new("fetch"),
        OsStr::new("--quiet"),
        OsStr::new("--no-tags"),
        bundle_path.as_os_str(),
        OsStr::new(&refspec),
    ];
    let Some(fetch_out) = run_git(repo_root, &fetch_args)? else {
        return Ok(None);
    };
    if !fetch_out.status.success() {
        bail!(
            "fetching git bundle {}: {}",
            bundle_path.display(),
            String::from_utf8_lossy(&fetch_out.stderr).trim()
        );
    }

    let head_info = resolve_head_fast(repo_root, git_dir)?;
    let branch = head_info
        .as_ref()
        .and_then(|(b, _)| b.clone())
        .unwrap_or_else(|| "main".to_string());
    let peer_ref = format!("refs/remotes/omacloud/{stem}/{branch}");
    let Some(peer_oid) = resolve_ref(repo_root, &peer_ref)? else {
        return Ok(Some(false));
    };
    let (target, oid) = match head_info.as_ref().map(|(_, oid)| oid.as_str()) {
        None => (format!("refs/heads/{branch}"), peer_oid),
        // Already contains peer's history.
        Some(local) if local == peer_oid || is_ancestor(repo_root, &peer_oid, local)? => return Ok(Some(false)),
        Some(local) if is_ancestor(repo_root, local, &peer_oid)? => ("HEAD".to_string(), peer_oid),
        Some(local) => {
            let Some(merged) = try_in_memory_merge(repo_root, local, &peer_oid, stem)? else {
                bail!("commits from {stem} conflict with this computer's: merge {peer_ref} by hand");
            };
            ("HEAD".to_string(), merged)
        }
    };
    // The index first: refused (another git holds it), the branch hasn't
    // moved and the next try does both. The working tree is left alone.
    git_done(repo_root, &[OsStr::new("read-tree"), OsStr::new(&oid)])?;
    git_done(
        repo_root,
        &[OsStr::new("update-ref"), OsStr::new(&target), OsStr::new(&oid)],
    )?;
    Ok(Some(true))
}

fn stem_matches_own(bundles: &[(String, PathBuf, u128)], own_stem: &str) -> bool {
    bundles.iter().any(|(s, _, _)| s == own_stem)
}

/// A commit joining both histories, `None` when they change the same lines.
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
    // 1 is a conflict, anything above it git failing
    if mt_out.status.code() == Some(1) {
        return Ok(None);
    }
    if !mt_out.status.success() {
        bail!("git merge-tree: {}", String::from_utf8_lossy(&mt_out.stderr).trim());
    }
    let tree_oid = String::from_utf8_lossy(&mt_out.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    if !is_hex_oid(&tree_oid) {
        bail!("git merge-tree named no tree: {tree_oid}");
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
        bail!("git commit-tree: {}", String::from_utf8_lossy(&out.stderr).trim());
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

    /// History that can't be joined, or that git refuses to move, is said and
    /// tried again at each sync until it goes through.
    #[test]
    fn an_import_that_fails_is_said_and_tried_again() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        fs::create_dir_all(&a)?;
        fs::create_dir_all(b.join(BUNDLES_DIR))?;
        let send = |bundle: PathBuf| fs::copy(bundle, b.join(BUNDLES_DIR).join("alarm.bundle"));
        let import = || {
            let applied = apply_repo(&b, "thinkpad");
            note_problem(&b, Step::Apply, applied.as_ref().err());
            applied
        };
        git_commit_file(&a, "n.md", "one\n", "One");
        _ = send(capture_repo(&a, "alarm")?.expect("bundle"))?;
        assert!(import()?);

        // another git holds the index: nothing moves, and the next try does it
        git_commit_file(&a, "n.md", "two\n", "Two");
        _ = send(capture_repo(&a, "alarm")?.expect("bundle"))?;
        fs::write(b.join(".git/index.lock"), "")?;
        assert!(import().is_err());
        assert_eq!(log_subjects(&b), ["One"]);
        assert!(problems(&b)[0].contains("index.lock"), "{:?}", problems(&b));
        fs::remove_file(b.join(".git/index.lock"))?;
        assert!(import()?);
        assert_eq!(log_subjects(&b), ["Two", "One"]);
        assert!(problems(&b).is_empty());

        // the same line changed on both: said until someone merges it
        git_commit_file(&a, "n.md", "from a\n", "A's");
        git_commit_file(&b, "n.md", "from b\n", "B's");
        _ = send(capture_repo(&a, "alarm")?.expect("bundle"))?;
        for _ in 0..2 {
            assert!(import().is_err());
            assert!(problems(&b)[0].contains("conflict"), "{:?}", problems(&b));
        }
        let merge = git_cmd(&b)
            .args(["-c", "user.name=T", "-c", "user.email=t@localhost"])
            .args([
                "merge",
                "--quiet",
                "-s",
                "ours",
                "-m",
                "Merged",
                "refs/remotes/omacloud/alarm/main",
            ])
            .output()?;
        assert!(merge.status.success(), "{}", String::from_utf8_lossy(&merge.stderr));
        assert!(!import()?);
        assert!(problems(&b).is_empty());
        Ok(())
    }

    #[test]
    fn a_checkout_with_a_remote_keeps_its_own_rules() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();
        git_commit_file(repo, "main.rs", "fn main() {}\n", "Start");
        let remote = git_cmd(repo)
            .args(["remote", "add", "origin", "https://example.com/x.git"])
            .output()?;
        assert!(remote.status.success());
        assert!(capture_repo(repo, "alarm")?.is_some());
        fs::write(repo.join("logo.png"), b"\x89PNG")?;
        let st = git_cmd(repo).args(["status", "--porcelain"]).output()?;
        assert_eq!(String::from_utf8_lossy(&st.stdout).trim(), "?? logo.png");
        assert!(!repo.join(".git/hooks/pre-commit").exists());
        Ok(())
    }

    #[test]
    fn a_large_repository_and_a_detached_head_are_bundled_whole() -> Result<()> {
        use std::{fmt::Write as _, io::Write as _};
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();
        git_commit_file(repo, "a.md", "a\n", "Start");
        // more objects than the pipes to and from git hold
        let mut import = String::from("commit refs/heads/big\ncommitter t <t@t> 1 +0000\ndata 1\nx\n");
        for n in 0..20_000 {
            let body = n.to_string();
            writeln!(
                import,
                "M 644 inline d/a-rather-long-file-name-{n}.txt\ndata {}\n{body}",
                body.len()
            )?;
        }
        let mut child = git_cmd(repo)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(import.as_bytes())?;
        assert!(child.wait_with_output()?.status.success());
        assert!(
            git_cmd(repo)
                .args(["checkout", "-q", "--detach"])
                .output()?
                .status
                .success()
        );
        git_commit_file(repo, "b.md", "b\n", "Detached");
        let head = resolve_ref(repo, "HEAD")?.unwrap();
        let bundle = capture_repo(repo, "alarm")?.expect("bundle created");
        let heads = git_cmd(repo).args(["bundle", "list-heads"]).arg(&bundle).output()?;
        assert!(String::from_utf8_lossy(&heads.stdout).contains(&format!("{head} HEAD")));
        Ok(())
    }

    #[test]
    fn info_exclude_and_pre_commit_hook_guard_large_and_binary_blobs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dev_a = tmp.path().join("a");
        let dev_b = tmp.path().join("b");
        fs::create_dir_all(&dev_a)?;
        fs::create_dir_all(&dev_b)?;

        // Device A commits an initial note and runs capture_repo.
        git_commit_file(&dev_a, "notes.md", "# Notes\n", "Initial note");
        let bundle_a = capture_repo(&dev_a, "alarm")?.expect("bundle created");

        // Binary/archive extensions stay out of `git status` automatically via .git/info/exclude.
        fs::write(dev_a.join("photo.PNG"), b"\x89PNG\r\n\x1a\n")?;
        fs::write(dev_a.join("model.gguf"), b"GGUF")?;
        let st_a = git_cmd(&dev_a).args(["status", "--porcelain"]).output()?;
        assert_eq!(String::from_utf8_lossy(&st_a.stdout).trim(), "");

        // Device B auto-initializes .git from Device A's bundle via apply_repo.
        fs::write(dev_b.join("notes.md"), "# Notes\n")?;
        fs::create_dir_all(dev_b.join(BUNDLES_DIR))?;
        fs::copy(&bundle_a, dev_b.join(BUNDLES_DIR).join("alarm.bundle"))?;
        assert!(apply_repo(&dev_b, "thinkpad")?);

        // Both devices reject >256 KB staged blobs via the installed pre-commit hook.
        for repo in [&dev_a, &dev_b] {
            let big = "a\n".repeat(140_000); // 280 KB > 262144 bytes
            fs::write(repo.join("huge.md"), &big)?;
            assert!(git_cmd(repo).args(["add", "huge.md"]).output()?.status.success());
            let blocked = git_cmd(repo)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@localhost")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@localhost")
                .args(["commit", "-m", "Should reject >256 KB"])
                .output()?;
            assert!(
                !blocked.status.success(),
                "expected >256 KB commit to be rejected in {}",
                repo.display()
            );
            let err = String::from_utf8_lossy(&blocked.stderr);
            assert!(err.contains("262144") && err.contains("GIT_ALLOW_LARGE=1"), "{err}");

            // Force-staged binary blob is rejected too.
            assert!(
                git_cmd(repo)
                    .args(["reset", "-q", "HEAD", "--", "huge.md"])
                    .output()?
                    .status
                    .success()
            );
            fs::remove_file(repo.join("huge.md"))?;
            fs::write(repo.join("raw.dat"), b"\x00\x01\x02binary")?;
            assert!(git_cmd(repo).args(["add", "-f", "raw.dat"]).output()?.status.success());
            let blocked_bin = git_cmd(repo)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@localhost")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@localhost")
                .args(["commit", "-m", "Should reject binary"])
                .output()?;
            assert!(!blocked_bin.status.success());
            assert!(String::from_utf8_lossy(&blocked_bin.stderr).contains("binary"));

            // GIT_ALLOW_LARGE=1 overrides cleanly when explicitly requested.
            let allowed = git_cmd(repo)
                .env("GIT_ALLOW_LARGE", "1")
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@localhost")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@localhost")
                .args(["commit", "-m", "Explicit override"])
                .output()?;
            assert!(allowed.status.success(), "{}", String::from_utf8_lossy(&allowed.stderr));
        }

        // An existing user pre-commit hook is never overwritten.
        let custom_hook = dev_a.join(".git/hooks/pre-commit");
        fs::write(&custom_hook, "#!/bin/sh\n# user custom hook\nexit 0\n")?;
        ensure_pre_commit_hook(&dev_a.join(".git"));
        assert!(fs::read_to_string(&custom_hook)?.contains("user custom hook"));

        // Local GC hygiene keys are configured automatically.
        let gc_auto = git_cmd(&dev_a)
            .args(["config", "--local", "--get", "gc.auto"])
            .output()?;
        assert_eq!(String::from_utf8_lossy(&gc_auto.stdout).trim(), "256");

        // Even if a user bypasses pre-commit with `--no-verify`, capture_repo refuses to export a > 1 MiB blob.
        let over_1mib = "x\n".repeat(600_000); // ~1.2 MiB > 1_048_576 bytes
        fs::write(dev_b.join("bypassed.txt"), &over_1mib)?;
        assert!(git_cmd(&dev_b).args(["add", "bypassed.txt"]).output()?.status.success());
        let bypassed = git_cmd(&dev_b)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@localhost")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@localhost")
            .args(["commit", "--no-verify", "-m", "Bypassed pre-commit"])
            .output()?;
        assert!(bypassed.status.success());
        let refused = capture_repo(&dev_b, "thinkpad").expect_err("capture_repo must refuse > 1 MiB blob");
        assert!(refused.to_string().contains("blob > 1 MiB"), "{refused:#}");
        Ok(())
    }
}
