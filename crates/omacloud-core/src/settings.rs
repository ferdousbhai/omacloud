//! Which settings sync, following Omarchy's dots manifest.
//!
//! The manifest (omacom/omarchy PR #12037, `default/dots/manifest`) lists
//! home relative files as `shared` (travel between machines) or `local`
//! (machine specific, never synced). omacloud syncs the shared tier
//! continuously. Settings live in the folder's history under
//! [`PREFIX`], so versions, key rotation and plain restic restores cover
//! them too.
//!
//! Omacloud's own `machine` tier is a third kind: a file about one computer
//! (its monitors, what it starts) that is kept, with its versions, under
//! that computer's key ([`MACHINES`]) and never written on another. A
//! person can make any shared file their computer's own too (see
//! [`Manifest::keeping`]), and an `own` line is a shared file that starts
//! that way on every computer, until one shares it ([`Manifest::sharing`]).
//! People see this tier as "backed up only".
//!
//! As dots does, settings sync stands down ("dormant") when manifest paths
//! are symlinks or another dotfile manager is in use: those users already
//! have their own sync, and writing through their links would fight it.

use std::collections::{BTreeSet, HashMap};
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context as _, Result};

/// Where settings live in the synced tree.
pub const PREFIX: &str = ".omacloud/settings";

/// Where each computer's own settings live in the synced tree:
/// `<MACHINES>/<device key>/<path under home>` (a key, since names repeat).
pub const MACHINES: &str = ".omacloud/machines";

/// The manifest from Omarchy's dots (PR #12037), used until Omarchy ships
/// its own at `$OMARCHY_PATH/default/dots/manifest`, then Omacloud's
/// additions after [`ADDITIONS`].
const BUNDLED: &str = include_str!("dots-manifest");

/// The line in [`BUNDLED`] that begins Omacloud's additions, which apply
/// over Omarchy's own manifest too.
const ADDITIONS: &str = "# Omacloud's additions";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Shared,
    Local,
    /// One computer's own: kept under its name, never applied elsewhere.
    Machine,
}

/// One parsed manifest entry: components split once so scans and matches
/// needn't re-split or allocate per call.
#[derive(Debug, Clone)]
struct Pattern {
    tier: Tier,
    parts: Vec<String>,
    /// Pattern ended with `/**`; `parts` holds the prefix before `**`.
    deep: bool,
}

impl Pattern {
    fn new(tier: Tier, path: &str) -> Self {
        let (base, deep) = match path.strip_suffix("/**") {
            Some(prefix) => (prefix, true),
            None => (path, false),
        };
        let parts = base.split('/').map(str::to_string).collect();
        Self { tier, parts, deep }
    }
}

/// Parsed manifest: `tier path` per line, `#` comments. A `*` matches
/// within one path component, never across `/`; a last component `**`
/// matches every file below, as [`DEEP`] allows.
#[derive(Debug, Clone)]
pub struct Manifest {
    entries: Vec<Pattern>,
    /// Indices into `entries` bucketed by literal first component (for non-`.config`),
    /// by literal second component under `.config`, and any wildcard fallbacks.
    by_first: HashMap<String, Vec<usize>>,
    by_config: HashMap<String, Vec<usize>>,
    any_first: Vec<usize>,
    any_config: Vec<usize>,
    /// How many entries are Omarchy's own: the rest are Omacloud's
    /// additions (after [`ADDITIONS`]).
    omarchy: usize,
    /// Groups this computer leaves out (see [`group_of`]).
    skip: BTreeSet<String>,
    /// Files this computer keeps as its own, though the manifest shares them.
    keep: BTreeSet<PathBuf>,
    /// Files this computer leaves out: neither shared nor kept as its own.
    off: BTreeSet<PathBuf>,
    /// Files each computer keeps as its own unless it chooses to share them
    /// (`own` lines): shared entries otherwise.
    own: BTreeSet<PathBuf>,
    /// The `own` files this computer shares.
    share: BTreeSet<PathBuf>,
}

