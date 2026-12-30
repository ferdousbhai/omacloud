//! The secrets bundle: ssh and gpg keys, tokens. Never synced as files.
//!
//! `omacloud secrets save` packs the listed files into one bundle sealed to
//! the account root, and it travels in the folder's history like a package
//! list (one per device, under [`crate::SECRETS`]). Any device can seal to the
//! root, but only the recovery code opens a bundle: a device holding the
//! repository key, even one removed later, can't read another machine's
//! keys, and a restore always takes the person's own code and consent.

use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::SigningKey;

use crate::{
    devices::{open_with, seal_to},
    head::{write_atomic, write_private},
};

/// What a bundle holds unless `~/.config/omacloud/secrets` lists otherwise.
pub const DEFAULT_PATHS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".netrc",
    ".git-credentials",
    ".config/git/credentials",
    // npm registry tokens; kept out of settings for that reason
    ".npmrc",
    ".config/gh/hosts.yml",
    ".config/icloud-md",
];

/// Files in `.gnupg` that belong to the running agent, not to the keys.
fn skip_name(name: &str) -> bool {
    name == "random_seed" || name.starts_with(".#lk")
}

/// A bundle stays small: keys and tokens, not data.
const MAX_BYTES: u64 = 16 << 20;

const MAGIC: &[u8] = b"omacloud-secrets-v1\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative to home.
    pub path: PathBuf,
    /// Permission bits.
    pub mode: u32,
    pub data: Vec<u8>,
}

/// The paths to bundle: one per line (relative to home, `#` comments) from
/// `list`, or [`DEFAULT_PATHS`] when there is no list.
///
/// # Errors
///
/// If a listed path isn't plainly relative.
pub fn paths(list: Option<&str>) -> Result<Vec<PathBuf>> {
    let Some(list) = list else {
        return Ok(DEFAULT_PATHS.iter().map(PathBuf::from).collect());
    };
    list.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let p = PathBuf::from(l);
            ensure!(plain(&p), "`{l}` must be a plain path relative to home");
            Ok(p)
        })
        .collect()
}

fn plain(p: &Path) -> bool {
    p.components().next().is_some() && p.components().all(|c| matches!(c, Component::Normal(_)))
}

/// Walk regular files at or under `paths`, relative to `home`, collecting
/// `(path, mode)` without reading file contents. Symlinks, sockets and missing
/// paths are skipped.
fn walk(home: &Path, paths: &[PathBuf]) -> Result<Vec<(PathBuf, u32)>> {
    fn go(home: &Path, rel: &Path, out: &mut Vec<(PathBuf, u32)>, total: &mut u64) -> Result<()> {
        let full = home.join(rel);
        let meta = match fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("inspecting {}", full.display())),
        };
        if meta.is_dir() {
            let mut names: Vec<_> = fs::read_dir(&full)?
                .map(|e| e.map(|e| e.file_name()))
                .collect::<std::io::Result<_>>()?;
            names.sort();
            for name in names {
                go(home, &rel.join(name), out, total)?;
            }
        } else if meta.is_file() {
            let name = rel.file_name().unwrap_or_default().to_string_lossy();
            if skip_name(&name) {
                return Ok(());
            }
            *total += meta.len();
            ensure!(
                *total <= MAX_BYTES,
                "the secrets add up to more than 16 MB; list fewer paths in ~/.config/omacloud/secrets"
            );
            out.push((rel.to_path_buf(), meta.permissions().mode() & 0o7777));
        }
        Ok(())
    }
    let (mut out, mut total) = (Vec::new(), 0);
    for p in paths {
        go(home, p, &mut out, &mut total)?;
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    Ok(out)
}

/// Relative paths of regular files at or under `paths` that [`collect`] would
/// bundle, without reading file contents. Symlinks, sockets and missing paths
/// are skipped.
///
/// # Errors
///
/// If a path can't be inspected, or the files add up to more than 16 MB.
pub fn list(home: &Path, paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    Ok(walk(home, paths)?.into_iter().map(|(path, _)| path).collect())
}

/// Regular files at or under `paths`, relative to `home`. Symlinks, sockets
/// and missing paths are skipped.
///
/// # Errors
///
/// If a file can't be read, or the files add up to more than 16 MB.
pub fn collect(home: &Path, paths: &[PathBuf]) -> Result<Vec<Entry>> {
    walk(home, paths)?
        .into_iter()
        .map(|(path, mode)| {
            let full = home.join(&path);
            let data = fs::read(&full).with_context(|| format!("reading {}", full.display()))?;
            Ok(Entry { path, mode, data })
        })
        .collect()
}

fn encode(entries: &[Entry]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    for e in entries {
        let path = e.path.to_string_lossy();
        out.extend((path.len() as u32).to_le_bytes());
        out.extend(path.as_bytes());
        out.extend(e.mode.to_le_bytes());
        out.extend((e.data.len() as u64).to_le_bytes());
        out.extend(&e.data);
    }
    out
}

