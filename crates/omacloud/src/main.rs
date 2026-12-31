//! `omacloud`: set up the folders of home that sync, sync them once, or keep
//! them synced.
//!
//! Output follows the shared product contract (`output.rs`): text on a
//! terminal, a JSON envelope when piped; errors, on stderr with exit 1, in
//! `fail.rs`.
//! Commands that print a secret print it only to a terminal. `watch`, which
//! systemd runs, keeps its own exit codes (see [`UPGRADED`]).

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, mpsc},
    time::{Duration, Instant},
};

mod agent_skill;
mod alerts;
mod bar;
mod daemon;
mod doorbell;
mod dropbox;
mod fail;
mod gdrive;
mod logger;
mod loopback;
mod mcp;
mod output;
mod plan;
mod power;
mod signals;
mod uploads;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use daemon::{Ended, UPGRADED, daemon_running, watch};
use log::{debug, info, warn};
use notify::{RecursiveMode, Watcher};
use omacloud_core::{
    BucketCoordinator, Coordinator, DirCoordinator, Engine, KeyChange, Links, Membership, RepoSpec, SettingsSetup,
    Setup, account,
    bucket::{clock_wrong, coordinator_beside, key_refused},
    bucket_key::Credentials,
    devices::{fingerprint, public_hex},
    head::{load_or_create_key, write_private},
    settings::Manifest,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::fail::CliError;
use crate::output::{Kind, Mode, OutputFlags, Response};

/// Appends a line to a command's text output.
macro_rules! say {
    ($out:expr) => {
        $out.push('\n')
    };
    ($out:expr, $($arg:tt)*) => {{
        use std::fmt::Write as _;
        _ = writeln!($out, $($arg)*);
    }};
}

/// Default max items returned by list/history commands so small-context agents
/// never drown in unbounded dumps. `--limit 0` returns every item.
const DEFAULT_LIMIT: usize = 20;
const CHOOSE_DEFAULT_LIMIT: usize = 30;

fn bounded_len(total: usize, limit: usize) -> usize {
    if limit == 0 { total } else { total.min(limit) }
}

fn suggest_usage_hint(e: &clap::Error, prefix: &str) -> Option<String> {
    use clap::error::{ContextKind, ContextValue};
    let invalid = match e.get(ContextKind::InvalidSubcommand) {
        Some(ContextValue::String(s)) => s.to_ascii_lowercase(),
        _ => return None,
    };
    let parent = prefix.split_whitespace().nth(1).unwrap_or_default();

    let hint = match (parent, invalid.as_str()) {
        ("devices", "remove" | "delete" | "rm" | "kick" | "ban") => {
            "Try: omacloud devices revoke <fingerprint> --yes  (confirm with owner first)"
        }
        ("devices", "ls" | "show" | "status") => "Try: omacloud devices list",
        ("devices", "accept" | "allow" | "trust") => "Try: omacloud devices approve <fingerprint>",
        ("devices", "invite" | "code" | "join" | "add") => "Try: omacloud devices join-code  (owner runs in terminal)",
        ("devices", "logout" | "leave" | "disconnect") => {
            "Try: omacloud devices sign-out --yes  (confirm with owner first)"
        }
        ("conflicts", "ls" | "show" | "status") => "Try: omacloud conflicts list",
        ("secrets", "ls" | "show" | "status") => "Try: omacloud secrets list",
        ("secrets", "backup" | "push" | "export") => "Try: omacloud secrets save",
        ("plan", "start" | "change" | "upgrade" | "downgrade" | "subscribe" | "set") => {
            "Try: omacloud plan 100gb  (or `omacloud plan --set 100gb`)"
        }
        ("bucket", "rotate" | "rotate-key" | "key" | "rekey") => "Try: omacloud bucket set-key --help",
        ("mcp", "list" | "ls" | "clients") => "Try: omacloud mcp status",
        ("mcp", "delete" | "remove" | "rm") => "Try: omacloud mcp revoke <id>  (or `omacloud mcp revoke --all`)",
        ("", "list" | "ls" | "files" | "dirs" | "directories" | "folder" | "folders") => {
            "Try: omacloud choose --folders  (or `omacloud choose` / `omacloud status`)"
        }
        ("", "history" | "log" | "logs" | "revisions" | "snapshots") => {
            "Try: omacloud versions <path>  (or `omacloud versions --deleted` for deleted files)"
        }
        ("", "trash" | "bin" | "deleted" | "deleted-files" | "undelete") => "Try: omacloud versions --deleted",
        ("", "recover" | "undo" | "revert" | "rollback") => "Try: omacloud restore <path> --at <N> --to /tmp/<file>.vN",
        ("", "pull" | "push" | "upload" | "download" | "refresh" | "run") => "Try: omacloud sync",
        ("", "doctor" | "info" | "check" | "health" | "diag" | "diagnose" | "state") => "Try: omacloud status",
        ("", "setup" | "login" | "signin" | "sign-in" | "connect" | "join" | "create") => "Try: omacloud init --help",
        ("", "join-code") => "Try: omacloud devices join-code  (owner runs in terminal)",
        ("", "sign-out" | "signout" | "logout" | "disconnect" | "leave" | "reset" | "uninstall") => {
            "Try: omacloud devices sign-out --yes  (confirm with owner first)"
        }
        ("", "keys" | "credentials" | "ssh" | "gpg" | "secret") => "Try: omacloud secrets list",
        ("", "compact" | "prune" | "clean" | "cleanup" | "gc" | "tidy" | "free") => {
            "Try: omacloud sync compact --keep-days 0 --yes  (confirm with owner first)"
        }
        ("", "exclude" | "ignore" | "skip") => "Try: omacloud choose <path> off",
        ("", "include" | "unignore" | "unskip" | "add") => "Try: omacloud choose <path> sync",
        ("", "remove" | "delete" | "rm" | "revoke") => {
            "Try: omacloud choose <folder> remove --yes  (or `omacloud devices revoke <fp> --yes`)"
        }
        ("", "show" | "read" | "get" | "inspect" | "view") => {
            "Try: omacloud status  (or `omacloud versions <path>` / `omacloud choose`)"
        }
        ("", "prefs" | "config" | "configure" | "preferences" | "options") => {
            "Edit ~/.config/omacloud/config.toml directly  (or Try: omacloud sync prefs --help)"
        }
        ("", "start" | "stop" | "restart" | "daemon" | "service") => {
            "Try: omacloud status  (or `omacloud sync pause` / `omacloud sync resume`)"
        }
        ("", "pause") => "Try: omacloud sync pause",
        ("", "resume" | "unpause") => "Try: omacloud sync resume",
        ("", "subscription" | "subscribe" | "upgrade" | "billing") => "Try: omacloud plan 100gb  (or `omacloud plan`)",
        ("", "conflict" | "resolve") => "Try: omacloud conflicts list  (or `omacloud status --scope settings`)",
        ("", "device" | "computers" | "machines" | "peers") => "Try: omacloud devices list",
        ("", "packages" | "package" | "pkg" | "pkgs") => "Try: omacloud restore --packages",
        ("", "settings" | "setting" | "dotfiles" | "dots") => {
            "Try: omacloud status --scope settings  (or `omacloud conflicts resolve`)"
        }
        ("", "version") => "Try: omacloud versions <path>  (or `omacloud --version`)",
        ("", "restore-machine" | "backup" | "migrate" | "catch-up" | "catchup") => {
            "Try: omacloud restore --machine --from <device> --yes  (confirm with owner first)"
        }
        ("", "web-link") => "Try: omacloud web link  (owner runs in terminal)",
        ("", "web-code") => "Try: omacloud web code  (owner runs in terminal)",
        ("", "link" | "browser" | "share") => "Try: omacloud web link  (owner runs in terminal) or `omacloud web code`",
        _ => return None,
    };
    Some(hint.to_string())
}

/// What a command returns: its result, or a failure `fail::classify` maps.
type Out = Result<Response>;

/// The output mode, set once the arguments are parsed.
static MODE: OnceLock<Mode> = OnceLock::new();

fn mode() -> Mode {
    MODE.get().copied().unwrap_or(Mode::Human)
}

const AFTER_HELP: &str = "\
Output: text on a terminal, a JSON envelope {\"ok\":true,\"data\",\"summary\"} when
piped. --json forces the envelope, --styled text, --quiet prints only the data,
--ids-only one id per line (devices, versions, conflicts, secrets),
--count the number of results; ids-only > count > quiet > json > styled. Only
a result goes to stdout; a failure goes to stderr (below).

Preferences (`keep_days`, `notifications`, `[limits] bandwidth`, `pause_on_battery_below`)
live in ~/.config/omacloud/config.toml; the background daemon reloads edits automatically.

Commands that print a secret (init when it creates an account, devices join-code,
export, web code, web link, mcp approve/code/init/pair/token) print only to a terminal,
in text mode, with stdin a terminal too.

Exit codes: 0 ok, 1 failed. A failure goes to stderr, as error:/hint: lines
or, piped or with --json, as {\"ok\":false,\"error\":{\"code\",\"kind\",\"message\",\"hint\"}}
on one line; its kind is usage, setup, not_found, unavailable or error.";

#[derive(Parser)]
#[command(
    name = "omacloud",
    version,
    about = "Omacloud: your files, settings, agents and keys, the same on every Omarchy computer, end to end encrypted",
    after_help = AFTER_HELP
)]
struct Cli {
    #[command(flatten)]
    out: OutputFlags,
    /// Config file [default: $XDG_CONFIG_HOME/omacloud/config.toml]
    #[arg(long, global = true, env = "OMACLOUD_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

// made once a run, so Init's size beside the rest costs nothing
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Cmd {
    /// Set up this computer: make the account, or join one
    ///
    /// Make the account in storage at Omacloud (free up to 1 GB), Google Drive, Dropbox, a bucket or a
    /// folder (`--provider ...`), or join one with the code from `omacloud devices join-code` in
    /// OMACLOUD_JOIN_CODE (joining is then approved on a computer already in), or with the recovery code
    /// in OMACLOUD_RECOVERY_CODE and `--provider ...` as when it was made
    Init {
        #[command(flatten)]
        bucket: BucketArgs,
        /// With `--provider omacloud`: subscribe for more storage than the
        /// free 1 GB, `100gb` ($3.99/mo or $39/yr) or `500gb` ($9.99/mo or
        /// $99/yr), paid before setting up goes on [default: free]
        #[arg(long)]
        plan: Option<String>,
        /// With `--plan`: bill yearly ($39/yr for 100 GB, $99/yr for 500 GB)
        #[arg(long)]
        yearly: bool,
        /// For development, without a bucket: where the files live, a path
        /// (with --coordinator)
        #[arg(long)]
        repo: Option<String>,
        /// For development, without a bucket: where computers keep in step,
        /// a shared directory (with --repo)
        #[arg(long)]
        coordinator: Option<String>,
        /// Which of the usual folders of home sync on this computer, comma
        /// separated [default: Desktop,Documents,Pictures]. The usual ones
        /// left out (Music, Videos, Downloads, ...) are skipped here even if
        /// another computer syncs them. Any other folder the account syncs
        /// (say `Work`) comes here too: `omacloud choose <folder> off`
        /// leaves one out
        #[arg(long, value_delimiter = ',')]
        folders: Option<Vec<String>>,
        /// Leave Omarchy settings out on this computer: they sync by default
        /// (`omacloud choose settings sync` turns them on later)
        #[arg(long)]
        no_settings: bool,
        /// Name for this device [default: the hostname]
        #[arg(long)]
        device: Option<String>,
    },
    /// Open the Omacloud window, on one of its pages [default: overview]
    #[command(hide = true)]
    Open {
        #[arg(value_enum)]
        page: Option<Page>,
    },
    /// Show how sync stands on this computer
    ///
    /// Everything the Omacloud app shows, as JSON with --json or when piped.
    /// Pass `--scope` to query only one section without scanning the others.
    Status {
        /// Limit status output and work to a single section
        #[arg(long, value_enum)]
        scope: Option<StatusScope>,
    },
    /// Sync once, pause or resume background syncing, or compact cloud storage
    Sync {
        #[command(subcommand)]
        action: Option<SyncCmd>,
    },
    /// List or resolve local file (`*.sync-conflict-*`) and settings conflicts
    Conflicts {
        /// Max conflicts to show when listing (0 for all) [default: 20]
        #[arg(long)]
        limit: Option<usize>,
        #[command(subcommand)]
        action: Option<ConflictsCmd>,
    },
    /// Choose what syncs on this computer (`sync|backup|off`), list `--folders`, or `remove` a folder
    ///
    /// With nothing given, show what syncs on every computer
    Choose {
        /// A folder (`Pictures`, `Documents/Notes`, a file in one), `settings`,
        /// a group of settings (shell, agents, apps, theme, chromium, wifi),
        /// or a settings file (`~/.claude/CLAUDE.md`)
        what: Option<String>,
        /// sync: shared across computers; backup: backed up from here only (settings files);
        /// off: skipped here; remove: take a home folder out of the cloud (keeps local files)
        #[arg(value_enum)]
        choice: Option<ChooseAction>,
        /// List this computer's home folders with disk sizes, held status, and cloud removals
        #[arg(long, conflicts_with_all = ["what", "choice", "yes"])]
        folders: bool,
        /// Confirm removing a folder from the cloud (`choose <folder> remove --yes`)
        #[arg(long)]
        yes: bool,
        /// Max items to show when listing choices or `--folders` (0 for all)
        #[arg(long)]
        limit: Option<usize>,
    },
    /// List, `join-code`, `approve`, `revoke`, or `sign-out` devices
    Devices {
        /// Max devices per section when listing (0 for all) [default: 20]
        #[arg(long)]
        limit: Option<usize>,
        #[command(subcommand)]
        action: Option<DevicesCmd>,
    },
    /// List the versions of a file (oldest first), or `--deleted` files (newest first)
    Versions {
        /// Path inside a folder that syncs (omit with `--deleted`)
        #[arg(conflicts_with = "deleted")]
        path: Option<PathBuf>,
        /// List files deleted lately and not made again, newest first
        #[arg(long)]
        deleted: bool,
        /// With `--deleted`: how many days back to look [default: 30]
        #[arg(long, requires = "deleted")]
        days: Option<u32>,
        /// Max items to show (0 for all)
        #[arg(long, default_value_t = DEFAULT_LIMIT)]
        limit: usize,
    },
    /// Restore a file version (`--at`), a full `--machine`, or `--packages` from another device
    Restore {
        /// Path inside a folder that syncs (for restoring a file version with `--at`)
        #[arg(conflicts_with_all = ["machine", "packages"])]
        path: Option<PathBuf>,
        /// Version (head number) from `omacloud versions`
        #[arg(long, conflicts_with_all = ["machine", "packages"])]
        at: Option<u64>,
        /// Where to write it [default: <name>.v<at> in the current directory]
        #[arg(long, conflicts_with_all = ["machine", "packages"])]
        to: Option<PathBuf>,
        /// Catch up this machine from `--from <device>` (settings, files, packages, daemon)
        #[arg(long, conflicts_with = "packages")]
        machine: bool,
        /// List per-device package lists, or with `--from <device>` restore missing packages
        #[arg(long, conflicts_with = "machine")]
        packages: bool,
        /// Source device for `--machine` or `--packages`
        #[arg(long)]
        from: Option<String>,
        /// With `--machine`: also bring settings that device backed up only
        #[arg(long, requires = "machine")]
        replacing: bool,
        /// With `--packages`: max devices or missing packages to show (0 for all) [default: 20]
        #[arg(long, requires = "packages")]
        limit: Option<usize>,
        /// Confirm overwriting a file, installing packages, or catching up this machine
        #[arg(long)]
        yes: bool,
    },
    /// Secrets bundle: recovery-sealed SSH and GPG keys and tokens
    Secrets {
        /// Max devices to show when listing (0 for all) [default: 20]
        #[arg(long)]
        limit: Option<usize>,
        #[command(subcommand)]
        action: Option<SecretsCmd>,
    },
    /// Storage key rotation: check status or `set-key` to cut off a lost computer
    Bucket {
        #[command(subcommand)]
        action: Option<BucketCmd>,
    },
    /// Open your files in a browser at omacloud.computer (`link`, `code`, or `--close`)
    Web {
        /// Close the web link that's open, if one is (shorthand for `web link --close`)
        #[arg(long)]
        close: bool,
        #[command(subcommand)]
        action: Option<WebCmd>,
    },
    /// Hosted storage (100 GB / 500 GB) + 24/7 remote MCP plan: status, subscribe, or `manage`
    ///
    /// Storage at Omacloud is free up to 1 GB. Paid plans (`100gb` $3.99/mo or $39/yr,
    /// `500gb` $9.99/mo or $99/yr) start with a 14-day free trial and include hosted remote MCP
    Plan {
        /// `100gb`, `500gb`, or `manage` (omit to show current plan status)
        #[arg(value_parser = ["100gb", "500gb", "manage"], conflicts_with_all = ["set", "manage_flag"])]
        target: Option<String>,
        /// Subscribe or move the subscription to `100gb` or `500gb`
        #[arg(long, value_parser = ["100gb", "500gb"], conflicts_with = "manage_flag")]
        set: Option<String>,
        /// Open Stripe's billing/cancellation page
        #[arg(long = "manage")]
        manage_flag: bool,
        /// Bill yearly ($39/yr for 100 GB, $99/yr for 500 GB)
        #[arg(long)]
        yearly: bool,
        /// Move an active subscription to the plan without prompting
        #[arg(long)]
        yes: bool,
    },
    /// Show how sync stands in Omarchy's bar, or take it out
    #[command(hide = true)]
    Bar {
        #[command(subcommand)]
        action: BarCmd,
    },
    /// Print the agent skill (SKILL.md) built into omacloud, or install it for your coding agents
    #[command(hide = true)]
    Skill {
        #[command(subcommand)]
        action: Option<SkillCmd>,
    },
    /// Connect AI apps (Gemini, Claude, ChatGPT, Codex) over hosted or local OAuth 2.1 MCP
    ///
    /// Approve hosted remote MCP (`omacloud.computer/mcp`), or run a local Streamable HTTP MCP
    /// server (default 127.0.0.1:7432) behind your own HTTPS tunnel.
    Mcp {
        #[command(subcommand)]
        action: McpCmd,
    },
    /// Print everything needed to restore with plain restic (`--to` copies the repository first)
    Export {
        /// Copy the repository to this path, then describe the copy
        #[arg(long)]
        to: Option<String>,
    },
    /// Keep the folders in sync until stopped (the background sync)
    #[command(hide = true)]
    Watch {
        /// Seconds between checks for other devices' changes
        #[arg(long, default_value_t = 10)]
        poll: u64,
    },
}

/// Where a bucket is: a provider's shorthand, or any S3 endpoint.
#[derive(clap::Args, Clone, Debug, Default)]
struct BucketArgs {
    /// Who keeps the files: `gdrive` or `dropbox` (allowed in the browser), a bucket:
    /// `r2` (with --account), `hetzner` (with --location) or `s3` (with
    /// --endpoint), or `folder` (with --path)
    #[arg(long, value_enum)]
    provider: Option<Provider>,
    /// With `--provider folder`: a folder on a drive or a NAS's share, there
    /// on every computer of the account (it needs hard links: ext4, btrfs,
    /// NFS; not exFAT or FAT)
    #[arg(long)]
    path: Option<PathBuf>,
    /// Cloudflare account id, from the R2 overview page
    #[arg(long)]
    account: Option<String>,
    /// The R2 bucket is in the EU jurisdiction
    #[arg(long)]
    eu: bool,
    /// Hetzner location: fsn1, nbg1 or hel1
    #[arg(long)]
    location: Option<String>,
    /// S3 endpoint, such as https://s3.example.com
    #[arg(long)]
    endpoint: Option<String>,
    /// S3 region [default: auto]
    #[arg(long)]
    region: Option<String>,
    /// The bucket's name; make it private, at your provider, first
    #[arg(long)]
    bucket: Option<String>,
    /// The key's id; its secret comes from OMACLOUD_SECRET_ACCESS_KEY, or is
    /// asked for
    #[arg(long)]
    access_key_id: Option<String>,
    /// A folder in the bucket, Google Drive or Dropbox app folder, if not all of it
    #[arg(long)]
    root: Option<String>,
    /// Keep the records that keep computers in step in this second bucket
    /// (same endpoint and key). A bucket under a lock or object lock needs one:
    /// the records change in place
    #[arg(long)]
    coordination_bucket: Option<String>,
}

/// The pages `omacloud open` can open the window on, as the window names them.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Overview,
    Devices,
    Settings,
    Secrets,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum StatusScope {
    Overview,
    Devices,
    Settings,
    Secrets,
}

impl StatusScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Devices => "devices",
            Self::Settings => "settings",
            Self::Secrets => "secrets",
        }
    }
}

/// Where the window's program is: OMACLOUD_APP, else `lib/omacloud/omacloud-app` beside this program's
/// `bin` (the package's /usr/lib/omacloud), else `omacloud-app` in this program's own directory (a
/// development build's `target/debug`). The window is kept out of `bin` so that the one command is
/// `omacloud`, and out of this program so that it never links GTK and runs where there is no display.
fn window_program() -> Option<PathBuf> {
    if let Some(app) = std::env::var_os("OMACLOUD_APP").filter(|a| !a.is_empty()) {
        return Some(app.into());
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [dir.join("../lib/omacloud/omacloud-app"), dir.join("omacloud-app")]
        .into_iter()
        .find(|p| p.is_file())
}

/// `omacloud open`: becomes the window's program, which is handed this
/// program (to run as its CLI) and the config given here. Returns only when
/// that fails.
fn open_window(config: Option<PathBuf>, page: Option<Page>) -> Out {
    use std::os::unix::process::CommandExt;
    let Some(app) = window_program() else {
        return Err(
            fail::not_found("the Omacloud window isn't installed (no /usr/lib/omacloud/omacloud-app)")
                .hint("Try: omacloud status  (or reinstall the omacloud package for the desktop app)")
                .into(),
        );
    };
    let mut cmd = std::process::Command::new(&app);
    if let Some(page) = page.and_then(|p| clap::ValueEnum::to_possible_value(&p)) {
        cmd.arg(page.get_name());
    }
    // the window runs this CLI, and so the same build of it, unless told otherwise
    if std::env::var_os("OMACLOUD_BIN").is_none()
        && let Ok(me) = std::env::current_exe()
    {
        cmd.env("OMACLOUD_BIN", me);
    }
    if let Some(config) = config {
        cmd.env("OMACLOUD_CONFIG", absolute(&config)?);
    }
    let error = cmd.exec();
    Err(fail::unavailable(format!("opening {}: {error}", app.display())).into())
}

#[derive(Subcommand)]
enum SyncCmd {
    /// Pause background syncing on this computer until resumed
    Pause,
    /// Resume background syncing on this computer
    Resume,
    /// Free cloud storage now by dropping older versions and pruning unused data
    Compact {
        /// Keep versions from this many days (0 drops all older versions immediately)
        #[arg(long, default_value_t = 0)]
        keep_days: u32,
        /// Confirm compacting without prompting
        #[arg(long)]
        yes: bool,
    },
    /// Update sync preferences in config.toml (models may also edit config.toml directly)
    Prefs {
        /// Transfer speed cap (e.g. "5MiB", "20MiB") or "none" for unlimited
        #[arg(long)]
        bandwidth: Option<String>,
        /// Pause on battery below this percentage (0 disables battery pause)
        #[arg(long)]
        battery: Option<u8>,
        /// Desktop notifications ("on" or "off")
        #[arg(long)]
        notifications: Option<String>,
        /// Days to keep earlier versions and deleted files (default 30; 0 keeps latest only)
        #[arg(long)]
        keep_days: Option<u32>,
    },
}

#[derive(Subcommand)]
enum WebCmd {
    /// Show a link that opens your files in a browser, and its code for a phone's camera
    ///
    /// It works for five minutes; nothing is typed or pasted
    Link {
        /// Leave it open for its five minutes instead of waiting for Enter
        #[arg(long, conflicts_with = "close")]
        keep: bool,
        /// Close the link that's open, if one is
        #[arg(long)]
        close: bool,
    },
    /// Print a code that opens your files in a browser
    ///
    /// It holds the key to your storage and the key to your files
    Code,
}

enum SubscriptionCmd {
    Plan { plan: String, yearly: bool, yes: bool },
    Manage,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum Provider {
    /// Storage Omacloud runs for you, free up to 1 GB and more with a
    /// subscription: nothing to set up at a provider (`init` only)
    Omacloud,
    Dropbox,
    /// Your own Google Drive (uses your Google One / Google Drive storage)
    #[value(alias = "google-drive")]
    Gdrive,
    R2,
    Hetzner,
    S3,
    /// A folder every computer of the account reaches: a drive, or a NAS's
    /// share (`init` only)
    Folder,
}

impl BucketArgs {
    fn given(&self) -> bool {
        self.provider.is_some() || self.bucket.is_some() || self.endpoint.is_some() || self.path.is_some()
    }

    /// The folder `--provider folder --path` names, once it's seen to be
    /// there and to take hard links: `None` for any other provider. Nothing
    /// is made in it yet.
    fn folder(&self) -> Result<Option<PathBuf>, CliError> {
        if self.provider != Some(Provider::Folder) {
            if self.path.is_some() {
                return Err(fail::usage("--path goes with --provider folder")
                    .hint("Try: omacloud init --provider folder --path <dir>"));
            }
            return Ok(None);
        }
        if self.bucket.is_some()
            || self.access_key_id.is_some()
            || self.endpoint.is_some()
            || self.account.is_some()
            || self.location.is_some()
            || self.root.is_some()
            || self.coordination_bucket.is_some()
        {
            return Err(fail::usage("a folder takes only --path: no bucket, key or root")
                .hint("Try: omacloud init --provider folder --path <dir>"));
        }
        let path = self.path.as_ref().ok_or_else(|| {
            fail::usage("this provider needs the folder: --path")
                .hint("Try: omacloud init --provider folder --path <dir>")
        })?;
        let path = std::path::absolute(path).map_err(|e| fail::usage(format!("{}: {e}", path.display())))?;
        if !path.is_dir() {
            return Err(
                fail::unavailable(format!("{} isn't a folder that's there", path.display()))
                    .hint("Plug in/mount the drive and create the folder first, then Try: omacloud init --provider folder --path <dir>"),
            );
        }
        // create-only writes are hard links there (DirCoordinator)
        let probe = path.join(format!(".omacloud-check-{}", std::process::id()));
        let link = probe.with_extension("link");
        let wrote = fs::write(&probe, b"");
        let linked = wrote.is_ok() && fs::hard_link(&probe, &link).is_ok();
        _ = fs::remove_file(&probe);
        _ = fs::remove_file(&link);
        if let Err(e) = wrote {
            return Err(fail::setup(
                "folder_not_writable",
                format!("{} can't be written to: {e}", path.display()),
            )
            .hint(
                "Check directory permissions or pick another folder. Try: omacloud init --provider folder --path <dir>",
            ));
        }
        if !linked {
            return Err(fail::setup(
                "no_hard_links",
                format!("{} can't keep an account: its filesystem has no hard links", path.display()),
            )
            .hint("use a drive formatted as ext4 or btrfs, or a NAS's NFS share; exFAT, FAT and most SMB shares have none"));
        }
        Ok(Some(path.join("Omacloud")))
    }

    /// The repository these name, with all of its key but the secret: what's
    /// missing is refused before anything is asked for.
    fn repo(&self) -> Result<RepoSpec, CliError> {
        let provider = self.provider.ok_or_else(|| {
            fail::usage("say where the files live").hint(
                "`--provider gdrive` or `--provider dropbox` (your own, nothing more to pay), `--provider omacloud` \
                 (storage Omacloud keeps, free up to 1 GB), a bucket (`--provider r2 --account <id> --bucket <name> \
                 --access-key-id <id>`, or `hetzner --location fsn1`, or `s3 --endpoint <url>`), or `--provider \
                 folder --path <folder>`; to join your other computer, choose its storage again, or put a join code \
                 in OMACLOUD_JOIN_CODE. The Omacloud app walks through the same.",
            )
        })?;
        match provider {
            Provider::Folder => {
                return Err(fail::usage("a folder holds the account of the one who set it up").hint(
                    "the other person sets up their own: `omacloud init --provider folder --path <their folder>`",
                ));
            }
            Provider::Omacloud => {
                return Err(fail::usage(
                    "storage at Omacloud is for your own account: `omacloud init --provider omacloud`",
                )
                .hint("Try: omacloud init --provider omacloud"));
            }
            Provider::Dropbox => {
                if self.bucket.is_some() || self.access_key_id.is_some() || self.coordination_bucket.is_some() {
                    return Err(
                        fail::usage("Dropbox takes no bucket or key: it asks you to allow it in the browser")
                            .hint("Try: omacloud init --provider dropbox"),
                    );
                }
                let root = self.root.clone().unwrap_or_else(|| "/Omacloud".to_string());
                return Ok(RepoSpec {
                    repository: "opendal:dropbox".into(),
                    options: [("root", root), ("client_id", dropbox::APP_KEY.to_string())]
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v))
                        .collect(),
                });
            }
            Provider::Gdrive => {
                if self.bucket.is_some()
                    || self.access_key_id.is_some()
                    || self.coordination_bucket.is_some()
                    || self.endpoint.is_some()
                    || self.account.is_some()
                    || self.location.is_some()
                {
                    return Err(fail::usage(
                        "Google Drive takes no bucket or key: it asks you to allow it in the browser",
                    )
                    .hint("Try: omacloud init --provider gdrive"));
                }
                let (client_id, client_secret, built_in) = gdrive::client_credentials()?;
                let root = self
                    .root
                    .clone()
                    .unwrap_or_else(|| omacloud_core::gdrive::DEFAULT_ROOT.to_string());
                let mut options: BTreeMap<String, String> = [("root", root), ("client_id", client_id)]
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect();
                if !client_secret.is_empty() {
                    _ = options.insert("client_secret".into(), client_secret);
                }
                if let Some(api_url) = gdrive::api_override() {
                    _ = options.insert("api_url".into(), api_url);
                }
                let (_, token_url, custom_token) = gdrive::oauth_endpoints(built_in);
                if custom_token {
                    _ = options.insert("token_url".into(), token_url);
                }
                return Ok(RepoSpec {
                    repository: "gdrive".into(),
                    options,
                });
            }
            Provider::R2 | Provider::Hetzner | Provider::S3 => {}
        };
        // a bucket: everything it still needs, said at once
        let (place, flag) = match provider {
            Provider::R2 => (&self.account, "--account <id>"),
            Provider::Hetzner => (&self.location, "--location <fsn1, nbg1 or hel1>"),
            _ => (&self.endpoint, "--endpoint <url>"),
        };
        let needs: Vec<&str> = [
            (place.is_none(), flag),
            (self.bucket.is_none(), "--bucket <name>"),
            (self.access_key_id.is_none(), "--access-key-id <id>"),
        ]
        .into_iter()
        .filter_map(|(missing, flag)| missing.then_some(flag))
        .collect();
        let (Some(place), Some(bucket), Some(key_id)) = (place, &self.bucket, &self.access_key_id) else {
            return Err(fail::usage(format!("this provider also needs {}", needs.join(" ")))
                .hint("make the bucket private, at your provider; the key's secret is asked for after"));
        };
        let (endpoint, region) = match provider {
            Provider::R2 => {
                let eu = if self.eu { ".eu" } else { "" };
                (
                    format!("https://{place}{eu}.r2.cloudflarestorage.com"),
                    "auto".to_string(),
                )
            }
            Provider::Hetzner => (format!("https://{place}.your-objectstorage.com"), place.clone()),
            _ => (
                place.trim_end_matches('/').to_string(),
                self.region.clone().unwrap_or_else(|| "auto".to_string()),
            ),
        };
        let (bucket, key_id) = (bucket.clone(), key_id.clone());
        let mut options: BTreeMap<String, String> = [
            ("endpoint", endpoint),
            ("region", region),
            ("bucket", bucket),
            ("access_key_id", key_id),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        if let Some(root) = &self.root {
            _ = options.insert("root".into(), root.clone());
        }
        Ok(RepoSpec {
            repository: "opendal:s3".into(),
            options,
        })
    }
}

/// A key's secret half, from the environment or a prompt.
fn read_key_secret() -> Result<String> {
    read_secret("OMACLOUD_SECRET_ACCESS_KEY", "secret access key")
}

#[derive(Subcommand)]
enum BucketCmd {
    /// Show the latest key change and which computers switched to it
    Status,
    /// Switch every computer to a new key. Make it at your provider first,
    /// and keep the old one until `bucket status` says every computer
    /// switched. The secret comes from OMACLOUD_SECRET_ACCESS_KEY, or is
    /// asked for. On Dropbox and Google Drive it asks you to allow Omacloud
    /// again instead
    SetKey {
        /// The new key's id; Dropbox and Google Drive ask you to allow it again instead
        #[arg(long)]
        access_key_id: Option<String>,
        /// This computer only, when the old key no longer works here
        #[arg(long)]
        here_only: bool,
    },
}

#[derive(Subcommand)]
enum SkillCmd {
    /// Copy SKILL.md to ~/.agents/skills/omacloud/ and link it into
    /// ~/.claude/skills/ when Claude Code is installed
    Install,
    /// Remove the skill and link that `skill install` created; anything
    /// else is left alone
    Remove,
}

#[derive(Subcommand)]
enum McpCmd {
    /// Approve an 8-character code shown at omacloud.computer when connecting an AI app
    Approve {
        /// 8-character code shown in your browser (e.g. K7M4-P9X2); prompts if omitted
        code: Option<String>,
        /// Omit write access (read, search, and version history only)
        #[arg(long)]
        read_only: bool,
        /// Limit access to specific synced folders (repeatable or comma-separated)
        #[arg(long = "folder", value_delimiter = ',')]
        folders: Vec<String>,
    },
    /// Print a connect code for hosted remote MCP (`https://omacloud.computer/mcp`, works while computers are offline)
    Code {
        /// Omit write access (read, search, and version history only)
        #[arg(long)]
        read_only: bool,
    },
    /// Initialize local MCP server on this computer and print a one-time access code
    Init {
        /// Local address to listen on [default: 127.0.0.1:7432]
        #[arg(long)]
        bind: Option<String>,
        /// Public HTTPS tunnel origin (e.g. https://my-pc.tailnet.ts.net:8443)
        #[arg(long)]
        public_url: Option<String>,
        /// Restrict connected AI clients to read-only tools (no writes, renames, or deletes)
        #[arg(long, conflicts_with = "read_write")]
        read_only: bool,
        /// Allow connected AI clients to write, rename, delete, and restore inside synced folders
        #[arg(long, conflicts_with = "read_only")]
        read_write: bool,
        /// Require a fresh 10-minute `omacloud mcp pair` code for every approval (no static access code)
        #[arg(long)]
        pair_only: bool,
        /// Also install and start the user systemd service (`omacloud-mcp.service`)
        #[arg(long)]
        enable: bool,
    },
    /// Run the local Streamable HTTP + OAuth 2.1 MCP server in the foreground
    Serve {
        /// Local address to listen on (overrides configured bind address)
        #[arg(long)]
        bind: Option<String>,
        /// Public HTTPS tunnel origin (overrides configured public_url)
        #[arg(long)]
        public_url: Option<String>,
        /// Force read-only mode for this server process
        #[arg(long)]
        read_only: bool,
    },
    /// Print a 10-minute single-use pairing code to authorize an AI client (Gemini, Claude, ...)
    Pair,
    /// Print a revocable personal Bearer token for clients that use static headers
    Token {
        /// Label shown in `omacloud mcp status`
        #[arg(long, default_value = "personal")]
        name: String,
        /// Restrict this token to read-only tools
        #[arg(long)]
        read_only: bool,
    },
    /// Show MCP server status, tunnel URL, and connected AI clients
    Status {
        /// Max connected clients to show (0 for all)
        #[arg(long, default_value_t = DEFAULT_LIMIT)]
        limit: usize,
    },
    /// Revoke one connected client/token by ID prefix, or `--all`
    Revoke {
        /// Token ID (or prefix) from `omacloud mcp status`
        id: Option<String>,
        /// Revoke every connected AI client and token
        #[arg(long, conflicts_with = "id")]
        all: bool,
    },
    /// Install or remove the user systemd service (`omacloud-mcp.service`)
    Service {
        #[command(subcommand)]
        action: McpServiceCmd,
    },
}

#[derive(Subcommand)]
enum McpServiceCmd {
    /// Install and start `~/.config/systemd/user/omacloud-mcp.service`
    Install,
    /// Stop, disable, and remove `~/.config/systemd/user/omacloud-mcp.service`
    Remove,
}

const SKILL: agent_skill::Skill = agent_skill::Skill {
    name: "omacloud",
    body: include_str!("../../../plugin/skills/omacloud/SKILL.md"),
    references: &[],
    cli: "omacloud",
    version: env!("CARGO_PKG_VERSION"),
    adopts_legacy: false,
};

/// Distinct from `agent_skill`'s `.managed-by-omacloud` marker, which pre-0.0.48
/// releases wrote during default account setup as well as explicit installs.
/// Automatic upgrade refreshes require this explicit opt-in marker so copies
/// whose original consent cannot be established are never silently rewritten.
const SKILL_OPT_IN_MARKER: &str = ".opted-in-by-omacloud";

fn skill_dir(home: &Path) -> PathBuf {
    home.join(".agents/skills").join(SKILL.name)
}

fn skill_opted_in(home: &Path) -> bool {
    let dir = skill_dir(home);
    fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
        && fs::symlink_metadata(dir.join(SKILL_OPT_IN_MARKER)).is_ok_and(|m| m.is_file())
}

fn record_skill_opt_in(home: &Path) -> std::io::Result<()> {
    let marker = skill_dir(home).join(SKILL_OPT_IN_MARKER);
    if let Ok(m) = fs::symlink_metadata(&marker)
        && !m.is_file()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a regular file", marker.display()),
        ));
    }
    fs::write(
        &marker,
        "Explicit opt-in recorded by `omacloud skill install`. Upgrades may refresh SKILL.md.\n",
    )
}