impl Manifest {
    /// # Errors
    ///
    /// On a line that isn't `shared`, `own`, `local` or `machine` and a path, or
    /// a path that isn't plainly relative.
    pub fn parse(text: &str) -> Result<Self> {
        let mut entries = Vec::new();
        let mut omarchy = None;
        let mut own = BTreeSet::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.starts_with(ADDITIONS) && omarchy.is_none() {
                omarchy = Some(entries.len());
            }
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (tier, path) = line
                .split_once(char::is_whitespace)
                .ok_or_else(|| anyhow::anyhow!("manifest line {}: expected `tier path`", n + 1))?;
            let tier = match tier {
                "shared" | "own" => Tier::Shared,
                "local" => Tier::Local,
                "machine" => Tier::Machine,
                other => anyhow::bail!("manifest line {}: unknown tier `{other}`", n + 1),
            };
            let by_default = tier == Tier::Shared && line.starts_with("own");
            let path = path.trim();
            anyhow::ensure!(
                !path.contains("**") || (path.ends_with("/**") && path.matches("**").count() == 1),
                "manifest line {}: `**` can only end a path",
                n + 1
            );
            anyhow::ensure!(
                Path::new(path).components().all(|c| matches!(c, Component::Normal(_))),
                "manifest line {}: `{path}` must be a plain relative path",
                n + 1
            );
            if by_default {
                anyhow::ensure!(
                    !path.contains('*'),
                    "manifest line {}: an `own` line names one file",
                    n + 1
                );
                _ = own.insert(PathBuf::from(path));
            }
            entries.push(Pattern::new(tier, path));
        }
        let omarchy = omarchy.unwrap_or(entries.len());
        let mut by_first: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_config: HashMap<String, Vec<usize>> = HashMap::new();
        let mut any_first = Vec::new();
        let mut any_config = Vec::new();
        for (idx, pat) in entries.iter().enumerate() {
            match pat.parts.first().map(String::as_str) {
                None => any_first.push(idx),
                Some(first) if first.contains('*') => any_first.push(idx),
                Some(".config") => match pat.parts.get(1).map(String::as_str) {
                    Some(second) if !second.contains('*') => by_config.entry(second.to_string()).or_default().push(idx),
                    _ => any_config.push(idx),
                },
                Some(first) => by_first.entry(first.to_string()).or_default().push(idx),
            }
        }
        Ok(Self {
            entries,
            by_first,
            by_config,
            any_first,
            any_config,
            omarchy,
            skip: BTreeSet::new(),
            keep: BTreeSet::new(),
            off: BTreeSet::new(),
            own,
            share: BTreeSet::new(),
        })
    }

    /// The manifest from dots (PR #12037) that omacloud ships.
    ///
    /// # Panics
    ///
    /// Never: the bundled manifest is tested to parse.
    #[must_use]
    pub fn bundled() -> Self {
        Self::parse(BUNDLED).expect("bundled manifest parses")
    }

    /// Omarchy's manifest if it ships one, otherwise the bundled copy.
    ///
    /// # Errors
    ///
    /// If Omarchy's manifest exists but can't be read or doesn't parse.
    pub fn load() -> Result<Self> {
        let omarchy = std::env::var_os("OMARCHY_PATH")
            .map_or_else(|| PathBuf::from("/usr/share/omarchy"), PathBuf::from)
            .join("default/dots/manifest");
        match fs::read_to_string(&omarchy) {
            Ok(text) => Self::parse(&format!("{text}\n{}", additions())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::parse(BUNDLED),
            Err(e) => Err(e).with_context(|| format!("reading {}", omarchy.display())),
        }
    }

    /// The same manifest, with these groups of settings left out here.
    #[must_use]
    pub fn skipping(mut self, groups: &BTreeSet<String>) -> Self {
        self.skip.clone_from(groups);
        self
    }

    /// The groups of settings left out here.
    #[must_use]
    pub fn skipped(&self) -> &BTreeSet<String> {
        &self.skip
    }

    /// The same manifest, with these shared files kept as this computer's
    /// own (paths relative to home).
    #[must_use]
    pub fn keeping(mut self, files: &BTreeSet<PathBuf>) -> Self {
        self.keep.clone_from(files);
        self
    }

    /// The same manifest, with these files left out here (relative to home).
    #[must_use]
    pub fn leaving_out(mut self, files: &BTreeSet<PathBuf>) -> Self {
        self.off.clone_from(files);
        self
    }

    /// The same manifest, with these of the files a computer keeps as its
    /// own unless it says otherwise shared from this one.
    #[must_use]
    pub fn sharing(mut self, files: &BTreeSet<PathBuf>) -> Self {
        self.share.clone_from(files);
        self
    }

    /// The files this computer doesn't share though the manifest could:
    /// backed up only (chosen so, or left that way), or off.
    pub fn chosen(&self) -> impl Iterator<Item = &PathBuf> {
        self.keep
            .iter()
            .chain(&self.off)
            .chain(self.own.difference(&self.share))
    }

    /// Whether `rel` is a file each computer keeps as its own until it
    /// chooses to share it.
    #[must_use]
    pub fn own_by_default(&self, rel: &Path) -> bool {
        self.own.contains(rel)
    }

    /// Whether this computer chose to keep `rel` as its own (without
    /// re-checking whether the manifest shares it).
    fn is_kept_choice(&self, rel: &Path) -> bool {
        self.keep.contains(rel) || (self.own.contains(rel) && !self.share.contains(rel))
    }

    /// Whether this computer keeps `rel`, which could be shared, as its own.
    fn kept(&self, rel: &Path) -> bool {
        self.is_kept_choice(rel) && self.can_keep(rel)
    }

    /// Call `f` for each entry index that could possibly match `rel` (already
    /// verified normal), short-circuiting if `f` returns `true`.
    fn for_candidates(&self, rel: &Path, mut f: impl FnMut(usize) -> bool) -> bool {
        let mut comps = rel.components();
        let Some(Component::Normal(first_os)) = comps.next() else {
            return false;
        };
        let first = first_os.to_string_lossy();
        if first == ".config" {
            if let Some(Component::Normal(second_os)) = comps.next() {
                let second = second_os.to_string_lossy();
                if let Some(list) = self.by_config.get(&*second) {
                    for &idx in list {
                        if f(idx) {
                            return true;
                        }
                    }
                }
            }
            for &idx in &self.any_config {
                if f(idx) {
                    return true;
                }
            }
        } else if let Some(list) = self.by_first.get(&*first) {
            for &idx in list {
                if f(idx) {
                    return true;
                }
            }
        }
        for &idx in &self.any_first {
            if f(idx) {
                return true;
            }
        }
        false
    }

    /// Whether `rel` is a settings file the manifest names, shared or a
    /// computer's own, so one a computer can choose about.
    #[must_use]
    pub fn lists(&self, rel: &Path) -> bool {
        if secret_name(rel) || !is_normal_rel(rel) {
            return false;
        }
        let mut shared = false;
        let mut local = false;
        let machine = self.for_candidates(rel, |idx| {
            let pat = &self.entries[idx];
            if !matches_normal(pat, rel) {
                return false;
            }
            match pat.tier {
                Tier::Machine => true,
                Tier::Local => {
                    local = true;
                    false
                }
                Tier::Shared => {
                    shared = true;
                    false
                }
            }
        });
        machine || (shared && !local)
    }

    fn matching(&self, tier: Tier, rel: &Path) -> bool {
        if !is_normal_rel(rel) {
            return false;
        }
        self.for_candidates(rel, |idx| {
            let pat = &self.entries[idx];
            pat.tier == tier && matches_normal(pat, rel)
        })
    }

    /// Whether `rel` is one computer's own: a `machine` entry, or a shared
    /// file this computer keeps. Sign-ins and tokens never are.
    #[must_use]
    pub fn is_machine(&self, rel: &Path) -> bool {
        if self.off.contains(rel) || secret_name(rel) || self.skip.contains(group_of(rel)) {
            return false;
        }
        self.matching(Tier::Machine, rel) || self.kept(rel)
    }

    /// Whether `rel` could be kept as this computer's own: a file the
    /// manifest shares, read as it is (not one an app's group merges).
    #[must_use]
    pub fn can_keep(&self, rel: &Path) -> bool {
        if secret_name(rel) || !is_normal_rel(rel) {
            return false;
        }
        let mut shared = false;
        let blocked = self.for_candidates(rel, |idx| {
            let pat = &self.entries[idx];
            if !matches_normal(pat, rel) {
                return false;
            }
            match pat.tier {
                Tier::Local | Tier::Machine => true,
                Tier::Shared => {
                    shared = true;
                    false
                }
            }
        });
        shared && !blocked
    }

    /// This computer's own settings files present under `home`, relative to
    /// it: regular files, never one reached through a link.
    #[must_use]
    pub fn machine_files(&self, home: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for pat in &self.entries {
            if pat.tier == Tier::Machine {
                expand(home, Path::new(""), &pat.parts, pat.deep, &mut out);
            }
        }
        out.extend(self.keep.iter().chain(&self.own).cloned());
        out.retain(|p| {
            self.is_machine(p) && !via_link(home, p) && fs::symlink_metadata(home.join(p)).is_ok_and(|m| m.is_file())
        });
        out.sort();
        out.dedup();
        out
    }

    /// Whether `rel` (relative to home) is in the shared tier. A path listed
    /// as local is never shared, whatever else matches.
    /// Sign-ins and tokens never are, whatever matches (see [`secret_name`]).
    #[must_use]
    pub fn is_shared(&self, rel: &Path) -> bool {
        !self.off.contains(rel) && !self.is_kept_choice(rel) && !self.skip.contains(group_of(rel)) && self.can_keep(rel)
    }

    /// Whether `rel` is shared only by Omacloud's additions.
    fn addition(&self, rel: &Path) -> bool {
        !is_normal_rel(rel)
            || !self.for_candidates(rel, |idx| {
                idx < self.omarchy && self.entries[idx].tier == Tier::Shared && matches_normal(&self.entries[idx], rel)
            })
    }

    /// Links among what Omacloud's additions would share or keep for one
    /// computer (a file, or a directory on the way to one): left as they
    /// are, never read or written through.
    #[must_use]
    pub fn linked(&self, home: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for pat in &self.entries[self.omarchy..] {
            if pat.tier == Tier::Local {
                continue;
            }
            expand_any(home, Path::new(""), &pat.parts, false, false, &mut out);
        }
        out.sort();
        out.dedup();
        out
    }

    /// Whether `rel` is shared only through a `**` entry, and so must pass
    /// [`DEEP`]'s checks.
    fn deep(&self, rel: &Path) -> bool {
        !is_normal_rel(rel)
            || !self.for_candidates(rel, |idx| {
                let pat = &self.entries[idx];
                pat.tier == Tier::Shared && !pat.deep && matches_normal(pat, rel)
            })
    }

    /// Whether a shared file at `full` (`rel` under home) can sync: one
    /// shared through `**` is text of at most [`DEEP`]'s size.
    /// Nor does what another program installed and manages there: that
    /// belongs to the computer the program is on (see [`managed`]).
    /// Of launchers and their icons, only a web app's sync (see [`web_app`]).
    /// Of the files of hooks in an agent's hooks folder, only one whose
    /// every hook travels (see [`crate::agents`]).
    #[must_use]
    pub fn admits(&self, rel: &Path, full: &Path) -> bool {
        if HOOK_FOLDERS
            .iter()
            .any(|folder| rel.parent() == Some(Path::new(folder)))
        {
            return full
                .ancestors()
                .nth(rel.components().count())
                .is_some_and(|home| crate::agents::hook_file_travels(self, home, full));
        }
        self.admits_file(rel, full)
    }

    /// [`Manifest::admits`] for a file a hook runs: by what it is, never by
    /// what it would run in turn.
    pub(crate) fn admits_file(&self, rel: &Path, full: &Path) -> bool {
        self.admits_file_with(rel, full, None, &mut std::collections::HashMap::new())
    }

    fn admits_file_with(
        &self,
        rel: &Path,
        full: &Path,
        icons: Option<&std::collections::HashSet<String>>,
        marked_dirs: &mut std::collections::HashMap<PathBuf, bool>,
    ) -> bool {
        if let Some(ours) = web_app_with(rel, full, icons) {
            return ours;
        }
        !self.deep(rel) || plain_unmanaged_text(rel, full, marked_dirs)
    }

    /// Whether a shared path under `home` passes through a symlink below a
    /// `**` entry's directory, or is one: never synced (writing through a
    /// link would land outside it).
    #[must_use]
    /// The same goes for anything shared only by Omacloud's additions: a
    /// linked `~/.claude` or `CLAUDE.md` is left as it is, instead of
    /// standing settings sync down (see [`Manifest::linked`]).
    pub fn through_link(&self, home: &Path, rel: &Path) -> bool {
        if !self.deep(rel) && !self.addition(rel) {
            return false;
        }
        via_link(home, rel)
    }

    /// Shared files present under `home`, relative to it.
    #[must_use]
    pub fn shared_files(&self, home: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for pat in &self.entries {
            if pat.tier != Tier::Shared {
                continue;
            }
            expand(home, Path::new(""), &pat.parts, pat.deep, &mut out);
        }
        let has_icons = out.iter().any(|p| p.parent() == Some(Path::new(ICONS)));
        let icons = has_icons.then(|| web_app_icons(home));
        let mut marked_dirs = std::collections::HashMap::new();
        out.retain(|p| {
            if !self.is_shared(p) {
                return false;
            }
            let full = home.join(p);
            if HOOK_FOLDERS.iter().any(|folder| p.parent() == Some(Path::new(folder))) {
                return crate::agents::hook_file_travels(self, home, &full);
            }
            self.admits_file_with(p, &full, icons.as_ref(), &mut marked_dirs)
        });
        out.sort();
        out.dedup();
        out
    }

    /// Directories the manifest may match in, and whether to watch each
    /// recursively (for a `**` entry) or only its direct entries. A `*` in
    /// a directory's name stands for each directory there now
    /// (`.config/nvim/lua/*/`).
    #[must_use]
    pub fn watch_dirs(&self, home: &Path) -> Vec<(PathBuf, bool)> {
        let mut dirs: Vec<(PathBuf, bool)> = self
            .keep
            .iter()
            .filter_map(|p| p.parent().map(|d| (home.join(d), false)))
            .collect();
        for pat in &self.entries {
            if pat.tier == Tier::Local {
                continue;
            }
            let dir_parts = if pat.deep {
                pat.parts.as_slice()
            } else {
                &pat.parts[..pat.parts.len().saturating_sub(1)]
            };
            let mut found = Vec::new();
            if dir_parts.iter().any(|p| p.contains('*')) {
                expand_dirs(home, Path::new(""), dir_parts, &mut found);
            } else {
                found.push(home.join(dir_parts.join("/")));
            }
            dirs.extend(found.into_iter().map(|d| (d, pat.deep)));
        }
        dirs.sort();
        dirs.dedup_by(|a, b| {
            a.0 == b.0 && {
                b.1 |= a.1;
                true
            }
        });
        dirs
    }

    /// Why settings sync should stand down, if it should: a manifest path is
    /// a symlink, or another dotfile manager is in use.
    #[must_use]
    pub fn dormant(&self, home: &Path) -> Option<String> {
        // only Omarchy's own entries: Omacloud's additions skip links
        // instead (see `through_link`)
        let mut found = Vec::new();
        for pat in &self.entries[..self.omarchy] {
            expand_any(home, Path::new(""), &pat.parts, pat.deep, true, &mut found);
            if let Some(p) = found.first() {
                return Some(format!("{} is a symlink (a dotfile manager?)", p.display()));
            }
        }
        for marker in [".local/share/chezmoi", ".local/share/yadm", ".config/yadm", ".git"] {
            if fs::symlink_metadata(home.join(marker)).is_ok() {
                return Some(format!("~/{marker} exists: another dotfile manager is in use"));
            }
        }
        None
    }
}