fn decode(bytes: &[u8]) -> Result<Vec<Entry>> {
    fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
        ensure!(b.len() >= n, "the secrets bundle is cut short");
        let (head, rest) = b.split_at(n);
        *b = rest;
        Ok(head)
    }
    let mut b = bytes.strip_prefix(MAGIC).context("not an omacloud secrets bundle")?;
    let mut out = Vec::new();
    while !b.is_empty() {
        let n = u32::from_le_bytes(take(&mut b, 4)?.try_into()?) as usize;
        let path = PathBuf::from(std::str::from_utf8(take(&mut b, n)?)?);
        ensure!(plain(&path), "the bundle holds a path outside home");
        let mode = u32::from_le_bytes(take(&mut b, 4)?.try_into()?) & 0o7777;
        let len = usize::try_from(u64::from_le_bytes(take(&mut b, 8)?.try_into()?))?;
        let data = take(&mut b, len)?.to_vec();
        out.push(Entry { path, mode, data });
    }
    Ok(out)
}

/// Seal `entries` to the account root (hex public key).
///
/// # Errors
///
/// If `root` isn't a valid public key.
pub fn seal(root: &str, entries: &[Entry]) -> Result<Vec<u8>> {
    seal_to(root, &encode(entries))
}

/// Open a bundle with the root key (from the recovery code).
///
/// # Errors
///
/// If the bundle wasn't sealed to this root, or was tampered with.
pub fn open(root_key: &SigningKey, sealed: &[u8]) -> Result<Vec<Entry>> {
    let plain =
        open_with(root_key, sealed).ok_or_else(|| anyhow::anyhow!("that recovery code doesn't open this bundle"))?;
    decode(&plain)
}

/// What restoring changes: files that are new or differ here.
#[must_use]
pub fn changes<'a>(home: &Path, entries: &'a [Entry]) -> Vec<&'a Entry> {
    entries
        .iter()
        .filter(|e| fs::read(home.join(&e.path)).map_or(true, |d| d != e.data))
        .collect()
}