fn clear_skill_opt_in(home: &Path) -> std::io::Result<()> {
    let dir = skill_dir(home);
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
        || !fs::symlink_metadata(dir.join(".managed-by-omacloud")).is_ok_and(|m| m.is_file())
    {
        return Ok(());
    }
    let marker = dir.join(SKILL_OPT_IN_MARKER);
    if fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file()) {
        fs::remove_file(&marker)?;
    }
    Ok(())
}

enum PackagesCmd {
    List { limit: Option<usize> },
    Restore { from: String, limit: usize, yes: bool },
}

#[derive(Subcommand)]
enum SecretsCmd {
    /// Show the devices that saved a secrets bundle
    List {
        /// Max devices to show (0 for all) [default: 20]
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Seal this device's secrets (~/.ssh, ~/.gnupg, tokens; or what
    /// ~/.config/omacloud/secrets lists) and sync them, replacing the last
    /// bundle saved here
    Save,
    /// Put another device's secrets on this one. Asks for the recovery code;
    /// files it replaces are backed up first
    Restore {
        /// The device whose bundle to open
        #[arg(long)]
        from: String,
        /// Write the files; otherwise only show what would change
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Clone, Copy)]
enum Keep {
    Local,
    Remote,
    Each,
}

#[derive(Subcommand)]
enum BarCmd {
    /// Put Omacloud's cloud in the bar
    On,
    /// Take it out, and don't put it back
    Off,
}

enum FoldersCmd {
    List { limit: Option<usize> },
    Add { name: String },
    Skip { name: String },
    Exclude { path: String },
    Include { path: String },
    Remove { name: String, yes: bool },
}

#[derive(Subcommand)]
enum ConflictsCmd {
    /// List local file conflict copies and held settings conflicts
    List {
        /// Max conflicts to show (0 for all) [default: 20]
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Resolve one `.sync-conflict-*` file or held settings conflict
    Resolve {
        /// Path to the `.sync-conflict-*` file or held setting (e.g. `~/.config/hypr/bindings.lua`)
        path: PathBuf,
        /// Which version to keep: `mine`/`local` (this computer), `theirs`/`remote` (other computer), or `both`/`each`
        #[arg(long, value_enum)]
        keep: ConflictKeep,
        /// Confirm resolving this conflict (required off-TTY)
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ConflictKeep {
    /// Keep this computer's version (discard conflict copy / keep local setting)
    Mine,
    /// Keep the other computer's version (replace file / apply remote setting)
    Theirs,
    /// Keep both files renamed, or keep each computer's setting separate
    Both,
    /// Keep this computer's version (settings or file)
    Local,
    /// Keep the other computer's version (settings or file)
    Remote,
    /// Back up this computer's setting separately while others stay synced (or keep both files)
    Each,
}

#[derive(Subcommand)]
enum DevicesCmd {
    /// Show devices and join requests
    List {
        /// Max devices per section (0 for all) [default: 20]
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Print the code another computer joins this account with (TTY only)
    JoinCode,
    /// Let a device join, after checking the fingerprint it shows
    Approve {
        /// Fingerprint (or its start) of the requesting device
        fingerprint: String,
    },
    /// Remove a device from the account
    Revoke {
        /// Fingerprint (or its start) of the device
        fingerprint: String,
        /// Also rotate the repository key, so the device can't read new data
        #[arg(long)]
        rotate: bool,
        /// It's lost or stolen: rotate too, and on Dropbox or Google Drive change
        /// the token (it asks you to allow Omacloud again) so it can't reach the storage either
        #[arg(long)]
        lost: bool,
        /// Don't ask; needed where nobody can be asked
        #[arg(long)]
        yes: bool,
    },
    /// Stop syncing and remove this computer's Omacloud configuration (local files stay untouched)
    SignOut {
        /// Skip the confirmation prompt
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Serialize, Deserialize, Clone)]
struct Config {
    device: String,
    /// Home: the folders that sync are folders of it
    folder: PathBuf,
    /// `bucket` (coordination beside the files, in `repo`'s bucket), or the
    /// shared directory computers keep in step through, for development
    coordinator: String,
    /// Where the files live; a bucket's key among its options, so this file
    /// is readable by its owner only
    repo: RepoSpec,
    /// The account root public key (hex), pinned at setup
    root: String,
    #[serde(default)]
    limits: Limits,
    /// Sync settings (the dots manifest's shared tier) on this device
    #[serde(default)]
    settings: bool,
    /// Groups of settings this device leaves out
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    settings_skip: std::collections::BTreeSet<String>,
    /// Settings files this computer chose apart from the rest (relative to
    /// home): backed up only, or off
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    settings_files: BTreeMap<PathBuf, Choice>,
    /// Desktop notifications from the daemon: join requests, settings that
    /// need a choice, this device being removed
    #[serde(default = "yes")]
    notifications: bool,
    /// Days to keep earlier versions and deleted files before daily tidy drops
    /// them (default 30; 0 keeps only the latest version)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keep_days: Option<u32>,
    /// The folders of home that sync here. A config without them synced one
    /// folder whole, which Omacloud no longer does (`read_config`)
    folders: FolderChoice,
    /// With `coordinator = "bucket"`: a second bucket for the coordination,
    /// at the same endpoint and with the same key
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coordination_bucket: Option<String>,
    /// The last bucket key change this device switched to
    #[serde(default)]
    bucket_key_seq: u64,
}

/// `coordinator = "bucket"`: coordination lives in the account's bucket,
/// beside the files.
const BUCKET: &str = "bucket";

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
struct FolderChoice {
    /// Folders this device adds to the account
    #[serde(default)]
    add: std::collections::BTreeSet<String>,
    /// Folders this device doesn't sync
    #[serde(default)]
    skip: std::collections::BTreeSet<String>,
    /// Subfolders this device leaves out, by path in the account
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    exclude: std::collections::BTreeSet<String>,
    /// Folders with a `.nosync` marker (kept by another sync) this device
    /// explicitly chose to sync here too, by path in the account
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    include_held: std::collections::BTreeSet<String>,
}

/// What syncs by default, as iCloud's Desktop & Documents and Photos.
const DEFAULT_FOLDERS: &[&str] = &["Desktop", "Documents", "Pictures"];

/// The folders of home a computer is asked about.
const USUAL_FOLDERS: &[&str] = &["Desktop", "Documents", "Pictures", "Music", "Videos", "Downloads"];

/// The XDG user folders this machine sets, by the English names the
/// account uses, with what `user-dirs.dirs` gives each (unquoted).
fn user_dirs(home: &Path) -> Vec<(&'static str, String)> {
    let dirs = fs::read_to_string(
        std::env::var_os("XDG_CONFIG_HOME")
            .map_or_else(|| home.join(".config"), PathBuf::from)
            .join("user-dirs.dirs"),
    )
    .unwrap_or_default();
    [
        ("DESKTOP", "Desktop"),
        ("DOCUMENTS", "Documents"),
        ("PICTURES", "Pictures"),
        ("MUSIC", "Music"),
        ("VIDEOS", "Videos"),
        ("DOWNLOAD", "Downloads"),
    ]
    .into_iter()
    .filter_map(|(key, name)| {
        let value = dirs.lines().find_map(|l| {
            l.trim()
                .strip_prefix(&format!("XDG_{key}_DIR="))
                .map(|v| v.trim_matches('"').to_string())
        })?;
        Some((name, value))
    })
    .collect()
}

/// Parsed XDG user directories for one machine, loaded once per command.
struct UserDirs {
    names: BTreeMap<String, String>,
    at_home: Vec<String>,
}

impl UserDirs {
    fn load(home: &Path) -> Self {
        let entries = user_dirs(home);
        let names = entries
            .iter()
            .filter_map(|(name, value)| {
                let local = value.replace("$HOME/", "");
                let direct = !local.is_empty() && !local.contains('/') && !local.starts_with('$');
                (direct && local != *name).then(|| ((*name).to_string(), local))
            })
            .collect();
        let at_home = entries
            .into_iter()
            .filter(|(name, value)| {
                matches!(*name, "Desktop" | "Downloads") && matches!(value.as_str(), "$HOME" | "$HOME/")
            })
            .map(|(name, _)| name.to_string())
            .collect();
        Self { names, at_home }
    }

    fn folder_name(&self, home: &Path, name: &str) -> Result<String> {
        let name = name.trim().trim_end_matches('/');
        let name = name.strip_prefix("~/").unwrap_or(name);
        let name = Path::new(name)
            .strip_prefix(home)
            .ok()
            .and_then(Path::to_str)
            .unwrap_or(name);
        if name.is_empty() || name.contains('/') || name.starts_with('.') {
            return Err(fail::usage(format!("{name:?} isn't a folder directly in home"))
                .hint("Try: omacloud choose --folders  (pass a folder directly in home, e.g. Music)")
                .into());
        }
        Ok(self
            .names
            .iter()
            .find(|(_, local)| local.as_str() == name)
            .map_or_else(|| name.to_string(), |(account, _)| account.clone()))
    }
}

/// The account's name for a folder of home given by its name here
/// (`Bilder` is `Pictures` when that's where Pictures lives here), or a
/// usage error when it isn't a folder directly in home.
fn folder_name(home: &Path, name: &str) -> Result<String> {
    UserDirs::load(home).folder_name(home, name)
}

/// A folder of home by its account name, and where it lives here (`local`:
/// [`xdg_names`]).
fn folder_here(home: &Path, local: &BTreeMap<String, String>, name: &str) -> Value {
    json!({ "name": name, "path": home.join(local.get(name).map_or(name, String::as_str)) })
}

/// This machine's names for the XDG user folders, where they differ from
/// the English names the account uses (`Documents` -> `Dokumente`). Only
/// folders directly in home count.
fn xdg_names(home: &Path) -> BTreeMap<String, String> {
    UserDirs::load(home).names
}

/// The usual folders this computer points at home itself (Omarchy's
/// `XDG_DESKTOP_DIR="$HOME/"`): there is no such folder to sync.
fn xdg_at_home(home: &Path) -> Vec<String> {
    UserDirs::load(home).at_home
}

/// Create a private directory (`0o700`) for keys, state, and lock files.
fn create_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    Ok(())
}

/// First `n` Unicode scalar values of `s`, safe for any UTF-8 string.
fn prefix_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Quote `s` safely for POSIX shells, leaving plain safe words unquoted.
fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-')
        })
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Preserve an outer recovery instruction even when `err` carries a `CliError`
/// (`fail::classify` otherwise surfaces only the inner `CliError`).
fn with_recovery_note(err: anyhow::Error, note: String) -> anyhow::Error {
    if let Some(inner) = err.chain().find_map(|c| c.downcast_ref::<CliError>()) {
        let mut updated = inner.clone();
        updated.message = format!("{note}: {}", updated.message);
        return updated.into();
    }
    err.context(note)
}

fn yes() -> bool {
    true
}

/// How much of the machine sync may use.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
struct Limits {
    /// Transfer rate cap for remote repositories, such as "5MiB" (per second)
    bandwidth: Option<String>,
    /// Parallel connections to a remote repository
    connections: Option<u32>,
    /// Pause while on battery below this percent; 0 never pauses
    pause_on_battery_below: u8,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bandwidth: None,
            connections: None,
            pause_on_battery_below: 20,
        }
    }
}

impl Limits {
    /// Backend options that enforce these limits: `bandwidth` on any
    /// backend, `connections` on bucket ones.
    fn apply(&self, repo: &mut RepoSpec) {
        if let Some(bw) = &self.bandwidth {
            // a token bucket around the backend (throttle.rs), which also
            // holds for small transfers
            _ = repo.options.entry("bandwidth".into()).or_insert_with(|| bw.clone());
        }
        if let Some(n) = self.connections {
            _ = repo.options.entry("connections".into()).or_insert(n.to_string());
        }
    }
}

/// Paths for one configuration: secrets and state live next to each other in
/// the data directory, readable only by the owner.
struct Paths {
    config: PathBuf,
    data: PathBuf,
    /// The default configuration, the one the packaged systemd unit runs.
    default: bool,
}

impl Paths {
    fn new(config: Option<PathBuf>) -> Result<Self> {
        let home = std::env::var_os("HOME").map(PathBuf::from).context("HOME not set")?;
        let xdg_config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        let xdg_data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        Self::resolve(config, &home, xdg_config.as_deref(), xdg_data.as_deref())
    }

    fn resolve(
        config: Option<PathBuf>,
        home: &Path,
        xdg_config: Option<&Path>,
        xdg_data: Option<&Path>,
    ) -> Result<Self> {
        let config_home = xdg_config.map_or_else(|| home.join(".config"), Path::to_path_buf);
        let data_home = xdg_data.map_or_else(|| home.join(".local/share"), Path::to_path_buf);
        let standard = config_home.join("omacloud/config.toml");
        // the default by where it is, not its name: a test's config.toml
        // elsewhere must never reach the real account's data
        let config = config
            .map(std::path::absolute)
            .transpose()?
            .unwrap_or_else(|| standard.clone());
        let default = config == standard;
        Ok(Self {
            // a custom config file gets its own data directory beside it
            data: if default {
                data_home.join("omacloud")
            } else {
                config.with_extension("d")
            },
            config,
            default,
        })
    }
    /// Whether this is the default configuration, the one the packaged
    /// systemd unit runs.
    fn is_default(&self) -> bool {
        self.default
    }
    /// Where a person's settings live (`~/.config`).
    fn config_home() -> PathBuf {
        std::env::var_os("XDG_CONFIG_HOME").map_or_else(
            || PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"),
            PathBuf::from,
        )
    }
    /// This computer's key at omacloud.computer (`plan.rs`): what a
    /// subscription goes by. Made when first needed.
    fn subscription(&self) -> PathBuf {
        self.data.join("subscription.key")
    }
    /// There once `omacloud plan` was run here: the key above alone
    /// doesn't say anyone asked the site for anything (web links made it,
    /// before passkeys went), and nobody who didn't has the site asked about
    /// them.
    fn subscribing(&self) -> PathBuf {
        self.data.join("subscribing")
    }
    /// There when this account's storage is the one Omacloud runs: the key
    /// above then goes to the account's other computers in a join code, and
    /// the daemon asks the site how full the storage is.
    fn hosted(&self) -> PathBuf {
        self.data.join("hosted")
    }
    /// How full that storage is, its quota and its plan, as the daemon last
    /// asked the site: what `status` shows, with no request of its own.
    fn storage_standing(&self) -> PathBuf {
        self.data.join("storage.json")
    }
    /// There once the site took what the recovery code needs to reach that
    /// storage (`leave_for_recovery`).
    fn recovery_left(&self) -> PathBuf {
        self.data.join("recovery-left")
    }
    /// The files the daemon found noisy, as it last wrote them, for
    /// `status` (and so for the window and agents) to show.
    fn noisy(&self) -> PathBuf {
        self.data.join("noisy.json")
    }
    /// Lightweight runtime snapshot of settings status and file conflicts
    /// published by the running daemon so `status` avoids repeating heavy scans.
    fn status_cache(&self) -> PathBuf {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|_| self.default);
        let dir = runtime.map_or_else(|| self.data.clone(), |r| PathBuf::from(r).join("omacloud"));
        dir.join("status-cache.json")
    }
    /// Its being there pauses background sync on this computer until `omacloud sync resume`.
    fn paused(&self) -> PathBuf {
        self.data.join("paused")
    }
    /// Its being there says the bar was decided: shown once by the daemon,
    /// or turned on or off by the person. So it's never put back unasked.
    fn bar_decided(&self) -> PathBuf {
        self.data.join("bar-decided")
    }
    fn device_key(&self) -> PathBuf {
        self.data.join("device.key")
    }
    fn state(&self) -> PathBuf {
        self.data.join("state.json")
    }
    /// The user's ignore rules, beside the config file.
    fn ignore(&self) -> PathBuf {
        if self.is_default() {
            self.config.with_file_name("ignore")
        } else {
            self.config.with_extension("ignore")
        }
    }
}

fn load(paths: &Paths) -> Result<Config> {
    let config = read_config(paths)?;
    if let Some(kind) = storage_gone(&config) {
        return Err(fail::storage_gone(kind).into());
    }
    Ok(config)
}

fn read_config(paths: &Paths) -> Result<Config> {
    let text = match fs::read_to_string(&paths.config) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(fail::not_set_up().into()),
        other => other.with_context(|| format!("reading {}", paths.config.display()))?,
    };
    let doc: toml_edit::DocumentMut = text.parse()?;
    if !doc.contains_key("folders") {
        return Err(fail::whole_folder().into());
    }
    Ok(toml_edit::de::from_document(doc)?)
}

/// What a config kept its files on, if that's storage Omacloud dropped: the
/// earlier Dropbox (its token in the keyring, for an app that's gone) and
/// Omacloud storage. The computer needs setting up again.
fn storage_gone(config: &Config) -> Option<&'static str> {
    if config.repo.is_dropbox() && !config.repo.options.contains_key("refresh_token") {
        return Some("the earlier Dropbox app");
    }
    if config
        .repo
        .options
        .get("endpoint")
        .is_some_and(|e| e.contains("omacloud.computer"))
    {
        return Some("Omacloud storage");
    }
    // before 0.0.18 a bucket's key was kept elsewhere
    (config.coordinator == BUCKET
        && !config.repo.is_dropbox()
        && !config.repo.is_gdrive()
        && !config.repo.options.contains_key("access_key_id"))
    .then_some("a bucket set up by an older version")
}

/// Before setting up again over a config on storage that's gone, or of one
/// whole folder: keep it and its sync state aside, under `.before-bucket`.
/// True if there was one.
fn set_aside_old_setup(paths: &Paths) -> Result<bool> {
    let again = match read_config(paths) {
        Ok(old) => storage_gone(&old).is_some(),
        Err(e) => fail::classify(&e).code == "whole_folder",
    };
    if !again {
        return Ok(false);
    }
    for path in [&paths.config, &paths.state()] {
        if path.exists() {
            let mut aside = path.clone().into_os_string();
            aside.push(".before-bucket");
            fs::rename(path, aside)?;
        }
    }
    Ok(true)
}

fn save(paths: &Paths, config: &Config) -> Result<()> {
    if let Some(dir) = paths.config.parent() {
        fs::create_dir_all(dir)?;
    }
    write_private(&paths.config, toml_edit::ser::to_string_pretty(config)?.as_bytes())
}

/// Where `config`'s computers keep in step: its remote storage, or a shared
/// directory.
fn coordinator(config: &Config) -> Result<Arc<dyn Coordinator>> {
    if config.coordinator == BUCKET {
        coordinator_beside(&config.repo, config.coordination_bucket.as_deref())
    } else {
        Ok(Arc::new(DirCoordinator::new(&config.coordinator)?))
    }
}

/// Whether a key just given reaches the storage, and it can hold an account.
fn check_bucket(coord: &dyn Coordinator) -> Result<()> {
    coord.check().map_err(given_key_refused)
}

/// The account at a key just given.
fn anchor_of(coord: &dyn Coordinator) -> Result<Option<omacloud_core::Anchor>> {
    coord.anchor().map_err(given_key_refused)
}

/// The storage's refusal said in terms of the key just given; anything else
/// as it is.
fn given_key_refused(e: anyhow::Error) -> anyhow::Error {
    if key_refused(&e) {
        fail::key_refused(format!("the storage refused this key: {e:#}")).into()
    } else {
        e
    }
}

/// What a join code carries: the account, where it is, and the key to reach it.
#[derive(Serialize, Deserialize)]
struct JoinCode {
    repo: RepoSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coordination_bucket: Option<String>,
    account: String,
    /// The account's key at omacloud.computer, when its storage is there:
    /// every computer of the account is the same subscriber
    #[serde(default, skip_serializing_if = "Option::is_none")]
    site_key: Option<String>,
}

impl JoinCode {
    const PREFIX: &str = "omacloud-join-";

    fn encode(&self) -> Result<String> {
        Ok(format!("{}{}", Self::PREFIX, hex::encode(serde_json::to_vec(self)?)))
    }

    fn parse(code: &str) -> Option<Self> {
        let bytes = hex::decode(code.trim().strip_prefix(Self::PREFIX)?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }
}

/// What the browser page needs to read an account's files from its
/// bucket in a browser: where the bucket is, its key, and the repository's
/// master key, which opens it with no password to work out (scrypt). One
/// line with no spaces, so a terminal's wrapping can't break a copy of it.
#[derive(Serialize)]
struct WebCode {
    v: u8,
    endpoint: String,
    bucket: String,
    root: String,
    region: String,
    key: String,
    secret: String,
    /// The current epoch's, as its key file holds it once opened: as
    /// powerful as the password, and gone with it at a key rotation.
    master: Value,
    /// For an account in Dropbox, in place of the bucket's fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    dropbox: Option<DropboxKey>,
    /// For an account in Google Drive, in place of the bucket's fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    gdrive: Option<GdriveKey>,
    /// What lets the page upload, in a web link only: a pasted code opens
    /// files to read.
    #[serde(skip_serializing_if = "Option::is_none")]
    upload: Option<UploadKey>,
}

/// How a page reaches an account's folder in Dropbox: the app it's allowed
/// as, the token that says so, and the repository's folder there.
#[derive(Serialize)]
struct DropboxKey {
    app_key: String,
    refresh_token: String,
    root: String,
}

/// How a page reaches an account's folder in Google Drive: the OAuth client
/// it's allowed as (its secret only for a client of the person's own; Omacloud's
/// stays at the site's `/google/token`), the token that says so, where that
/// token is renewed and the API is, as this computer has them, and the
/// repository's folder there.
#[derive(Serialize)]
struct GdriveKey {
    client_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    client_secret: String,
    refresh_token: String,
    root: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    token_url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    api_url: String,
}

/// A browser session's key for uploading, vouched for by this computer (see
/// `omacloud_core::inbox`), and the inbox's folder in the bucket.
#[derive(Serialize)]
struct UploadKey {
    inbox: String,
    seed: String,
    endorsement: omacloud_core::inbox::Endorsement,
}

/// How long a web link's session may upload: a working day.
const UPLOAD_KEY_VALID: Duration = Duration::from_secs(12 * 3600);
const MCP_UPLOAD_KEY_VALID: Duration = Duration::from_secs(365 * 86400);

impl WebCode {
    const PREFIX: &str = "omacloud-web-";

    /// This account's, with the configuration it was read from.
    /// With what lets the page upload too, vouched for by this computer.
    fn with_upload(paths: &Paths) -> Result<(Config, Self)> {
        Self::with_upload_for(paths, UPLOAD_KEY_VALID)
    }

    fn with_upload_for(paths: &Paths, valid: Duration) -> Result<(Config, Self)> {
        Self::with_upload_opts(paths, valid, true)
    }

    fn with_upload_fast(paths: &Paths, valid: Duration) -> Result<(Config, Self)> {
        Self::with_upload_opts(paths, valid, false)
    }

    fn with_upload_opts(paths: &Paths, valid: Duration, sync_first: bool) -> Result<(Config, Self)> {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let (config, engine, mut code) = Self::read_opts(paths, sync_first)?;
        let (seed, public) = omacloud_core::inbox::session_key();
        let until = (std::time::SystemTime::now() + valid)
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        code.upload = Some(UploadKey {
            inbox: omacloud_core::Inbox::beside(&config.repo)?.prefix().to_string(),
            seed: URL_SAFE_NO_PAD.encode(seed),
            endorsement: engine.endorse_upload_key(&public, until),
        });
        Ok((config, code))
    }

    fn of(paths: &Paths) -> Result<(Config, Self)> {
        let (config, _, code) = Self::read_opts(paths, true)?;
        Ok((config, code))
    }

    fn of_fast(paths: &Paths) -> Result<(Config, Self)> {
        let (config, _, code) = Self::read_opts(paths, false)?;
        Ok((config, code))
    }

    fn read_opts(paths: &Paths, sync_first: bool) -> Result<(Config, Engine, Self)> {
        let config = load(paths)?;
        let mut e = engine(paths, &config)?;
        if sync_first {
            e.sync()?; // pick up any key rotation first
        }
        let (spec, secret, _) = e.repository()?;
        if !spec.supports_web_link() && !spec.is_gdrive() {
            return Err(not_in_a_browser(&spec).into());
        }
        let opt = |k: &str| spec.options.get(k).cloned().unwrap_or_default();
        let dropbox = spec.is_dropbox().then(|| DropboxKey {
            app_key: opt("client_id"),
            refresh_token: opt("refresh_token"),
            root: opt("root"),
        });
        let gdrive = spec.is_gdrive().then(|| GdriveKey {
            client_id: opt("client_id"),
            client_secret: opt("client_secret"),
            refresh_token: opt("refresh_token"),
            root: opt("root"),
            token_url: opt("token_url"),
            api_url: opt("api_url"),
        });
        let code = Self {
            v: 2,
            endpoint: opt("endpoint"),
            bucket: opt("bucket"),
            root: opt("root").trim_matches('/').to_string(),
            region: opt("region"),
            key: opt("access_key_id"),
            secret: opt("secret_access_key"),
            master: serde_json::to_value(&secret.key)?,
            dropbox,
            gdrive,
            upload: None,
        };
        Ok((config, e, code))
    }

    fn encode(&self) -> Result<String> {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        Ok(format!(
            "{}{}",
            Self::PREFIX,
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?)
        ))
    }
}

/// How long a web link opens anything.
const WEB_LINK_VALID: Duration = Duration::from_secs(300);

/// What storage an account can't open in a browser, or not with a web link,
/// is told.
fn not_in_a_browser(spec: &RepoSpec) -> CliError {
    if spec.is_gdrive() {
        fail::unsupported(
            "a web link needs a bucket or a Dropbox: Google Drive gives no address a browser reads without signing in",
        )
        .hint("run `omacloud web code`, and paste the code it prints at omacloud.computer")
    } else {
        fail::unsupported("Omacloud in a browser reads a bucket, a Dropbox or a Google Drive")
            .hint("this account's files are in none of them; on a computer, they are in the folders that sync")
    }
}

/// Where Omacloud in a browser is served; `OMACLOUD_WEB_URL` names another
/// copy of the page, for trying one.
fn web_page() -> String {
    std::env::var("OMACLOUD_WEB_URL").unwrap_or_else(|_| "https://omacloud.computer/".into())
}

/// The address a web link is: the browser page, and after the `#`,
/// which a browser keeps to itself, the seed and where the sealed web code
/// waits. `OMACLOUD_WEB_URL` names another copy of the page, for trying one.
fn web_link(seed: &[u8], address: &str) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let page = web_page();
    // the address in base64 too: whatever passes the link along (a camera
    // app, a chat) then has nothing in it to re-encode, which would break
    // the address's signature
    format!(
        "{page}#link={}.{}",
        URL_SAFE_NO_PAD.encode(seed),
        URL_SAFE_NO_PAD.encode(address)
    )
}