/// Whether `rel` under `home` is a link or passes through one.
#[must_use]
pub fn via_link(home: &Path, rel: &Path) -> bool {
    let mut at = home.to_path_buf();
    rel.components().any(|c| {
        at.push(c);
        fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink())
    })
}

/// Omacloud's additions to the manifest, from [`BUNDLED`].
fn additions() -> &'static str {
    BUNDLED.find(ADDITIONS).map_or("", |i| &BUNDLED[i..])
}

/// Which group a shared setting belongs to, as `omacloud status --scope settings` and the
/// app list them: the shell and its dotfiles, AI agents, or the desktop and
/// apps.
#[must_use]
pub fn group_of(rel: &Path) -> &'static str {
    let mut parts = rel.components().map(|c| c.as_os_str().to_string_lossy());
    match (
        parts.next().as_deref(),
        parts.next().as_deref(),
        parts.next().as_deref(),
    ) {
        (Some(".claude" | ".codex" | ".gemini" | ".cursor" | ".pi" | ".grok" | ".copilot" | ".agents"), _, _)
        | (Some(".config"), Some("opencode"), _) => "agents",
        (Some(".config"), Some("omarchy"), Some("themes")) => "theme",
        (Some(".config"), Some("fish" | "git" | "nvim" | "mise" | "starship.toml" | "tmux" | "herdr"), _) => "shell",
        (Some(".config" | ".local"), _, _) => "apps",
        _ => "shell",
    }
}

/// Custom Omarchy themes may include wallpapers up to this size alongside text config files.
const THEME_IMAGE_LIMIT: u64 = 20 << 20;

fn is_theme_image(rel: &Path) -> bool {
    rel.starts_with(".config/omarchy/themes")
        && rel.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "avif"
            )
        })
}

/// What a `**` entry takes: text files of at most this size, outside
/// directories of installed packages, version control and caches.
pub const DEEP: (u64, &[&str]) = (
    2 << 20,
    &["node_modules", ".git", "__pycache__", "cache", ".cache", "caches"],
);

/// Where launchers and their icons are, under home.
/// Where Grok and Copilot keep hooks: a JSON file a program, side by side.
const HOOK_FOLDERS: [&str; 2] = [".grok/hooks", ".copilot/hooks"];

const LAUNCHERS: &str = ".local/share/applications";
const ICONS: &str = ".local/share/icons/hicolor/256x256/apps";

/// How Omarchy starts the web apps it installs: a launcher that runs one of
/// these is a web app's.
const WEB_APP_COMMANDS: [&str; 2] = ["omarchy-launch-webapp", "omarchy-webapp-handler"];