/// Write `entries` under `home`. A file that exists and differs is first
/// copied to `backups` (same relative path); new directories are private.
/// Returns the paths written.
///
/// # Errors
///
/// If a file can't be backed up or written; a symlink in the way is
/// refused rather than followed.
pub fn restore(home: &Path, entries: &[Entry], backups: &Path) -> Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    for e in changes(home, entries) {
        let dest = home.join(&e.path);
        let mut dir = home.to_path_buf();
        for c in e.path.parent().into_iter().flat_map(Path::components) {
            dir.push(c);
            match fs::symlink_metadata(&dir) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => bail!("{} is in the way", dir.display()),
                Err(_) => fs::DirBuilder::new().mode(0o700).create(&dir)?,
            }
        }
        match fs::symlink_metadata(&dest) {
            Ok(m) if m.file_type().is_symlink() => {
                bail!("{} is a symlink; not writing through it", dest.display())
            }
            Ok(_) => {
                let backup = backups.join(&e.path);
                let backup_dir = backup.parent().unwrap_or(backups);
                fs::DirBuilder::new().recursive(true).mode(0o700).create(backup_dir)?;
                fs::set_permissions(backups, fs::Permissions::from_mode(0o700))?;
                write_private(&backup, &fs::read(&dest)?)?;
            }
            Err(_) => {}
        }
        write_atomic(&dest, &e.data, Some(e.mode & 0o7777), false)?;
        written.push(e.path.clone());
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::{public_hex, root_key};

    #[test]
    fn round_trip_only_through_the_root() -> Result<()> {
        let home = tempfile::tempdir()?;
        let h = home.path();
        fs::create_dir_all(h.join(".ssh"))?;
        fs::create_dir_all(h.join(".gnupg"))?;
        fs::write(h.join(".ssh/id_ed25519"), "private\n")?;
        fs::set_permissions(h.join(".ssh/id_ed25519"), fs::Permissions::from_mode(0o600))?;
        fs::write(h.join(".ssh/config"), "Host x\n")?;
        fs::write(h.join(".gnupg/random_seed"), "noise")?;
        fs::write(h.join(".gnupg/.#lk0xdeadbeef.host.1234"), "lock")?;
        std::os::unix::fs::symlink("config", h.join(".ssh/link"))?;
        let entries = collect(h, &paths(None)?)?;
        let names: Vec<_> = entries.iter().map(|e| e.path.clone()).collect();
        assert_eq!(names, [".ssh/config", ".ssh/id_ed25519"].map(PathBuf::from));

        let code = crate::devices::new_recovery_code();
        let root = root_key(&code)?;
        let sealed = seal(&public_hex(&root), &entries)?;
        let other = SigningKey::generate(&mut rand::rng());
        assert!(open(&other, &sealed).is_err());
        assert_eq!(open(&root, &sealed)?, entries);

        // on a machine with an older config, the old one is backed up
        let fresh = tempfile::tempdir()?;
        let f = fresh.path();
        fs::create_dir_all(f.join(".ssh"))?;
        fs::write(f.join(".ssh/config"), "old\n")?;
        let backups = f.join("backups");
        let opened = open(&root, &sealed)?;
        assert_eq!(changes(f, &opened).len(), 2);
        assert_eq!(restore(f, &opened, &backups)?.len(), 2);
        assert_eq!(fs::read_to_string(f.join(".ssh/id_ed25519"))?, "private\n");
        let mode = fs::metadata(f.join(".ssh/id_ed25519"))?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(fs::read_to_string(backups.join(".ssh/config"))?, "old\n");
        assert!(changes(f, &opened).is_empty());
        Ok(())
    }

    #[test]
    fn refuses_paths_outside_home_and_symlinks_in_the_way() -> Result<()> {
        assert!(paths(Some("../etc/passwd")).is_err());
        assert!(paths(Some("/etc/passwd")).is_err());
        assert_eq!(paths(Some("# mine\n.ssh\n"))?, [PathBuf::from(".ssh")]);
        let bad = encode(&[Entry {
            path: "../x".into(),
            mode: 0o600,
            data: vec![],
        }]);
        assert!(decode(&bad).is_err());
        assert!(decode(&MAGIC[..5]).is_err());

        let home = tempfile::tempdir()?;
        let h = home.path();
        let outside = tempfile::tempdir()?;
        std::os::unix::fs::symlink(outside.path(), h.join(".ssh"))?;
        let entry = Entry {
            path: ".ssh/id".into(),
            mode: 0o600,
            data: b"k".to_vec(),
        };
        assert!(restore(h, &[entry], &h.join("b")).is_err());
        assert!(fs::read_dir(outside.path())?.next().is_none());
        Ok(())
    }

    #[test]
    fn list_matches_collect_without_reading_file_bytes() -> Result<()> {
        let home = tempfile::tempdir()?;
        let h = home.path();
        fs::create_dir_all(h.join(".ssh"))?;
        let key = h.join(".ssh/id_ed25519");
        fs::write(&key, "super secret")?;
        fs::write(h.join(".ssh/config"), "Host a\n")?;
        let spec = paths(None)?;
        let listed = list(h, &spec)?;
        let collected: Vec<PathBuf> = collect(h, &spec)?.into_iter().map(|e| e.path).collect();
        assert_eq!(listed, collected);

        // Unreadable file (0o000): `list` succeeds via metadata alone, while `collect` fails for non-root.
        fs::set_permissions(&key, fs::Permissions::from_mode(0o000))?;
        let listed_unreadable = list(h, &spec);
        let collected_unreadable = collect(h, &spec);
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
        assert_eq!(listed_unreadable?, listed);
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert!(collected_unreadable.is_err());
        }
        Ok(())
    }

    #[test]
    fn restore_backups_use_private_dir_and_file_permissions() -> Result<()> {
        let home = tempfile::tempdir()?;
        let h = home.path();
        fs::create_dir_all(h.join(".ssh"))?;
        fs::write(h.join(".ssh/id_ed25519"), "old-private-key\n")?;
        // Even if the existing file or pre-existing backups dir had loose modes,
        // restored backups must be strictly owner-only (0700 dirs, 0600 files).
        fs::set_permissions(h.join(".ssh/id_ed25519"), fs::Permissions::from_mode(0o644))?;
        let backups = h.join("backups");
        fs::create_dir(&backups)?;
        fs::set_permissions(&backups, fs::Permissions::from_mode(0o755))?;

        let entry = Entry {
            path: ".ssh/id_ed25519".into(),
            mode: 0o600,
            data: b"new-private-key\n".to_vec(),
        };
        assert_eq!(restore(h, &[entry], &backups)?, [PathBuf::from(".ssh/id_ed25519")]);
        let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(backups.clone()), 0o700);
        assert_eq!(mode(backups.join(".ssh")), 0o700);
        assert_eq!(mode(backups.join(".ssh/id_ed25519")), 0o600);
        assert_eq!(
            fs::read_to_string(backups.join(".ssh/id_ed25519"))?,
            "old-private-key\n"
        );

        // Fresh (non-existent) nested backups root is also created 0700 all the way down.
        let fresh_backups = h.join("nested/fresh-backups");
        let entry2 = Entry {
            path: ".ssh/id_ed25519".into(),
            mode: 0o600,
            data: b"newest-private-key\n".to_vec(),
        };
        assert_eq!(
            restore(h, &[entry2], &fresh_backups)?,
            [PathBuf::from(".ssh/id_ed25519")]
        );
        assert_eq!(mode(fresh_backups.clone()), 0o700);
        assert_eq!(mode(fresh_backups.join(".ssh")), 0o700);
        assert_eq!(mode(fresh_backups.join(".ssh/id_ed25519")), 0o600);
        Ok(())
    }
}