/// `text` as a QR code in half-height blocks, black on white whatever the
/// terminal's colours, or `None` if this terminal is too narrow for it: a
/// wrapped code reads as nothing.
fn qr_for_terminal(text: &str) -> Option<String> {
    const MARGIN: usize = 2;
    let code = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::L).ok()?;
    let width = code.width();
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // stderr is where it's drawn
    let columns = if unsafe { libc::ioctl(2, libc::TIOCGWINSZ, &raw mut size) } == 0 && size.ws_col > 0 {
        usize::from(size.ws_col)
    } else {
        80
    };
    if width + 2 * MARGIN > columns {
        return None;
    }
    let colors = code.to_colors();
    let side = width + 2 * MARGIN;
    let dark = |x: usize, y: usize| {
        (MARGIN..MARGIN + width).contains(&x)
            && (MARGIN..MARGIN + width).contains(&y)
            && colors[(y - MARGIN) * width + (x - MARGIN)] == qrcode::Color::Dark
    };
    let mut out = String::new();
    for y in (0..side).step_by(2) {
        out.push_str("\x1b[30;107m");
        for x in 0..side {
            out.push(match (dark(x, y), dark(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push_str("\x1b[0m\n");
    }
    Some(out)
}

/// Until Enter (or the terminal going away), SIGINT/SIGTERM, or `at_most`.
/// Call [`signals::block_signals`] before starting threads so Ctrl-C wakes this
/// and lets the caller clean up.
fn wait_for_enter(at_most: Duration) {
    let (done, wait) = std::sync::mpsc::channel();
    _ = std::thread::spawn(move || {
        let mut line = String::new();
        _ = std::io::stdin().read_line(&mut line);
        _ = done.send(());
    });
    let deadline = Instant::now() + at_most;
    loop {
        if wait.try_recv().is_ok() {
            return;
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return;
        };
        if signals::signalled(left.min(Duration::from_millis(200))) {
            return;
        }
    }
}

/// Switch this device to a newer bucket key, if one was published. Returns
/// `true` when the key switched (so the daemon restarts into it immediately).
fn follow_bucket_key(paths: &Paths, e: &mut Engine) -> Result<bool> {
    let mut config = load(paths)?;
    let (seq, switched) = match e.key_change_since(config.bucket_key_seq)? {
        KeyChange::None => return Ok(false),
        KeyChange::CaughtUp(seq) => (seq, false),
        KeyChange::Switch(seq, key) => {
            config.repo.set_key(&key);
            info!("switched to bucket key {seq}");
            (seq, true)
        }
    };
    // said first: said and not saved, it's only said again
    e.ack_bucket_key(seq)?;
    config.bucket_key_seq = seq;
    save(paths, &config)?;
    Ok(switched)
}

fn engine(paths: &Paths, config: &Config) -> Result<Engine> {
    let signing = load_or_create_key(&paths.device_key())?;
    // an account in a folder whose drive isn't there: opening it would make
    // an empty one where the drive mounts, on this computer's own disk
    if config.coordinator != BUCKET && !Path::new(&config.coordinator).join("account.json").exists() {
        return Err(
            fail::unavailable(format!("the account's folder isn't there: {}", config.coordinator))
                .hint("plug in or mount the drive it's on")
                .into(),
        );
    }
    let coord = coordinator(config)?;
    let mut repo = config.repo.clone();
    config.limits.apply(&mut repo);
    let setup = Setup {
        device: config.device.clone(),
        folder: config.folder.clone(),
        repo,
        signing,
        root: config.root.clone(),
        state_path: Some(paths.state()),
        settings: if config.settings {
            let home = home_dir()?;
            let merged = paths.data.join("merged");
            // Chromium's profiles and the saved Wi-Fi networks merge too
            let mut groups: Vec<Arc<dyn omacloud_core::merged::Group>> =
                omacloud_core::chromium::Chromium::for_home(&home, &merged.join("scratch"))
                    .into_iter()
                    .map(|c| Arc::new(c) as Arc<dyn omacloud_core::merged::Group>)
                    .collect();
            let manifest = Manifest::load()?
                .skipping(&config.settings_skip)
                .keeping(&config.files_chosen(Choice::Backup))
                .sharing(&config.files_chosen(Choice::Sync))
                .leaving_out(&config.files_chosen(Choice::Off));
            groups.push(Arc::new(
                omacloud_core::agents::Agents::new(&home).with_manifest(manifest.clone()),
            ));
            let omarchy =
                std::env::var_os("OMARCHY_PATH").map_or_else(|| PathBuf::from("/usr/share/omarchy"), PathBuf::from);
            groups.push(Arc::new(omacloud_core::theme::Theme::for_home(&home, &omarchy)));
            let user = std::env::var("USER").unwrap_or_default();
            groups.push(Arc::new(omacloud_core::wifi::Wifi::new(Box::new(
                omacloud_core::wifi::Nmcli::new(&user),
            ))));
            groups.retain(|g| !config.settings_skip.contains(g.name()));
            Some(SettingsSetup {
                home,
                manifest,
                backups: paths.data.join("settings"),
                packages: paths.data.join("packages"),
                secrets: paths.data.join("secrets"),
                merged,
                groups,
                defaults: Some(omarchy.join("config")),
            })
        } else {
            None
        },
        choices: Some(paths.data.join("choices")),
        folders: Some(omacloud_core::Folders {
            add: config.folders.add.clone(),
            skip: config.folders.skip.clone(),
            local_names: xdg_names(&config.folder),
            exclude: config.folders.exclude.clone(),
            include_held: config.folders.include_held.clone(),
        }),
    };
    let mut e = Engine::new(setup, coord)?;
    match fs::read_to_string(paths.ignore()) {
        Ok(text) => e.set_ignore_rules(text.lines().map(str::to_string).collect()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).context("reading ignore rules"),
    }
    Ok(e)
}

impl Config {
    /// The settings files chosen as `choice` here.
    fn files_chosen(&self, choice: Choice) -> std::collections::BTreeSet<PathBuf> {
        self.settings_files
            .iter()
            .filter(|(_, c)| **c == choice)
            .map(|(p, _)| p.clone())
            .collect()
    }

    fn keep_days(&self) -> u32 {
        self.keep_days.unwrap_or(omacloud_core::VERSIONS_KEPT_DAYS)
    }

    fn versions_kept(&self) -> Duration {
        Duration::from_secs(u64::from(self.keep_days()) * 86_400)
    }
}

fn already_set_up(paths: &Paths) -> CliError {
    CliError::new(
        "already_set_up",
        Kind::Usage,
        format!("{} exists; this device is already set up", paths.config.display()),
    )
    .hint("Try: omacloud status  (or pass `--config <path>` to set up a second account)")
}

/// Refuse where a new account's recovery code wouldn't be shown to anyone.
fn need_terminal_for_recovery_code() -> Result<(), CliError> {
    if output::to_terminal(mode()) {
        Ok(())
    } else {
        Err(fail::terminal_required("the new account's recovery code"))
    }
}

/// Where `init` was told to set up.
struct InitTarget {
    coordinator: String,
    repo: RepoSpec,
    coordination_bucket: Option<String>,
    /// The account a join code named, which the bucket must hold.
    account: Option<String>,
    /// The account's key at omacloud.computer, when a join code carried it.
    site_key: Option<String>,
}

/// A bucket, unless a shared directory is given (development).
fn init_target(
    coordinator: Option<String>,
    repo: Option<String>,
    bucket: &BucketArgs,
    join_code: Option<&str>,
    recovering: bool,
    // the key's secret, when the site made the key (`hosted`)
    key_secret: Option<String>,
) -> Result<InitTarget> {
    if let Some(dir) = coordinator {
        if join_code.is_some() {
            return Err(fail::usage("a join code is for a bucket, not a shared directory")
                .hint("Try: omacloud init  (with OMACLOUD_JOIN_CODE set and no --coordinator)")
                .into());
        }
        if bucket.given() {
            return Err(fail::usage("a bucket needs no --coordinator")
                .hint("Try: omacloud init --help")
                .into());
        }
        return Ok(InitTarget {
            coordinator: absolute(Path::new(&dir))?.to_string_lossy().into_owned(),
            repo: RepoSpec {
                repository: repo.unwrap_or_default(),
                options: BTreeMap::new(),
            },
            coordination_bucket: None,
            account: None,
            site_key: None,
        });
    }
    if repo.is_some() {
        return Err(fail::usage("--repo goes with --coordinator; a bucket needs neither")
            .hint("Try: omacloud init --help")
            .into());
    }
    if let Some(base) = bucket.folder()? {
        if join_code.is_some() {
            return Err(
                fail::usage("a join code is for a bucket; a folder is joined by naming it again")
                    .hint("Try: omacloud init --provider folder --path <dir>  (without OMACLOUD_JOIN_CODE)")
                    .into(),
            );
        }
        return Ok(InitTarget {
            coordinator: base.join("coordination").to_string_lossy().into_owned(),
            repo: RepoSpec {
                repository: base.join("repo").to_string_lossy().into_owned(),
                options: BTreeMap::new(),
            },
            coordination_bucket: None,
            account: None,
            site_key: None,
        });
    }
    if let Some(code) = join_code {
        if bucket.given() {
            return Err(fail::usage("a join code says where the bucket is already")
                .hint("Try: OMACLOUD_JOIN_CODE=... omacloud init  (without --provider/--bucket)")
                .into());
        }
        let joined = JoinCode::parse(code).ok_or_else(|| {
            fail::setup("join_code_rejected", "that join code is damaged").hint(
                "Copy the whole code again from `omacloud devices join-code` on an approved device, then Try: omacloud init",
            )
        })?;
        return Ok(InitTarget {
            coordinator: BUCKET.to_string(),
            repo: joined.repo,
            coordination_bucket: joined.coordination_bucket,
            account: Some(joined.account),
            site_key: joined.site_key,
        });
    }
    let mut repo = bucket.repo()?;
    if !recovering {
        need_terminal_for_recovery_code()?;
    }
    if repo.is_dropbox() {
        let refresh = dropbox::authorize()?;
        _ = repo.options.insert("refresh_token".into(), refresh);
    } else if repo.is_gdrive() {
        let client_id = repo.options.get("client_id").cloned().unwrap_or_default();
        let client_secret = repo.options.get("client_secret").cloned().unwrap_or_default();
        let token_url = repo.options.get("token_url").cloned();
        let refresh = gdrive::authorize(&client_id, &client_secret, token_url.as_deref())?;
        _ = repo.options.insert("refresh_token".into(), refresh);
    } else {
        let secret = match key_secret {
            Some(secret) => secret,
            None => read_key_secret()?,
        };
        _ = repo.options.insert("secret_access_key".into(), secret);
    }
    Ok(InitTarget {
        coordinator: BUCKET.to_string(),
        repo,
        coordination_bucket: bucket.coordination_bucket.clone(),
        account: None,
        site_key: None,
    })
}

/// The plans with storage at Omacloud, and what the site's payment page
/// charges for each (monthly, yearly).
const STORAGE_PLANS: [(&str, &str, &str, &str); 2] =
    [("100gb", "100 GB", "$3.99", "$39"), ("500gb", "500 GB", "$9.99", "$99")];

/// "1 GB", "1.2 GB": a size the way the site's plans say theirs.
fn gigabytes(bytes: f64) -> String {
    format!("{} GB", (bytes / 1e8).round() / 10.0)
}

/// What makes room in full storage at Omacloud on `plan`, as the site names it.
fn more_room(plan: &str) -> &'static str {
    match plan {
        "free" => "`omacloud plan 100gb` makes room: 100 GB for $3.99 a month ($39 a year with `--yearly`)",
        "100gb" => "`omacloud plan 500gb` makes room: 500 GB for $9.99 a month ($99 a year with `--yearly`)",
        _ => "deleting files makes room once their versions are 30 days old",
    }
}

fn storage_plan(name: Option<&str>) -> Result<(&'static str, &'static str, &'static str, &'static str), CliError> {
    let name = name.unwrap_or(STORAGE_PLANS[0].0);
    STORAGE_PLANS
        .into_iter()
        .find(|(plan, ..)| *plan == name)
        .ok_or_else(|| fail::usage(format!("no plan is called {name}")).hint("`--plan 100gb` or `--plan 500gb`"))
}

fn plan_terms(monthly: &'static str, yearly_price: &'static str, yearly: bool) -> (&'static str, &'static str) {
    if yearly {
        (yearly_price, "year")
    } else {
        (monthly, "month")
    }
}

/// Storage Omacloud runs (`--provider omacloud`): the site makes a bucket
/// for this account and a key to it alone, free up to its quota. With a plan
/// named, once the subscription is paid for, which this waits for. From
/// there it's a bucket like any other: the arguments naming it, its key's
/// secret, and this account's key at the site. With a recovery code, that key
/// is the one the account left sealed at the site when it was made, and the
/// bucket the one it had.
fn hosted(
    paths: &Paths,
    given: &BucketArgs,
    plan_name: Option<&str>,
    yearly: bool,
    recovery: Option<&str>,
) -> Result<(BucketArgs, String, plan::Plan, (String, u64))> {
    if given.bucket.is_some()
        || given.access_key_id.is_some()
        || given.endpoint.is_some()
        || given.region.is_some()
        || given.account.is_some()
        || given.root.is_some()
        || given.coordination_bucket.is_some()
    {
        return Err(fail::usage("storage at Omacloud takes no bucket or key: the site makes them").into());
    }
    let paying = plan_name.map(|name| storage_plan(Some(name))).transpose()?;
    if recovery.is_none() {
        need_terminal_for_recovery_code()?;
    }
    let plan = match recovery {
        Some(code) => {
            let root =
                omacloud_core::devices::root_key(code).map_err(|e| fail::recovery_code_rejected(format!("{e:#}")))?;
            let sealed = plan::Plan::left_for_recovery(&public_hex(&root))?.ok_or_else(|| {
                fail::setup(
                    "no_account",
                    "omacloud.computer keeps no storage for that recovery code",
                )
                .hint("a subscription that ended holding more than the free 1 GB took its storage with it")
            })?;
            let key: String = omacloud_core::epoch::open(&root, &sealed)
                .map_err(|e| fail::recovery_code_rejected(format!("{e:#}")))?;
            plan::Plan::adopt(&paths.subscription(), &key)?
        }
        None => plan::Plan::make(&paths.subscription())?,
    };
    fs::write(paths.subscribing(), "")?;
    if let Some((name, size, monthly, yearly_price)) = paying
        && plan.storage_paid() == 0
    {
        if recovery.is_some() {
            return Err(
                fail::setup("not_subscribed", "that account's subscription isn't paid for")
                    .hint("`omacloud plan 100gb` starts one again, or leave out --plan for the free 1 GB")
                    .into(),
            );
        }
        let (price, period) = plan_terms(monthly, yearly_price, yearly);
        let url = plan.subscribe_url_for(name, yearly);
        eprintln!(
            "Storage at Omacloud: {size} + 24/7 hosted remote MCP for {price} a {period}, paid through Stripe \
             (first 14 days free for new subscribers). It renews each {period} until you end it. If it ends while \
             the storage holds more than the free 1 GB, what is stored there is deleted: `omacloud export --to` \
             copies it to storage of your own first.\n\nOpen this to subscribe, and setting up goes on by \
             itself:\n\n     {url}\n"
        );
        // the window runs this too, with nobody reading the terminal
        if loopback::on_desktop() {
            loopback::open_browser(&url);
        }
        let asked = Instant::now();
        while plan.storage_paid() == 0 {
            if asked.elapsed() > Duration::from_secs(30 * 60) {
                return Err(
                    fail::setup("not_subscribed", "the subscription wasn't paid for in half an hour")
                        .hint("run this again once it is")
                        .into(),
                );
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    }
    let made = plan.storage()?;
    let said = |name| answered(&made, name);
    let args = BucketArgs {
        provider: Some(Provider::S3),
        endpoint: Some(said("endpoint")?),
        region: Some(said("region")?),
        bucket: Some(said("bucket")?),
        access_key_id: Some(said("access_key_id")?),
        ..BucketArgs::default()
    };
    let secret = said("secret_access_key")?;
    let made_plan = made["plan"].as_str().unwrap_or("free").to_string();
    let made_quota = made["quota"].as_f64().unwrap_or(0.0).max(0.0) as u64;
    if made_plan == "free" {
        eprintln!(
            "Storage at Omacloud is free up to {}. For more, `omacloud plan 100gb` is 100 GB for $3.99 \
             a month.",
            gigabytes(made_quota as f64)
        );
    }
    // a key Cloudflare just made is refused for a while: wait until the
    // storage takes it, rather than fail the setup on it
    let mut repo = args.repo()?;
    _ = repo.options.insert("secret_access_key".into(), secret.clone());
    let coord = BucketCoordinator::beside(&repo, None)?;
    let made_at = Instant::now();
    let mut said_so = false;
    loop {
        match coord.anchor() {
            Ok(_) => break,
            Err(e) if key_refused(&e) && made_at.elapsed() < Duration::from_secs(300) => {
                if !std::mem::replace(&mut said_so, true) {
                    eprintln!("Waiting for the new storage to be ready, which takes a minute or two...");
                }
                std::thread::sleep(Duration::from_secs(5));
            }
            Err(e) => return Err(given_key_refused(e)),
        }
    }
    Ok((args, secret, plan, (made_plan, made_quota)))
}

/// Write how full storage at Omacloud is, for `status` and the app to read without contacting the site.
fn save_storage_standing(paths: &Paths, used: u64, quota: u64, plan: &str) -> Result<()> {
    let standing = json!({ "used": used, "quota": quota, "plan": plan });
    write_private(&paths.storage_standing(), standing.to_string().as_bytes())
}

/// Ask omacloud.computer how full hosted storage is now and save it for `status` and the app. Best effort.
fn refresh_storage_standing(paths: &Paths) {
    if !paths.hosted().exists() {
        return;
    }
    let Some(plan) = plan::Plan::read(&paths.subscription()) else {
        return;
    };
    let Ok(said) = plan.storage_standing() else {
        return;
    };
    let used = said["used"].as_f64().unwrap_or(0.0).max(0.0) as u64;
    let quota = said["quota"].as_f64().unwrap_or(0.0).max(0.0) as u64;
    let name = said["plan"].as_str().unwrap_or("free");
    if name != "free" && fs::read_to_string(paths.subscribing()).ok().as_deref() == Some("upgrading") {
        _ = fs::write(paths.subscribing(), "");
    }
    _ = save_storage_standing(paths, used, quota, name);
}

/// The kind of storage `repo` is: `dropbox`, `gdrive`, `bucket` or `path`.
fn storage_kind(repo: &RepoSpec) -> &'static str {
    if repo.is_dropbox() {
        "dropbox"
    } else if repo.is_gdrive() {
        "gdrive"
    } else if repo.is_remote() {
        "bucket"
    } else {
        "path"
    }
}

/// What the site gave as `name`, in its answer `made`.
fn answered(made: &Value, name: &str) -> Result<String> {
    made[name]
        .as_str()
        .map(str::to_string)
        .with_context(|| format!("omacloud.computer gave no {name}"))
}

/// Leave this account's key at the site with the site, sealed so only the
/// account's recovery code opens it; noted once it's there.
fn leave_for_recovery(paths: &Paths, plan: &plan::Plan) -> Result<()> {
    let root = load(paths)?.root;
    let sealed = omacloud_core::epoch::seal(&root, &plan.key().to_string())?;
    plan.leave_for_recovery(&root, &sealed)?;
    fs::write(paths.recovery_left(), "")?;
    Ok(())
}

/// The storage's key in `config`, as a key record carries it.
fn bucket_key_of(config: &Config) -> Option<Credentials> {
    let options = &config.repo.options;
    Some(Credentials::S3 {
        access_key_id: options.get("access_key_id")?.clone(),
        secret_access_key: options.get("secret_access_key")?.clone(),
    })
}

/// Leave the storage's `key` with the site that runs it, sealed to the
/// account's computers: what one whose key was taken back gets in with.
fn leave_key(plan: &plan::Plan, e: &Engine, key: &Credentials) -> Result<()> {
    let Credentials::S3 { access_key_id, .. } = key else {
        return Ok(());
    };
    plan.leave_key(access_key_id, &serde_json::to_string(&e.seal_bucket_key(key)?)?)
}

/// A key storage at Omacloud refuses: the account's newest, as another of
/// its computers left it with the site, or else a new one, left there in
/// turn for the others. `true` once the config has it. Storage still well
/// over its plan gets no new key: a subscription is what gives one.
fn regain_hosted_key(paths: &Paths, e: &Engine) -> Result<bool> {
    let Some(plan) = plan::Plan::read(&paths.subscription()) else {
        return Ok(false);
    };
    let mut config = load(paths)?;
    let left = plan.storage_standing()?["record"].as_str().map(|record| {
        serde_json::from_str(record)
            .map_err(anyhow::Error::from)
            .and_then(|record| e.open_bucket_key(&record))
    });
    let key = match left {
        // this one: a key Cloudflare just made is refused for a while
        Some(Ok(key)) if Some(&key) == bucket_key_of(&config).as_ref() => return Ok(false),
        Some(Ok(key)) => key,
        left => {
            if let Some(Err(err)) = left {
                info!("the key another computer left doesn't open here: {err:#}");
            }
            let made = plan.storage()?;
            let key = Credentials::S3 {
                access_key_id: answered(&made, "access_key_id")?,
                secret_access_key: answered(&made, "secret_access_key")?,
            };
            if let Err(err) = leave_key(&plan, e, &key) {
                warn!("leaving the new key for the other computers: {err:#}");
            }
            key
        }
    };
    config.repo.set_key(&key);
    save(paths, &config)?;
    info!("this computer has a key to the storage again");
    Ok(true)
}

/// Starts the packaged unit now, for this session: it starts at login by
/// itself for a user with a config. False where there's no unit or no user
/// systemd to ask.
fn start_unit() -> bool {
    std::process::Command::new("systemctl")
        .args(["--user", "start", "omacloud"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Hosted storage state written during `init` BEFORE the systemd daemon starts
/// so the daemon's first loop sees `hosted`, `subscription.key`, `subscribing`,
/// and initial `storage.json` right away.
struct HostedInit<'a> {
    site_key: Option<&'a str>,
    is_hosted: bool,
    initial: Option<(&'a str, u64)>,
    recovering: bool,
}

fn write_hosted_markers(paths: &Paths, hosted: &HostedInit<'_>) {
    if let Some(key) = hosted.site_key {
        _ = plan::Plan::adopt(&paths.subscription(), key);
        _ = fs::write(paths.subscribing(), "");
    }
    if hosted.is_hosted || hosted.site_key.is_some() {
        _ = fs::write(paths.hosted(), "");
        if let Some((plan_name, quota)) = hosted.initial {
            if hosted.recovering {
                refresh_storage_standing(paths);
            } else if quota > 0 {
                _ = save_storage_standing(paths, 0, quota, plan_name);
            }
        } else {
            refresh_storage_standing(paths);
        }
    }
}

/// `account`: the account a join code named, which the bucket must hold.
fn init(
    paths: &Paths,
    config: Config,
    recovery: Option<String>,
    account: Option<String>,
    hosted: &HostedInit<'_>,
) -> Out {
    init_with_starter(paths, config, recovery, account, hosted, start_unit)
}

fn init_with_starter(
    paths: &Paths,
    mut config: Config,
    recovery: Option<String>,
    account: Option<String>,
    hosted: &HostedInit<'_>,
    starter: impl FnOnce() -> bool,
) -> Out {
    // the refusals that need no account come before anything is made here:
    // no folder, device key or coordination skeleton is left behind. A
    // shared directory is only looked at, as opening it makes its skeleton
    if config.coordinator != BUCKET && !Path::new(&config.coordinator).join("account.json").exists() {
        if config.repo.repository.is_empty() {
            return Err(fail::usage("creating an account needs --repo")
                .hint("run `omacloud init --help`")
                .into());
        }
        need_terminal_for_recovery_code()?;
    }
    let coord = coordinator(&config)?;
    let anchor = anchor_of(coord.as_ref())?;
    let creating = anchor.is_none();
    if creating && (recovery.is_some() || account.is_some()) {
        return Err(fail::setup("no_account", "this storage has no account in it")
            .hint("check that it's the bucket, Dropbox or Google Drive the code is for")
            .into());
    }
    if let (Some(anchor), Some(code)) = (&anchor, &recovery) {
        let root = omacloud_core::devices::root_key(code).ok().map(|k| public_hex(&k));
        if root.as_deref() != Some(anchor.root.as_str()) {
            return Err(fail::recovery_code_rejected("that recovery code doesn't belong to this account").into());
        }
    }
    if let (Some(anchor), Some(account)) = (&anchor, &account)
        && anchor.root != *account
    {
        return Err(fail::setup(
            "join_code_rejected",
            "this bucket holds another account than the join code's",
        )
        .into());
    }
    // creating an account shows its recovery code and password once: only
    // to a terminal
    if creating {
        need_terminal_for_recovery_code()?;
        check_bucket(coord.as_ref())?;
    }
    create_private_dir(&paths.data)?;
    let signing = load_or_create_key(&paths.device_key())?;
    let me = fingerprint(&public_hex(&signing));
    fs::create_dir_all(&config.folder)?;

    let mut out = String::new();
    let how = if creating {
        let created = account::create(coord.as_ref(), &config.repo, &signing, &config.device)?;
        config.root = created.root;
        let place = if config.repo.is_dropbox() {
            "in your Dropbox".to_string()
        } else if config.repo.is_gdrive() {
            "in your Google Drive".to_string()
        } else {
            config
                .repo
                .options
                .get("bucket")
                .map_or_else(|| config.repo.repository.clone(), |b| format!("in bucket {b}"))
        };
        say!(
            out,
            "created repository and account {}\n\n\
             account id: {}\n\n\
             recovery code: {}\n\n\
             Write it down and keep it offline. It is shown once. With it you can add a\n\
             device when no other device is at hand, and recover the account; without\n\
             it and without a device, the data is gone.\n\n\
             repository password (for leaving omacloud, also in `omacloud export`): {}\n\n\
             Other computers join with a code from `omacloud devices join-code`.",
            place,
            config.root,
            created.recovery_code,
            created.password
        );
        "created"
    } else if let Some(code) = recovery {
        config.root = account::join_with_recovery(coord.as_ref(), &code, &signing, &config.device)?;
        say!(out, "joined the account with the recovery code");
        "joined_with_recovery_code"
    } else {
        config.root = account::request(coord.as_ref(), &signing, &config.device)?;
        say!(
            out,
            "asked to join the account\n\n\
             this device's fingerprint: {me}\n\n\
             On a device that already syncs, run `omacloud devices` and check that it\n\
             shows the same fingerprint, then `omacloud devices approve {me}`."
        );
        "asked_to_join"
    };
    save(paths, &config)?;
    // Write hosted markers and initial storage standing BEFORE starting the daemon
    // so its first pass sees `hosted` and `storage.json` immediately.
    write_hosted_markers(paths, hosted);
    say!(out, "\naccount root: {}", fingerprint(&config.root));
    if paths.is_default() {
        if starter() {
            say!(out, "\nsyncing from now on (systemd user unit omacloud)");
        } else {
            say!(out, "\nstart syncing now: systemctl --user start omacloud");
        }
    }
    let summary = match how {
        "created" => "created the account".to_string(),
        "asked_to_join" => format!("asked to join; approve fingerprint {me} on a computer that syncs"),
        _ => "joined the account".to_string(),
    };
    let data = json!({
        "result": how,
        "device": config.device,
        "fingerprint": me,
        "account": config.root,
        "account_fingerprint": fingerprint(&config.root),
        "approved": how != "asked_to_join",
    });
    Ok(Response::new(data, summary).human(out.trim_end()))
}

fn main() -> std::process::ExitCode {
    // printing into a closed pipe (`omacloud devices | head`) ends quietly.
    // Not through SIGPIPE: a network connection the provider closed is a
    // broken pipe too, and the default disposition would kill the daemon on
    // its next request instead of letting it retry.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("");
        if message.contains("failed printing to stdout") && message.contains("Broken pipe") {
            std::process::exit(0);
        }
        default_hook(info);
    }));
    let cli = match output::parse_with::<Cli>(suggest_usage_hint) {
        Ok(cli) => cli,
        Err(code) => return code.into(),
    };
    let daemon = matches!(
        cli.cmd,
        Cmd::Watch { .. }
            | Cmd::Mcp {
                action: McpCmd::Serve { .. }
            }
    );
    // the daemon's stdout and stderr are its journal: text, unless asked
    let mode = if daemon { cli.out.asked_mode() } else { cli.out.mode() };
    _ = MODE.set(mode);
    // a program reading the output gets warnings, not progress; the
    // daemon's journal gets both.
    let filter = if mode.is_machine() && !daemon {
        "warn"
    } else {
        "info,rustic_core=warn"
    };
    logger::init(filter);
    if let Some(home) = agent_skill::home()
        && skill_opted_in(&home)
    {
        agent_skill::refresh(&home, &SKILL);
    }
    if let Cmd::Watch { poll } = cli.cmd {
        // block SIGINT/SIGTERM before spawning any threads so clean stops
        // unwind through `Bar::drop` and update `bar.json`
        signals::block_signals();
        // the daemon: systemd acts on these exit codes (contrib/omacloud.service)
        let ended = Paths::new(cli.config).and_then(|paths| watch(&paths, &load(&paths)?, Duration::from_secs(poll)));
        match ended {
            Ok(Ended::Interrupted) => return std::process::ExitCode::SUCCESS,
            Ok(Ended::Upgraded) => std::process::exit(UPGRADED),
            // the account stopped (this device was removed): a human looks
            Ok(Ended::Stopped) => std::process::exit(2),
            Err(e) => {
                let e = fail::classify(&e);
                // set up on storage that's gone, or for one whole folder:
                // restarting won't help
                let stop = e.code == "storage_gone" || e.code == "whole_folder";
                e.report(mode);
                std::process::exit(if stop { 2 } else { 1 })
            }
        }
    }
    let code = match run(cli) {
        Ok(response) => response.print(mode),
        Err(e) => fail::classify(&e).report(mode),
    };
    code.into()
}

/// Asks before something that can't be undone, where someone can answer;
/// elsewhere `--yes` is needed and `retry_cmd` names the exact command to run
/// after owner confirmation.
fn confirm_cmd(yes: bool, what: &str, question: &str, retry_cmd: &str) -> Result<()> {
    if yes {
        return Ok(());
    }
    if !output::interactive(mode()) {
        return Err(fail::confirmation_required_with(what, retry_cmd).into());
    }
    eprint!("{question} [y/N] ");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    if matches!(line.trim(), "y" | "Y" | "yes") {
        Ok(())
    } else {
        Err(
            CliError::new("cancelled", Kind::Error, "cancelled; nothing was changed")
                .hint(format!("Try: {retry_cmd}"))
                .into(),
        )
    }
}

fn skill(action: Option<SkillCmd>) -> Out {
    let Some(action) = action else {
        return Ok(Response::new(
            json!({ "name": SKILL.name, "body": SKILL.body }),
            "the omacloud agent skill",
        )
        .human(SKILL.body.trim_end()));
    };
    let home = agent_skill::home().context("no home directory to install the skill into")?;
    let (out, done) = match action {
        SkillCmd::Install => {
            let out = agent_skill::install(&home, &SKILL)?;
            record_skill_opt_in(&home)?;
            (out, "Installed")
        }
        SkillCmd::Remove => {
            clear_skill_opt_in(&home)?;
            (agent_skill::remove(&home, &SKILL)?, "Removed")
        }
    };
    let mut text = String::new();
    for p in &out.paths {
        say!(text, "{done} {}", p.display());
    }
    for n in &out.notices {
        say!(text, "{n}");
    }
    let summary = if out.paths.is_empty() && out.notices.is_empty() {
        "Nothing to do.".to_string()
    } else {
        format!("{done} {} paths", out.paths.len())
    };
    let data = json!({ "paths": out.paths, "notices": out.notices });
    Ok(Response::new(data, summary.clone()).human(if text.is_empty() { summary } else { text }))
}

fn normalize_mcp_pair_code(raw: &str) -> Option<String> {
    const ALPHABET: &str = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if cleaned.len() != 8 || !cleaned.chars().all(|c| ALPHABET.contains(c)) {
        return None;
    }
    Some(cleaned)
}

fn run_mcp(paths: &Paths, action: McpCmd) -> Out {
    let omacloud_cfg = (!paths.is_default()).then(|| paths.config.clone());
    let mcp_paths = mcp::McpPaths::new(&paths.data, omacloud_cfg);
    match action {
        McpCmd::Approve {
            code,
            read_only,
            folders,
        } => {
            if !output::to_terminal(mode()) {
                return Err(fail::terminal_required("approving an AI app (it opens your files)").into());
            }
            let raw_code = match code {
                Some(c) => c,
                None => {
                    use std::io::Write as _;
                    print!("Code from your browser (e.g. K7M4-P9X2): ");
                    std::io::stdout().flush()?;
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line
                }
            };
            let normalized = normalize_mcp_pair_code(&raw_code).ok_or_else(|| {
                fail::usage("enter the 8-character code shown in your browser (e.g. K7M4-P9X2)")
                    .hint("Try: omacloud mcp approve <XXXX-XXXX>")
            })?;
            let formatted = format!("{}-{}", &normalized[..4], &normalized[4..]);
            eprintln!("Approving {formatted}…");
            let repo = load(paths)?.repo;
            let include_write = !read_only && repo.supports_web_link();
            let (_, web_code) = if include_write {
                WebCode::with_upload_fast(paths, MCP_UPLOAD_KEY_VALID)?
            } else {
                WebCode::of_fast(paths)?
            };
            let encoded = web_code.encode()?;
            let site = plan::site();
            let client = loopback::http_client(Duration::from_secs(45))?;
            let body = serde_json::json!({
                "code": normalized,
                "credential": encoded,
                "read_only": read_only,
                "folders": folders,
            })
            .to_string();
            let auth_header = plan::Plan::read(&paths.subscription()).map(|p| format!("Bearer {}", p.key()));
            let mut headers = vec![("content-type", "application/json")];
            if let Some(ref auth) = auth_header {
                headers.push(("authorization", auth.as_str()));
            }
            let response = client
                .request(
                    "POST",
                    &format!("{site}/oauth/pair"),
                    &headers,
                    Some(body.as_bytes()),
                    None,
                    1024 * 1024,
                )
                .map_err(|e| fail::unavailable(format!("omacloud.computer didn't answer: {e:#}")))?;
            let status = response.status;
            let said: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
            if !response.is_success() {
                let msg = said["error_description"]
                    .as_str()
                    .or_else(|| said["error"].as_str())
                    .map_or_else(|| format!("omacloud.computer answered {status}"), str::to_string);
                if status == 402 {
                    return Err(fail::setup("not_subscribed", msg)
                        .hint(
                            "`omacloud plan 100gb` starts a 14-day free trial (100 GB + hosted remote MCP \
                             for $3.99/mo), or `omacloud mcp init --enable` runs locally for free",
                        )
                        .into());
                }
                return Err(if (400..500).contains(&status) {
                    fail::usage(msg).into()
                } else {
                    fail::unavailable(msg).into()
                });
            }
            let mut out = String::new();
            if said["purpose"].as_str() == Some("manage") {
                say!(out, "Opened Manage AI apps in your browser.");
            } else {
                let client_name = said["client_name"].as_str().unwrap_or("your AI app");
                let host = said["redirect_host"].as_str().unwrap_or("");
                let eff_ro = said["read_only"].as_bool().unwrap_or(!include_write);
                let eff_folders: Vec<&str> = said["folders"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let access = if eff_ro { "read-only" } else { "read + write" };
                let scope_note = if eff_folders.is_empty() {
                    "all synced folders".to_string()
                } else {
                    eff_folders.join(", ")
                };
                if host.is_empty() {
                    say!(out, "Approved {client_name}: {access}, {scope_note}.");
                } else {
                    say!(out, "Approved {client_name} ({host}): {access}, {scope_note}.");
                }
                say!(out, "Return to {client_name}. Revoke anytime at {site}/mcp/manage.");
            }
            Ok(Response::new(said, "approved AI app").human(out.trim_end()))
        }
        McpCmd::Code { read_only } => {
            if !output::to_terminal(mode()) {
                return Err(fail::terminal_required("a remote MCP connect code (it opens your files)").into());
            }
            let repo = load(paths)?.repo;
            let include_write = !read_only && repo.supports_web_link();
            let (_, code) = if include_write {
                WebCode::with_upload_for(paths, MCP_UPLOAD_KEY_VALID)?
            } else {
                WebCode::of(paths)?
            };
            let encoded = code.encode()?;
            let mut out = String::new();
            let mode_note = if include_write {
                "read + write (inbox write key valid 1 year)"
            } else {
                "read-only"
            };
            say!(out, "{encoded}");
            say!(out);
            say!(
                out,
                "Add {}mcp in Gemini, Claude, Codex, or ChatGPT, then paste this code to approve ({mode_note}).",
                web_page()
            );
            say!(
                out,
                "Works even when your computers are offline. Revoke anytime at {}mcp/manage.",
                web_page()
            );
            Ok(Response::new(Value::Null, "remote MCP code").human(out.trim_end()))
        }
        McpCmd::Init {
            bind,
            public_url,
            read_only,
            read_write,
            pair_only,
            enable,
        } => {
            if !pair_only && !output::to_terminal(mode()) {
                return Err(fail::terminal_required("the MCP access code").into());
            }
            let ro_opt = if read_only {
                Some(true)
            } else if read_write {
                Some(false)
            } else {
                None
            };
            let (cfg, passphrase) = mcp::init_mcp(&mcp_paths, bind, public_url, ro_opt, pair_only)?;
            let mut unit_path = None;
            if enable {
                unit_path = Some(mcp::install_systemd_unit(&mcp_paths)?);
                mcp::enable_systemd_unit()?;
            }
            let port = cfg.bind.rsplit_once(':').map_or("7432", |(_, p)| p);
            let endpoint = cfg
                .public_url
                .as_deref()
                .map(|u| format!("{u}/mcp"))
                .unwrap_or_else(|| "https://<your-tunnel-host>/mcp".to_string());
            let mut out = String::new();
            say!(out, "Omacloud MCP initialized.");
            say!(out);
            if let Some(code) = passphrase {
                say!(out, "Access code (save it now, or run `omacloud mcp pair` anytime):");
                say!(out, "  {code}");
            } else {
                say!(out, "Approval mode: one-time pairing codes only (`omacloud mcp pair`).");
            }
            say!(out);
            say!(out, "Listen:  http://{}", cfg.bind);
            say!(
                out,
                "Mode:    {}",
                if cfg.read_only {
                    "read-only"
                } else {
                    "read + write inside synced folders"
                }
            );
            if let Some(u) = &cfg.public_url {
                say!(out, "Public:  {u}/mcp");
            }
            if let Some(unit) = &unit_path {
                say!(out, "Service: started ({})", unit.display());
            } else {
                say!(out, "Run:     omacloud mcp serve   (or `omacloud mcp service install`)");
            }
            say!(out);
            say!(out, "Expose over HTTPS with a tunnel you control:");
            say!(out, "  Tailscale Funnel:  tailscale funnel --bg {port}");
            say!(
                out,
                "                     (if port 443 is busy: tailscale funnel --bg --https=8443 {port})"
            );
            say!(out, "  Cloudflare Tunnel: cloudflared tunnel --url http://{}", cfg.bind);
            say!(out);
            say!(
                out,
                "Then add {endpoint} in Gemini (gemini.google.com -> Settings -> Connected Apps -> Add a custom app) or Claude Connectors."
            );
            Ok(Response::new(
                json!({
                    "initialized": true,
                    "bind": cfg.bind,
                    "public_url": cfg.public_url,
                    "read_only": cfg.read_only,
                    "pair_only": pair_only,
                    "service_enabled": enable,
                }),
                "MCP initialized",
            )
            .human(out.trim_end()))
        }
        McpCmd::Serve {
            bind,
            public_url,
            read_only,
        } => {
            mcp::serve(mcp_paths, bind, public_url, read_only)?;
            Ok(Response::new(json!({ "stopped": true }), "MCP server stopped"))
        }
        McpCmd::Pair => {
            if !output::to_terminal(mode()) {
                return Err(fail::terminal_required("a one-time MCP pairing code").into());
            }
            let (code, expires_at) = mcp::create_pair_code(&mcp_paths)?;
            let mut out = String::new();
            say!(out, "One-time pairing code (valid 10 minutes):");
            say!(out, "  {code}");
            say!(out);
            say!(
                out,
                "Enter this code on the Omacloud approval page when connecting Gemini, Claude, or ChatGPT."
            );
            Ok(Response::new(json!({ "expires_at": expires_at }), "pairing code created").human(out.trim_end()))
        }
        McpCmd::Token { name, read_only } => {
            if !output::to_terminal(mode()) {
                return Err(fail::terminal_required("a personal MCP Bearer token").into());
            }
            let (raw, rec) = mcp::mint_static_token(&mcp_paths, &name, read_only)?;
            let mut out = String::new();
            say!(out, "Personal MCP Bearer token ({}, id {}):", rec.client_name, rec.id);
            say!(out, "  {raw}");
            say!(out);
            say!(
                out,
                "Use in header `Authorization: Bearer <token>`. Revoke anytime with `omacloud mcp revoke {}`.",
                rec.id
            );
            Ok(Response::new(
                json!({
                    "id": rec.id,
                    "name": rec.client_name,
                    "read_only": rec.read_only,
                    "expires_at": rec.access_expires_at,
                }),
                format!("created token {}", rec.id),
            )
            .human(out.trim_end()))
        }
        McpCmd::Status { limit } => {
            let Some(cfg) = mcp::load_config(&mcp_paths)? else {
                let msg = "MCP is not set up on this computer. Try: omacloud mcp init --pair-only --enable";
                return Ok(Response::new(json!({ "initialized": false }), "MCP not initialized").human(msg));
            };
            let state = mcp::load_state(&mcp_paths)?;
            let listening = mcp::is_listening(&cfg.bind);
            let total_clients = state.tokens.len();
            let shown_clients = bounded_len(total_clients, limit);
            let clients: Vec<Value> = state
                .tokens
                .iter()
                .take(shown_clients)
                .map(|t| {
                    json!({
                        "id": t.id,
                        "client_name": t.client_name,
                        "read_only": t.read_only || cfg.read_only,
                        "created_at": t.created_at,
                        "last_used_at": t.last_used_at,
                        "expires_at": t.access_expires_at,
                    })
                })
                .collect();
            let mut out = String::new();
            say!(out, "MCP server: {}", if listening { "listening" } else { "stopped" });
            say!(out, "Bind:       http://{}", cfg.bind);
            if let Some(u) = &cfg.public_url {
                say!(out, "MCP URL:    {u}/mcp");
            }
            say!(
                out,
                "Mode:       {}",
                if cfg.read_only {
                    "read-only"
                } else {
                    "read + write inside synced folders"
                }
            );
            if total_clients == 0 {
                say!(out, "Clients:    0 (none connected)");
            } else {
                say!(out, "Clients:    {total_clients}");
                for t in state.tokens.iter().take(shown_clients) {
                    let perm = if t.read_only || cfg.read_only { "ro" } else { "rw" };
                    say!(out, "  {}  {} ({perm})", t.id, t.client_name);
                }
                if shown_clients < total_clients {
                    say!(
                        out,
                        "showing {shown_clients} of {total_clients} connected clients (pass --limit 0 for all)"
                    );
                }
            }
            let summary = if shown_clients < total_clients {
                format!(
                    "MCP {} on {}, showing {shown_clients} of {total_clients} connected clients (pass --limit 0 for all)",
                    if listening { "listening" } else { "stopped" },
                    cfg.bind
                )
            } else {
                format!(
                    "MCP {} on {}, {} connected client(s)",
                    if listening { "listening" } else { "stopped" },
                    cfg.bind,
                    total_clients
                )
            };
            let mut data = json!({
                "initialized": true,
                "listening": listening,
                "bind": cfg.bind,
                "public_url": cfg.public_url,
                "mcp_url": cfg.public_url.as_deref().map(|u| format!("{u}/mcp")),
                "read_only": cfg.read_only,
                "pair_only": cfg.pass_hash.is_empty(),
                "clients": clients,
            });
            if shown_clients < total_clients {
                data["clients_total"] = json!(total_clients);
                data["truncated"] = json!(true);
            }
            Ok(Response::new(data, summary).human(out.trim_end()).count(total_clients))
        }
        McpCmd::Revoke { id, all } => {
            let id = id.as_deref().map(str::trim).filter(|s| !s.is_empty());
            if !all && id.is_none() {
                return Err(fail::usage("give a token id from `omacloud mcp status`, or `--all`")
                    .hint("Try: omacloud mcp status  (then `omacloud mcp revoke <id>` or `omacloud mcp revoke --all`)")
                    .into());
            }
            let removed = mcp::revoke_tokens(&mcp_paths, id, all)?;
            let summary = if all {
                format!("revoked all ({removed}) MCP token(s)")
            } else {
                format!("revoked {removed} MCP token(s)")
            };
            Ok(Response::new(json!({ "revoked": removed, "all": all }), summary))
        }
        McpCmd::Service { action } => match action {
            McpServiceCmd::Install => {
                if mcp::load_config(&mcp_paths)?.is_none() {
                    return Err(fail::setup("mcp_not_initialized", "MCP is not initialized yet")
                        .hint("Try: omacloud mcp init --pair-only --enable")
                        .into());
                }
                let unit = mcp::install_systemd_unit(&mcp_paths)?;
                mcp::enable_systemd_unit()?;
                let msg = format!("Installed and started {}", unit.display());
                Ok(Response::new(json!({ "installed": true, "unit": unit }), msg.clone()).human(msg))
            }
            McpServiceCmd::Remove => {
                let removed = mcp::remove_systemd_unit()?;
                let msg = match &removed {
                    Some(p) => format!("Stopped and removed {}", p.display()),
                    None => "No omacloud-mcp.service unit found.".to_string(),
                };
                Ok(Response::new(json!({ "removed": removed.is_some(), "unit": removed }), msg.clone()).human(msg))
            }
        },
    }
}

fn run(cli: Cli) -> Out {
    if let Cmd::Skill { action } = cli.cmd {
        return skill(action);
    }
    if let Cmd::Open { page } = cli.cmd {
        return open_window(cli.config, page);
    }
    let paths = Paths::new(cli.config)?;
    match cli.cmd {
        Cmd::Init {
            bucket,
            plan: plan_name,
            yearly,
            repo,
            coordinator,
            folders: chosen,
            no_settings,
            device,
        } => {
            // secrets never go on a command line
            let code = |var| std::env::var(var).ok().filter(|c: &String| !c.trim().is_empty());
            let (recovery_code, join_code) = (code("OMACLOUD_RECOVERY_CODE"), code("OMACLOUD_JOIN_CODE"));
            if set_aside_old_setup(&paths)? {
                eprintln!(
                    "The old setup ({}) is kept aside as .before-bucket; setting up in your storage.",
                    paths.config.display()
                );
            }
            if paths.config.exists() {
                return Err(already_set_up(&paths).into());
            }
            if repo.as_deref().is_some_and(|r| r.starts_with("opendal:")) {
                return Err(fail::usage("--repo takes a path; a bucket is --provider and --bucket")
                    .hint("Try: omacloud init --provider s3 --endpoint <url> --bucket <name> --access-key-id <id>")
                    .into());
            }
            // folder names are checked before anything is made here
            let chosen = chosen
                .map(|c| -> Result<Vec<String>> {
                    let home = home_dir()?;
                    // none chosen (`--folders ""`): settings only
                    c.iter()
                        .filter(|n| !n.trim().is_empty())
                        .map(|n| folder_name(&home, n))
                        .collect()
                })
                .transpose()?;
            // storage at Omacloud: the site makes the bucket and its key
            // (a join code names them already)
            let recovering = recovery_code.is_some();
            let (bucket, key_secret, hosted_plan, hosted_initial) =
                if bucket.provider == Some(Provider::Omacloud) && join_code.is_none() {
                    if coordinator.is_some() || repo.is_some() {
                        return Err(fail::usage("storage at Omacloud takes no --coordinator or --repo")
                            .hint("Try: omacloud init --provider omacloud")
                            .into());
                    }
                    let (bucket, secret, plan, initial) =
                        hosted(&paths, &bucket, plan_name.as_deref(), yearly, recovery_code.as_deref())?;
                    (bucket, Some(secret), Some(plan), Some(initial))
                } else if plan_name.is_some() || yearly {
                    return Err(fail::usage("--plan goes with --provider omacloud")
                        .hint("Try: omacloud init --provider omacloud --plan 100gb")
                        .into());
                } else {
                    (bucket, None, None, None)
                };
            let target = init_target(coordinator, repo, &bucket, join_code.as_deref(), recovering, key_secret)?;
            // folders this computer points at home itself don't exist
            let home = home_dir()?;
            let at_home = xdg_at_home(&home);
            // chosen: those sync here, and the other usual ones are skipped
            // here even if the account has them
            let skip = chosen.as_ref().map_or_else(Default::default, |c| {
                USUAL_FOLDERS
                    .iter()
                    .filter(|u| !c.iter().any(|n| n == *u))
                    .filter(|u| !at_home.iter().any(|h| h == *u))
                    .map(|u| (*u).to_string())
                    .collect()
            });
            // On the free 1 GB hosted tier, default to no home folders unless explicitly
            // passed via --folders (matching README and the desktop app) so large home
            // folders don't immediately overflow the free tier on day 1.
            let free_hosted_new = !recovering && hosted_initial.as_ref().is_some_and(|(p, _)| p == "free");
            let add = chosen
                .map_or_else(
                    || {
                        if free_hosted_new {
                            std::collections::BTreeSet::new()
                        } else {
                            DEFAULT_FOLDERS.iter().map(|s| (*s).to_string()).collect()
                        }
                    },
                    |c| c.into_iter().collect::<std::collections::BTreeSet<_>>(),
                )
                .into_iter()
                .filter(|n| !at_home.contains(n))
                .collect();
            let folders = FolderChoice {
                add,
                skip,
                exclude: std::collections::BTreeSet::new(),
                include_held: std::collections::BTreeSet::new(),
            };
            let device = device.unwrap_or_else(hostname);
            // a join request is signed as lines, the name one of them
            if device.trim().is_empty() || device.chars().any(char::is_control) {
                return Err(fail::usage("a computer's name is one line of text")
                    .hint("give one: `--device <name>`")
                    .into());
            }
            let site_key = target.site_key.clone();
            let config = Config {
                device,
                folder: home,
                coordinator: target.coordinator,
                repo: target.repo,
                root: String::new(),
                limits: Limits::default(),
                settings: !no_settings,
                settings_skip: std::collections::BTreeSet::new(),
                settings_files: BTreeMap::new(),
                notifications: true,
                keep_days: None,
                folders,
                coordination_bucket: target.coordination_bucket,
                bucket_key_seq: 0,
            };
            let hosted_init = HostedInit {
                site_key: site_key.as_deref(),
                is_hosted: hosted_plan.is_some(),
                initial: hosted_initial.as_ref().map(|(p, q)| (p.as_str(), *q)),
                recovering,
            };
            let done = init(&paths, config, recovery_code, target.account, &hosted_init);
            // a new account in storage at Omacloud: its key there is left
            // with the site, sealed for the recovery code, or that code
            // alone couldn't get back into the storage
            if let (Some(plan), Ok(_), false) = (&hosted_plan, &done, recovering)
                && let Err(e) = leave_for_recovery(&paths, plan)
            {
                eprintln!(
                    "warning: omacloud.computer didn't take what the recovery code needs to reach this \
                     storage ({e:#}); `omacloud plan` tries again. Until then, keep this computer"
                );
            }
            done
        }
        Cmd::Sync { action: None } => {
            let config = load(&paths)?;
            let mut e = engine(&paths, &config)?;
            record_packages(&paths, &config, &mut e, false);
            _ = record_choices(&paths, &config, &mut e, None);
            let st = match e.sync() {
                Err(err) if err.downcast_ref::<Membership>() == Some(&Membership::NotApproved) => {
                    let me = fingerprint(&e.device_key());
                    return Err(
                        fail::setup("not_approved", format!("this device ({me}) is not approved yet"))
                            .hint(format!("run `omacloud devices approve {me}` on a device that syncs"))
                            .into(),
                    );
                }
                // storage at Omacloud took the key back: the account's newest, and again with it
                Err(err) if key_refused(&err) && paths.hosted().exists() => {
                    if !regain_hosted_key(&paths, &e)? {
                        return Err(err);
                    }
                    e = engine(&paths, &load(&paths)?)?;
                    e.sync()?
                }
                other => other?,
            };
            let summary = format!("pushed {}, pulled {}, conflicts {}", st.pushed, st.pulled, st.conflicts);
            _ = follow_bucket_key(&paths, &mut e)?;
            refresh_storage_standing(&paths);
            let data = json!({
                "pushed": st.pushed,
                "pulled": st.pulled,
                "conflicts": st.conflicts,
            });
            Ok(Response::new(data, summary))
        }
        Cmd::Sync {
            action: Some(SyncCmd::Pause),
        } => {
            if let Some(parent) = paths.paused().parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(paths.paused(), "")?;
            Ok(Response::new(json!({ "paused": true }), "sync paused"))
        }
        Cmd::Sync {
            action: Some(SyncCmd::Resume),
        } => {
            if let Err(err) = fs::remove_file(paths.paused())
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(err.into());
            }
            Ok(Response::new(json!({ "paused": false }), "sync resumed"))
        }
        Cmd::Sync {
            action: Some(SyncCmd::Compact { keep_days, yes }),
        } => run_compact(
            &paths,
            keep_days,
            yes,
            &format!("omacloud sync compact --keep-days {keep_days} --yes"),
        ),
        Cmd::Sync {
            action:
                Some(SyncCmd::Prefs {
                    bandwidth,
                    battery,
                    notifications,
                    keep_days,
                }),
        } => {
            let mut config = load(&paths)?;
            if let Some(bw) = bandwidth {
                let bw = bw.trim();
                if bw.is_empty() || bw.eq_ignore_ascii_case("none") || bw.eq_ignore_ascii_case("unlimited") {
                    config.limits.bandwidth = None;
                } else {
                    if omacloud_core::throttle::parse_rate(bw).is_err() {
                        return Err(fail::usage(format!("`{bw}` isn't a valid bandwidth rate"))
                            .hint("Try: omacloud sync prefs --bandwidth 5MiB  (or `--bandwidth none`)")
                            .into());
                    }
                    config.limits.bandwidth = Some(bw.to_string());
                }
            }
            if let Some(pct) = battery {
                if pct > 100 {
                    return Err(fail::usage("battery threshold must be between 0 and 100")
                        .hint("Try: omacloud sync prefs --battery 20  (0 disables battery pause)")
                        .into());
                }
                config.limits.pause_on_battery_below = pct;
            }
            if let Some(n) = notifications {
                match n.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => config.notifications = true,
                    "off" | "false" | "0" => config.notifications = false,
                    _ => {
                        return Err(fail::usage("notifications must be on or off")
                            .hint("Try: omacloud sync prefs --notifications on  (or `off`)")
                            .into());
                    }
                }
            }
            if let Some(days) = keep_days {
                config.keep_days = (days != omacloud_core::VERSIONS_KEPT_DAYS).then_some(days);
            }
            save(&paths, &config)?;
            Ok(Response::new(
                json!({
                    "bandwidth": config.limits.bandwidth,
                    "pause_on_battery_below": config.limits.pause_on_battery_below,
                    "notifications": config.notifications,
                    "keep_days": config.keep_days(),
                }),
                "preferences saved",
            ))
        }
        Cmd::Conflicts { limit, action } => {
            let config = load(&paths)?;
            let mut e = engine(&paths, &config)?;
            e.load_folders()?;
            let synced = e.folder_list();
            match action.unwrap_or(ConflictsCmd::List { limit }) {
                ConflictsCmd::List { limit: sub_limit } => {
                    let eff_limit = sub_limit.or(limit).unwrap_or(DEFAULT_LIMIT);
                    let mut list = find_file_conflicts(&config.folder, &synced);
                    let held_settings = if config.settings { e.held_settings() } else { Vec::new() };
                    for rel in &held_settings {
                        let shown = format!("~/{}", rel.display());
                        list.push(json!({
                            "kind": "setting",
                            "conflict": shown,
                            "setting": shown,
                            "path": config.folder.join(rel),
                        }));
                    }
                    let total = list.len();
                    let shown = bounded_len(total, eff_limit);
                    let visible = list[..shown].to_vec();
                    let ids: Vec<String> = visible
                        .iter()
                        .filter_map(|v| v["conflict"].as_str().map(str::to_string))
                        .collect();
                    let mut out = String::new();
                    for item in &visible {
                        if item["kind"] == json!("setting") {
                            say!(
                                out,
                                "{}  (settings conflict; inspect diff: omacloud status --scope settings)",
                                item["conflict"].as_str().unwrap_or_default()
                            );
                        } else {
                            say!(
                                out,
                                "{}  (from {}, original: {})",
                                item["conflict"].as_str().unwrap_or_default(),
                                item["device"].as_str().unwrap_or_default(),
                                item["original"].as_str().unwrap_or_default()
                            );
                        }
                    }
                    let noun = if held_settings.is_empty() {
                        "file conflict"
                    } else {
                        "conflict"
                    };
                    if shown < total {
                        say!(out, "\nshowing {shown} of {total} {noun}s (pass --limit 0 for all)");
                    }
                    if let Some(first) = visible.first() {
                        let target = first["conflict"].as_str().unwrap_or_default();
                        let keeps = if first["kind"] == json!("setting") {
                            "local|remote|each"
                        } else {
                            "mine|theirs|both"
                        };
                        say!(
                            out,
                            "\nresolve with: omacloud conflicts resolve {} --keep {keeps} --yes",
                            sh_quote(target)
                        );
                    }
                    let summary = if total == 0 {
                        "No file conflicts (0).".to_string()
                    } else if shown < total {
                        format!("showing {shown} of {total} {noun}s (pass --limit 0 for all)")
                    } else {
                        counted(total, noun)
                    };
                    let human = if total == 0 {
                        "No file conflicts (0).".to_string()
                    } else {
                        out.trim_end().to_string()
                    };
                    Ok(Response::new(visible, summary).human(human).ids(ids).count(total))
                }
                ConflictsCmd::Resolve { path, keep, yes } => {
                    if limit.is_some() {
                        return Err(fail::usage("--limit only applies to `omacloud conflicts list`")
                            .hint("Try: omacloud conflicts list --limit 20")
                            .into());
                    }
                    let abs = if let Some(rest) = path.to_str().and_then(|s| s.strip_prefix("~/")) {
                        home_dir()?.join(rest)
                    } else if path.is_absolute() {
                        path.clone()
                    } else {
                        config.folder.join(&path)
                    };
                    if let Some((orig, device)) = parse_conflict_path(&abs) {
                        if !abs.exists() {
                            return Err(fail::not_found("conflict file not found")
                                .hint("Try: omacloud conflicts list")
                                .into());
                        }
                        let keep_word = match keep {
                            ConflictKeep::Mine | ConflictKeep::Local => "mine",
                            ConflictKeep::Theirs | ConflictKeep::Remote => "theirs",
                            ConflictKeep::Both | ConflictKeep::Each => "both",
                        };
                        let retry = format!(
                            "omacloud conflicts resolve {} --keep {keep_word} --yes",
                            sh_quote(&path.display().to_string())
                        );
                        confirm_cmd(
                            yes,
                            &format!("resolving conflict {} (--keep {keep_word})", path.display()),
                            &format!("Resolve conflict {} keeping {keep_word}?", path.display()),
                            &retry,
                        )?;
                        match keep_word {
                            "mine" => {
                                fs::remove_file(&abs)?;
                            }
                            "theirs" => {
                                fs::rename(&abs, &orig)?;
                            }
                            _ => {
                                let renamed = clean_both_path(&orig, &device);
                                fs::rename(&abs, &renamed)?;
                            }
                        }
                        invalidate_status_cache(&paths);
                        return Ok(Response::new(
                            json!({ "resolved": abs, "kept": keep_word }),
                            "conflict resolved",
                        ));
                    }
                    if config.settings
                        && let Ok(rel) = under_home(&path)
                        && e.held_settings().iter().any(|p| p == &rel)
                    {
                        drop(e);
                        let setting_keep = match keep {
                            ConflictKeep::Local | ConflictKeep::Mine => Keep::Local,
                            ConflictKeep::Remote | ConflictKeep::Theirs => Keep::Remote,
                            ConflictKeep::Each | ConflictKeep::Both => Keep::Each,
                        };
                        return settings_resolve(&paths, path, setting_keep, yes, "omacloud conflicts resolve");
                    }
                    Err(fail::usage("not a sync conflict file or held setting")
                        .hint("Try: omacloud conflicts list  (or `omacloud status --scope settings`)")
                        .into())
                }
            }
        }
        Cmd::Watch { .. } => unreachable!("handled before the other commands"),
        Cmd::Skill { .. } | Cmd::Open { .. } => unreachable!("handled before loading the config"),
        Cmd::Mcp { action } => run_mcp(&paths, action),
        Cmd::Status { scope } => status(&paths, scope),
        Cmd::Devices { limit, action } => devices(&paths, limit, action.unwrap_or(DevicesCmd::List { limit })),
        Cmd::Plan {
            target,
            set,
            manage_flag,
            yearly,
            yes,
        } => {
            let action = if manage_flag || target.as_deref() == Some("manage") {
                if yearly || yes {
                    return Err(
                        fail::usage("--yearly and --yes only apply when setting `100gb` or `500gb`")
                            .hint("Try: omacloud plan manage")
                            .into(),
                    );
                }
                Some(SubscriptionCmd::Manage)
            } else if let Some(plan_name) = set.or(target) {
                Some(SubscriptionCmd::Plan {
                    plan: plan_name,
                    yearly,
                    yes,
                })
            } else {
                if yearly || yes {
                    return Err(fail::usage("--yearly and --yes require a plan (`100gb` or `500gb`)")
                        .hint("Try: omacloud plan 100gb --yearly")
                        .into());
                }
                None
            };
            run_subscription(&paths, action, "omacloud plan")
        }
        Cmd::Versions {
            path,
            deleted,
            days,
            limit,
        } => {
            if deleted {
                return run_deleted(&paths, days.unwrap_or(30), limit);
            }
            let Some(path) = path else {
                return Err(
                    fail::usage("give `<path>` to list its versions, or `--deleted` to list deleted files")
                        .hint("Try: omacloud versions <path>  (or `omacloud versions --deleted`)")
                        .into(),
                );
            };
            let config = load(&paths)?;
            let mut e = engine(&paths, &config)?;
            let rel = relative(&config, &mut e, &path)?;
            let versions = e.versions(&rel)?;
            if versions.is_empty() {
                return Err(fail::not_found(format!("no versions of {}", rel.display()))
                    .hint("Try: omacloud choose  (or `omacloud versions --deleted` if the file was deleted)")
                    .into());
            }
            let total = versions.len();
            let shown = bounded_len(total, limit);
            // Keep the most recent `shown` versions, preserving oldest-first order.
            let visible = &versions[total - shown..];
            let mut out = String::new();
            let mut data = Vec::new();
            for v in visible {
                let what = v.size.map_or_else(|| "deleted".to_string(), |s| format!("{s} bytes"));
                say!(
                    out,
                    "{:>6}  {}  {:<12}  {what}",
                    v.seq,
                    local_time(v.time, "%Y-%m-%d %H:%M:%S"),
                    v.device
                );
                data.push(json!({
                    "seq": v.seq,
                    "time": v.time.to_string(),
                    "device": v.device,
                    "size": v.size,
                    "deleted": v.size.is_none(),
                }));
            }
            if shown < total {
                say!(
                    out,
                    "\nshowing {shown} of {total} versions (most recent; pass --limit 0 for all)"
                );
            }
            let ids = visible.iter().map(|v| v.seq.to_string()).collect();
            let summary = if shown < total {
                format!(
                    "showing {shown} of {total} versions of {} (most recent; pass --limit 0 for all)",
                    rel.display()
                )
            } else {
                format!("{} of {}", counted(total, "version"), rel.display())
            };
            Ok(Response::new(data, summary).human(out.trim_end()).ids(ids).count(total))
        }
        Cmd::Restore {
            path,
            at,
            to,
            machine,
            packages: pkgs,
            from,
            replacing,
            limit,
            yes,
        } => {
            if machine {
                let Some(from) = from else {
                    return Err(fail::usage("--machine requires `--from <device>`")
                        .hint("Try: omacloud devices list  (then `omacloud restore --machine --from <device> --yes`)")
                        .into());
                };
                return run_restore_machine(&paths, from, replacing, yes, "omacloud restore --machine");
            }
            if pkgs {
                return match from {
                    Some(dev) => packages(
                        &paths,
                        None,
                        PackagesCmd::Restore {
                            from: dev,
                            limit: limit.unwrap_or(DEFAULT_LIMIT),
                            yes,
                        },
                    ),
                    None => {
                        if yes {
                            return Err(fail::usage("--yes goes with `--packages --from <device>`")
                                .hint("Try: omacloud restore --packages --from <device> --yes")
                                .into());
                        }
                        packages(&paths, None, PackagesCmd::List { limit })
                    }
                };
            }
            if from.is_some() {
                return Err(fail::usage("--from goes with `--machine` or `--packages`")
                    .hint(
                        "Try: omacloud restore --machine --from <device> --yes  \
                         (or `omacloud restore --packages --from <device>`)",
                    )
                    .into());
            }
            let (Some(path), Some(at)) = (path, at) else {
                return Err(fail::usage(
                    "give `<path> --at <version>` to restore a file, or `--machine --from <device>` / `--packages`",
                )
                .hint("Try: omacloud restore <path> --at <version>  (or `omacloud restore --help`)")
                .into());
            };
            let config = load(&paths)?;
            let mut e = engine(&paths, &config)?;
            let rel = relative(&config, &mut e, &path)?;
            let name = rel
                .file_name()
                .map_or_else(|| "file".to_string(), |n| n.to_string_lossy().into_owned());
            let dest = to.unwrap_or_else(|| PathBuf::from(format!("{name}.v{at}")));
            if dest.exists() && !yes {
                let quoted_src = sh_quote(&path.display().to_string());
                let quoted_dest = sh_quote(&dest.display().to_string());
                let safe_copy = sh_quote(&format!("/tmp/{name}.v{at}"));
                let retry = format!("omacloud restore {quoted_src} --at {at} --to {quoted_dest} --yes");
                if !output::interactive(mode()) {
                    return Err(CliError::new(
                        "exists",
                        Kind::Usage,
                        format!("{} already exists; nothing was changed", dest.display()),
                    )
                    .hint(format!(
                        "Try: omacloud restore {quoted_src} --at {at} --to {safe_copy} (safe copy) \
                         or confirm with owner then Try: {retry}"
                    ))
                    .into());
                }
                confirm_cmd(
                    false,
                    &format!("replacing {}", dest.display()),
                    &format!("replace {}?", dest.display()),
                    &retry,
                )?;
            }
            e.restore_version(&rel, at, &dest)
                .map_err(|e| missing_version(e, &rel, at))?;
            Ok(Response::new(
                json!({ "path": rel, "at": at, "written": dest }),
                format!("wrote {}", dest.display()),
            ))
        }
        Cmd::Secrets { limit, action } => secrets(&paths, limit, action.unwrap_or(SecretsCmd::List { limit })),
        Cmd::Bucket { action } => bucket(&paths, action.unwrap_or(BucketCmd::Status)),
        Cmd::Choose {
            what,
            choice,
            folders: list_folders,
            yes,
            limit,
        } => {
            if list_folders {
                return folders(&paths, limit, FoldersCmd::List { limit });
            }
            choose(&paths, what, choice, yes, limit)
        }
        Cmd::Bar { action } => {
            create_private_dir(&paths.data)?;
            fs::write(paths.bar_decided(), "")?;
            let home = Paths::config_home();
            match action {
                BarCmd::On => {
                    bar::show(&home).map_err(|e| {
                        fail::unsupported(format!("couldn't put Omacloud in the bar: {e:#}"))
                            .hint("it needs Omarchy's shell (omarchy-shell) and the omacloud package")
                    })?;
                    Ok(Response::new(json!({ "bar": true }), "Omacloud is in the bar"))
                }
                BarCmd::Off => {
                    bar::hide(&home)?;
                    Ok(Response::new(json!({ "bar": false }), "Omacloud is out of the bar"))
                }
            }
        }
        Cmd::Web {
            close: true,
            action: Some(WebCmd::Code),
        } => Err(fail::usage("--close only applies to web links")
            .hint("Try: omacloud web --close")
            .into()),
        Cmd::Web {
            close: false,
            action: None,
        } => Err(
            fail::usage("choose `omacloud web link` (5-minute link/QR) or `omacloud web code`")
                .hint("Try: omacloud web link  (or `omacloud web code` / `omacloud web --close`)")
                .into(),
        ),
        Cmd::Web {
            close: _,
            action: Some(WebCmd::Code),
        } => {
            if !output::to_terminal(mode()) {
                return Err(fail::terminal_required("a web code (it opens your files)").into());
            }
            let code = WebCode::of(&paths)?.1.encode()?;
            eprintln!(
                "Paste it at {} to open your files in a browser. Keep it\n\
                 private: it holds the key to your storage and the key to your files, so whoever has it\n\
                 can read them. It stops working when the key to your storage is changed, or when a\n\
                 computer is removed with a new key.",
                web_page()
            );
            Ok(Response::new(Value::Null, "web code").human(code))
        }
        Cmd::Web {
            close: true,
            action: None | Some(WebCmd::Link { .. }),
        }
        | Cmd::Web {
            close: false,
            action: Some(WebCmd::Link { close: true, .. }),
        } => {
            let config = load(&paths)?;
            if !config.repo.supports_web_link() {
                return Err(not_in_a_browser(&config.repo).into());
            }
            Links::beside(&config.repo)?.clear()?;
            Ok(Response::new(Value::Null, "web link closed"))
        }
        Cmd::Web {
            close: false,
            action: Some(WebCmd::Link { keep, close: false }),
        } => {
            if !output::to_terminal(mode()) {
                return Err(fail::terminal_required("a web link (it opens your files)").into());
            }
            let repo = load(&paths)?.repo;
            if !repo.supports_web_link() {
                return Err(not_in_a_browser(&repo).into());
            }
            if !keep {
                // block SIGINT/SIGTERM before any background threads start so Ctrl-C closes the link cleanly
                signals::block_signals();
            }
            let (config, code) = WebCode::with_upload(&paths)?;
            let seed: [u8; omacloud_web::link::SEED] = rand::random();
            let sealed = omacloud_web::link::seal(&seed, rand::random(), &serde_json::to_vec(&code)?)
                .map_err(anyhow::Error::msg)?;
            let links = Links::beside(&config.repo)?;
            // one a killed command left behind, and any still open: only the newest works
            links.clear()?;
            let name = links.leave(sealed)?;
            // a bucket signs an address good for these minutes; Dropbox gives
            // one of its own, which works until the file is taken back
            let address = if config.repo.is_dropbox() {
                let token = config
                    .repo
                    .options
                    .get("refresh_token")
                    .map(String::as_str)
                    .unwrap_or_default();
                dropbox::temporary_link(token, &links.path(&name))
            } else {
                links.address(&name, WEB_LINK_VALID)
            };
            let address = match address {
                Ok(address) => address,
                Err(e) => {
                    _ = links.remove(&name);
                    return Err(e);
                }
            };
            let link = web_link(&seed, &address);
            match qr_for_terminal(&link) {
                Some(qr) => eprintln!("{qr}\nPoint a phone's camera at this, or open the link below in any browser."),
                None => eprintln!(
                    "(This window is too narrow to draw the code a phone's camera reads: widen it and run this again, or open the link below.)"
                ),
            }
            println!("{link}");
            let warning = format!(
                "\nIt opens your files for the next {} minutes, to whoever has it: don't send it through\n\
                 anything you don't trust.",
                WEB_LINK_VALID.as_secs() / 60
            );
            if keep {
                eprintln!("{warning} `omacloud web link --close` closes it sooner.");
                return Ok(Response::new(Value::Null, "web link open"));
            }
            eprintln!("{warning} Press Enter to close it now.");
            wait_for_enter(WEB_LINK_VALID);
            links.remove(&name)?;
            Ok(Response::new(Value::Null, "web link closed"))
        }
        Cmd::Export { to } => {
            if !output::to_terminal(mode()) {
                return Err(fail::terminal_required("the repository password").into());
            }
            let config = load(&paths)?;
            let mut e = engine(&paths, &config)?;
            e.sync()?; // pick up any key rotation first
            let (mut spec, secret, epoch) = e.repository()?;
            let password = secret.password;
            if let Some(to) = to {
                let dest = RepoSpec {
                    repository: to,
                    options: BTreeMap::new(),
                };
                let n = spec.copy_files_to(&dest)?;
                eprintln!("copied {n} files to {}", dest.repository);
                spec = dest;
            }
            let repo = &spec.repository;
            let mut out = String::new();
            if spec.is_dropbox() {
                let target = format!(
                    "rclone:dropbox:Apps/Omacloud{}",
                    spec.options.get("root").map_or("", |r| r.trim_end_matches('/'))
                );
                say!(
                    out,
                    "# restore without omacloud: restic reads Dropbox through rclone (a remote you\n\
                     # set up, here called dropbox), or copy it first with `omacloud export --to <folder>`\n\
                     # (repository epoch {epoch})\n\
                     RESTIC_PASSWORD={} \\\n  \
                     restic -r {} restore latest --target <dir>",
                    sh_quote(&password),
                    sh_quote(&target),
                );
                return Ok(Response::new(Value::Null, "export").human(out.trim_end()));
            }
            if spec.is_gdrive() {
                let target = format!(
                    "rclone:gdrive:{}",
                    spec.options.get("root").map_or("Omacloud", |r| r.trim_matches('/'))
                );
                say!(
                    out,
                    "# restore without omacloud: restic reads Google Drive through rclone (a remote you\n\
                     # set up, here called gdrive), or copy it first with `omacloud export --to <folder>`\n\
                     # (repository epoch {epoch})\n\
                     RESTIC_PASSWORD={} \\\n  \
                     restic -r {} restore latest --target <dir>",
                    sh_quote(&password),
                    sh_quote(&target),
                );
                return Ok(Response::new(Value::Null, "export").human(out.trim_end()));
            }
            if spec.is_remote() {
                let opt = |k: &str| spec.options.get(k).cloned().unwrap_or_default();
                let target = format!(
                    "s3:{}/{}{}",
                    opt("endpoint"),
                    opt("bucket"),
                    opt("root").trim_end_matches('/')
                );
                say!(
                    out,
                    "# restore without omacloud: restic or rustic, this bucket and password\n\
                     # (repository epoch {epoch}; restic reads any S3 storage's key from the AWS_ names,\n\
                     # whoever the provider is)\n\
                     AWS_ACCESS_KEY_ID={} AWS_SECRET_ACCESS_KEY={} AWS_DEFAULT_REGION={} \\\n  \
                     RESTIC_PASSWORD={} \\\n  \
                     restic -r {} restore latest --target <dir>",
                    sh_quote(&opt("access_key_id")),
                    sh_quote(&opt("secret_access_key")),
                    sh_quote(&opt("region")),
                    sh_quote(&password),
                    sh_quote(&target),
                );
                return Ok(Response::new(Value::Null, "export").human(out.trim_end()));
            }
            say!(
                out,
                "# restore without omacloud: restic or rustic, this repository and password"
            );
            say!(out, "# (repository epoch {epoch})");
            say!(out, "repository: {repo}");
            say!(out, "password:   {password}");
            say!(out);
            say!(
                out,
                "RESTIC_PASSWORD={} restic -r {} restore latest --target <dir>",
                sh_quote(&password),
                sh_quote(repo),
            );
            Ok(Response::new(Value::Null, "export").human(out.trim_end()))
        }
    }
}

/// `t` in this computer's time zone, as `fmt` lays it out.
fn local_time(t: omacloud_core::jiff::Timestamp, fmt: &str) -> String {
    t.to_zoned(omacloud_core::jiff::tz::TimeZone::system())
        .strftime(fmt)
        .to_string()
}

/// `n` things, as "1 device" or "2 devices".
fn counted(n: usize, thing: &str) -> String {
    if n == 1 {
        format!("1 {thing}")
    } else {
        format!("{n} {thing}s")
    }
}

/// A restore of a version or path that isn't in the history: not found.
fn missing_version(e: anyhow::Error, rel: &Path, at: u64) -> anyhow::Error {
    // the engine says so in its own words, with no underlying error
    let message = e.to_string();
    if e.chain().count() == 1 && (message == format!("no head {at}") || message.contains(" is not a file at head ")) {
        return fail::not_found(format!("{} has no version {at}", rel.display()))
            .hint(format!(
                "Try: omacloud versions {}",
                sh_quote(&rel.display().to_string())
            ))
            .into();
    }
    e
}

/// Devices by key, as `devices` and `status` give them: `me` marks this one.
fn device_list(m: &BTreeMap<String, String>, me: &str) -> Vec<Value> {
    m.iter()
        .map(|(k, name)| json!({ "fingerprint": fingerprint(k), "name": name, "this": k == me }))
        .collect()
}

fn request_list(requests: &[omacloud_core::JoinRequest]) -> Vec<Value> {
    requests
        .iter()
        .map(|r| json!({ "fingerprint": fingerprint(&r.device), "name": r.name }))
        .collect()
}

fn run_sign_out(paths: &Paths, yes: bool, retry_cmd: &str) -> Out {
    confirm_cmd(
        yes,
        "signing out of Omacloud on this computer",
        "Stop syncing and remove Omacloud's configuration on this computer? Your local files stay untouched.",
        retry_cmd,
    )?;
    if paths.is_default() {
        for unit in ["omacloud", "omacloud-mcp"] {
            _ = std::process::Command::new("systemctl")
                .args(["--user", "stop", unit])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    if paths.config.exists() {
        fs::remove_file(&paths.config)?;
    }
    if paths.data.exists() {
        _ = fs::remove_dir_all(&paths.data);
    }
    invalidate_status_cache(paths);
    Ok(Response::new(json!({ "signed_out": true }), "signed out"))
}

fn run_join_code(paths: &Paths) -> Out {
    if !output::to_terminal(mode()) {
        return Err(fail::terminal_required("a join code (it holds the key to your storage)").into());
    }
    let config = load(paths)?;
    if config.coordinator != BUCKET {
        return Err(
            fail::unsupported("this account keeps in step through a folder on a drive or NAS, not a bucket")
                .hint("Try: omacloud init --provider folder --path <folder>  (on the other computer)")
                .into(),
        );
    }
    let code = JoinCode {
        repo: config.repo.clone(),
        coordination_bucket: config.coordination_bucket.clone(),
        account: config.root.clone(),
        // storage at Omacloud: the new computer is the same subscriber
        site_key: paths
            .hosted()
            .exists()
            .then(|| plan::Plan::read(&paths.subscription()).map(|plan| plan.key().to_string()))
            .flatten(),
    }
    .encode()?;
    eprintln!(
        "Pass it privately: it holds the key to your storage (it can't open your files). The new\n\
         computer runs `omacloud init` with it in OMACLOUD_JOIN_CODE (or Add This Computer\n\
         in the app), and then needs your approval (or your recovery code)."
    );
    Ok(Response::new(Value::Null, "join code").human(code))
}

fn run_deleted(paths: &Paths, days: u32, limit: usize) -> Out {
    let config = load(paths)?;
    let now = omacloud_core::jiff::Timestamp::now();
    let secs = i64::from(days).saturating_mul(86_400);
    let since = omacloud_core::jiff::Timestamp::from_second(now.as_second().saturating_sub(secs).max(0))?;
    let mut e = engine(paths, &config)?;
    e.load_folders()?;
    let mut gone = e.deleted(since)?;
    // only what syncs here: a folder skipped here has none to put back
    gone.retain(|d| e.syncs(&d.path));
    let total = gone.len();
    let shown = bounded_len(total, limit);
    let visible = &gone[..shown];
    let mut out = String::new();
    let mut data = Vec::new();
    for d in visible {
        let path = e.on_disk(&d.path);
        say!(
            out,
            "{}  {:<12}  {}",
            local_time(d.time, "%Y-%m-%d %H:%M"),
            d.device,
            d.path.display()
        );
        data.push(json!({
            "path": path,
            "relative": d.path,
            "deleted_at": d.time.to_string(),
            "device": d.device,
            "seq": d.seq,
            "version": d.last,
            "size": d.size,
        }));
    }
    if shown < total {
        say!(
            out,
            "\nshowing {shown} of {total} deleted files (pass --limit 0 for all, or --days N)"
        );
    }
    if let Some(d) = visible.first() {
        let path = e.on_disk(&d.path);
        let quoted = sh_quote(&path.display().to_string());
        say!(
            out,
            "\nput one back: omacloud restore {quoted} --at {} --to {quoted}",
            d.last
        );
    }
    let ids = visible.iter().map(|d| d.path.display().to_string()).collect();
    let summary = if total == 0 {
        format!("No deleted files in the last {days} days (0).")
    } else if shown < total {
        format!("showing {shown} of {total} deleted files in the last {days} days (pass --limit 0 for all)")
    } else {
        format!("{} deleted in the last {days} days", counted(total, "file"))
    };
    let human = if total == 0 {
        format!("No deleted files in the last {days} days (0).")
    } else {
        out.trim_end().to_string()
    };
    Ok(Response::new(data, summary).human(human).ids(ids).count(total))
}

fn run_compact(paths: &Paths, keep_days: u32, yes: bool, retry_cmd: &str) -> Out {
    let prompt = if keep_days == 0 {
        "Drop all earlier versions and Recently Deleted files to free cloud space now? Current synced files stay untouched."
            .to_string()
    } else {
        format!(
            "Drop versions and Recently Deleted files older than {keep_days} days to free cloud space now? Current synced files stay untouched."
        )
    };
    confirm_cmd(yes, "compacting cloud storage", &prompt, retry_cmd)?;
    let config = load(paths)?;
    let mut e = engine(paths, &config)?;
    let dropped = e.compact(Duration::from_secs(u64::from(keep_days) * 86_400))?;
    refresh_storage_standing(paths);
    let summary = if dropped == 0 {
        "compacted storage (no older versions to drop)".to_string()
    } else {
        format!("compacted storage (dropped {})", counted(dropped, "older version"))
    };
    Ok(Response::new(
        json!({ "dropped_versions": dropped, "keep_days": keep_days }),
        summary,
    ))
}

fn run_restore_machine(paths: &Paths, from: String, replacing: bool, yes: bool, cmd_prefix: &str) -> Out {
    let mut config = load(paths)?;
    if replacing && from == config.device {
        return Err(fail::usage("a computer can't take its own place")
            .hint("Try: omacloud devices list  (then pass the replaced device with `--from <name>`)")
            .into());
    }
    let mut retry = format!("{cmd_prefix} --from {}", sh_quote(&from));
    if replacing {
        retry.push_str(" --replacing");
    }
    retry.push_str(" --yes");
    confirm_cmd(
        yes,
        &format!(
            "restoring this machine from {from} (enables settings sync, pulls files/settings, \
             starts daemon, and installs packages)"
        ),
        &format!(
            "Enable settings sync, pull files/settings from {from}, start background sync, \
             and restore packages?"
        ),
        &retry,
    )?;
    if !config.settings {
        config.settings = true;
        save(paths, &config)?;
    }
    let mut e = engine(paths, &config)?;
    let settings_st = e.settings_status();
    let mut out = settings_text(&settings_st);
    record_packages(paths, &config, &mut e, true);
    _ = record_choices(paths, &config, &mut e, Some(&settings_st.own));
    let mut pulled = e.pull_settings_first()?;
    say!(out, "settings and config: pulled {pulled}");
    // only a computer taking another's place gets what it backed up only
    let mut taken = Vec::new();
    if replacing {
        let keep = e.files_to_back_up_for(&from)?;
        if !keep.is_empty() {
            config
                .settings_files
                .extend(keep.into_iter().map(|p| (p, Choice::Backup)));
            save(paths, &config)?;
            e = engine(paths, &config)?;
        }
        taken = e.take_machine_files(&from)?;
        say!(
            out,
            "{from}'s backed-up-only settings: {} file{} brought here",
            taken.len(),
            if taken.len() == 1 { "" } else { "s" }
        );
        for p in &taken {
            say!(out, "  ~/{}", p.display());
        }
    }
    let packages = packages_from_disk(
        paths,
        PackagesCmd::Restore {
            from: from.clone(),
            limit: DEFAULT_LIMIT,
            yes: true,
        },
    )?;
    say!(out, "{}", packages.text());
    let has_secrets = e.secrets_devices().contains(&from);
    if has_secrets {
        say!(
            out,
            "{from} saved a secrets bundle (ssh and gpg keys, tokens). To put it here: \
             omacloud secrets restore --from {from}"
        );
    }
    let started = start_unit();
    if started {
        say!(out, "files: syncing in background (systemd user unit omacloud)");
    } else {
        let st = e.sync()?;
        pulled += st.pulled;
        say!(out, "files: pulled {}", st.pulled);
        say!(
            out,
            "to keep in sync, run `omacloud watch` (or install the package for its unit)"
        );
    }
    let data = json!({
        "from": from,
        "pulled": pulled,
        "replacing": replacing,
        "backed_up_only": taken,
        "packages": packages.data(),
        "secrets_bundle": has_secrets,
        "daemon_started": started,
        "background_files": started,
    });
    let response = Response::new(data, format!("set up from {from}")).human(out.trim_end());
    Ok(if started {
        response
    } else {
        response.fell_short(
            CliError::new(
                "unavailable",
                Kind::Unavailable,
                "the systemd user unit omacloud did not start",
            )
            .hint("Try: systemctl --user status omacloud  (or run `omacloud watch`)"),
        )
    })
}

fn run_subscription(paths: &Paths, action: Option<SubscriptionCmd>, plan_cmd: &str) -> Out {
    if let Some(SubscriptionCmd::Plan {
        plan: plan_name,
        yearly,
        yes,
    }) = action
    {
        let (name, size, monthly, yearly_price) = storage_plan(Some(&plan_name))?;
        let (price, period) = plan_terms(monthly, yearly_price, yearly);
        let plan = plan::Plan::make(&paths.subscription())?;
        let standing = plan.status()?;
        fs::write(paths.subscribing(), "")?;
        let is_active = standing["active"] == json!(true);
        if is_active {
            if already_on_plan(&standing, name, yearly) {
                let mut data = json!({ "plan": name, "changed": false });
                if let Some(interval) = standing["interval"].as_str() {
                    data["interval"] = json!(interval);
                }
                let human = if yearly {
                    format!("You're on the {size} yearly plan already.")
                } else {
                    format!("You're on the {size} plan already.")
                };
                return Ok(Response::new(data, "already on that plan").human(human));
            }
            let prompt = if yearly {
                format!(
                    "Move your subscription to {size} of storage at {yearly_price} a year? Stripe charges or \
                     credits the difference for the rest of this billing period."
                )
            } else {
                format!(
                    "Move your subscription to {size} of storage ({yearly_price}/yr if billed yearly, \
                     {monthly}/mo if monthly)? Stripe charges or credits the difference for the rest of this \
                     billing period."
                )
            };
            let retry = if yearly {
                format!("{plan_cmd} {name} --yearly --yes")
            } else {
                format!("{plan_cmd} {name} --yes")
            };
            confirm_cmd(yes, "changing the subscription plan", &prompt, &retry)?;
            let said = plan.change(name, yearly)?;
            refresh_storage_standing(paths);
            if said["changed"] == json!(false) {
                let human = if yearly {
                    format!("You're on the {size} yearly plan already.")
                } else {
                    format!("You're on the {size} plan already.")
                };
                return Ok(Response::new(said, "already on that plan").human(human));
            }
            let actual_yearly = said["interval"].as_str() == Some("year") || yearly;
            let (actual_price, actual_period) = plan_terms(monthly, yearly_price, actual_yearly);
            return Ok(Response::new(said, format!("on the {size} plan")).human(format!(
                "Your subscription is now {size} of storage at {actual_price} a {actual_period}."
            )));
        }
        if paths.hosted().exists() {
            _ = fs::write(paths.subscribing(), "upgrading");
        }
        let url = plan.subscribe_url_for(name, yearly);
        let then = if paths.hosted().exists() {
            "Your computers see the new plan within a minute, and hosted remote MCP (omacloud.computer/mcp) works right away."
        } else {
            "Hosted remote MCP (omacloud.computer/mcp) works right away; run `omacloud init --provider omacloud` to use the hosted storage too."
        };
        let other = if name == "500gb" {
            "`omacloud plan 100gb` is 100 GB for $3.99/mo ($39/yr with `--yearly`)."
        } else {
            "`omacloud plan 500gb` is 500 GB for $9.99/mo ($99/yr with `--yearly`)."
        };
        return Ok(Response::new(
            json!({ "url": url, "plan": name, "interval": if yearly { "year" } else { "month" } }),
            "open the address to subscribe",
        )
        .human(format!(
            "Storage at Omacloud: {size} + 24/7 hosted remote MCP for {price} a {period}, paid through Stripe \
             (14-day free trial on a first subscription). It renews each {period} until you end it \
             (`omacloud plan manage`). If it ends while the storage holds more than the free 1 GB, that \
             storage is deleted: `omacloud export --to` copies it to storage of your own first.\n\n     \
             {url}\n\n{then} {other}"
        )));
    }
    let plan = plan::Plan::read(&paths.subscription()).filter(|_| paths.subscribing().exists());
    let Some(plan) = plan else {
        return Ok(
            Response::new(json!({ "active": false, "status": "none" }), "not subscribed").human(
                "No subscription. Your own storage needs none. `omacloud plan 100gb` starts \
                 storage at Omacloud.",
            ),
        );
    };
    match action {
        Some(SubscriptionCmd::Plan { .. }) => unreachable!("handled above"),
        Some(SubscriptionCmd::Manage) => {
            let url = plan.portal()?;
            let stored = paths.hosted().exists() || plan.storage_paid() > 0;
            let warning = if stored {
                "Your files are kept in storage at Omacloud. If you end the subscription while it holds more \
                 than the free 1 GB, that storage is deleted when your current billing period ends, and the \
                 files in it can't be brought back. The files on your computers stay. To keep the versions \
                 and deleted files too, copy everything to storage of your own first: `omacloud export \
                 --to`.\n\n"
            } else {
                ""
            };
            Ok(Response::new(
                json!({ "url": url, "storage_ends_with_it": stored }),
                "open the address to manage it",
            )
            .human(format!(
                "{warning}Change the card or end the subscription here:\n\n     {url}"
            )))
        }
        None => {
            if paths.hosted().exists() && !paths.recovery_left().exists() {
                match leave_for_recovery(paths, &plan) {
                    Ok(()) => {
                        eprintln!("omacloud.computer now has what your recovery code needs to reach your storage.");
                    }
                    Err(e) => eprintln!(
                        "warning: omacloud.computer still hasn't what your recovery code needs to reach your \
                         storage ({e:#})"
                    ),
                }
            }
            let said = plan.status()?;
            refresh_storage_standing(paths);
            let human = if said["active"] == json!(true) {
                match said["plan"].as_str().and_then(|p| storage_plan(Some(p)).ok()) {
                    Some((_, size, monthly, yearly_price)) => match said["interval"].as_str() {
                        Some("year") => format!("Subscribed ({size} plan, {yearly_price}/year)."),
                        Some("month") => format!("Subscribed ({size} plan, {monthly}/month)."),
                        _ => format!("Subscribed ({size} plan)."),
                    },
                    None => "Subscribed.".to_string(),
                }
            } else if said["status"] == json!("none") && paths.hosted().exists() {
                "No subscription: storage at Omacloud is free up to 1 GB. `omacloud plan \
                 100gb` gets 100 GB for $3.99 a month."
                    .to_string()
            } else if said["status"] == json!("none") {
                format!("Not paid for yet. Open {} to subscribe.", plan.subscribe_url())
            } else {
                format!(
                    "The subscription has ended ({}). `omacloud plan 100gb` starts it again.",
                    text_of(&said["status"])
                )
            };
            let summary = if said["active"] == json!(true) {
                "subscribed"
            } else {
                "not subscribed"
            };
            Ok(Response::new(said, summary).human(human))
        }
    }
}

fn devices(paths: &Paths, top_limit: Option<usize>, action: DevicesCmd) -> Out {
    if top_limit.is_some() && !matches!(action, DevicesCmd::List { .. }) {
        return Err(fail::usage("--limit only applies to `omacloud devices list`")
            .hint("Try: omacloud devices list --limit 20")
            .into());
    }
    match action {
        DevicesCmd::JoinCode => return run_join_code(paths),
        DevicesCmd::SignOut { yes } => return run_sign_out(paths, yes, "omacloud devices sign-out --yes"),
        _ => {}
    }
    let config = load(paths)?;
    let mut e = engine(paths, &config)?;
    let me = e.device_key();
    let chain = e.refresh_devices()?.clone();
    let members = chain.members();
    // a fingerprint prefix, dashes optional, matched against `keys`
    let pick = |fp: &str, keys: Vec<(String, String)>| -> Result<(String, String)> {
        let want: String = fp.chars().filter(|c| *c != '-').collect();
        let mut hits: Vec<_> = keys
            .into_iter()
            .filter(|(k, _)| fingerprint(k).replace('-', "").starts_with(&want))
            .collect();
        match hits.len() {
            1 => Ok(hits.remove(0)),
            0 => Err(fail::not_found(format!("no device with fingerprint {fp}"))
                .hint("Try: omacloud devices list")
                .into()),
            _ => Err(
                CliError::new("ambiguous", Kind::Usage, format!("{fp} matches several devices"))
                    .hint("Try: omacloud devices list  (then pass a longer fingerprint prefix)")
                    .into(),
            ),
        }
    };
    match action {
        DevicesCmd::List { limit: sub_limit } => {
            let eff_limit = sub_limit.or(top_limit).unwrap_or(DEFAULT_LIMIT);
            let requests = e.requests()?;
            let all_devices = device_list(&members.valid, &me);
            let all_removed = device_list(&members.revoked, &me);
            let all_requests = request_list(&requests);
            let total_devices = all_devices.len();
            let total_removed = all_removed.len();
            let total_requests = all_requests.len();
            let shown_devices = bounded_len(total_devices, eff_limit);
            let shown_removed = bounded_len(total_removed, eff_limit);
            let shown_requests = bounded_len(total_requests, eff_limit);
            let truncated =
                shown_devices < total_devices || shown_removed < total_removed || shown_requests < total_requests;

            let mut out = String::new();
            say!(out, "account root {}", fingerprint(&chain.root));
            say!(out, "\ndevices:");
            if total_devices == 0 {
                say!(out, "  No approved devices (0).");
            } else {
                for (k, name) in members.valid.iter().take(shown_devices) {
                    let this = if *k == me { "  (this device)" } else { "" };
                    say!(out, "  {}  {name}{this}", fingerprint(k));
                }
                if shown_devices < total_devices {
                    say!(
                        out,
                        "  showing {shown_devices} of {total_devices} devices (pass --limit 0 for all)"
                    );
                }
            }
            if total_removed > 0 {
                say!(out, "\nremoved:");
                for (k, name) in members.revoked.iter().take(shown_removed) {
                    say!(out, "  {}  {name}", fingerprint(k));
                }
                if shown_removed < total_removed {
                    say!(
                        out,
                        "  showing {shown_removed} of {total_removed} removed devices (pass --limit 0 for all)"
                    );
                }
            }
            if total_requests > 0 {
                say!(out, "\nasking to join (compare with the fingerprint the device shows):");
                for r in requests.iter().take(shown_requests) {
                    say!(out, "  {}  {}", fingerprint(&r.device), r.name);
                }
                if shown_requests < total_requests {
                    say!(
                        out,
                        "  showing {shown_requests} of {total_requests} join requests (pass --limit 0 for all)"
                    );
                }
            }
            let mut data = json!({
                "account_fingerprint": fingerprint(&chain.root),
                "devices": &all_devices[..shown_devices],
                "removed": &all_removed[..shown_removed],
                "requests": &all_requests[..shown_requests],
            });
            if truncated {
                data["truncated"] = json!(true);
                data["totals"] = json!({
                    "devices": total_devices,
                    "removed": total_removed,
                    "requests": total_requests,
                });
            }
            let ids: Vec<String> = members
                .valid
                .keys()
                .take(shown_devices)
                .map(|k| fingerprint(k))
                .collect();
            let mut summary = format!(
                "{}, {} asking to join",
                counted(total_devices, "device"),
                total_requests
            );
            if truncated {
                summary.push_str(&format!(
                    " (showing {shown_devices} of {total_devices} devices; pass --limit 0 for all)"
                ));
            }
            Ok(Response::new(data, summary)
                .human(out.trim_end())
                .ids(ids)
                .count(total_devices))
        }
        DevicesCmd::JoinCode | DevicesCmd::SignOut { .. } => unreachable!("handled above"),
        DevicesCmd::Approve { fingerprint: fp } => {
            let requests = e.requests()?;
            let keys = requests.iter().map(|r| (r.device.clone(), r.name.clone())).collect();
            let (key, name) = pick(&fp, keys)?;
            let req = requests
                .into_iter()
                .find(|r| r.device == key)
                .context("request vanished")?;
            e.approve(&req)?;
            let fp = fingerprint(&key);
            Ok(Response::new(
                json!({ "approved": { "fingerprint": fp, "name": name } }),
                format!("approved {name} ({fp})"),
            )
            .ids(vec![fp]))
        }
        DevicesCmd::Revoke {
            fingerprint: fp,
            rotate,
            lost,
            yes,
        } => {
            let (key, name) = pick(&fp, members.valid.into_iter().collect())?;
            if key == me {
                return Err(fail::usage("this is the device being removed")
                    .hint(
                        "Remove this computer from another device, or confirm with owner then \
                         Try: omacloud devices sign-out --yes",
                    )
                    .into());
            }
            let full_fp = fingerprint(&key);
            let mut retry = format!("omacloud devices revoke {}", sh_quote(&full_fp));
            if rotate {
                retry.push_str(" --rotate");
            }
            if lost {
                retry.push_str(" --lost");
            }
            retry.push_str(" --yes");
            confirm_cmd(
                yes,
                &format!("removing device {name} ({full_fp})"),
                &format!("remove {name} ({full_fp}) from the account?"),
                &retry,
            )?;
            e.revoke(&key)?;
            let mut out = String::new();
            say!(out, "removed {name} ({}). It can't push anymore.", fingerprint(&key));
            let mut rotated = Value::Null;
            if rotate || lost {
                let r = e.rotate()?;
                say!(
                    out,
                    "moved to repository epoch {} ({} snapshots copied); {name} can't read it",
                    r.epoch,
                    r.snapshots
                );
                say!(out, "{}", leftover_text(&r));
                rotated = json!({ "epoch": r.epoch, "snapshots": r.snapshots, "left": r.left });
            } else if paths.hosted().exists() || config.coordinator != BUCKET {
                say!(
                    out,
                    "It still holds the repository key it had. If the device is lost or not trusted, run \
                     `omacloud devices revoke {} --lost` to rotate your keys.",
                    fingerprint(&key)
                );
            } else {
                say!(
                    out,
                    "It still holds the repository key it had, and the key to your storage. If the device is \
                     lost or not trusted, `omacloud bucket set-key` changes the key to your storage, which cuts \
                     it off."
                );
            }
            // what it backed up only leaves the latest version; best effort, after
            // the steps that lock it out, so a failure here stops none of them
            let forgot = match e.forget_machine(&key) {
                Ok(forgot) => forgot,
                Err(err) => {
                    say!(
                        out,
                        "{name}'s backed-up-only settings stay in the latest version for now: {err:#}"
                    );
                    false
                }
            };
            if forgot {
                say!(
                    out,
                    "{name}'s backed-up-only settings left the latest version; while versions are kept, \
                     `omacloud restore --machine --from {name} --replacing` still brings them"
                );
            }
            if lost && (config.repo.is_dropbox() || config.repo.is_gdrive()) {
                let on_gdrive = config.repo.is_gdrive();
                drop(e);
                bucket(
                    paths,
                    BucketCmd::SetKey {
                        access_key_id: None,
                        here_only: false,
                    },
                )
                .map_err(|err| {
                    let finish = if on_gdrive {
                        format!("{name} is removed; finish with `omacloud bucket set-key --here-only`")
                    } else {
                        format!("{name} is removed; finish with `omacloud bucket set-key`")
                    };
                    with_recovery_note(err, finish)
                })?;
                if on_gdrive {
                    say!(
                        out,
                        "The old Google Drive sign-in is revoked immediately. Run `omacloud bucket set-key --here-only` on your other computers."
                    );
                } else {
                    say!(
                        out,
                        "The old Dropbox token is revoked once your other computers have switched."
                    );
                }
            } else if lost && paths.hosted().exists() {
                let mut rotated_hosted = false;
                if let Some(plan) = plan::Plan::read(&paths.subscription()) {
                    match plan.storage() {
                        Ok(made) => {
                            if let (Ok(id), Ok(secret)) =
                                (answered(&made, "access_key_id"), answered(&made, "secret_access_key"))
                            {
                                let new_key = Credentials::S3 {
                                    access_key_id: id,
                                    secret_access_key: secret,
                                };
                                if let Err(err) = leave_key(&plan, &e, &new_key) {
                                    warn!("leaving the new hosted storage key for other computers: {err:#}");
                                }
                                let mut updated = config.clone();
                                updated.repo.set_key(&new_key);
                                if let Err(err) = save(paths, &updated) {
                                    warn!("saving the new hosted storage key: {err:#}");
                                } else {
                                    rotated_hosted = true;
                                }
                            }
                        }
                        Err(err) => warn!("rotating hosted storage key: {err:#}"),
                    }
                }
                if rotated_hosted {
                    say!(
                        out,
                        "Rotated the hosted storage key. Your other computers switch automatically."
                    );
                } else {
                    say!(
                        out,
                        "Your encryption keys were rotated so {name} can't read anything new."
                    );
                }
            } else if lost && config.coordinator != BUCKET {
                say!(
                    out,
                    "Your encryption keys were rotated so {name} can't read anything new. Remove its access to the \
                     drive or NAS as well."
                );
            } else if lost {
                say!(
                    out,
                    "It still holds the bucket's key: make a new one at your provider, and run `omacloud bucket set-key`."
                );
            }
            let fp = fingerprint(&key);
            let data = json!({ "removed": { "fingerprint": fp, "name": name }, "rotated": rotated, "backed_up_only_removed": forgot });
            Ok(Response::new(data, format!("removed {name} ({fp})"))
                .human(out.trim_end())
                .ids(vec![fp]))
        }
    }
}

fn text_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// This machine's explicitly installed packages, repository and foreign
/// (AUR) apart; `None` without pacman.
fn package_list(device: &str) -> Option<String> {
    let run = |args: &[&str]| -> Option<Vec<String>> {
        let out = std::process::Command::new("pacman").args(args).output().ok()?;
        out.status.success().then(|| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::to_string)
                .collect()
        })
    };
    let repo = run(&["-Qqen"])?;
    let foreign = run(&["-Qqem"]).unwrap_or_default();
    let mut text = format!("# explicitly installed packages on {device}\n[repo]\n");
    for p in &repo {
        text.push_str(p);
        text.push('\n');
    }
    text.push_str("[foreign]\n");
    for p in &foreign {
        text.push_str(p);
        text.push('\n');
    }
    Some(text)
}

/// pacman's record of what is installed: installing, upgrading or removing a
/// package changes its time.
const PACMAN_DB: &str = "/var/lib/pacman/local";

/// Record this device's package list when settings sync is on. Unless
/// `always`, only when pacman's record changed since the list was last
/// recorded: asking pacman takes about a second, which a sync run by hand
/// shouldn't wait for. Marking a package explicitly installed leaves the
/// record's time alone, so the daemon asks hourly all the same.
fn record_packages(paths: &Paths, config: &Config, e: &mut Engine, always: bool) {
    if !config.settings {
        return;
    }
    let stamp_file = paths.data.join("packages-recorded");
    // taken before pacman runs: an install meanwhile is recorded next time
    let stamp = fs::metadata(PACMAN_DB)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|t| format!("{} {}\n", config.device, t.as_nanos()));
    let listed = paths.data.join("packages").join(format!("{}.txt", config.device));
    if !always && stamp.is_some() && fs::read_to_string(&stamp_file).ok() == stamp && listed.is_file() {
        return;
    }
    let Some(list) = package_list(&config.device) else {
        return;
    };
    match e.update_package_list(&list) {
        Ok(_) => {
            if let Some(stamp) = stamp {
                _ = fs::write(&stamp_file, stamp);
            }
        }
        Err(err) => warn!("recording the package list: {err:#}"),
    }
}

fn packages(paths: &Paths, top_limit: Option<usize>, action: PackagesCmd) -> Out {
    if top_limit.is_some() && !matches!(action, PackagesCmd::List { .. }) {
        return Err(fail::usage("--limit only applies to `omacloud restore --packages`")
            .hint("Try: omacloud restore --packages --limit 20")
            .into());
    }
    let config = load(paths)?;
    if !config.settings {
        return Err(fail::settings_off("package lists").into());
    }
    let mut e = engine(paths, &config)?;
    record_packages(paths, &config, &mut e, true);
    e.sync()?;
    let action = match action {
        PackagesCmd::List { limit } => PackagesCmd::List {
            limit: limit.or(top_limit),
        },
        other => other,
    };
    packages_from_disk(paths, action)
}

fn packages_from_disk(paths: &Paths, action: PackagesCmd) -> Out {
    let dir = paths.data.join("packages");
    let read = |device: &str| -> Result<(Vec<String>, Vec<String>)> {
        let mut comps = Path::new(device).components();
        if !matches!(
            (comps.next(), comps.next()),
            (Some(std::path::Component::Normal(_)), None)
        ) {
            return Err(fail::usage(format!("{device:?} isn't a device name"))
                .hint("Try: omacloud restore --packages")
                .into());
        }
        let text = match fs::read_to_string(dir.join(format!("{device}.txt"))) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(fail::not_found(format!("no package list from {device}"))
                    .hint("Try: omacloud restore --packages")
                    .into());
            }
            other => other.with_context(|| format!("reading the package list from {device}"))?,
        };
        let (mut repo, mut foreign, mut section) = (Vec::new(), Vec::new(), "");
        for line in text.lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
            match line {
                "[repo]" | "[foreign]" => section = line,
                p if section == "[repo]" => repo.push(p.to_string()),
                p => foreign.push(p.to_string()),
            }
        }
        Ok((repo, foreign))
    };
    match action {
        PackagesCmd::List { limit } => {
            let eff_limit = limit.unwrap_or(DEFAULT_LIMIT);
            let mut devices: Vec<String> = fs::read_dir(&dir)
                .map(|it| {
                    it.flatten()
                        .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".txt").map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            devices.sort();
            let total = devices.len();
            let shown = bounded_len(total, eff_limit);
            let visible = &devices[..shown];
            let (mut out, mut data) = (String::new(), Vec::new());
            for d in visible {
                let (repo, foreign) = read(d)?;
                say!(out, "{d:<16} {} packages, {} from the AUR", repo.len(), foreign.len());
                data.push(json!({ "device": d, "packages": repo.len(), "aur": foreign.len() }));
            }
            if shown < total {
                say!(
                    out,
                    "\nshowing {shown} of {total} devices with package lists (pass --limit 0 for all)"
                );
            }
            let summary = if total == 0 {
                "No package lists yet (0).".to_string()
            } else if shown < total {
                format!("showing {shown} of {total} devices with package lists (pass --limit 0 for all)")
            } else {
                format!("{} with package lists", counted(total, "device"))
            };
            let human = if total == 0 {
                "No package lists yet (0).".to_string()
            } else {
                out.trim_end().to_string()
            };
            Ok(Response::new(data, summary)
                .human(human)
                .ids(visible.to_vec())
                .count(total))
        }
        PackagesCmd::Restore { from, limit, yes } => {
            let (repo, foreign) = read(&from)?;
            let installed: std::collections::BTreeSet<String> = std::process::Command::new("pacman")
                .arg("-Qq")
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect())
                .unwrap_or_default();
            let missing: Vec<&String> = repo.iter().filter(|p| !installed.contains(*p)).collect();
            let missing_aur: Vec<&String> = foreign.iter().filter(|p| !installed.contains(*p)).collect();
            let total_missing = missing.len();
            let total_aur = missing_aur.len();
            if total_missing == 0 && total_aur == 0 {
                let data = json!({ "from": from, "missing": [], "missing_aur": [], "installed": false });
                return Ok(Response::new(data, format!("No missing packages from {from} (0)."))
                    .human(format!(
                        "No missing packages from {from} (0). Everything is installed here."
                    ))
                    .count(0));
            }
            let (shown_missing, shown_aur) = if yes {
                (total_missing, total_aur)
            } else {
                (bounded_len(total_missing, limit), bounded_len(total_aur, limit))
            };
            let missing_view = &missing[..shown_missing];
            let aur_view = &missing_aur[..shown_aur];
            let truncated = shown_missing < total_missing || shown_aur < total_aur;
            let mut data = json!({
                "from": from,
                "missing": missing_view,
                "missing_aur": aur_view,
                "installed": false,
            });
            if truncated {
                data["missing_total"] = json!(total_missing);
                data["missing_aur_total"] = json!(total_aur);
                data["truncated"] = json!(true);
            }
            let mut out = String::new();
            let list = |v: &[&String]| v.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" ");
            if !missing_view.is_empty() {
                say!(out, "from the repositories ({total_missing}): {}", list(missing_view));
                if shown_missing < total_missing {
                    say!(
                        out,
                        "  showing {shown_missing} of {total_missing} repository packages (pass --limit 0 for all)"
                    );
                }
            }
            if !aur_view.is_empty() {
                say!(
                    out,
                    "from the AUR ({total_aur}), install these yourself: {}",
                    list(aur_view)
                );
                if shown_aur < total_aur {
                    say!(
                        out,
                        "  showing {shown_aur} of {total_aur} AUR packages (pass --limit 0 for all)"
                    );
                }
            }
            let quoted_from = sh_quote(&from);
            if yes && !missing.is_empty() {
                for p in &missing {
                    let valid = !p.is_empty()
                        && !p.starts_with('-')
                        && p.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'_' | b'+' | b'-'));
                    if !valid {
                        return Err(fail::usage(format!("{p:?} isn't a valid Arch package name")).into());
                    }
                }
                let mut pacman = std::process::Command::new("sudo");
                pacman.args(["pacman", "-S", "--needed"]);
                // --yes said it already where nobody can answer pacman
                if !output::interactive(mode()) {
                    pacman.arg("--noconfirm");
                }
                // stdout is the result's; pacman talks on stderr
                if mode().is_machine() {
                    pacman.stdout(std::io::stderr());
                } else {
                    // what it found goes out before pacman asks
                    eprint!("{out}");
                    out.clear();
                }
                let status = pacman
                    .arg("--")
                    .args(missing.iter().map(|s| s.as_str()))
                    .status()
                    .map_err(|e| {
                        CliError::new("unavailable", Kind::Unavailable, format!("running sudo pacman: {e}"))
                            .hint("Install pacman or install the listed packages manually.")
                    })?;
                if !status.success() {
                    return Err(CliError::new("command_failed", Kind::Error, "pacman did not finish")
                        .hint("Check pacman output above and retry.")
                        .into());
                }
                data["installed"] = json!(true);
                say!(out, "installed {total_missing} packages from the repositories");
            } else if !missing.is_empty() {
                say!(
                    out,
                    "Nothing was installed. Confirm with the owner, then Try: omacloud restore --packages --from {quoted_from} --yes"
                );
            } else {
                say!(out, "Nothing was installed (AUR packages must be installed manually).");
            }
            let summary = if yes {
                format!("{total_missing} packages and {total_aur} from the AUR processed")
            } else if truncated {
                format!(
                    "{total_missing} packages and {total_aur} from the AUR missing here \
                     (showing {shown_missing} of {total_missing}; nothing was installed; \
                     Try: omacloud restore --packages --from {quoted_from} --yes)"
                )
            } else {
                format!(
                    "{total_missing} packages and {total_aur} from the AUR missing here \
                     (nothing was installed; Try: omacloud restore --packages --from {quoted_from} --yes)"
                )
            };
            Ok(Response::new(data, summary)
                .human(out.trim_end())
                .count(total_missing + total_aur))
        }
    }
}