/// The icon a web app's launcher names, `None` for any other launcher.
fn web_app_icon(launcher: &Path) -> Option<String> {
    let text = fs::read_to_string(launcher).ok()?;
    let field = |name: &str| text.lines().find_map(|l| l.strip_prefix(name)).map(str::trim);
    let runs = field("Exec=")?;
    WEB_APP_COMMANDS
        .iter()
        .any(|c| {
            runs.split_whitespace()
                .next()
                .is_some_and(|program| program.starts_with(c))
        })
        .then(|| field("Icon=").unwrap_or_default().to_string())
}

/// All icon names referenced by Omarchy web-app launchers under `home`.
fn web_app_icons(home: &Path) -> std::collections::HashSet<String> {
    fs::read_dir(home.join(LAUNCHERS))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|l| web_app_icon(&l.path()))
        .collect()
}

/// For a launcher or an icon at `full` (`rel` under home): whether it's a web
/// app's, installed through Omarchy. Other programs put launchers and icons
/// in the same folders, and those stay. `None` for any other file.
fn web_app_with(rel: &Path, full: &Path, icons: Option<&std::collections::HashSet<String>>) -> Option<bool> {
    if rel.parent() == Some(Path::new(LAUNCHERS)) {
        return Some(web_app_icon(full).is_some());
    }
    if rel.parent() != Some(Path::new(ICONS)) {
        return None;
    }
    // an icon is a web app's when a web app's launcher here names it
    let name = rel.file_stem()?.to_string_lossy();
    let named = match icons {
        Some(set) => set.contains(name.as_ref()),
        None => {
            let home = full.ancestors().nth(rel.components().count())?;
            fs::read_dir(home.join(LAUNCHERS)).is_ok_and(|launchers| {
                launchers
                    .flatten()
                    .any(|l| web_app_icon(&l.path()).is_some_and(|icon| icon == name))
            })
        }
    };
    Some(named)
}

/// How a program marks a folder as its own: `.managed-by-<program>` in it.
const MANAGED_MARKER: &str = ".managed-by-";

/// Whether `full` (`rel` under home) is plain text within [`DEEP`]'s limit and
/// not managed by another program (via a `.managed-by-*` folder marker or a
/// `"managed by "` header in its first 5 lines), checked in a single file read.
fn plain_unmanaged_text(rel: &Path, full: &Path, marked_dirs: &mut std::collections::HashMap<PathBuf, bool>) -> bool {
    use std::io::Read;
    let Ok(m) = fs::symlink_metadata(full) else {
        return false;
    };
    let theme_img = is_theme_image(rel);
    let max_len = if theme_img { THEME_IMAGE_LIMIT } else { DEEP.0 };
    if !m.is_file() || m.len() > max_len {
        return false;
    }
    // the folders of `rel`, from the file's own up to home's
    let depth = rel.components().count().saturating_sub(1);
    for dir in full.ancestors().skip(1).take(depth) {
        let is_marked = *marked_dirs.entry(dir.to_path_buf()).or_insert_with(|| {
            fs::read_dir(dir).is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|e| e.file_name().to_string_lossy().starts_with(MANAGED_MARKER))
            })
        });
        if is_marked {
            return false;
        }
    }
    if theme_img {
        return true;
    }
    let Ok(mut f) = fs::File::open(full) else {
        return false;
    };
    let mut buf = [0u8; 8192];
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    let head = &buf[..n];
    if head.contains(&0) {
        return false;
    }
    let text = String::from_utf8_lossy(head);
    !text.lines().take(5).any(contains_managed_by)
}

fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle))
}

fn contains_managed_by(line: &str) -> bool {
    if !line.is_ascii() {
        return line.to_lowercase().contains("managed by ");
    }
    contains_ascii_ci(line.as_bytes(), b"managed by ")
}

/// A file name that holds a sign-in, a token or a key: never synced as a
/// setting, whatever a manifest says. Those go in the sealed secrets
/// bundle, or stay.
#[must_use]
pub fn secret_name(rel: &Path) -> bool {
    let Some(os) = rel.file_name() else {
        return false;
    };
    let raw = os.to_string_lossy();
    if raw.is_ascii() {
        let b = raw.as_bytes();
        return [
            b"credential".as_slice(),
            b"token",
            b"oauth",
            b"secret",
            b"password",
            b"cookie",
        ]
        .iter()
        .any(|w| contains_ascii_ci(b, w))
            || raw.eq_ignore_ascii_case("auth.json")
            || (b.len() >= 5
                && b[..5].eq_ignore_ascii_case(b"auth.")
                && b[b.len() - 5..].eq_ignore_ascii_case(b".lock"))
            || raw.eq_ignore_ascii_case(".env")
            || (b.len() >= 5 && b[..5].eq_ignore_ascii_case(b".env."))
            || [b".pem".as_slice(), b".key", b".p12", b".pfx"]
                .iter()
                .any(|e| b.len() >= e.len() && b[b.len() - e.len()..].eq_ignore_ascii_case(e))
            || (b.len() >= 6 && b[..6].eq_ignore_ascii_case(b"id_rsa"))
            || (b.len() >= 10 && b[..10].eq_ignore_ascii_case(b"id_ed25519"));
    }
    let name = raw.to_lowercase();
    ["credential", "token", "oauth", "secret", "password", "cookie"]
        .iter()
        .any(|w| name.contains(w))
        || name == "auth.json"
        || name.starts_with("auth.") && name.ends_with(".lock")
        || name == ".env"
        || name.starts_with(".env.")
        || [".pem", ".key", ".p12", ".pfx"].iter().any(|e| name.ends_with(e))
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
}

/// A `..` or `.` component would reach a file other than the one matched.
fn is_normal_rel(rel: &Path) -> bool {
    rel.components().all(|c| matches!(c, Component::Normal(_)))
}

/// Whether `rel` (already checked by [`is_normal_rel`]) matches `pat` component
/// by component; a `deep` pattern takes any path below, outside [`DEEP`]'s
/// directories.
fn matches_normal(pat: &Pattern, rel: &Path) -> bool {
    let mut comps = rel.components();
    for p in &pat.parts {
        let Some(Component::Normal(os)) = comps.next() else {
            return false;
        };
        if !glob(p, &os.to_string_lossy()) {
            return false;
        }
    }
    if pat.deep {
        let mut any = false;
        for c in comps {
            any = true;
            let Component::Normal(os) = c else {
                return false;
            };
            if DEEP.1.contains(&&*os.to_string_lossy()) {
                return false;
            }
        }
        any
    } else {
        comps.next().is_none()
    }
}

/// `*` matches any run of characters within one component.
fn glob(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == name,
        Some((head, tail)) => {
            let Some(rest) = name.strip_prefix(head) else {
                return false;
            };
            (0..=rest.len())
                .filter(|&i| rest.is_char_boundary(i))
                .any(|i| glob(tail, &rest[i..]))
        }
    }
}

/// Every regular file below `home.join(rel)`, skipping links and [`DEEP`] dirs.
fn expand_deep(home: &Path, rel: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(home.join(rel)) else {
        return;
    };
    for e in entries.flatten() {
        let file_name = e.file_name();
        let Ok(ft) = e.file_type() else { continue };
        let path = rel.join(&file_name);
        if ft.is_dir() && !DEEP.1.contains(&&*file_name.to_string_lossy()) {
            expand_deep(home, &path, out);
        } else if ft.is_file() {
            out.push(path);
        }
    }
}

