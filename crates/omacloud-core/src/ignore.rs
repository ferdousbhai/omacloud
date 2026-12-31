//! Which paths don't sync, in gitignore syntax.
//!
//! Rules come from built-in defaults, the user's own list, and a
//! `.omacloudignore` file at the folder root. Syncing one whole folder, that
//! file syncs like any other, so every device follows the same rules;
//! syncing folders of home, it's `~/.omacloudignore`, kept per computer. An ignored path is neither pushed
//! nor pulled; copies already in history stay there.

use std::path::Path;

use anyhow::Result;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

/// Prefix of the temp files a pull writes before renaming into place.
pub const TEMP_PREFIX: &str = ".~omacloud-";

/// Rules file at the root of a synced folder.
pub(crate) const FOLDER_FILE: &str = ".omacloudignore";

/// Always ignored: our temp files, editor swap files, desktop junk, and, as
/// in iCloud, anything named `*.nosync`: a file or folder that stays on this
/// computer.
const DEFAULTS: &[&str] = &[
    "*.nosync",
    // Live git internals stay per-computer; commit history replicates via `.git-bundles/<device>.bundle`.
    ".git",
    // iCloud for Omarchy's Notes sync engine keeps per-computer state in the vault.
    ".icloud-notes/",
    ".~omacloud-*",
    "*.swp",
    "*.swx",
    ".#*",
    ".DS_Store",
    "Thumbs.db",
    // Re-creatable local inference weights must not multiply across devices.
    "embeddinggemma-*.gguf*",
    "mmproj-embeddinggemma-*.gguf*",
    ".Trash-*/",
];

#[derive(Debug, Clone)]
pub struct Ignores {
    rules: Gitignore,
}

impl Ignores {
    /// Defaults, then `extra` (one rule per entry, gitignore syntax), then the
    /// folder's `.omacloudignore` if present. Later rules win, so `!pattern`
    /// can re-include.
    ///
    /// # Errors
    ///
    /// If a rule doesn't parse or the folder file can't be read.
    pub fn load(folder: &Path, extra: &[String]) -> Result<Self> {
        let mut b = GitignoreBuilder::new(folder);
        for rule in DEFAULTS.iter().copied().chain(extra.iter().map(String::as_str)) {
            _ = b.add_line(None, rule)?;
        }
        let file = folder.join(FOLDER_FILE);
        if file.is_file()
            && let Some(err) = b.add(&file)
        {
            return Err(err.into());
        }
        Ok(Self { rules: b.build()? })
    }

    /// Only the built-in defaults.
    #[must_use]
    pub fn defaults() -> Self {
        let mut b = GitignoreBuilder::new("");
        for rule in DEFAULTS {
            _ = b.add_line(None, rule);
        }
        Self {
            rules: b.build().unwrap_or_else(|_| Gitignore::empty()),
        }
    }

    /// Whether `rel` (relative to the folder) or any of its parent
    /// directories is ignored. `is_dir` matters for rules ending in `/`.
    #[must_use]
    pub fn is_ignored(&self, rel: &Path, is_dir: bool) -> bool {
        if rel.has_root()
            || rel
                .components()
                .any(|c| c.as_os_str().to_string_lossy().starts_with(TEMP_PREFIX))
        {
            return true;
        }
        self.rules.matched_path_or_any_parents(rel, is_dir).is_ignore()
    }

    /// Like [`Self::is_ignored`], when every ancestor directory of `rel` has
    /// already been verified not to be ignored (during a top-down tree walk).
    #[must_use]
    pub(crate) fn is_entry_ignored(&self, rel: &Path, file_name: &std::ffi::OsStr, is_dir: bool) -> bool {
        if file_name.to_string_lossy().starts_with(TEMP_PREFIX) {
            return true;
        }
        self.rules.matched(rel, is_dir).is_ignore()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_user_rules_and_folder_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join(FOLDER_FILE), "build/\n*.log\n!keep.log\n")?;
        let ig = Ignores::load(dir.path(), &["node_modules/".into()])?;
        let yes = |p: &str, d| assert!(ig.is_ignored(Path::new(p), d), "{p} should be ignored");
        let no = |p: &str, d| assert!(!ig.is_ignored(Path::new(p), d), "{p} should sync");
        yes(".~omacloud-notes.md", false);
        yes("Models/embeddinggemma-2-300M-Q8_0.gguf", false);
        yes("Models/mmproj-embeddinggemma-2-300M-f16.gguf.part", false);
        no("notes/embeddinggemma-review.md", false);
        yes("docs/.notes.md.swp", false);
        yes("web/node_modules/react/index.js", false);
        yes("build", true);
        yes("build/out.o", false);
        yes("server/debug.log", false);
        no("server/keep.log", false);
        no("notes.md", false);
        no(FOLDER_FILE, false);
        // as in iCloud: a name ending in .nosync stays on this computer
        yes("photos/raw.nosync", true);
        yes("photos/raw.nosync/img.cr3", false);
        yes("cache.db.nosync", false);
        yes(".nosync", false);
        yes("Documents/Notes/.nosync", false);
        no("nosync.md", false);
        // live .git internals stay local while .git-bundles/*.bundle syncs
        yes(".git", true);
        yes("Work/.git", true);
        yes("Work/.git/index", false);
        no("Work/.git-bundles/alarm.bundle", false);
        no("Work/.gitignore", false);
        // iCloud Notes' local engine state stays on this computer when the vault syncs
        yes("Documents/Notes/.icloud-notes", true);
        yes("Documents/Notes/.icloud-notes/state.json", false);
        yes("Documents/Notes/.icloud-notes/background.json", false);
        no("Documents/Notes/Groceries.md", false);
        no("Documents/Notes/attachments/pic.png", false);
        // absolute paths from untrusted input are ignored rather than panicking
        yes("/etc/passwd", false);
        Ok(())
    }
}