fn hostname() -> String {
    fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "device".to_string())
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).context("HOME not set")
}

/// The groups of settings a computer can leave out.
const SETTINGS_GROUPS: &[&str] = &["shell", "agents", "apps", "theme", "chromium", "wifi"];

fn settings_resolve(paths: &Paths, path: PathBuf, keep: Keep, yes: bool, retry_prefix: &str) -> Out {
    let mut config = load(paths)?;
    let rel = under_home(&path)?;
    let rel = rel.as_path();
    let mut e = engine(paths, &config)?;
    if !e.held_settings().iter().any(|p| p.as_path() == rel) {
        return Err(
            fail::not_found(format!("~/{} is not waiting to be resolved", rel.display()))
                .hint("Try: omacloud status --scope settings")
                .into(),
        );
    }
    let kept = match keep {
        Keep::Local => "local",
        Keep::Remote => "remote",
        Keep::Each => "each",
    };
    let display_path = format!("~/{}", rel.display());
    let shell_path = format!("~/{}", sh_quote(&rel.display().to_string()));
    let retry = format!("{retry_prefix} {shell_path} --keep {kept} --yes");
    confirm_cmd(
        yes,
        &format!("resolving settings conflict for {display_path} (--keep {kept})"),
        &format!(
            "Resolve settings conflict for {display_path} keeping {kept}? \
             (Inspect the diff first with `omacloud status --scope settings`.)"
        ),
        &retry,
    )?;
    // each computer's: this one's is backed up only from here
    if matches!(keep, Keep::Each) && set_file_choice(&mut config, rel, Choice::Backup)? {
        save(paths, &config)?;
        e = engine(paths, &config)?;
    }
    e.resolve_setting(rel, matches!(keep, Keep::Remote))?;
    e.sync()?;
    invalidate_status_cache(paths);
    Ok(Response::new(
        json!({ "resolved": display_path, "kept": kept }),
        format!("resolved {}", rel.display()),
    ))
}