/// Regular files under `home` matching the pattern components.
fn expand(home: &Path, rel: &Path, pattern: &[String], deep: bool, out: &mut Vec<PathBuf>) {
    let Some((first, rest)) = pattern.split_first() else {
        if deep {
            expand_deep(home, rel, out);
        }
        return;
    };
    // literal component: one lstat instead of reading the whole directory
    if !first.contains('*') {
        let path = rel.join(first);
        let Ok(meta) = fs::symlink_metadata(home.join(&path)) else {
            return;
        };
        let ft = meta.file_type();
        if rest.is_empty() {
            if deep {
                if ft.is_dir() {
                    expand_deep(home, &path, out);
                }
            } else if ft.is_file() {
                out.push(path);
            }
        } else if ft.is_dir() {
            expand(home, &path, rest, deep, out);
        }
        return;
    }
    let Ok(entries) = fs::read_dir(home.join(rel)) else {
        return;
    };
    for e in entries.flatten() {
        let file_name = e.file_name();
        if !glob(first, &file_name.to_string_lossy()) {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        let path = rel.join(&file_name);
        if rest.is_empty() {
            if deep {
                if ft.is_dir() {
                    expand_deep(home, &path, out);
                }
            } else if ft.is_file() {
                out.push(path);
            }
        } else if ft.is_dir() {
            expand(home, &path, rest, deep, out);
        }
    }
}

/// Directories under `home` matching every pattern component.
fn expand_dirs(home: &Path, rel: &Path, pattern: &[String], out: &mut Vec<PathBuf>) {
    let Some((first, rest)) = pattern.split_first() else {
        out.push(home.join(rel));
        return;
    };
    if !first.contains('*') {
        let path = rel.join(first);
        if fs::symlink_metadata(home.join(&path)).is_ok_and(|m| m.file_type().is_dir()) {
            expand_dirs(home, &path, rest, out);
        }
        return;
    }
    let Ok(entries) = fs::read_dir(home.join(rel)) else {
        return;
    };
    for e in entries.flatten() {
        let file_name = e.file_name();
        if glob(first, &file_name.to_string_lossy()) && e.file_type().is_ok_and(|t| t.is_dir()) {
            expand_dirs(home, &rel.join(&file_name), rest, out);
        }
    }
}

/// Symlinks anywhere along the pattern's matches. When `deep_children` is set,
/// direct entries of a matched directory are checked too (matching a trailing `**`).
fn expand_any(
    home: &Path,
    rel: &Path,
    pattern: &[String],
    deep_children: bool,
    first_only: bool,
    out: &mut Vec<PathBuf>,
) {
    let Some((first, rest)) = pattern.split_first() else {
        if deep_children && let Ok(entries) = fs::read_dir(home.join(rel)) {
            for e in entries.flatten() {
                if e.file_type().is_ok_and(|t| t.is_symlink()) {
                    out.push(rel.join(e.file_name()));
                    if first_only {
                        return;
                    }
                }
            }
        }
        return;
    };
    if !first.contains('*') {
        let path = rel.join(first);
        let Ok(meta) = fs::symlink_metadata(home.join(&path)) else {
            return;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            out.push(path);
        } else if ft.is_dir() && (!rest.is_empty() || deep_children) {
            expand_any(home, &path, rest, deep_children, first_only, out);
        }
        return;
    }
    let Ok(entries) = fs::read_dir(home.join(rel)) else {
        return;
    };
    for e in entries.flatten() {
        let file_name = e.file_name();
        if !glob(first, &file_name.to_string_lossy()) {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        let path = rel.join(&file_name);
        if ft.is_symlink() {
            out.push(path);
            if first_only {
                return;
            }
        } else if ft.is_dir() && (!rest.is_empty() || deep_children) {
            expand_any(home, &path, rest, deep_children, first_only, out);
            if first_only && !out.is_empty() {
                return;
            }
        }
    }
}

/// Three way merge of text settings: `None` when the two sides changed the
/// same or touching lines, or a side isn't UTF-8 text.
#[must_use]
pub fn merge(base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    let (Ok(base), Ok(ours), Ok(theirs)) = (
        std::str::from_utf8(base),
        std::str::from_utf8(ours),
        std::str::from_utf8(theirs),
    ) else {
        return None;
    };
    merge_text(base, ours, theirs).map(String::into_bytes)
}

#[derive(Debug, PartialEq, Eq)]
struct LineEdit<'a> {
    base_start: usize,
    base_end: usize,
    replacement: &'a [&'a str],
}

fn split_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        Vec::new()
    } else {
        s.split_inclusive('\n').collect()
    }
}

/// Compute minimal contiguous edits turning `base` into `side` via LCS after
/// trimming matching prefix and suffix. Returns `None` if the differing region
/// exceeds a bounded DP budget (falling back safely to a conflict copy).
fn diff_edits<'a>(base: &[&'a str], side: &'a [&'a str]) -> Option<Vec<LineEdit<'a>>> {
    let mut prefix = 0;
    while prefix < base.len() && prefix < side.len() && base[prefix] == side[prefix] {
        prefix += 1;
    }
    let mut base_tail = base.len();
    let mut side_tail = side.len();
    while base_tail > prefix && side_tail > prefix && base[base_tail - 1] == side[side_tail - 1] {
        base_tail -= 1;
        side_tail -= 1;
    }
    if prefix == base_tail && prefix == side_tail {
        return Some(Vec::new());
    }

    let b = &base[prefix..base_tail];
    let s = &side[prefix..side_tail];
    let m = b.len();
    let n = s.len();
    if (m + 1).checked_mul(n + 1)? > 4_000_000 {
        return None;
    }
    let width = n + 1;
    let mut dp = vec![0u32; (m + 1) * width];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * width + j] = if b[i] == s[j] {
                dp[(i + 1) * width + (j + 1)] + 1
            } else {
                dp[(i + 1) * width + j].max(dp[i * width + (j + 1)])
            };
        }
    }

    let mut edits = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < m || j < n {
        if i < m && j < n && b[i] == s[j] {
            i += 1;
            j += 1;
            continue;
        }
        let b_start = i;
        let s_start = j;
        while i < m || j < n {
            if i < m && j < n && b[i] == s[j] {
                break;
            }
            if i < m && (j == n || dp[(i + 1) * width + j] >= dp[i * width + (j + 1)]) {
                i += 1;
            } else {
                j += 1;
            }
        }
        edits.push(LineEdit {
            base_start: prefix + b_start,
            base_end: prefix + i,
            replacement: &side[prefix + s_start..prefix + j],
        });
    }
    Some(edits)
}

fn merge_text(base: &str, ours: &str, theirs: &str) -> Option<String> {
    if ours == theirs || theirs == base {
        return Some(ours.to_string());
    }
    if ours == base {
        return Some(theirs.to_string());
    }
    let base_lines = split_lines(base);
    let our_lines = split_lines(ours);
    let their_lines = split_lines(theirs);

    let our_edits = diff_edits(&base_lines, &our_lines)?;
    let their_edits = diff_edits(&base_lines, &their_lines)?;

    let mut out = String::with_capacity(ours.len().max(theirs.len()));
    let mut base_pos = 0;
    let (mut oi, mut ti) = (0, 0);
    let mut apply = |edit: &LineEdit<'_>, pos: &mut usize| {
        for line in &base_lines[*pos..edit.base_start] {
            out.push_str(line);
        }
        for line in edit.replacement {
            out.push_str(line);
        }
        *pos = edit.base_end;
    };

    while oi < our_edits.len() || ti < their_edits.len() {
        match (our_edits.get(oi), their_edits.get(ti)) {
            (Some(o), Some(t)) if o.base_end < t.base_start => {
                apply(o, &mut base_pos);
                oi += 1;
            }
            (Some(o), Some(t)) if t.base_end < o.base_start => {
                apply(t, &mut base_pos);
                ti += 1;
            }
            (Some(o), Some(t)) if o == t => {
                apply(o, &mut base_pos);
                oi += 1;
                ti += 1;
            }
            (Some(_), Some(_)) => return None,
            (Some(o), None) => {
                apply(o, &mut base_pos);
                oi += 1;
            }
            (None, Some(t)) => {
                apply(t, &mut base_pos);
                ti += 1;
            }
            (None, None) => break,
        }
    }
    for line in &base_lines[base_pos..] {
        out.push_str(line);
    }
    Some(out)
}