/// A settings file given on the command line, relative to home.
fn under_home(path: &Path) -> Result<PathBuf> {
    let home = home_dir()?;
    let abs = if let Some(rest) = path.to_str().and_then(|s| s.strip_prefix("~/")) {
        home.join(rest)
    } else if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let raw = abs.strip_prefix(&home).map_err(|_| {
        fail::usage(format!("{} is not under your home", abs.display()))
            .hint("give a setting like ~/.config/hypr/bindings.lua")
    })?;
    // drop `.` components, and reject `..` which would name another file than the manifest matched
    let mut rel = PathBuf::new();
    for c in raw.components() {
        match c {
            std::path::Component::Normal(p) => rel.push(p),
            std::path::Component::CurDir => {}
            _ => {
                return Err(fail::usage(format!("{} names a file through `..`", path.display()))
                    .hint("give the file's own path, like ~/.config/hypr/bindings.lua")
                    .into());
            }
        }
    }
    if rel.as_os_str().is_empty() {
        return Err(
            fail::usage(format!("{} is your home folder, not a file under it", path.display()))
                .hint("give a setting like ~/.config/hypr/bindings.lua")
                .into(),
        );
    }
    Ok(rel)
}

/// What a computer chooses for something that can sync.
#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Choice {
    /// The same on every computer
    Sync,
    /// Backed up from this computer only, not synced
    Backup,
    /// Neither synced nor backed up here
    Off,
}

impl Choice {
    /// As `choose` takes it, and as the choices other computers read.
    fn word(self) -> &'static str {
        match self {
            Choice::Sync => "sync",
            Choice::Backup => "backup",
            Choice::Off => "off",
        }
    }

    /// As `choose` shows it.
    fn label(word: &str) -> &'static str {
        match word {
            "sync" => "synced",
            "backup" => "backed up only",
            "off" => "off",
            _ => "-",
        }
    }
}

/// Set this computer's choice for a settings file (`rel`, relative to home)
/// in `config`; returns whether it changed. Fails when the file can't be
/// chosen that way.
fn set_file_choice(config: &mut Config, rel: &Path, choice: Choice) -> Result<bool> {
    let manifest = Manifest::load()?;
    let shown = format!("~/{}", rel.display());
    if !manifest.lists(rel) {
        return Err(fail::usage(format!("{shown} isn't a settings file Omacloud syncs"))
            .hint("`omacloud choose` shows what it syncs; an app's settings that merge (Chromium, an agent's settings.json) go by their group")
            .into());
    }
    // about this computer whatever is chosen: backed up only, or off
    let by_default = manifest.own_by_default(rel);
    let its_own = !by_default && manifest.is_machine(rel);
    if its_own && choice == Choice::Sync {
        return Err(
            fail::usage(format!("{shown} is about this computer, so it doesn't sync"))
                .hint(format!("choose backup or off: `omacloud choose {shown} backup`"))
                .into(),
        );
    }
    if choice != Choice::Sync || by_default {
        settings_here(config)?;
        let group = omacloud_core::settings::group_of(rel);
        if config.settings_skip.contains(group) {
            return Err(
                fail::usage(format!("{shown} is in {group}, which is off on this computer"))
                    .hint(format!("`omacloud choose {group} sync` first"))
                    .into(),
            );
        }
        // a link would be neither synced nor backed up from here
        if omacloud_core::settings::via_link(&home_dir()?, rel) {
            return Err(fail::usage(format!("{shown} is a link"))
                .hint("choose the file it points to")
                .into());
        }
    }
    // synced is the default, and backed up only for a file about this
    // computer or one each computer keeps until it shares it: neither is
    // written down
    let default = if its_own || by_default {
        Choice::Backup
    } else {
        Choice::Sync
    };
    let new = (choice != default).then_some(choice);
    let was = match new {
        Some(c) => config.settings_files.insert(rel.to_path_buf(), c),
        None => config.settings_files.remove(rel),
    };
    Ok(was != new)
}

/// Fails unless settings sync on this computer.
fn settings_here(config: &Config) -> Result<()> {
    if config.settings {
        return Ok(());
    }
    Err(fail::usage("settings don't sync on this computer")
        .hint("`omacloud choose settings sync` first")
        .into())
}

/// What `omacloud choose` was given.
enum Chosen {
    /// All settings, or one group of them
    Settings(Option<String>),
    /// A folder of the account, or something in one: where it is here, and
    /// its name in the account
    InFolder(PathBuf, PathBuf),
    /// A settings file, relative to home
    File(PathBuf),
}

/// CLI action for `omacloud choose <what> <action>`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
enum ChooseAction {
    /// The same on every computer
    Sync,
    /// Backed up from this computer only, not synced (settings files)
    Backup,
    /// Neither synced nor backed up here
    Off,
    /// Take a home folder out of the cloud (keeps local files; requires `--yes` off-TTY)
    Remove,
}

/// `omacloud choose`: what syncs on each computer, or a change to this one's.
fn choose(paths: &Paths, what: Option<String>, action: Option<ChooseAction>, yes: bool, limit: Option<usize>) -> Out {
    let (what, action) = match (what, action) {
        (None, _) => return choices(paths, limit.unwrap_or(CHOOSE_DEFAULT_LIMIT)),
        (Some(what), None) => {
            return Err(
                fail::usage(format!("say what {what} should do: sync, backup, off or remove"))
                    .hint(format!(
                        "Try: omacloud choose {} sync  (or `backup` / `off` / `remove --yes`)",
                        sh_quote(&what)
                    ))
                    .into(),
            );
        }
        (Some(what), Some(action)) => {
            if limit.is_some() {
                return Err(fail::usage("--limit only applies when listing with `omacloud choose`")
                    .hint("Try: omacloud choose --limit 30")
                    .into());
            }
            (what, action)
        }
    };
    let choice = match action {
        ChooseAction::Sync => Choice::Sync,
        ChooseAction::Backup => Choice::Backup,
        ChooseAction::Off => Choice::Off,
        ChooseAction::Remove => {
            return folders(paths, None, FoldersCmd::Remove { name: what, yes });
        }
    };
    let mut config = load(paths)?;
    let chosen = chosen(paths, &config, &what)?;
    if choice == Choice::Backup && !matches!(chosen, Chosen::File(_)) {
        return Err(fail::usage("only a settings file can be backed up only")
            .hint("Try: omacloud choose <folder-or-group> sync  (or `off`; `backup` is for settings files only)")
            .into());
    }
    let on = choice == Choice::Sync;
    let shown = match chosen {
        Chosen::Settings(None) => {
            config.settings = on;
            save(paths, &config)?;
            what
        }
        Chosen::Settings(Some(group)) => {
            settings_here(&config)?;
            if on {
                _ = config.settings_skip.remove(&group);
            } else {
                _ = config.settings_skip.insert(group.clone());
            }
            save(paths, &config)?;
            group
        }
        Chosen::InFolder(abs, account) => {
            let name = account.to_string_lossy().into_owned();
            let top = account.components().count() == 1;
            // a subfolder left out here may not be on disk to look at
            if top || abs.is_dir() || (on && config.folders.exclude.contains(&name)) {
                // adding takes a skipped folder back too, and also one that
                // was left out here and never synced (Music, at setup)
                let action = match (top, on) {
                    (true, true) => FoldersCmd::Add { name: name.clone() },
                    (true, false) => FoldersCmd::Skip { name: name.clone() },
                    (false, true) => FoldersCmd::Include { path: name.clone() },
                    (false, false) => FoldersCmd::Exclude { path: name.clone() },
                };
                folders(paths, None, action)?;
                config = load(paths)?;
            } else {
                set_ignore_rule(paths, &account, abs.is_dir(), !on)?;
            }
            name
        }
        Chosen::File(rel) => {
            if set_file_choice(&mut config, &rel, choice)? {
                save(paths, &config)?;
            }
            format!("~/{}", rel.display())
        }
    };
    let mut e = engine(paths, &config)?;
    let mut out = String::new();
    // the latest version holds only what this computer backs up
    if let Err(err) = e.tidy_own() {
        say!(out, "an older copy backed up from this computer stays for now: {err:#}");
    }
    _ = record_choices(paths, &config, &mut e, None);
    let label = Choice::label(choice.word());
    say!(out, "{shown}: {label} on this computer");
    Ok(Response::new(
        json!({ "what": shown, "choice": choice.word() }),
        format!("{shown}: {label}"),
    )
    .human(out.trim_end()))
}

/// What `what` names: `settings`, a group, a folder of the account by its
/// name (`Pictures`, `Documents/Notes`) or a path in one, or a settings file.
fn chosen(paths: &Paths, config: &Config, what: &str) -> Result<Chosen> {
    if what == "settings" {
        return Ok(Chosen::Settings(None));
    }
    if SETTINGS_GROUPS.contains(&what) {
        return Ok(Chosen::Settings(Some(what.to_string())));
    }
    let abs = match what.strip_prefix("~/") {
        Some(rest) => home_dir()?.join(rest),
        // a folder or subfolder of home by its name alone (`Work`, `Documents/Notes`),
        // wherever this runs
        None if !what.starts_with(['/', '.']) && config.folder.join(what).is_dir() => config.folder.join(what),
        None => absolute(Path::new(what))?,
    };
    let mut e = engine(paths, config)?;
    e.load_folders()?;
    let mut names: std::collections::BTreeSet<String> = e.folder_list().into_iter().map(|(n, _)| n).collect();
    names.extend(config.folders.skip.iter().cloned());
    // whether a path is in a folder of the account, by its first part
    let in_account = |p: &Path| {
        p.components()
            .next()
            .is_some_and(|c| names.contains(&*c.as_os_str().to_string_lossy()))
    };
    if !what.starts_with(['/', '~', '.']) && in_account(Path::new(what)) {
        let account = PathBuf::from(what);
        return Ok(Chosen::InFolder(e.on_disk(&account), account));
    }
    // a folder of home by a name not made yet (`Music`): syncing it makes it
    if !what.is_empty() && !what.contains('/') && !what.starts_with(['.', '~']) && !abs.exists() {
        let account = PathBuf::from(folder_name(&config.folder, what)?);
        return Ok(Chosen::InFolder(config.folder.join(what), account));
    }
    let in_folder = abs
        .strip_prefix(&config.folder)
        .ok()
        .and_then(|rel| e.account_path(rel))
        .filter(|account| {
            // a folder of home not synced yet (`~/Work`, `~/iCloud Drive`) is added like Music,
            // and a `.nosync` subfolder (`Documents/Notes`) is handled as a folder choice too
            let new_folder =
                account.components().count() == 1 && !account.to_string_lossy().starts_with('.') && abs.is_dir();
            let held_sub = account.components().count() == 2
                && !account.to_string_lossy().starts_with('.')
                && abs.join(omacloud_core::sync::HELD_MARKER).is_file();
            in_account(account) || new_folder || held_sub
        });
    Ok(match in_folder {
        Some(account) => Chosen::InFolder(abs, account),
        None => Chosen::File(under_home(&abs)?),
    })
}

/// Unescape a single ignore rule written by [`set_ignore_rule`], preserving
/// escaped backslashes and trailing spaces.
fn unescape_ignore_rule(rule: &str) -> String {
    let mut out = String::with_capacity(rule.len());
    let mut chars = rule.chars();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(next) = chars.next()
        {
            out.push(next);
            continue;
        }
        out.push(c);
    }
    out
}

/// Leave one path of a folder that syncs out here, or take it back, through
/// this computer's ignore rules (`~/.config/omacloud/ignore`).
fn set_ignore_rule(paths: &Paths, account: &Path, dir: bool, off: bool) -> Result<()> {
    let mut rule = String::from("/");
    for c in account.to_string_lossy().chars() {
        if "\\*?[]!# ".contains(c) {
            rule.push('\\');
        }
        rule.push(c);
    }
    if dir {
        rule.push('/');
    }
    let file = paths.ignore();
    let text = match fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).context("reading ignore rules"),
    };
    let mut lines: Vec<&str> = text
        .lines()
        .filter(|l| l.strip_suffix('\r').unwrap_or(l).trim_start() != rule)
        .collect();
    if off {
        lines.push(&rule);
    }
    let mut new = lines.join("\n");
    if !new.is_empty() {
        new.push('\n');
    }
    if new != text {
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&file, new).context("writing ignore rules")?;
    }
    Ok(())
}

/// What syncs on this computer, as the others show it: each folder, group
/// of settings and settings file with a choice made (or made for it).
fn my_choices(paths: &Paths, config: &Config, e: &mut Engine, own_settings: Option<&[PathBuf]>) -> Value {
    let mut folders = serde_json::Map::new();
    let f = &config.folders;
    _ = e.load_folders();
    let synced = e.folder_list();
    for (name, _) in &synced {
        _ = folders.insert(name.clone(), json!("sync"));
    }
    for name in &f.include_held {
        let parent = name.split('/').next().unwrap_or("");
        if synced.iter().any(|(n, _)| n == parent) && !f.exclude.contains(name) {
            _ = folders.insert(name.clone(), json!("sync"));
        }
    }
    for name in f.skip.iter().chain(&f.exclude).chain(e.held_folders()) {
        _ = folders.insert(name.clone(), json!("off"));
    }
    // paths `choose` left out through the ignore rules
    for line in fs::read_to_string(paths.ignore()).unwrap_or_default().lines() {
        let line = line.strip_suffix('\r').unwrap_or(line).trim_start();
        if let Some(rule) = line.strip_prefix('/') {
            let path = unescape_ignore_rule(rule.strip_suffix('/').unwrap_or(rule));
            _ = folders.insert(path, json!("off"));
        }
    }
    let mut settings = serde_json::Map::new();
    _ = settings.insert("settings".into(), json!(if config.settings { "sync" } else { "off" }));
    for g in SETTINGS_GROUPS {
        let on = config.settings && !config.settings_skip.contains(*g);
        _ = settings.insert((*g).into(), json!(if on { "sync" } else { "off" }));
    }
    let mut files = serde_json::Map::new();
    if config.settings {
        // what's backed up only from here, then each file chosen (one that
        // isn't here still shows)
        let owned;
        let own = match own_settings {
            Some(own) => own,
            None => {
                owned = e.own_settings();
                &owned
            }
        };
        for p in own {
            _ = files.insert(format!("~/{}", p.display()), json!("backup"));
        }
        for (p, c) in &config.settings_files {
            _ = files.insert(format!("~/{}", p.display()), json!(c.word()));
        }
    }
    // where the daemon's doorbell answers. A command run beside it has none of its own: it keeps the
    // address recorded last, or the other computers would stop ringing this one until the daemon wrote it again
    let doorbell = doorbell::reach().or_else(|| {
        e.choices().remove(&e.device_key())?["doorbell"]
            .as_str()
            .map(str::to_owned)
    });
    json!({ "name": config.device, "folders": folders, "settings": settings, "files": files,
            "doorbell": doorbell })
}

/// Publish this computer's choices, for `omacloud choose` on the others;
/// the next sync carries them. Returns them.
fn record_choices(paths: &Paths, config: &Config, e: &mut Engine, own_settings: Option<&[PathBuf]>) -> Value {
    let mine = my_choices(paths, config, e, own_settings);
    if let Err(err) = e.record_choices(&mine) {
        warn!("recording what syncs here: {err:#}");
    }
    mine
}

/// `omacloud choose` with nothing given: every computer's choices side by side.
fn choices(paths: &Paths, limit: usize) -> Out {
    let config = load(paths)?;
    let mut e = engine(paths, &config)?;
    let (data, text, total, shown) = choice_table(paths, &config, &mut e, limit);
    let n = data["devices"].as_array().map_or(0, Vec::len);
    let summary = if total == 0 {
        "No sync choices configured (0).".to_string()
    } else if shown < total {
        format!(
            "what syncs on {n} computer{} (showing {shown} of {total} items; pass --limit 0 for all)",
            if n == 1 { "" } else { "s" }
        )
    } else {
        format!("what syncs on {n} computer{}", if n == 1 { "" } else { "s" })
    };
    Ok(Response::new(data, summary).human(text).count(total))
}

/// Every computer's choices: as data (`devices`, `items`), and as a table.
/// This computer's are recorded first, as they stand now.
fn choice_table(paths: &Paths, config: &Config, e: &mut Engine, limit: usize) -> (Value, String, usize, usize) {
    let mine = record_choices(paths, config, e, None);
    let me = e.device_key();
    let members = e.state().devices.members();
    let recorded = e.choices();
    let empty = json!({});
    let of = |k: &String| {
        if *k == me {
            &mine
        } else {
            recorded.get(k).unwrap_or(&empty)
        }
    };
    // this computer first, then the others by name
    let mut devices: Vec<(String, String)> = members.valid.into_iter().collect();
    devices.sort_by_key(|(k, name)| (*k != me, name.clone()));
    let mut out = String::new();
    let mut rows: Vec<(&str, String)> = Vec::new();
    for kind in ["folders", "settings", "files"] {
        let mut names = std::collections::BTreeSet::new();
        for (k, _) in &devices {
            if let Some(m) = of(k)[kind].as_object() {
                names.extend(m.keys().cloned());
            }
        }
        // all settings first, then each group
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort_by_key(|n| n != "settings");
        rows.extend(names.into_iter().map(|n| (kind, n)));
    }
    let total = rows.len();
    let shown = bounded_len(total, limit);
    let visible = &rows[..shown];
    let width = visible.iter().map(|(_, n)| n.chars().count()).max().unwrap_or(0).max(8);
    let mut header = format!("{:width$}", "");
    for (k, name) in &devices {
        let this = if *k == me { " (this one)" } else { "" };
        header.push_str(&format!("  {:<18}", format!("{name}{this}")));
    }
    say!(out, "{}", header.trim_end());
    let mut last = "";
    let mut table = Vec::new();
    for (kind, name) in visible {
        if *kind != last {
            say!(
                out,
                "{}",
                match *kind {
                    "folders" => "Folders",
                    "settings" => "Settings",
                    _ => "Settings files",
                }
            );
            last = kind;
        }
        let mut line = format!("{name:width$}");
        let mut by_device = serde_json::Map::new();
        for (k, device) in &devices {
            // a computer that doesn't say (an older version): a dash
            let word = of(k)[*kind][name].as_str().unwrap_or("-");
            line.push_str(&format!("  {:<18}", Choice::label(word)));
            _ = by_device.insert(device.clone(), json!(word));
        }
        say!(out, "{}", line.trim_end());
        table.push(json!({ "kind": kind, "name": name, "choices": by_device }));
    }
    if total == 0 {
        say!(out, "No sync choices configured (0).");
    } else if shown < total {
        say!(out, "\nshowing {shown} of {total} items (pass --limit 0 for all)");
    }
    say!(out);
    say!(
        out,
        "synced: the same on every computer · backed up only: from this computer, not synced"
    );
    say!(out, "off: neither synced nor backed up from that computer");
    say!(
        out,
        "change one here: omacloud choose <folder, group or file> sync|backup|off"
    );
    let names: Vec<&String> = devices.iter().map(|(_, n)| n).collect();
    let mut data = json!({ "devices": names, "this_device": config.device, "items": table });
    if shown < total {
        data["total"] = json!(total);
        data["truncated"] = json!(true);
    }
    (data, out.trim_end().to_string(), total, shown)
}

/// Where the list of settings to sync comes from.
fn settings_source() -> &'static str {
    if std::env::var_os("OMARCHY_PATH")
        .map_or_else(|| PathBuf::from("/usr/share/omarchy"), PathBuf::from)
        .join("default/dots/manifest")
        .is_file()
    {
        "Omarchy's dots manifest"
    } else {
        "the dots manifest bundled with omacloud"
    }
}

fn settings_text(st: &omacloud_core::SettingsStatus) -> String {
    let mut out = String::new();
    match (st.on, &st.dormant) {
        (false, _) => say!(out, "settings sync is off (`omacloud choose settings sync`)"),
        (true, Some(why)) => say!(out, "settings sync stands down: {why}"),
        (true, None) => say!(out, "settings sync is on, following {}", settings_source()),
    }
    out.push_str(&groups_text(&st.groups, "  "));
    if !st.own.is_empty() {
        say!(out, "  backed up only, from this computer:");
        let shown = st.own.len().min(DEFAULT_LIMIT);
        for p in st.own.iter().take(shown) {
            say!(out, "    ~/{}", p.display());
        }
        if shown < st.own.len() {
            say!(
                out,
                "    showing {shown} of {} backed-up-only files (use `omacloud status --scope settings --json` for all)",
                st.own.len()
            );
        }
    }
    if st.on && st.dormant.is_none() && st.held.is_empty() {
        say!(out, "  conflicts: none (0)");
    }
    for p in &st.held {
        let shell_path = format!("~/{}", sh_quote(&p.display().to_string()));
        say!(
            out,
            "  waiting: ~/{} changed here and on another device; inspect diff (`omacloud status --scope settings`), \
             confirm with owner, then `omacloud conflicts resolve {shell_path} --keep local|remote|each --yes`",
            p.display()
        );
    }
    out
}

/// Each settings group and how it stands, one line each, then what to do.
fn groups_text(groups: &[omacloud_core::merged::Item], indent: &str) -> String {
    let mut out = String::new();
    for g in groups {
        let state = match (g.group.as_str(), g.state.as_str()) {
            (_, "synced") => "in sync",
            (_, "new") => "not synced yet",
            ("chromium", "waiting") => "waiting for Chromium to close",
            (_, "waiting") => "waiting to apply",
            (_, "install") => "to install",
            (_, "settled") => "edits settled",
            (_, "refused") => "not applied",
            (_, "failed") => "can't write",
            (_, "conflict") => "to resolve",
            (_, "unavailable") => "not available",
            (_, other) => other,
        };
        say!(out, "{indent}{:<22} {state}: {}", g.title, g.detail);
        for i in &g.install {
            say!(out, "{indent}  install {}: {}", i.name, i.command.join(" "));
        }
        for n in &g.not_synced {
            say!(out, "{indent}  not synced: {n}");
        }
    }
    out
}