/// Whether `big` holds every line of `small`, in the same order, perhaps
/// with more lines among them: `big` is `small` with lines added. Never for
/// a side that isn't UTF-8 text.
#[must_use]
pub fn holds_lines(big: &[u8], small: &[u8]) -> bool {
    let (Ok(big), Ok(small)) = (std::str::from_utf8(big), std::str::from_utf8(small)) else {
        return false;
    };
    let mut lines = big.lines();
    small.lines().all(|want| lines.any(|l| l == want))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_added_lines_make_one_version_hold_the_other() {
        assert!(holds_lines(b"a\nx\nb\ny\n", b"a\nb\n"));
        assert!(holds_lines(b"a\n", b""));
        // a changed line, lines out of order, a repeated line, bytes that aren't text
        assert!(!holds_lines(b"a\nB\n", b"a\nb\n"));
        assert!(!holds_lines(b"b\na\n", b"a\nb\n"));
        assert!(!holds_lines(b"a\n", b"a\na\n"));
        assert!(!holds_lines(b"a\n\xff\n", b"a\n"));
    }

    #[test]
    fn a_path_through_dot_dot_matches_nothing() {
        let m = Manifest::parse(BUNDLED).unwrap();
        assert!(m.is_shared(Path::new(".claude/skills/mine/SKILL.md")));
        for p in [
            ".claude/skills/../../.bash_history",
            ".claude/skills/x/../../../.ssh/config",
        ] {
            assert!(!m.is_shared(Path::new(p)), "{p}");
            assert!(!m.can_keep(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn a_hooks_file_syncs_when_all_it_runs_does() {
        let home = tempfile::tempdir().unwrap();
        let manifest = Manifest::parse(BUNDLED).unwrap();
        let hooks = home.path().join(".grok/hooks");
        fs::create_dir_all(&hooks).unwrap();
        let write = |name: &str, command: &str| {
            let text =
                serde_json::json!({ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": command }] }] } });
            fs::write(hooks.join(name), text.to_string()).unwrap();
        };
        let admits = |name: &str| {
            let rel = Path::new(".grok/hooks").join(name);
            manifest.is_shared(&rel) && manifest.admits(&rel, &home.path().join(&rel))
        };
        // names no file: it works wherever the program is
        write(
            "keep-going.json",
            "command -v keep-going >/dev/null || exit 0; keep-going hook grok",
        );
        assert!(admits("keep-going.json"));
        // runs a script a program installed beside it, which doesn't sync
        fs::write(hooks.join("state.sh"), "#!/bin/sh\n# managed by herdr\n").unwrap();
        write("herdr.json", "sh '~/.grok/hooks/state.sh' session");
        assert!(!admits("herdr.json"));
        // something of this computer
        write("local.json", "/opt/tool/bin/hook");
        assert!(!admits("local.json"));
        fs::write(hooks.join("broken.json"), "{").unwrap();
        assert!(!admits("broken.json"));
        // a script there isn't a hooks file, and isn't shared
        assert!(!admits("state.sh"));
    }

    #[test]
    fn what_is_about_the_machine_stays_whatever_omarchys_manifest_says() -> Result<()> {
        let omarchy = "shared .config/hypr/input.lua\nshared .config/omarchy/shell.json\n";
        let m = Manifest::parse(&format!("{omarchy}\n{}", additions()))?;
        assert!(!m.is_shared(Path::new(".config/hypr/input.lua")));
        assert!(!m.is_shared(Path::new(".config/omarchy/shell.json")));
        Ok(())
    }

    #[test]
    fn tiers_and_wildcards() -> Result<()> {
        let m = Manifest::parse(BUNDLED)?;
        let yes = |p: &str| assert!(m.is_shared(Path::new(p)), "{p} should be shared");
        let no = |p: &str| assert!(!m.is_shared(Path::new(p)), "{p} should not be shared");
        yes(".bashrc");
        yes(".config/hypr/bindings.lua");
        yes(".config/alacritty/alacritty.toml");
        yes(".config/omarchy/extensions/x.jsonc");
        no(".config/hypr/monitors.lua"); // local tier
        no(".config/hypr/hyprland.lua");
        no(".config/hypr/input.lua"); // about the machine, over Omarchy's own tier
        no(".config/omarchy/shell.json");
        no(".config/alacritty/themes/x.toml"); // * stays within one component
        no(".ssh/id_ed25519");
        no(".config/chromium/Default/Preferences");
        assert!(Manifest::parse("secret .x").is_err());
        assert!(Manifest::parse("shared ../escape").is_err());
        Ok(())
    }

    #[test]
    fn expands_present_files_and_stands_down_for_symlinks() -> Result<()> {
        let home = tempfile::tempdir()?;
        let h = home.path();
        fs::create_dir_all(h.join(".config/hypr"))?;
        fs::create_dir_all(h.join(".config/alacritty/themes"))?;
        fs::write(h.join(".bashrc"), "x")?;
        fs::write(h.join(".config/hypr/bindings.lua"), "x")?;
        fs::write(h.join(".config/hypr/monitors.lua"), "x")?;
        fs::write(h.join(".config/alacritty/alacritty.toml"), "x")?;
        fs::write(h.join(".config/alacritty/themes/dark.toml"), "x")?;
        let m = Manifest::parse(BUNDLED)?;
        assert_eq!(
            m.shared_files(h),
            [
                ".bashrc",
                ".config/alacritty/alacritty.toml",
                ".config/hypr/bindings.lua"
            ]
            .map(PathBuf::from)
        );
        assert_eq!(m.dormant(h), None);
        std::os::unix::fs::symlink(".bashrc", h.join(".XCompose"))?;
        assert!(m.dormant(h).unwrap().contains(".XCompose"));
        Ok(())
    }

    #[test]
    fn merges_separate_changes_and_refuses_overlapping_ones() {
        let base = b"a = 1\nb = 2\nc = 3\n";
        let ours = b"a = 10\nb = 2\nc = 3\n";
        let theirs = b"a = 1\nb = 2\nc = 30\n";
        assert_eq!(merge(base, ours, theirs).unwrap(), b"a = 10\nb = 2\nc = 30\n");
        // identical edits on both sides merge cleanly
        assert_eq!(merge(base, ours, ours).unwrap(), ours);
        // insertions and deletions at separate positions merge cleanly
        assert_eq!(
            merge(
                b"a = 1\nb = 2\nc = 3\nd = 4\n",
                b"x = 0\na = 1\nb = 2\nc = 3\nd = 4\n",
                b"a = 1\nb = 2\nc = 3\n",
            )
            .unwrap(),
            b"x = 0\na = 1\nb = 2\nc = 3\n"
        );
        // overlapping or adjacent differing edits conflict
        assert!(merge(base, b"a = 5\nb = 2\nc = 3\n", ours).is_none());
        assert!(merge(b"a = 1\nb = 2\n", b"a = 10\nb = 2\n", b"a = 1\nb = 20\n").is_none());
        assert!(merge(b"\xff", b"x", b"y").is_none());
    }

    #[test]
    fn omacloud_adds_dotfiles_but_not_histories_or_tokens() -> Result<()> {
        let m = Manifest::parse(BUNDLED)?;
        for p in [
            ".bash_aliases",
            ".gitconfig",
            ".config/git/ignore",
            ".config/fish/config.fish",
            ".config/fish/functions/ll.fish",
            ".config/nvim/init.lua",
            ".config/nvim/lua/plugins/theme.lua",
            ".config/nvim/lua/a/b/deep.lua",
            ".config/mpv/mpv.conf",
            ".config/fastfetch/config.jsonc",
        ] {
            assert!(m.is_shared(Path::new(p)), "{p} should be shared");
        }
        for p in [
            ".bash_history",
            ".bash_profile",
            ".profile",
            ".config/fish/conf.d/installer.fish",
            ".config/fish/fish_variables",
            ".config/fish/fish_history",
            ".config/git/credentials",
            ".config/nvim/lazy-lock.json",
            ".npmrc",
        ] {
            assert!(!m.is_shared(Path::new(p)), "{p} should not be shared");
        }
        // over a manifest Omarchy ships, the additions still apply
        let omarchy = Manifest::parse(&format!("shared .bashrc\n{}", additions()))?;
        assert!(omarchy.is_shared(Path::new(".gitconfig")));
        assert!(!omarchy.is_shared(Path::new(".config/git/credentials")));
        assert!(!omarchy.is_shared(Path::new(".config/hypr/bindings.lua")));
        assert_eq!(group_of(Path::new(".config/fish/config.fish")), "shell");
        assert_eq!(group_of(Path::new(".config/hypr/bindings.lua")), "apps");
        Ok(())
    }

    #[test]
    fn watches_each_directory_a_pattern_reaches() -> Result<()> {
        let home = tempfile::tempdir()?;
        let h = home.path();
        fs::create_dir_all(h.join(".config/x/one"))?;
        fs::create_dir_all(h.join(".config/x/two"))?;
        let dirs = Manifest::parse("shared .config/x/*/*.conf\n")?.watch_dirs(h);
        for d in [".config/x/one", ".config/x/two"] {
            assert!(dirs.contains(&(h.join(d), false)), "{d} should be watched");
        }
        // Omarchy links Neovim's theme in: watched, skipped, and no reason
        // to stand down
        fs::create_dir_all(h.join(".config/nvim/lua/plugins"))?;
        fs::write(h.join(".config/nvim/lua/plugins/editor.lua"), "return {}\n")?;
        std::os::unix::fs::symlink("/elsewhere/theme.lua", h.join(".config/nvim/lua/plugins/theme.lua"))?;
        let m = Manifest::parse(BUNDLED)?;
        assert!(m.watch_dirs(h).contains(&(h.join(".config/nvim/lua"), true)));
        assert_eq!(m.dormant(h), None);
        assert_eq!(
            m.shared_files(h),
            [PathBuf::from(".config/nvim/lua/plugins/editor.lua")]
        );
        assert!(!dirs.iter().any(|d| d.0.to_string_lossy().contains('*')));
        Ok(())
    }

    #[test]
    fn deep_entries_take_text_below_and_never_sign_ins() -> Result<()> {
        let home = tempfile::tempdir()?;
        let h = home.path();
        let put = |rel: &str, body: &[u8]| {
            let p = h.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        };
        put(".claude/settings.json", b"{}");
        put(".claude/skills/review/SKILL.md", b"# Review\n");
        put(".claude/skills/review/scripts/run.sh", b"echo\n");
        put(".claude/skills/review/node_modules/x/index.js", b"x");
        put(".claude/skills/review/logo.png", b"\x89PNG\0\0");
        put(".claude/skills/review/big.txt", &vec![b'a'; (DEEP.0 + 1) as usize]);
        put(".claude/skills/synced/managed/SKILL.md", b"managed\n");
        put(".claude/skills/review/token.json", b"{}");
        put(".claude/.credentials.json", b"{}");
        put(".claude/settings.local.json", b"{}");
        put(".claude/projects/x/session.jsonl", b"{}");
        put(".claude/projects/x/memory/MEMORY.md", b"- [Mine](mine.md)\n");
        put(".claude/projects/x/memory/mine.md", b"remembered\n");
        put(".codex/auth.json", b"{}");
        put(".config/herdr/config.toml", b"x = 1\n");
        put(".config/herdr/session.json", b"{}");
        // a web app's launcher and icon, and other programs' beside them
        put(
            ".local/share/applications/Maps.desktop",
            b"[Desktop Entry]\nName=Maps\nExec=omarchy-launch-webapp https://maps.example\nIcon=maps\n",
        );
        put(
            ".local/share/applications/Mail.desktop",
            b"[Desktop Entry]\nName=Mail\nExec=omarchy-webapp-handler-mail %u\nIcon=mail\n",
        );
        put(
            ".local/share/applications/editor.desktop",
            b"[Desktop Entry]\nName=Editor\nExec=editor %F\nIcon=editor\n",
        );
        put(".local/share/icons/hicolor/256x256/apps/maps.png", b"\x89PNG\0\0");
        put(".local/share/icons/hicolor/256x256/apps/editor.png", b"\x89PNG\0\0");
        // a person's own skill, and what programs put beside it
        put(".agents/skills/mine/SKILL.md", b"# Mine\n");
        put(".agents/skills/product/SKILL.md", b"# A product's\n");
        put(".agents/skills/product/.managed-by-product", b"");
        put(".agents/skills/product/scripts/run.sh", b"echo\n");
        put(".claude/hooks/mine.sh", b"#!/bin/sh\necho mine\n");
        put(
            ".claude/hooks/state.sh",
            b"#!/bin/sh\n# installed by herdr\n# managed by herdr; updating overwrites this file.\n",
        );
        put(".codex/hooks.json", b"{}");
        put(".pi/agent/extensions/mine.ts", b"// my own\nexport {}\n");
        put(
            ".pi/agent/extensions/state.ts",
            b"// installed by herdr\n// managed by herdr; updating overwrites this file.\n",
        );
        // Antigravity's own, and its state beside them
        put(".gemini/AGENTS.md", b"# Mine\n");
        put(".gemini/config/skills/mine/SKILL.md", b"# Mine\n");
        put(".gemini/config/workflows/release.md", b"# Release\n");
        put(".gemini/config/global_workflows/review.md", b"# Review\n");
        put(".gemini/config/hooks/mine.sh", b"#!/bin/sh\necho mine\n");
        put(
            ".gemini/config/hooks/state.sh",
            b"#!/bin/sh\n# installed by herdr\n# managed by herdr; updating overwrites this file.\n",
        );
        put(".gemini/config/mcp_config.json", b"{}");
        put(".gemini/config/projects/default-cli-project.json", b"{}");
        put(".gemini/antigravity-cli/brain/x/scratch/note.md", b"x\n");
        put(".gemini/antigravity-cli/conversations/x.pb", b"\0");
        std::os::unix::fs::symlink("/etc", h.join(".claude/skills/outside"))?;
        let m = Manifest::parse(BUNDLED)?;
        let files = m.shared_files(h);
        let has = |p: &str| files.contains(&PathBuf::from(p));
        assert!(has(".claude/skills/review/SKILL.md"));
        assert!(has(".agents/skills/mine/SKILL.md"));
        assert!(has(".pi/agent/extensions/mine.ts"));
        assert!(has(".claude/hooks/mine.sh"));
        assert!(has(".local/share/applications/Maps.desktop"));
        assert!(has(".local/share/applications/Mail.desktop"));
        assert!(has(".local/share/icons/hicolor/256x256/apps/maps.png"));
        assert!(has(".claude/skills/review/scripts/run.sh"));
        assert!(has(".config/herdr/config.toml"));
        assert!(has(".claude/projects/x/memory/MEMORY.md"));
        assert!(has(".claude/projects/x/memory/mine.md"));
        // instructions for every project are each computer's own
        assert!(!has(".gemini/AGENTS.md") && m.is_machine(Path::new(".gemini/AGENTS.md")));
        assert!(m.is_machine(Path::new(".claude/CLAUDE.md")) && m.is_machine(Path::new(".agents/AGENTS.md")));
        // until a computer chooses to share one
        let claude = PathBuf::from(".claude/CLAUDE.md");
        assert!(m.chosen().any(|p| *p == claude));
        fs::write(h.join(&claude), "be brief\n")?;
        assert!(m.machine_files(h).contains(&claude) && !m.shared_files(h).contains(&claude));
        let sharing = m.clone().sharing(&BTreeSet::from([claude.clone()]));
        assert!(sharing.is_shared(&claude) && !sharing.is_machine(&claude));
        assert!(sharing.shared_files(h).contains(&claude) && !sharing.machine_files(h).contains(&claude));
        assert!(!sharing.chosen().any(|p| *p == claude));
        assert!(sharing.is_machine(Path::new(".agents/AGENTS.md")));
        assert!(Manifest::parse("own .claude/*.md\n").is_err());
        for p in [
            ".gemini/config/skills/mine/SKILL.md",
            ".gemini/config/workflows/release.md",
            ".gemini/config/global_workflows/review.md",
            ".gemini/config/hooks/mine.sh",
            ".gemini/config/mcp_config.json",
        ] {
            assert!(has(p), "{p}");
        }
        for p in [
            ".claude/skills/review/node_modules/x/index.js",
            ".claude/skills/review/logo.png",
            ".claude/skills/review/big.txt",
            ".claude/skills/synced/managed/SKILL.md",
            ".claude/skills/review/token.json",
            ".claude/.credentials.json",
            ".claude/settings.local.json",
            ".claude/projects/x/session.jsonl",
            ".codex/auth.json",
            ".config/herdr/session.json",
            ".gemini/config/hooks/state.sh",
            ".gemini/config/projects/default-cli-project.json",
            ".gemini/antigravity-cli/brain/x/scratch/note.md",
            ".gemini/antigravity-cli/conversations/x.pb",
            // merged without its hooks instead (agents.rs)
            ".claude/settings.json",
            // another program's: a launcher and its icon, hooks, a marked
            // folder, a file that says so
            ".local/share/applications/editor.desktop",
            ".local/share/icons/hicolor/256x256/apps/editor.png",
            ".codex/hooks.json",
            ".claude/hooks/state.sh",
            ".agents/skills/product/SKILL.md",
            ".agents/skills/product/scripts/run.sh",
            ".pi/agent/extensions/state.ts",
        ] {
            assert!(!has(p), "{p} must not sync");
        }
        assert!(!files.iter().any(|f| f.starts_with(".claude/skills/outside")));
        // a link below a deep entry: neither synced nor a dotfile manager
        assert!(m.through_link(h, Path::new(".claude/skills/outside/passwd")));
        assert_eq!(m.dormant(h), None);
        // the backstop holds whatever an entry says
        let wide = Manifest::parse("shared .tool/**\n")?;
        for p in [
            ".tool/auth.json",
            ".tool/oauth_creds.json",
            ".tool/api-token",
            ".tool/.env",
            ".tool/x.pem",
        ] {
            assert!(!wide.is_shared(Path::new(p)), "{p}");
        }
        assert!(wide.is_shared(Path::new(".tool/keybindings.json")));
        // watched recursively
        assert!(m.watch_dirs(h).contains(&(h.join(".claude/skills"), true)));
        assert!(Manifest::parse("shared a/**/b\n").is_err());
        assert_eq!(group_of(Path::new(".claude/skills/review/SKILL.md")), "agents");
        assert_eq!(group_of(Path::new(".config/opencode/opencode.json")), "agents");
        assert_eq!(group_of(Path::new(".agents/skills/mine/SKILL.md")), "agents");
        assert_eq!(group_of(Path::new(".config/herdr/config.toml")), "shell");
        Ok(())
    }

    #[test]
    fn a_linked_agent_file_is_skipped_not_a_reason_to_stand_down() -> Result<()> {
        let home = tempfile::tempdir()?;
        let h = home.path();
        fs::write(h.join("AGENTS.md"), "shared notes\n")?;
        fs::create_dir_all(h.join(".claude"))?;
        std::os::unix::fs::symlink(h.join("AGENTS.md"), h.join(".claude/CLAUDE.md"))?;
        fs::create_dir_all(h.join("dots/codex"))?;
        fs::write(h.join("dots/codex/AGENTS.md"), "x\n")?;
        std::os::unix::fs::symlink(h.join("dots/codex"), h.join(".codex"))?;
        fs::write(h.join(".bashrc"), "x\n")?;
        let m = Manifest::parse(BUNDLED)?;
        assert_eq!(m.dormant(h), None);
        assert!(m.through_link(h, Path::new(".claude/CLAUDE.md")));
        assert!(m.through_link(h, Path::new(".codex/AGENTS.md")));
        assert!(!m.through_link(h, Path::new(".bashrc")));
        assert_eq!(m.linked(h), [".claude/CLAUDE.md", ".codex"].map(PathBuf::from));
        assert_eq!(m.shared_files(h), [PathBuf::from(".bashrc")]);
        // a link among Omarchy's own still stands settings sync down
        fs::remove_file(h.join(".bashrc"))?;
        std::os::unix::fs::symlink(h.join("AGENTS.md"), h.join(".bashrc"))?;
        assert!(m.dormant(h).is_some());
        // and over a manifest Omarchy ships, the same
        let over = Manifest::parse(&format!("shared .bashrc\n{}", additions()))?;
        fs::remove_file(h.join(".bashrc"))?;
        assert_eq!(over.dormant(h), None);
        Ok(())
    }

    #[test]
    fn custom_themes_sync_colors_and_wallpapers() -> Result<()> {
        let home = tempfile::tempdir()?;
        let h = home.path();
        fs::create_dir_all(h.join(".config/omarchy/themes/noir/backgrounds"))?;
        fs::write(h.join(".config/omarchy/themes/noir/colors.toml"), "bg = \"#000000\"\n")?;
        // PNG magic + binary bytes (not UTF-8) should still sync under themes
        fs::write(
            h.join(".config/omarchy/themes/noir/backgrounds/wall.png"),
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\xff\xfe",
        )?;
        // Random binary executables under themes must NOT sync
        fs::write(h.join(".config/omarchy/themes/noir/tool.bin"), b"\x7fELF\x00\xff")?;
        let m = Manifest::parse(BUNDLED)?;
        let files = m.shared_files(h);
        assert!(files.contains(&PathBuf::from(".config/omarchy/themes/noir/colors.toml")));
        assert!(files.contains(&PathBuf::from(".config/omarchy/themes/noir/backgrounds/wall.png")));
        assert!(!files.contains(&PathBuf::from(".config/omarchy/themes/noir/tool.bin")));
        assert_eq!(group_of(Path::new(".config/omarchy/themes/noir/colors.toml")), "theme");
        Ok(())
    }
}