/// A path given on the command line, relative to home, or
/// (for a setting under home) under the settings prefix.
fn relative(config: &Config, e: &mut Engine, path: &Path) -> Result<PathBuf> {
    // the account's folders, those other computers added among them
    e.load_folders()?;
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    if let Ok(rel) = abs.strip_prefix(&config.folder) {
        // what's outside the folders that sync is settings
        if let Some(path) = e.account_path(rel) {
            // a folder skipped here is still the account's folder
            let skipped = path
                .components()
                .next()
                .and_then(|c| c.as_os_str().to_str())
                .is_some_and(|n| config.folders.skip.contains(n));
            if e.syncs(&path) || skipped || !config.settings {
                return Ok(path);
            }
        }
    }
    if config.settings
        && let Ok(rest) = abs.strip_prefix(home_dir()?)
    {
        return Ok(e.setting_path(rest));
    }
    if path.is_relative() {
        return Ok(path.to_path_buf()); // taken as folder relative
    }
    Err(
        fail::usage(format!("{} is not inside {}", path.display(), config.folder.display()))
            .hint("give a path inside a folder that syncs")
            .into(),
    )
}

/// `p` made absolute, with symlinks resolved as far as it exists. It makes
/// nothing: `init` creates the folder only once it knows it goes ahead.
fn absolute(p: &Path) -> Result<PathBuf> {
    // Resolve what exists (symlinks included); a `..` in the part that does not
    // exist yet is taken lexically, so `new/../B` stores `…/B`. Nothing is created.
    let mut out = PathBuf::new();
    for c in std::path::absolute(p)?.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => {
                out.push(other);
                if let Ok(real) = fs::canonicalize(&out) {
                    out = real;
                }
            }
        }
    }
    Ok(out)
}

fn leftover_text(r: &omacloud_core::Rotated) -> String {
    if r.left == 0 {
        "the old repository is deleted".to_string()
    } else {
        format!(
            "{} or more files of the old repository couldn't be deleted; a later rotation tries again",
            r.left
        )
    }
}

fn secrets(paths: &Paths, top_limit: Option<usize>, action: SecretsCmd) -> Out {
    use omacloud_core::secrets;
    if top_limit.is_some() && !matches!(action, SecretsCmd::List { .. }) {
        return Err(fail::usage("--limit only applies to `omacloud secrets list`")
            .hint("Try: omacloud secrets list --limit 20")
            .into());
    }
    let config = load(paths)?;
    if !config.settings {
        return Err(fail::settings_off("secrets bundles").into());
    }
    let mut e = engine(paths, &config)?;
    let home = home_dir()?;
    match action {
        SecretsCmd::List { limit: sub_limit } => {
            let eff_limit = sub_limit.or(top_limit).unwrap_or(DEFAULT_LIMIT);
            e.sync()?;
            let devices = e.secrets_devices();
            let total = devices.len();
            let shown = bounded_len(total, eff_limit);
            let visible = devices[..shown].to_vec();
            let summary = if total == 0 {
                "No secrets bundles (0).".to_string()
            } else if shown < total {
                format!("showing {shown} of {total} devices with secrets bundles (pass --limit 0 for all)")
            } else {
                format!("{} saved a secrets bundle", counted(total, "device"))
            };
            let human = if total == 0 {
                "No secrets bundles (0). Save this device's with: omacloud secrets save".to_string()
            } else if shown < total {
                format!(
                    "{}\n\nshowing {shown} of {total} devices with secrets bundles (pass --limit 0 for all)",
                    visible.join("\n")
                )
            } else {
                visible.join("\n")
            };
            Ok(Response::new(&visible, summary)
                .human(human)
                .ids(visible.clone())
                .count(total))
        }
        SecretsCmd::Save => {
            let list_file = paths.config.with_file_name("secrets");
            let list = match fs::read_to_string(&list_file) {
                Ok(text) => Some(text),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => return Err(err).context("reading the secrets list"),
            };
            let entries = secrets::collect(&home, &secrets::paths(list.as_deref())?)?;
            if entries.is_empty() {
                return Err(fail::not_found("none of the secrets paths exist here")
                    .hint(format!(
                        "List the paths to save in {}, then Try: omacloud secrets save",
                        list_file.display()
                    ))
                    .into());
            }
            let mut out = String::new();
            for en in &entries {
                say!(out, "  ~/{}", en.path.display());
            }
            e.put_secrets(&secrets::seal(&config.root, &entries)?)?;
            e.sync()?;
            let summary = format!(
                "sealed {} files for {}; only the recovery code opens them",
                entries.len(),
                config.device
            );
            say!(out, "{summary}");
            let files: Vec<String> = entries.iter().map(|en| format!("~/{}", en.path.display())).collect();
            Ok(
                Response::new(json!({ "device": config.device, "files": files }), summary)
                    .human(out.trim_end())
                    .count(entries.len()),
            )
        }
        SecretsCmd::Restore { from, yes } => {
            e.sync()?;
            if !e.secrets_devices().contains(&from) {
                return Err(fail::not_found(format!("no secrets bundle from {from}"))
                    .hint("Try: omacloud secrets list")
                    .into());
            }
            let sealed = e.secrets_of(&from)?;
            let code = read_recovery_code()?;
            let root =
                omacloud_core::devices::root_key(&code).map_err(|e| fail::recovery_code_rejected(format!("{e:#}")))?;
            let entries = secrets::open(&root, &sealed).map_err(|e| fail::recovery_code_rejected(format!("{e:#}")))?;
            let changes = secrets::changes(&home, &entries);
            let list: Vec<Value> = changes
                .iter()
                .map(|en| {
                    let action = if home.join(&en.path).exists() { "replace" } else { "new" };
                    json!({ "path": format!("~/{}", en.path.display()), "action": action })
                })
                .collect();
            let mut data = json!({ "from": from, "changes": list, "written": 0, "backups": null });
            if changes.is_empty() {
                return Ok(
                    Response::new(data, format!("No secret changes needed from {from} (0)."))
                        .human(format!(
                            "No secret changes needed (0). This device already has {from}'s secrets."
                        ))
                        .count(0),
                );
            }
            let mut out = String::new();
            for c in &list {
                say!(
                    out,
                    "  {:<8} {}",
                    c["action"].as_str().unwrap_or_default(),
                    c["path"].as_str().unwrap_or_default()
                );
            }
            let retry = format!("omacloud secrets restore --from {} --yes", sh_quote(&from));
            if !yes {
                // Interactive terminal users already typed their 28-character recovery code:
                // show the preview and ask `[y/N]` right away so they don't have to type it twice.
                if output::interactive(mode()) {
                    eprintln!("{out}");
                    confirm_cmd(
                        false,
                        "writing secrets",
                        &format!("Write {}?", counted(changes.len(), "file")),
                        &retry,
                    )?;
                } else {
                    say!(out, "Nothing was changed. Confirm with the owner, then Try: {retry}");
                    return Ok(Response::new(
                        data,
                        format!(
                            "{} would change; nothing was changed (confirm with owner, then Try: {retry})",
                            counted(changes.len(), "file")
                        ),
                    )
                    .human(out.trim_end())
                    .count(changes.len()));
                }
            }
            let stamp = omacloud_core::jiff::Zoned::now().strftime("%Y%m%d-%H%M%S");
            let backups = paths.data.join(format!("secrets-backup/{stamp}"));
            let written = secrets::restore(&home, &entries, &backups)?;
            let summary = format!("wrote {} files", written.len());
            say!(out, "{summary}");
            data["written"] = json!(written.len());
            if backups.exists() {
                say!(out, "the files they replaced are in {}", backups.display());
                data["backups"] = json!(backups);
            }
            Ok(Response::new(data, summary).human(out.trim_end()).count(written.len()))
        }
    }
}

/// The recovery code from `OMACLOUD_RECOVERY_CODE`, or asked for on stdin.
fn read_recovery_code() -> Result<String> {
    read_secret("OMACLOUD_RECOVERY_CODE", "recovery code")
}

/// Restores terminal echo settings even on early return or panic.
struct EchoGuard(Option<libc::termios>);

impl Drop for EchoGuard {
    fn drop(&mut self) {
        if let Some(old) = self.0 {
            // SAFETY: restoring the termios captured from STDIN_FILENO
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw const old) };
            eprintln!();
        }
    }
}

/// A secret from the environment variable `var`, or asked for on stdin
/// without echoing it: never from the command line, where other processes
/// can read it.
fn read_secret(var: &str, what: &str) -> Result<String> {
    if let Ok(s) = std::env::var(var)
        && !s.trim().is_empty()
    {
        return Ok(s);
    }
    // asked only where someone can answer
    if !output::interactive(mode()) {
        return Err(fail::usage(format!("the {what} is needed"))
            .hint(format!(
                "Ask the owner to run this in their terminal, or set {var} in the environment"
            ))
            .into());
    }
    eprint!("{what}: ");
    // SAFETY: termios calls on stdin with a zeroed, then filled, struct
    let _guard = EchoGuard(unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        (libc::tcgetattr(libc::STDIN_FILENO, &raw mut t) == 0).then(|| {
            let old = t;
            t.c_lflag &= !libc::ECHO;
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw const t);
            old
        })
    });
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    drop(_guard);
    let secret = line.trim().to_string();
    if secret.is_empty() {
        return Err(fail::usage(format!("no {what} given")).into());
    }
    Ok(secret)
}

const STATUS_CACHE_VERSION: u32 = 1;
const STATUS_CACHE_TTL_SECS: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StatusFileStamp {
    secs: u64,
    nanos: u32,
    len: u64,
    ino: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StatusCache {
    version: u32,
    at: u64,
    config_stamp: Option<StatusFileStamp>,
    state_stamp: Option<StatusFileStamp>,
    synced_head: Option<u64>,
    synced_folders: Vec<String>,
    settings: omacloud_core::SettingsStatus,
    held_diffs: BTreeMap<String, String>,
    file_conflicts: Vec<Value>,
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn status_file_stamp(path: &Path) -> Option<StatusFileStamp> {
    use std::os::unix::fs::MetadataExt as _;
    let m = fs::metadata(path).ok()?;
    let modified = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(StatusFileStamp {
        secs: modified.as_secs(),
        nanos: modified.subsec_nanos(),
        len: m.len(),
        ino: m.ino(),
    })
}

fn invalidate_status_cache(paths: &Paths) {
    _ = fs::remove_file(paths.status_cache());
}

fn build_held_diffs(e: &Engine, held: &[PathBuf]) -> BTreeMap<String, String> {
    held.iter()
        .filter_map(|rel| e.held_diff(rel).map(|diff| (rel.display().to_string(), diff)))
        .collect()
}

pub(crate) fn write_status_cache(paths: &Paths, config: &Config, e: &Engine) {
    let synced = e.folder_list();
    let settings = e.settings_status();
    let held_diffs = build_held_diffs(e, &settings.held);
    let file_conflicts = find_file_conflicts(&config.folder, &synced);
    let cache = StatusCache {
        version: STATUS_CACHE_VERSION,
        at: unix_now_secs(),
        config_stamp: status_file_stamp(&paths.config),
        state_stamp: status_file_stamp(&paths.state()),
        synced_head: e.state().base.as_ref().map(|b| b.seq),
        synced_folders: synced.iter().map(|(name, _)| name.clone()).collect(),
        settings,
        held_diffs,
        file_conflicts,
    };
    let path = paths.status_cache();
    if let Some(parent) = path.parent() {
        _ = create_private_dir(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(&cache)
        && let Err(err) = omacloud_core::head::write_private(&path, &bytes)
    {
        debug!("writing status cache {}: {err:#}", path.display());
    }
}

fn read_fresh_status_cache(
    paths: &Paths,
    synced_head: Option<u64>,
    synced_folders: Option<&[String]>,
    now: u64,
) -> Option<StatusCache> {
    let bytes = fs::read(paths.status_cache()).ok()?;
    let cache: StatusCache = serde_json::from_slice(&bytes).ok()?;
    if cache.version != STATUS_CACHE_VERSION {
        return None;
    }
    if cache.at > now.saturating_add(60) || now.saturating_sub(cache.at) > STATUS_CACHE_TTL_SECS {
        return None;
    }
    if cache.config_stamp != status_file_stamp(&paths.config) {
        return None;
    }
    if cache.state_stamp != status_file_stamp(&paths.state()) {
        return None;
    }
    if cache.synced_head != synced_head {
        return None;
    }
    if let Some(want) = synced_folders
        && cache.synced_folders.as_slice() != want
    {
        return None;
    }
    if !cache
        .file_conflicts
        .iter()
        .all(|c| c["path"].as_str().is_some_and(|p| Path::new(p).exists()))
    {
        return None;
    }
    Some(cache)
}

fn secrets_preview_list(paths: &Paths, folder: &Path) -> Vec<String> {
    let list_file = paths.config.with_file_name("secrets");
    let list = fs::read_to_string(&list_file).ok();
    omacloud_core::secrets::paths(list.as_deref())
        .ok()
        .and_then(|spec| omacloud_core::secrets::list(folder, &spec).ok())
        .map(|items| items.into_iter().map(|path| format!("~/{}", path.display())).collect())
        .unwrap_or_default()
}

fn already_on_plan(standing: &Value, plan: &str, yearly: bool) -> bool {
    standing["plan"].as_str() == Some(plan) && (!yearly || standing["interval"].as_str() == Some("year"))
}

fn peer_folder_counts(
    choices: &BTreeMap<String, Value>,
    valid_members: &BTreeMap<String, String>,
    me: &str,
) -> BTreeMap<String, usize> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (dev_key, val) in choices {
        if dev_key == me || (!valid_members.is_empty() && !valid_members.contains_key(dev_key)) {
            continue;
        }
        if let Some(obj) = val["folders"].as_object() {
            for (name, choice) in obj {
                if choice.as_str() == Some("sync") {
                    *counts.entry(name.clone()).or_insert(0) += 1;
                }
            }
        }
    }
    counts
}

fn build_folders_json(config: &Config, e: &Engine, me: &str, synced: &[(String, PathBuf)]) -> Value {
    let valid_members = e.state().devices.members().valid;
    let peer_counts = peer_folder_counts(&e.choices(), &valid_members, me);
    let f = &config.folders;
    let dirs = UserDirs::load(&config.folder);
    let here = |name: &str| folder_here(&config.folder, &dirs.names, name);
    let others: Vec<_> = other_folders(&dirs, synced, &f.skip).into_iter().map(here).collect();
    let skipped: Vec<_> = f.skip.iter().map(|s| here(s)).collect();
    let held: Vec<_> = held_folders(&config.folder, &dirs, synced, f)
        .into_iter()
        .map(|(name, path, syncing, parent_synced)| {
            json!({
                "name": name,
                "path": path,
                "syncing": syncing,
                "parent_synced": parent_synced,
            })
        })
        .collect();
    json!({
        "synced": synced.iter()
            .map(|(name, path)| json!({
                "name": name,
                "path": path,
                "peers": peer_counts.get(name).copied().unwrap_or(0),
            }))
            .collect::<Vec<_>>(),
        "skipped": skipped,
        "others": others,
        "more": more_folders(&config.folder, &dirs, synced, &f.skip)
            .iter()
            .map(|n| here(n))
            .collect::<Vec<_>>(),
        "held": held,
        "excluded": f.exclude,
    })
}

fn build_limits_json(config: &Config) -> Value {
    let skill_installed = agent_skill::home()
        .map(|h| h.join(".agents/skills/omacloud/SKILL.md").is_file())
        .unwrap_or(false);
    json!({
        "bandwidth": config.limits.bandwidth,
        "pause_on_battery_below": config.limits.pause_on_battery_below,
        "notifications": config.notifications,
        "keep_days": config.keep_days(),
        "bar": bar::is_shown(&Paths::config_home()),
        "skill": skill_installed,
    })
}

fn device_role(members: &omacloud_core::devices::Members, me: &str) -> &'static str {
    if members.valid.contains_key(me) {
        "member"
    } else if members.revoked.contains_key(me) {
        "removed"
    } else {
        "waiting"
    }
}

fn read_storage_standing(paths: &Paths) -> Option<Value> {
    paths
        .hosted()
        .exists()
        .then(|| fs::read(paths.storage_standing()).ok())
        .flatten()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
}

fn read_noisy_files(paths: &Paths, daemon: bool) -> Vec<omacloud_core::Noisy> {
    daemon
        .then(|| fs::read(paths.noisy()).ok())
        .flatten()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn build_repo_json(repo: &RepoSpec) -> Value {
    json!({
        "kind": storage_kind(repo),
        "repository": repo.repository,
        "bucket": repo.options.get("bucket"),
        "endpoint": repo.options.get("endpoint"),
    })
}

fn build_settings_status_json(
    settings: &omacloud_core::SettingsStatus,
    held_diffs: &BTreeMap<String, String>,
    config: &Config,
) -> Value {
    json!({
        "on": settings.on,
        "dormant": settings.dormant,
        "held": settings.held,
        "held_diffs": held_diffs,
        "own": settings.own,
        "skipped": config.settings_skip,
        "groups": settings.groups,
    })
}

/// `status`: what the Omacloud app shows. Reads only; no sync. A computer
/// not set up yet is a state to show (`set_up: false`), not a failure.
fn status(paths: &Paths, scope: Option<StatusScope>) -> Out {
    if !paths.config.exists() {
        return Ok(Response::new(json!({ "set_up": false }), "this computer isn't set up")
            .human("this computer isn't set up: run `omacloud init`, or set it up in the Omacloud app"));
    }
    // set up in a way that's no longer kept: not set up, and why, so the app offers its setup again
    let config = match read_config(paths) {
        Err(err) if fail::classify(&err).code == "whole_folder" => {
            let e = fail::whole_folder();
            return Ok(
                Response::new(json!({ "set_up": false, "whole_folder": true }), e.message.clone()).human(format!(
                    "{}: {}",
                    e.message,
                    e.hint.clone().unwrap_or_default()
                )),
            );
        }
        other => other?,
    };
    if let Some(kind) = storage_gone(&config) {
        let e = fail::storage_gone(kind);
        return Ok(
            Response::new(json!({ "set_up": false, "storage_gone": kind }), e.message.clone()).human(format!(
                "{}: {}",
                e.message,
                e.hint.clone().unwrap_or_default()
            )),
        );
    }
    let mut e = engine(paths, &config)?;
    let daemon = daemon_running(paths);
    let me = e.device_key();
    let now = unix_now_secs();

    // Scoped fast paths skip unrelated scans, subprocesses, and network calls.
    if let Some(sc) = scope {
        let st_head = e.state().base.as_ref().map(|b| b.seq);
        match sc {
            StatusScope::Secrets => {
                let secrets_devices = e.secrets_devices();
                let secrets_preview = secrets_preview_list(paths, &config.folder);
                let mut out = String::new();
                say!(out, "device   {}", config.device);
                if secrets_devices.is_empty() {
                    say!(out, "secrets  none saved (0)");
                } else {
                    say!(out, "secrets  {} device(s) saved", secrets_devices.len());
                }
                let summary = format!("{} ({} secret bundles)", config.device, secrets_devices.len());
                let data = json!({
                    "set_up": true,
                    "scope": sc.as_str(),
                    "device": config.device,
                    "secrets": secrets_devices,
                    "secrets_preview": secrets_preview,
                    "daemon": daemon,
                });
                return Ok(Response::new(data, summary).human(out.trim_end()));
            }
            StatusScope::Settings => {
                let cached = daemon
                    .then(|| read_fresh_status_cache(paths, st_head, None, now))
                    .flatten();
                let (settings, held_diffs) = match cached {
                    Some(c) => (c.settings, c.held_diffs),
                    None => {
                        let s = e.settings_status();
                        let diffs = build_held_diffs(&e, &s.held);
                        (s, diffs)
                    }
                };
                let mut out = String::new();
                say!(out, "device   {}", config.device);
                match (settings.on, &settings.dormant) {
                    (false, _) => say!(out, "settings off"),
                    (true, Some(why)) => say!(out, "settings standing down: {why}"),
                    (true, None) => {
                        say!(out, "settings");
                        out.push_str(&groups_text(&settings.groups, "  "));
                    }
                }
                let summary = if !settings.on {
                    format!("{} (settings off)", config.device)
                } else if settings.dormant.is_some() {
                    format!("{} (settings standing down)", config.device)
                } else {
                    format!("{} ({} held settings)", config.device, settings.held.len())
                };
                let data = json!({
                    "set_up": true,
                    "scope": sc.as_str(),
                    "device": config.device,
                    "settings": build_settings_status_json(&settings, &held_diffs, &config),
                    "limits": build_limits_json(&config),
                    "daemon": daemon,
                });
                return Ok(Response::new(data, summary).human(out.trim_end()));
            }
            StatusScope::Devices => {
                let offline = match e.refresh_devices() {
                    Ok(_) => false,
                    Err(err) if fail::classify(&err).kind == Kind::Unavailable => true,
                    Err(err) => return Err(err),
                };
                let chain = e.state().devices.clone();
                let members = chain.members();
                let role = device_role(&members, &me);
                let requests_raw = if offline {
                    Vec::new()
                } else {
                    e.requests().unwrap_or_default()
                };
                let requests = request_list(&requests_raw);
                let mut out = String::new();
                say!(out, "device   {}", config.device);
                say!(out, "account  {}", config.root);
                say!(
                    out,
                    "device   {} ({}, {} devices)",
                    fingerprint(&me),
                    if role == "waiting" {
                        "waiting for approval"
                    } else {
                        role
                    },
                    members.valid.len()
                );
                let summary = format!("{} ({role}), {}", config.device, counted(members.valid.len(), "device"));
                let data = json!({
                    "set_up": true,
                    "scope": sc.as_str(),
                    "device": config.device,
                    "account": config.root,
                    "account_fingerprint": fingerprint(&config.root),
                    "this_device": { "fingerprint": fingerprint(&me), "role": role },
                    "devices": device_list(&members.valid, &me),
                    "removed": device_list(&members.revoked, &me),
                    "requests": requests,
                    "daemon": daemon,
                    "offline": offline,
                });
                return Ok(Response::new(data, summary).human(out.trim_end()));
            }
            StatusScope::Overview => {
                _ = e.load_folders();
                let chain = e.state().devices.clone();
                let members = chain.members();
                let st = e.state();
                let repo = e.repository().map_or_else(|_| config.repo.clone(), |r| r.0);
                let role = device_role(&members, &me);
                let synced = e.folder_list();
                let synced_names: Vec<String> = synced.iter().map(|(n, _)| n.clone()).collect();
                let cached = daemon
                    .then(|| read_fresh_status_cache(paths, st.base.as_ref().map(|b| b.seq), Some(&synced_names), now))
                    .flatten();
                let file_conflicts = match cached {
                    Some(c) => c.file_conflicts,
                    None => find_file_conflicts(&config.folder, &synced),
                };
                let standing = read_storage_standing(paths);
                let noisy = read_noisy_files(paths, daemon);
                let folders = build_folders_json(&config, &e, &me, &synced);
                let mut out = String::new();
                say!(out, "device   {}", config.device);
                say!(out, "account  {}", config.root);
                say!(out, "daemon   {}", if daemon { "running" } else { "not running" });
                let summary = format!(
                    "{} ({role}), {}",
                    config.device,
                    st.base.as_ref().map_or_else(
                        || "nothing synced yet".to_string(),
                        |b| format!("synced head {}", b.seq)
                    )
                );
                let data = json!({
                    "set_up": true,
                    "scope": sc.as_str(),
                    "device": config.device,
                    "account": config.root,
                    "account_fingerprint": fingerprint(&config.root),
                    "folder": config.folder,
                    "folders": folders,
                    "file_conflicts": file_conflicts,
                    "repo": build_repo_json(&repo),
                    "storage": standing,
                    "synced_head": st.base.as_ref().map(|b| b.seq),
                    "synced_at": (st.synced_at > 0).then_some(st.synced_at),
                    "epoch": st.secret.as_ref().map(|s| s.0),
                    "this_device": { "fingerprint": fingerprint(&me), "role": role },
                    "limits": build_limits_json(&config),
                    "noisy": noisy,
                    "daemon": daemon,
                    "paused": paths.paused().exists(),
                    "daemon_says": bar::said(&paths.data, paths.is_default())
                        .filter(|v| daemon || v["sticky"] == json!(true)),
                });
                return Ok(Response::new(data, summary).human(out.trim_end()));
            }
        }
    }

    // storage out of reach (a laptop offline): what this computer last heard, said to be that, rather than nothing
    let offline = match e.refresh_devices() {
        Ok(_) => false,
        Err(err) if fail::classify(&err).kind == Kind::Unavailable => true,
        Err(err) => return Err(err),
    };
    let chain = e.state().devices.clone();
    let members = chain.members();
    if !offline || e.has_cached_folders() {
        _ = e.load_folders();
    }
    let git_problems = e.git_problems();
    let st = e.state();
    let repo = e.repository().map_or_else(|_| config.repo.clone(), |r| r.0);
    let bucket_name = repo.options.get("bucket");
    let role = device_role(&members, &me);
    let synced = e.folder_list();
    let synced_names: Vec<String> = synced.iter().map(|(n, _)| n.clone()).collect();
    let cached = daemon
        .then(|| read_fresh_status_cache(paths, st.base.as_ref().map(|b| b.seq), Some(&synced_names), now))
        .flatten();
    let (requests_raw, settings, held_diffs, file_conflicts) = match cached {
        Some(c) => {
            let reqs = if offline {
                Vec::new()
            } else {
                e.requests().unwrap_or_default()
            };
            (reqs, c.settings, c.held_diffs, c.file_conflicts)
        }
        None => {
            let (reqs, settings) = std::thread::scope(|s| {
                let reqs = s.spawn(|| {
                    if offline {
                        Vec::new()
                    } else {
                        e.requests().unwrap_or_default()
                    }
                });
                let settings = e.settings_status();
                (reqs.join().unwrap_or_default(), settings)
            });
            let diffs = build_held_diffs(&e, &settings.held);
            let conflicts = find_file_conflicts(&config.folder, &synced);
            (reqs, settings, diffs, conflicts)
        }
    };
    let requests = request_list(&requests_raw);

    let mut out = String::new();
    say!(out, "device   {}", config.device);
    say!(out, "account  {}", config.root);
    let dirs: Vec<String> = synced
        .iter()
        .map(|(_, d)| format!("~/{}", d.file_name().unwrap_or_default().to_string_lossy()))
        .collect();
    if dirs.is_empty() {
        say!(out, "folders  none (0)");
    } else {
        say!(out, "folders  {}", dirs.join(", "));
    }
    match bucket_name {
        Some(b) => say!(
            out,
            "storage  bucket {b} at {}",
            repo.options.get("endpoint").map_or("", String::as_str)
        ),
        None if repo.is_dropbox() => say!(out, "storage  your Dropbox, its Apps/Omacloud folder"),
        None if repo.is_gdrive() => say!(
            out,
            "storage  your Google Drive, its {} folder",
            repo.options.get("root").map_or("Omacloud", |r| r.trim_matches('/'))
        ),
        None => say!(out, "repo     {}", repo.repository),
    }
    // storage at Omacloud: how full, as the daemon last asked the site
    let standing = read_storage_standing(paths);
    if let Some(s) = &standing {
        say!(
            out,
            "used     {} of {} ({})",
            gigabytes(s["used"].as_f64().unwrap_or(0.0)),
            gigabytes(s["quota"].as_f64().unwrap_or(0.0)),
            match s["plan"].as_str() {
                Some("free") | None => "free: `omacloud plan 100gb` for 100 GB".to_string(),
                Some(plan) => format!(
                    "the {} plan",
                    storage_plan(Some(plan)).map_or(plan, |(_, size, _, _)| size)
                ),
            }
        );
    }
    match &st.base {
        Some(b) => say!(
            out,
            "synced   head {} (snapshot {})",
            b.seq,
            prefix_chars(&b.snapshot, 8)
        ),
        None => say!(out, "synced   nothing yet"),
    }
    if let Some((epoch, _)) = &st.secret {
        say!(out, "epoch    {epoch}");
    }
    say!(
        out,
        "device   {} ({}, {} devices)",
        fingerprint(&me),
        if role == "waiting" {
            "waiting for approval"
        } else {
            role
        },
        members.valid.len()
    );
    match (settings.on, &settings.dormant) {
        (false, _) => say!(out, "settings off"),
        (true, Some(why)) => say!(out, "settings standing down: {why}"),
        (true, None) => {
            say!(out, "settings");
            out.push_str(&groups_text(&settings.groups, "  "));
        }
    }
    if !file_conflicts.is_empty() {
        say!(
            out,
            "conflicts {} (Try: omacloud conflicts list)",
            counted(file_conflicts.len(), "file conflict")
        );
    }
    for (folder, why) in &git_problems {
        say!(out, "git      {}: history not synced: {why}", folder.display());
    }
    // only while the daemon runs: it alone holds them back
    let noisy = read_noisy_files(paths, daemon);
    let shown_noisy = noisy.len().min(10);
    for n in noisy.iter().take(shown_noisy) {
        say!(
            out,
            "noisy    {} changes all the time: it goes up every {} minutes (`omacloud choose {} off` stops syncing it)",
            n.on_disk.as_deref().unwrap_or(&n.path).display(),
            omacloud_core::NOISY_EVERY.as_secs() / 60,
            sh_quote(&n.on_disk.as_deref().unwrap_or(&n.path).display().to_string())
        );
    }
    if shown_noisy < noisy.len() {
        say!(
            out,
            "noisy    showing {shown_noisy} of {} noisy files (use `omacloud status --json` for all)",
            noisy.len()
        );
    }
    let paused = paths.paused().exists();
    if paused {
        say!(out, "paused   yes (resume with: omacloud sync resume)");
    }
    if offline {
        say!(out, "offline  storage unreachable (showing last cached state)");
    }
    say!(out, "daemon   {}", if daemon { "running" } else { "not running" });

    let mut summary = format!(
        "{} ({role}), {}, {}",
        config.device,
        counted(members.valid.len(), "device"),
        st.base.as_ref().map_or_else(
            || "nothing synced yet".to_string(),
            |b| format!("synced head {}", b.seq)
        )
    );
    if offline {
        summary.push_str(" (offline)");
    }
    if paused {
        summary.push_str(" (paused)");
    }
    let secrets_preview = secrets_preview_list(paths, &config.folder);
    let folders = build_folders_json(&config, &e, &me, &synced);
    let data = json!({
        "set_up": true,
        "device": config.device,
        "account": config.root,
        "account_fingerprint": fingerprint(&config.root),
        "folder": config.folder,
        "folders": folders,
        "file_conflicts": file_conflicts,
        "git_problems": git_problems
            .iter()
            .map(|(folder, why)| json!({ "folder": folder, "problem": why }))
            .collect::<Vec<_>>(),
        "repo": build_repo_json(&repo),
        // storage at Omacloud: `used` and `quota` in bytes, and the `plan`, as the daemon last heard
        "storage": standing,
        "synced_head": st.base.as_ref().map(|b| b.seq),
        "synced_at": (st.synced_at > 0).then_some(st.synced_at),
        "epoch": st.secret.as_ref().map(|s| s.0),
        "this_device": { "fingerprint": fingerprint(&me), "role": role },
        "devices": device_list(&members.valid, &me),
        "removed": device_list(&members.revoked, &me),
        "requests": requests,
        "settings": build_settings_status_json(&settings, &held_diffs, &config),
        "limits": build_limits_json(&config),
        "secrets": e.secrets_devices(),
        "secrets_preview": secrets_preview,
        "noisy": noisy,
        "daemon": daemon,
        "paused": paths.paused().exists(),
        // the daemon's own line, as the bar shows it: paused, storage full, waiting to be approved...
        // sticky lines (such as a verification stop) remain visible even after the daemon exits.
        "daemon_says": bar::said(&paths.data, paths.is_default())
            .filter(|v| daemon || v["sticky"] == json!(true)),
        "offline": offline,
    });
    Ok(Response::new(data, summary).human(out.trim_end()))
}

/// Extract `(original_path, source_device)` from a `name.sync-conflict-<date>-<time>-<device>.ext` file path.
fn parse_conflict_path(path: &Path) -> Option<(PathBuf, String)> {
    let fname = path.file_name()?.to_str()?;
    let idx = fname.find(".sync-conflict-")?;
    let stem = &fname[..idx];
    let rest = &fname[idx + ".sync-conflict-".len()..];
    // rest is `<YYYYMMDD>-<HHMMSS>-<device>[.<ext>]` (possibly `-<n>` suffix)
    let (tail, ext) = match rest.rfind('.') {
        Some(dot) if dot > 0 => (&rest[..dot], &rest[dot..]),
        _ => (rest, ""),
    };
    let mut parts = tail.splitn(3, '-');
    let _date = parts.next()?;
    let _time = parts.next()?;
    let device = parts.next().unwrap_or("other").to_string();
    let orig_name = format!("{stem}{ext}");
    Some((path.with_file_name(orig_name), device))
}

/// Pick a non-colliding clean name for keeping both versions of a conflicted file.
fn clean_both_path(orig: &Path, device: &str) -> PathBuf {
    let parent = orig.parent().unwrap_or_else(|| Path::new(""));
    let stem = orig.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = orig.extension().and_then(|e| e.to_str());
    let dev = device.split('-').next().unwrap_or(device);
    for n in 0..1000u32 {
        let suffix = if n == 0 {
            format!(" (from {dev})")
        } else {
            format!(" (from {dev} {n})")
        };
        let name = match ext {
            Some(e) => format!("{stem}{suffix}.{e}"),
            None => format!("{stem}{suffix}"),
        };
        let candidate = parent.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem} (copy)"))
}

/// Fast bounded walk of synced folders for `*.sync-conflict-*` files.
fn find_file_conflicts(home: &Path, synced: &[(String, PathBuf)]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = synced.iter().map(|(_, p)| (p.clone(), 0)).collect();
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if visited > 15_000 || out.len() >= 50 || depth > 8 {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if matches!(s.as_ref(), ".git" | "node_modules" | ".omacloud" | "target" | ".cache") {
                continue;
            }
            let p = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push((p, depth + 1));
            } else if ft.is_file()
                && s.contains(".sync-conflict-")
                && let Some((orig, device)) = parse_conflict_path(&p)
            {
                let rel_conflict = p.strip_prefix(home).unwrap_or(&p).display().to_string();
                let rel_orig = orig.strip_prefix(home).unwrap_or(&orig).display().to_string();
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                out.push(json!({
                    "conflict": rel_conflict,
                    "original": rel_orig,
                    "path": p,
                    "original_path": orig,
                    "device": device,
                    "size": size,
                }));
            }
        }
    }
    out.sort_by(|a, b| a["original"].as_str().cmp(&b["original"].as_str()));
    out
}

fn folders(paths: &Paths, top_limit: Option<usize>, action: FoldersCmd) -> Out {
    if top_limit.is_some() && !matches!(action, FoldersCmd::List { .. }) {
        return Err(fail::usage("--limit only applies to `omacloud choose --folders`")
            .hint("Try: omacloud choose --folders --limit 20")
            .into());
    }
    let mut config = load(paths)?;
    // folders the account or this computer has by a name: kept as given,
    // though it's also another's name here (an account folder `Bilder`
    // where Pictures is `~/Bilder`)
    let known: std::collections::BTreeSet<String> = match &action {
        FoldersCmd::Skip { .. } | FoldersCmd::Include { .. } => {
            let mut e = engine(paths, &config)?;
            e.load_folders()?;
            e.folder_list().into_iter().map(|(name, _)| name).collect()
        }
        _ => Default::default(),
    };
    let choice = &mut config.folders;
    let (mut back, mut removing) = (None, None);
    // what's weighed is for choosing: not after every change
    let list_limit = match action {
        FoldersCmd::List { limit } => Some(limit.or(top_limit).unwrap_or(DEFAULT_LIMIT)),
        _ => None,
    };
    let weigh = list_limit.is_some();
    let dirs = UserDirs::load(&config.folder);
    let local = &dirs.names;
    let here_of = |name: &str| local.get(name).cloned().unwrap_or_else(|| name.to_string());
    let held_marker = |p: &Path| p.join(omacloud_core::sync::HELD_MARKER).is_file();
    let changed = match action {
        FoldersCmd::List { .. } => false,
        FoldersCmd::Add { name } => {
            let name = dirs.folder_name(&config.folder, &name)?;
            back = Some(name.clone());
            let dir = config.folder.join(here_of(&name));
            fs::create_dir_all(&dir)?;
            let mut ch = choice.skip.remove(&name);
            ch |= choice.add.insert(name.clone());
            if held_marker(&dir) {
                ch |= choice.include_held.insert(name);
            }
            ch
        }
        FoldersCmd::Skip { name } => {
            let given = name.trim();
            let name = if known.contains(given) || choice.add.contains(given) || choice.skip.contains(given) {
                given.to_string()
            } else {
                dirs.folder_name(&config.folder, given)?
            };
            let dir = config.folder.join(here_of(&name));
            let mut ch = choice.add.remove(&name);
            ch |= choice.include_held.remove(&name);
            if held_marker(&dir) {
                ch
            } else {
                choice.skip.insert(name) || ch
            }
        }
        FoldersCmd::Exclude { ref path } => {
            let p = subfolder(&config.folder, path)?;
            let on_disk = account_on_disk(&config.folder, local, &p);
            let was_held = choice.include_held.remove(&p);
            if held_marker(&on_disk) {
                was_held
            } else {
                choice.exclude.insert(p) || was_held
            }
        }
        FoldersCmd::Include { ref path } => {
            let p = subfolder(&config.folder, path)?;
            let parent = p.split('/').next().unwrap_or("");
            if !known.contains(parent) {
                return Err(fail::usage(format!("{parent} isn't synced on this computer"))
                    .hint(format!("Try: omacloud choose {} sync", sh_quote(parent)))
                    .into());
            }
            let on_disk = account_on_disk(&config.folder, local, &p);
            let mut ch = choice.exclude.remove(&p);
            if held_marker(&on_disk) {
                ch |= choice.include_held.insert(p);
            }
            ch
        }
        FoldersCmd::Remove { ref name, yes } => {
            let name = dirs.folder_name(&config.folder, name)?;
            let retry = format!("omacloud choose {} remove --yes", sh_quote(&name));
            confirm_cmd(
                yes,
                &format!("taking folder {name} out of the cloud"),
                &format!(
                    "take {name} out of the cloud? No computer deletes its files; each stops syncing it, and its earlier versions go within 30 days."
                ),
                &retry,
            )?;
            removing = Some(name.clone());
            let ch = choice.add.remove(&name);
            choice.include_held.remove(&name) || ch
        }
    };
    if changed {
        save(paths, &config)?;
    }
    // the account's folders are the ones in its history: a change syncs to see them, a look reads them as
    // last synced, which pushes nothing and takes no round of storage requests. A running daemon follows the
    // saved choice at once (it watches the config): the change is left to it, so the switch doesn't wait.
    let mut e = engine(paths, &config)?;
    if let Some(name) = &back {
        e.take_back(name)?;
    }
    let daemon = !weigh && removing.is_none() && daemon_running(paths);
    if let Some(name) = &removing {
        e.remove_from_cloud(name)?;
    } else if weigh || daemon {
        e.load_folders()?;
    } else {
        e.sync()?;
    }
    let eff_limit = list_limit.unwrap_or(0);
    let synced = e.folder_list();
    let total_synced = synced.len();
    let shown_synced = bounded_len(total_synced, eff_limit);
    let mut out = String::new();
    if total_synced == 0 {
        say!(out, "No folders syncing here (0).");
    } else {
        for (_, dir) in synced.iter().take(shown_synced) {
            say!(out, "{}", dir.display());
        }
        if shown_synced < total_synced {
            say!(
                out,
                "showing {shown_synced} of {total_synced} synced folders (pass --limit 0 for all)"
            );
        }
    }
    let choice = &config.folders;
    let skipped = &choice.skip;
    if !skipped.is_empty() {
        let list: Vec<&str> = skipped.iter().map(String::as_str).collect();
        say!(out, "skipped here: {}", list.join(", "));
    }

    let excluded = &choice.exclude;
    if !excluded.is_empty() {
        let list: Vec<&str> = excluded.iter().map(String::as_str).collect();
        say!(out, "left out here: {}", list.join(", "));
    }
    let held = held_folders(&config.folder, &dirs, &synced, choice);
    let held_off: Vec<&str> = held.iter().filter(|h| !h.2).map(|h| h.0.as_str()).collect();
    if !held_off.is_empty() {
        say!(out, "kept by another sync (off here): {}", held_off.join(", "));
    }
    let held_on: Vec<&str> = held.iter().filter(|h| h.2).map(|h| h.0.as_str()).collect();
    if !held_on.is_empty() {
        say!(out, "kept by another sync (syncing here too): {}", held_on.join(", "));
    }
    if !e.dropped_folders().is_empty() {
        let list: Vec<&str> = e.dropped_folders().iter().map(String::as_str).collect();
        say!(out, "out of the cloud, kept here: {}", list.join(", "));
    }
    if daemon && changed {
        say!(out, "the background sync takes it from here");
    }

    // with sizes, for whoever is choosing
    let home = &config.folder;
    let size = |path: &Path| weigh.then(|| tree_size(path));
    let sized = |name: &str| {
        let path = e.on_disk(Path::new(name));
        json!({ "name": name, "path": path, "size": size(&path) })
    };
    let others = other_folders(&dirs, &synced, skipped);
    let more_all = more_folders(home, &dirs, &synced, skipped);
    let total_more = more_all.len();
    let shown_more = bounded_len(total_more, eff_limit);
    let total_excluded = excluded.len();
    let shown_excluded = bounded_len(total_excluded, eff_limit);
    let truncated = shown_synced < total_synced || shown_more < total_more || shown_excluded < total_excluded;
    if shown_more < total_more {
        say!(
            out,
            "other home folders: showing {shown_more} of {total_more} (pass --limit 0 for all)"
        );
    }
    let mut data = json!({
        "synced": synced.iter().take(shown_synced).map(|(name, path)| json!({ "name": name, "path": path, "size": size(path) })).collect::<Vec<_>>(),
        "skipped": skipped.iter().map(|s| sized(s)).collect::<Vec<_>>(),
        "others": others.iter().map(|n| sized(n)).collect::<Vec<_>>(),
        // not weighed: these can be most of home
        "more": more_all
            .iter()
            .take(shown_more)
            .map(|n| json!({ "name": n, "path": e.on_disk(Path::new(n)) }))
            .collect::<Vec<_>>(),
        "held": held.iter().map(|(name, path, syncing, parent_synced)| json!({
            "name": name,
            "path": path,
            "syncing": syncing,
            "parent_synced": parent_synced,
            "size": size(path),
        })).collect::<Vec<_>>(),
        "excluded": excluded.iter().take(shown_excluded).map(|p| json!({ "path": p, "size": size(&e.on_disk(Path::new(p))) })).collect::<Vec<_>>(),
        "removed_from_cloud": e.dropped_folders(),
        "changed": changed,
    });
    if truncated {
        data["truncated"] = json!(true);
        data["totals"] = json!({
            "synced": total_synced,
            "more": total_more,
            "excluded": total_excluded,
        });
    }
    let ids = synced.iter().take(shown_synced).map(|(name, _)| name.clone()).collect();
    let mut summary = if total_synced == 0 {
        "No folders syncing here (0).".to_string()
    } else {
        format!("{} sync here", counted(total_synced, "folder"))
    };
    let mut parts = Vec::new();
    if shown_synced < total_synced {
        parts.push(format!("{shown_synced} of {total_synced} synced"));
    }
    if shown_more < total_more {
        parts.push(format!("{shown_more} of {total_more} other home folders"));
    }
    if shown_excluded < total_excluded {
        parts.push(format!("{shown_excluded} of {total_excluded} excluded"));
    }
    if !parts.is_empty() {
        summary.push_str(&format!(" (showing {}; pass --limit 0 for all)", parts.join(", ")));
    }
    Ok(Response::new(data, summary)
        .human(out.trim_end())
        .ids(ids)
        .count(total_synced))
}

/// The usual folders this computer doesn't sync and could.
fn other_folders(
    dirs: &UserDirs,
    synced: &[(String, PathBuf)],
    skip: &std::collections::BTreeSet<String>,
) -> Vec<&'static str> {
    USUAL_FOLDERS
        .iter()
        .filter(|u| !synced.iter().any(|(n, _)| n == *u) && !skip.contains(**u))
        .filter(|u| !dirs.at_home.iter().any(|h| h == *u))
        .copied()
        .collect()
}

/// The folders directly in home, hidden ones aside, by their names here.
fn home_folders(home: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(home)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    names
}

/// Every other folder of home this computer could sync, past the usual
/// ones: `~/Projects`, by the account's names.
fn more_folders(
    home: &Path,
    dirs: &UserDirs,
    synced: &[(String, PathBuf)],
    skip: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    home_folders(home)
        .into_iter()
        .filter_map(|n| dirs.folder_name(home, &n).ok())
        .filter(|n| !USUAL_FOLDERS.contains(&n.as_str()))
        .filter(|n| !synced.iter().any(|(s, _)| s == n) && !skip.contains(n))
        // another sync keeps it (`~/iCloud Drive`): listed under `held` instead
        .filter(|n| !home.join(n).join(omacloud_core::sync::HELD_MARKER).is_file())
        .collect()
}

/// Where an account path (`Documents/Notes`) lives on disk under `home`,
/// mapping its first component through XDG user dirs.
fn account_on_disk(home: &Path, local: &BTreeMap<String, String>, account: &str) -> PathBuf {
    match account.split_once('/') {
        Some((first, rest)) => {
            let here = local.get(first).map_or(first, String::as_str);
            home.join(here).join(rest)
        }
        None => {
            let here = local.get(account).map_or(account, String::as_str);
            home.join(here)
        }
    }
}

/// Folders on this computer holding a `.nosync` marker (kept by another sync
/// such as iCloud for Omarchy): `(account name, path on disk, syncing here,
/// parent folder syncing here)`.
fn held_folders(
    home: &Path,
    dirs: &UserDirs,
    synced: &[(String, PathBuf)],
    choice: &FolderChoice,
) -> Vec<(String, PathBuf, bool, bool)> {
    use omacloud_core::sync::HELD_MARKER;
    let local = &dirs.names;
    let marked = |dir: &Path| dir.join(HELD_MARKER).is_file();
    let is_synced = |top: &str| synced.iter().any(|(n, _)| n == top);
    let mut out: BTreeMap<String, (PathBuf, bool, bool)> = BTreeMap::new();

    for dir in home_folders(home) {
        let Ok(name) = dirs.folder_name(home, &dir) else {
            continue;
        };
        let path = home.join(&dir);
        if marked(&path) {
            let syncing = is_synced(&name);
            _ = out.insert(name, (path, syncing, true));
        }
    }

    let mut parents: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (name, path) in synced {
        _ = parents.insert(name.clone(), path.clone());
    }
    for name in USUAL_FOLDERS
        .iter()
        .copied()
        .filter(|u| !dirs.at_home.iter().any(|h| h == u))
        .map(str::to_string)
        .chain(choice.skip.iter().cloned())
    {
        _ = parents.entry(name.clone()).or_insert_with(|| {
            let here = local.get(&name).map_or(name.as_str(), String::as_str);
            home.join(here)
        });
    }
    for (top, dir) in parents {
        let parent_synced = is_synced(&top);
        if marked(&dir) && !parent_synced {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Ok(sub) = entry.file_name().into_string() else {
                continue;
            };
            if sub.starts_with('.') {
                continue;
            }
            let path = dir.join(&sub);
            if marked(&path) {
                let rel = format!("{top}/{sub}");
                let syncing = parent_synced && choice.include_held.contains(&rel) && !choice.exclude.contains(&rel);
                _ = out.insert(rel, (path, syncing, parent_synced));
            }
        }
    }

    out.into_iter()
        .map(|(name, (path, syncing, parent_synced))| (name, path, syncing, parent_synced))
        .collect()
}

/// A subfolder of a folder of home, as the account names it: `Documents/Notes`.
fn subfolder(home: &Path, given: &str) -> Result<String> {
    let given = given.trim().trim_end_matches('/');
    let rel = Path::new(given).strip_prefix(home).unwrap_or(Path::new(given));
    let parts: Vec<_> = rel.components().collect();
    let plain = parts.iter().all(|c| matches!(c, std::path::Component::Normal(_)));
    let (Some(first), true, true) = (parts.first(), parts.len() >= 2, plain) else {
        return Err(fail::usage(format!("{given:?} isn't a subfolder of a folder of home"))
            .hint("give one like Documents/Notes; a whole folder is `choose <folder> off`")
            .into());
    };
    let name = folder_name(home, &first.as_os_str().to_string_lossy())?;
    let rest = parts[1..]
        .iter()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>();
    Ok(format!("{name}/{}", rest.join("/")))
}

/// The bytes of the files under `path`, not following links (iterative).
fn tree_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&cur) else {
            continue;
        };
        if !meta.is_dir() {
            total = total.saturating_add(meta.len());
            continue;
        }
        if let Ok(entries) = fs::read_dir(&cur) {
            for entry in entries.flatten() {
                stack.push(entry.path());
            }
        }
    }
    total
}

/// Revoke the Dropbox token a key change here replaced, once every computer has
/// switched. Only the computer that made the change holds it. True if it did.
fn retire_old_token(paths: &Paths, e: &mut Engine) -> Result<bool> {
    let file = paths.data.join(dropbox::OLD_TOKEN_FILE);
    let old = match fs::read_to_string(&file) {
        Ok(token) => token,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    // saved by a change that never got published: it's still the one in use
    if load(paths)?.repo.options.get("refresh_token") == Some(&old) {
        return Ok(false);
    }
    let Some((seq, acked)) = e.bucket_key_status()? else {
        return Ok(false);
    };
    if !e.refresh_devices()?.members().valid.keys().all(|k| acked.contains(k)) {
        return Ok(false);
    }
    dropbox::revoke(&old)?;
    fs::remove_file(file)?;
    info!("revoked the old Dropbox token after key change {seq}");
    Ok(true)
}

/// Show or change the bucket's key.
fn bucket(paths: &Paths, action: BucketCmd) -> Out {
    let config = load(paths)?;
    if config.coordinator != BUCKET {
        return Err(
            fail::unsupported("only accounts that keep in step through their bucket have a bucket key")
                .hint("Try: omacloud status")
                .into(),
        );
    }
    match action {
        BucketCmd::Status => {
            let mut e = engine(paths, &config)?;
            let members = e.refresh_devices()?.members();
            let Some((seq, acked)) = e.bucket_key_status()? else {
                return Ok(Response::new(
                    json!({ "seq": null, "computers": [], "waiting": 0 }),
                    "No bucket key changes recorded (0).",
                )
                .human("No bucket key changes recorded (0)."));
            };
            let (mut computers, mut lines, mut waiting) = (Vec::new(), String::new(), 0);
            for (key, name) in &members.valid {
                let switched = acked.contains(key);
                let fp = fingerprint(key);
                say!(lines, "{name}  {fp}  {}", if switched { "switched" } else { "waiting" });
                computers.push(json!({ "device": name, "fingerprint": fp, "switched": switched }));
                waiting += usize::from(!switched);
            }
            let revoked = waiting == 0 && retire_old_token(paths, &mut e)?;
            let summary = if revoked {
                format!("every computer switched to key change {seq}; the old Dropbox token is revoked")
            } else if waiting == 0 && config.repo.is_dropbox() {
                format!("every computer switched to key change {seq}; the computer that made it revokes the old token")
            } else if waiting == 0 && config.repo.is_gdrive() {
                format!("every computer switched to key change {seq}; the old Google Drive sign-in was already revoked")
            } else if waiting == 0 {
                format!("every computer switched to key change {seq}; delete the old key at your provider")
            } else {
                format!("key change {seq}: {} still to switch", counted(waiting, "computer"))
            };
            let text = format!("{summary}\n{}", lines.trim_end());
            Ok(Response::new(
                json!({ "seq": seq, "computers": computers, "waiting": waiting }),
                summary,
            )
            .human(text))
        }
        BucketCmd::SetKey {
            access_key_id,
            here_only,
        } => {
            let old_token = paths.data.join(dropbox::OLD_TOKEN_FILE);
            let key = if config.repo.is_dropbox() {
                // not after sending anyone to the browser; the same token again
                // was saved by a change that never got published
                if !here_only
                    && fs::read_to_string(&old_token)
                        .is_ok_and(|saved| Some(&saved) != config.repo.options.get("refresh_token"))
                {
                    return Err(fail::usage("an earlier Dropbox token is still waiting to be revoked")
                        .hint("wait until every computer switched (`omacloud bucket status`), then try again")
                        .into());
                }
                let refresh_token = dropbox::authorize()?;
                if !here_only && config.repo.options.get("refresh_token") == Some(&refresh_token) {
                    return Err(CliError::new(
                        "same_key",
                        Kind::Usage,
                        "Dropbox returned the token in use, which would cut nobody off",
                    )
                    .hint("allow Omacloud again for a new one")
                    .into());
                }
                Credentials::OAuth { refresh_token }
            } else if config.repo.is_gdrive() {
                let client_id = config.repo.options.get("client_id").cloned().unwrap_or_default();
                let client_secret = config.repo.options.get("client_secret").cloned().unwrap_or_default();
                let token_url = config.repo.options.get("token_url").cloned();
                // Google's revoke endpoint invalidates every token previously issued
                // to this client for this Google account, so revoke BEFORE minting the
                // new token: the removed device is cut off immediately, and the new
                // token starts a fresh grant.
                if !here_only && let Some(old) = config.repo.options.get("refresh_token") {
                    gdrive::revoke(old, token_url.as_deref())?;
                }
                let refresh_token = gdrive::authorize(&client_id, &client_secret, token_url.as_deref())?;
                if !here_only && config.repo.options.get("refresh_token") == Some(&refresh_token) {
                    return Err(CliError::new(
                        "same_key",
                        Kind::Usage,
                        "Google Drive returned the token in use, which would cut nobody off",
                    )
                    .hint("allow Omacloud again for a new one")
                    .into());
                }
                Credentials::OAuth { refresh_token }
            } else {
                let access_key_id = access_key_id.ok_or_else(|| {
                    fail::usage("give the new key's id: --access-key-id").hint("make it at your provider")
                })?;
                // the same key again would cut nobody off
                if !here_only && config.repo.options.get("access_key_id") == Some(&access_key_id) {
                    return Err(
                        CliError::new("same_key", Kind::Usage, format!("{access_key_id} is the key in use"))
                            .hint("make a new key at your provider first")
                            .into(),
                    );
                }
                Credentials::S3 {
                    access_key_id,
                    secret_access_key: read_key_secret()?,
                }
            };
            // does the new key reach the storage, and may it write there?
            let mut trial = config.clone();
            trial.repo.set_key(&key);
            let coord = coordinator(&trial)?;
            check_bucket(coord.as_ref())?;
            if anchor_of(coord.as_ref())?.is_none() {
                return Err(
                    fail::setup("no_account", "the new key reaches storage with no account in it")
                        .hint("Check the key's bucket/permissions, then Try: omacloud bucket set-key --help")
                        .into(),
                );
            }
            if here_only {
                save(paths, &trial)?;
                return Ok(Response::new(
                    json!({ "seq": null, "here_only": true }),
                    "this computer uses the new key; it picks up the account's key change on the next sync",
                ));
            }
            // Google Drive already revoked the old token above, so publish with the new one.
            let publisher = if config.repo.is_gdrive() { &trial } else { &config };
            let mut e = engine(paths, publisher)?;
            if config.repo.is_dropbox() {
                let old = config.repo.options.get("refresh_token").context("no Dropbox token")?;
                write_private(&old_token, old.as_bytes())?;
            }
            let seq = e.change_bucket_key(&key)?;
            trial.bucket_key_seq = seq;
            save(paths, &trial)?;
            let after = if trial.repo.is_dropbox() {
                "Once all have, the old token is revoked by itself, which cuts off a removed computer."
            } else if trial.repo.is_gdrive() {
                "The old Google Drive sign-in is already revoked, cutting off a removed computer. On your other computers, run `omacloud bucket set-key --here-only` to allow Google Drive again."
            } else {
                "Keep the old key until all have, then delete it at your provider."
            };
            Ok(Response::new(
                json!({ "seq": seq, "here_only": false }),
                format!("key change {seq} published"),
            )
            .human(format!(
                "key change {seq} published, sealed to this account's computers. Each switches on its \
                 next sync; `omacloud bucket status` shows which have. {after}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_resolves_dotdot_in_parts_that_do_not_exist_and_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        assert_eq!(absolute(&root.join("new/../B")).unwrap(), root.join("B"));
        assert_eq!(absolute(&root.join("a/./b/../c")).unwrap(), root.join("a/c"));
        assert!(!root.join("new").exists() && !root.join("B").exists() && !root.join("a").exists());
        // What exists is resolved for real, symlinks included.
        fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        assert_eq!(absolute(&root.join("link/x")).unwrap(), root.join("real/x"));
    }

    #[test]
    fn cli_helpers_handle_quoting_utf8_and_ignore_escapes() {
        assert_eq!(sh_quote("simple"), "simple");
        assert_eq!(
            sh_quote("rclone:gdrive:Omacloud/omacloud-e1"),
            "rclone:gdrive:Omacloud/omacloud-e1"
        );
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("it's $(bad)"), "'it'\\''s $(bad)'");
        assert_eq!(prefix_chars("héllo_world", 8), "héllo_wo");
        assert_eq!(prefix_chars("short", 8), "short");
        assert_eq!(unescape_ignore_rule(r"a\\b\ c\ "), r"a\b c ");
        let inner: anyhow::Error = fail::setup("dropbox_not_allowed", "refused").into();
        let wrapped = with_recovery_note(inner, "laptop is removed; finish with `omacloud bucket set-key`".into());
        let classified = fail::classify(&wrapped);
        assert_eq!(classified.code, "dropbox_not_allowed");
        assert!(classified.message.contains("laptop is removed"));
        assert!(classified.message.contains("refused"));
    }

    #[test]
    fn a_config_named_config_toml_elsewhere_keeps_its_own_data() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().join("home");
        let default_paths = Paths::resolve(None, &home, None, None)?;
        assert!(default_paths.is_default());
        assert_eq!(default_paths.data, home.join(".local/share/omacloud"));

        let elsewhere = tmp.path().join("elsewhere/config.toml");
        let custom = Paths::resolve(Some(elsewhere.clone()), &home, None, None)?;
        assert!(!custom.is_default());
        assert_eq!(custom.config, elsewhere);
        assert_eq!(custom.data, tmp.path().join("elsewhere/config.d"));
        Ok(())
    }

    #[test]
    fn conflict_path_parsing_and_clean_both_names() {
        let (orig, dev) =
            parse_conflict_path(Path::new("Documents/notes.sync-conflict-20261217-101500-laptop.md")).unwrap();
        assert_eq!(orig, PathBuf::from("Documents/notes.md"));
        assert_eq!(dev, "laptop");
        assert!(parse_conflict_path(Path::new("Documents/notes.md")).is_none());

        let tmp = tempfile::tempdir().unwrap();
        let orig = tmp.path().join("notes.md");
        assert_eq!(
            clean_both_path(&orig, "laptop"),
            tmp.path().join("notes (from laptop).md")
        );
        fs::write(tmp.path().join("notes (from laptop).md"), "taken").unwrap();
        assert_eq!(
            clean_both_path(&orig, "laptop"),
            tmp.path().join("notes (from laptop 1).md")
        );
    }

    #[test]
    fn status_cache_freshness_ttl_stamps_and_conflict_invalidation() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir()?;
        let home = tmp.path().join("home");
        fs::create_dir_all(&home)?;
        let cfg_path = tmp.path().join("custom.toml");
        fs::write(&cfg_path, "device = \"a\"\n")?;
        let paths = Paths::resolve(Some(cfg_path.clone()), &home, None, None)?;
        create_private_dir(&paths.data)?;
        fs::write(paths.state(), "{}")?;
        let conflict = home.join("note.sync-conflict-20261218-010203-other.txt");
        fs::write(&conflict, "theirs")?;

        let now = 1_750_000_000u64;
        let cache = StatusCache {
            version: STATUS_CACHE_VERSION,
            at: now,
            config_stamp: status_file_stamp(&paths.config),
            state_stamp: status_file_stamp(&paths.state()),
            synced_head: Some(5),
            synced_folders: vec!["Documents".into()],
            settings: omacloud_core::SettingsStatus {
                on: false,
                dormant: None,
                held: Vec::new(),
                own: Vec::new(),
                groups: Vec::new(),
            },
            held_diffs: BTreeMap::new(),
            file_conflicts: vec![json!({ "path": conflict })],
        };
        omacloud_core::head::write_private(&paths.status_cache(), &serde_json::to_vec(&cache)?)?;
        let mode = fs::metadata(paths.status_cache())?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Fresh exact match hits.
        assert!(read_fresh_status_cache(&paths, Some(5), Some(&["Documents".into()]), now + 30).is_some());
        // Expired TTL misses.
        assert!(
            read_fresh_status_cache(
                &paths,
                Some(5),
                Some(&["Documents".into()]),
                now + STATUS_CACHE_TTL_SECS + 1
            )
            .is_none()
        );
        // Synced head or folder list change misses.
        assert!(read_fresh_status_cache(&paths, Some(6), Some(&["Documents".into()]), now + 5).is_none());
        assert!(read_fresh_status_cache(&paths, Some(5), Some(&["Pictures".into()]), now + 5).is_none());

        // Removing a cached conflict file on disk invalidates immediately.
        fs::remove_file(&conflict)?;
        assert!(read_fresh_status_cache(&paths, Some(5), Some(&["Documents".into()]), now + 5).is_none());

        // Re-create conflict, then mutate config.toml -> stamp mismatch invalidates.
        fs::write(&conflict, "theirs")?;
        assert!(read_fresh_status_cache(&paths, Some(5), Some(&["Documents".into()]), now + 5).is_some());
        fs::write(&cfg_path, "device = \"a\"\nnotifications = false\n")?;
        assert!(read_fresh_status_cache(&paths, Some(5), Some(&["Documents".into()]), now + 5).is_none());
        Ok(())
    }

    #[test]
    fn peer_folder_counts_reads_choices_object_and_skips_self_and_off() {
        let mut choices = BTreeMap::new();
        _ = choices.insert(
            "me-key".into(),
            json!({ "folders": { "Documents": "sync", "Pictures": "sync" } }),
        );
        _ = choices.insert(
            "peer-a".into(),
            json!({ "folders": { "Documents": "sync", "Pictures": "off", "Work": "sync" } }),
        );
        _ = choices.insert(
            "peer-b".into(),
            json!({ "folders": { "Documents": "sync", "Music": "off" } }),
        );
        _ = choices.insert(
            "revoked-peer".into(),
            json!({ "folders": { "Documents": "sync", "Pictures": "sync" } }),
        );
        let valid = BTreeMap::from([
            ("me-key".into(), "me".into()),
            ("peer-a".into(), "laptop".into()),
            ("peer-b".into(), "desktop".into()),
        ]);
        let counts = peer_folder_counts(&choices, &valid, "me-key");
        assert_eq!(counts.get("Documents"), Some(&2));
        assert_eq!(counts.get("Work"), Some(&1));
        assert_eq!(counts.get("Pictures"), None);
        assert_eq!(counts.get("Music"), None);
    }

    #[test]
    fn already_on_plan_checks_both_plan_and_yearly_interval() {
        let monthly_100 = json!({ "active": true, "plan": "100gb", "interval": "month" });
        let yearly_100 = json!({ "active": true, "plan": "100gb", "interval": "year" });
        let no_interval_100 = json!({ "active": true, "plan": "100gb" });

        assert!(already_on_plan(&monthly_100, "100gb", false));
        assert!(!already_on_plan(&monthly_100, "100gb", true));
        assert!(!already_on_plan(&monthly_100, "500gb", false));

        assert!(already_on_plan(&yearly_100, "100gb", true));
        assert!(already_on_plan(&yearly_100, "100gb", false));
        assert!(!already_on_plan(&yearly_100, "500gb", true));

        assert!(already_on_plan(&no_interval_100, "100gb", false));
        assert!(!already_on_plan(&no_interval_100, "100gb", true));
    }

    #[test]
    fn init_writes_hosted_markers_and_storage_standing_before_starting_unit() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().join("home");
        fs::create_dir_all(&home)?;
        let coord_dir = tmp.path().join("coord");
        let repo_dir = tmp.path().join("repo");
        let repo = RepoSpec {
            repository: repo_dir.to_string_lossy().into_owned(),
            options: BTreeMap::new(),
        };
        let coord = DirCoordinator::new(&coord_dir)?;
        let creator_key = load_or_create_key(&tmp.path().join("creator.key"))?;
        let created = account::create(&coord, &repo, &creator_key, "first")?;

        // Use a default-mode Paths rooted inside our isolated tempdir.
        let paths = Paths::resolve(None, &home, None, None)?;
        assert!(paths.is_default());
        let site_key = "a".repeat(64);
        let config = Config {
            device: "second".into(),
            folder: home.clone(),
            coordinator: coord_dir.to_string_lossy().into_owned(),
            repo,
            root: String::new(),
            limits: Limits::default(),
            settings: false,
            settings_skip: std::collections::BTreeSet::new(),
            settings_files: BTreeMap::new(),
            notifications: false,
            keep_days: None,
            folders: FolderChoice::default(),
            coordination_bucket: None,
            bucket_key_seq: 0,
        };
        let hosted = HostedInit {
            site_key: Some(&site_key),
            is_hosted: true,
            initial: Some(("free", 1_000_000_000)),
            recovering: false,
        };
        let mut saw_markers_at_start = false;
        let _ = init_with_starter(
            &paths,
            config,
            Some(created.recovery_code),
            Some(created.root),
            &hosted,
            || {
                saw_markers_at_start = paths.hosted().exists()
                    && paths.subscription().exists()
                    && paths.subscribing().exists()
                    && paths.storage_standing().exists()
                    && fs::read_to_string(paths.subscription()).ok().as_deref() == Some(site_key.as_str())
                    && serde_json::from_slice::<Value>(&fs::read(paths.storage_standing()).unwrap_or_default())
                        .ok()
                        .is_some_and(|v| v["quota"] == json!(1_000_000_000u64) && v["plan"] == json!("free"));
                true
            },
        )?;
        assert!(
            saw_markers_at_start,
            "hosted, subscription.key, subscribing, and storage.json must exist BEFORE start_unit runs"
        );
        Ok(())
    }
}
