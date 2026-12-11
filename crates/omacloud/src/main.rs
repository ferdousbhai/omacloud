//! `omacloud`: set up a synced folder, sync it once, or keep it synced.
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
mod cloudflare;
mod doorbell;
mod dropbox;
mod fail;
mod gdrive;
mod loopback;
mod mount;
mod output;
mod plan;
mod power;
mod uploads;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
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
--ids-only one id per line (devices, browsers, versions, deleted, folders,
packages, secrets),
--count the number of results; ids-only > count > quiet > json > styled. Only
a result goes to stdout; a failure goes to stderr (below).

Commands that print a secret (init when it creates an account, join-code,
invite, export, web-code, web-link, agents connect, recovery split and
combine) print only to a
terminal, in text mode, with stdin a terminal too (combine excepted: its shares
may come on stdin).

Exit codes: 0 ok, 1 failed. A failure goes to stderr, as error:/hint: lines
or, piped or with --json, as {\"ok\":false,\"error\":{\"code\",\"kind\",\"message\",\"hint\"}}
on one line; its kind is usage, setup, not_found, unavailable or error.
`watch` (the daemon) exits 2 when this computer was
removed, the account can't be verified or its storage is gone (sync stops until
someone looks), and 75 after an upgrade, a change to settings sync or a new bucket key (the unit
restarts it into that).";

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

#[derive(Subcommand)]
enum Cmd {
    /// Open the Omacloud window, on one of its pages [default: overview].
    /// The window is a program of its own (/usr/lib/omacloud/omacloud-app,
    /// or OMACLOUD_APP), so this command line never needs a display
    Open {
        #[arg(value_enum)]
        page: Option<Page>,
    },
    /// Set up this device: create the account in Google Drive, Dropbox, a bucket or a folder
    /// (`--provider ...`), or join one with the code from `omacloud join-code` or `omacloud
    /// invite` in OMACLOUD_JOIN_CODE (joining is then approved on a computer
    /// already in), or with the recovery code in OMACLOUD_RECOVERY_CODE and
    /// `--provider ...` as when it was made
    Init {
        /// Sync this one folder, whole [default: Desktop, Documents and
        /// Pictures in home, as iCloud does; `omacloud folders` changes them]
        #[arg(long)]
        folder: Option<PathBuf>,
        #[command(flatten)]
        bucket: BucketArgs,
        /// With `--provider omacloud`: how much storage, `100gb` ($3.99 a
        /// month) or `500gb` ($9.99) [default: 100gb]
        #[arg(long)]
        plan: Option<String>,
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
        /// (`omacloud settings on` turns them on later)
        #[arg(long)]
        no_settings: bool,
        /// Name for this device [default: the hostname]
        #[arg(long)]
        device: Option<String>,
    },
    /// Print a code another computer joins this account with (`omacloud
    /// init` with it in OMACLOUD_JOIN_CODE)
    JoinCode,
    /// Print a code that starts someone else's own account, in a bucket you
    /// made for them; they run `omacloud init` with it in OMACLOUD_JOIN_CODE,
    /// and get a recovery code only they hold. Their key's secret comes from
    /// OMACLOUD_SECRET_ACCESS_KEY, or is asked for
    Invite {
        #[command(flatten)]
        bucket: BucketArgs,
    },
    /// The key to your storage: change it, to cut off a lost or removed computer
    Bucket {
        #[command(subcommand)]
        action: Option<BucketCmd>,
    },
    /// Sync once and exit
    Sync,
    /// Keep the folder in sync until stopped
    Watch {
        /// Seconds between checks for other devices' changes
        #[arg(long, default_value_t = 10)]
        poll: u64,
    },
    /// Show this device's sync state (everything the Omacloud app shows, as
    /// JSON with --json or when piped)
    Status,
    /// Print this device's public key and fingerprint
    DeviceKey,
    /// List, approve or remove the account's devices
    Devices {
        #[command(subcommand)]
        action: Option<DevicesCmd>,
    },
    /// Let an agent that isn't on your computers (claude.ai, one on a phone)
    /// read and write folders you name, through a connector put up only by
    /// `agents connect`: at Omacloud with a subscription, else in your own
    /// Cloudflare account
    Agents {
        #[command(subcommand)]
        action: Option<AgentsCmd>,
    },
    /// Start a subscription to storage at Omacloud ($3.99 a month for 100
    /// GB, $9.99 for 500 GB), which runs your connector for agents too. Shows
    /// the address where you pay; no account, no email kept here. With a
    /// subscription already, `--plan` moves it to another plan
    Subscribe {
        /// `100gb` ($3.99 a month) or `500gb` ($9.99) [default: 100gb]
        #[arg(long)]
        plan: Option<String>,
        /// Move to the plan without asking
        #[arg(long)]
        yes: bool,
    },
    /// Where your subscription stands; `manage` changes the card or ends it
    Subscription {
        #[command(subcommand)]
        action: Option<SubscriptionCmd>,
    },
    /// The browsers that stay signed in to your files (a phone, at
    /// omacloud.computer/files), as each said so; `remove` cuts one off
    Browsers {
        #[command(subcommand)]
        action: Option<BrowsersCmd>,
    },
    /// List the versions of a file, oldest first
    Versions {
        /// Path inside the synced folder
        path: PathBuf,
    },
    /// List files deleted lately and not made again, newest first
    Deleted {
        /// How many days back to look
        #[arg(long, default_value_t = 30)]
        days: u32,
    },
    /// Show every file of the account as a read-only folder, each
    /// fetched when it's opened (folders skipped here too), until Ctrl-C
    Mount {
        /// An empty folder outside the synced ones
        dir: PathBuf,
    },
    /// Write a file as it was at a given version
    Restore {
        /// Path inside the synced folder
        path: PathBuf,
        /// Version (head number) from `omacloud versions`
        #[arg(long)]
        at: u64,
        /// Where to write it [default: <name>.v<at> in the current directory]
        #[arg(long)]
        to: Option<PathBuf>,
        /// Replace the file there if there is one
        #[arg(long)]
        yes: bool,
    },
    /// Move to a new repository key, locking out removed devices. Uploads
    /// everything again and deletes the old repository
    Rotate {
        /// Don't ask; needed where nobody can be asked
        #[arg(long)]
        yes: bool,
    },
    /// Package lists: what each device has installed, to restore elsewhere
    Packages {
        #[command(subcommand)]
        action: Option<PackagesCmd>,
    },
    /// Which folders of home sync: Desktop, Documents and Pictures to start
    Folders {
        #[command(subcommand)]
        action: Option<FoldersCmd>,
    },
    /// Secrets bundle: ssh and gpg keys and tokens, sealed so only the
    /// recovery code opens them
    Secrets {
        #[command(subcommand)]
        action: Option<SecretsCmd>,
    },
    /// Recovery with people you trust: the recovery code split among
    /// several people
    Recovery {
        #[command(subcommand)]
        action: RecoveryCmd,
    },
    /// Settings sync: the dots manifest's shared files, on this device
    Settings {
        #[command(subcommand)]
        action: Option<SettingsCmd>,
    },
    /// Choose what syncs on this computer: a folder, a group of settings or a
    /// settings file. With nothing given, show what syncs on every computer
    Choose {
        /// A folder (`Pictures`, `Documents/Notes`, a file in one), `settings`,
        /// a group of settings (shell, agents, apps, theme, chromium, wifi),
        /// or a settings file (`~/.claude/CLAUDE.md`)
        what: Option<String>,
        /// sync: the same on every computer; backup: backed up from this
        /// computer only, not synced; off: neither synced nor backed up here
        #[arg(value_enum)]
        choice: Option<Choice>,
    },
    /// Set up a fresh machine from another: settings on, everything synced,
    /// the other machine's packages, the daemon started. Run `init` first
    RestoreMachine {
        /// The device to take packages from
        #[arg(long)]
        from: String,
        /// This computer takes that one's place: bring the settings it backed
        /// up only too (its monitors, a CLAUDE.md of its own, ...)
        #[arg(long)]
        replacing: bool,
        /// Install the packages (pacman still asks); otherwise only show
        #[arg(long)]
        yes: bool,
    },
    /// Print a code that opens your files in a browser, at
    /// omacloud.computer/files (it holds the key to your storage and the
    /// password to your files)
    WebCode,
    /// Show how sync stands in Omarchy's bar (a cloud; a click opens
    /// Omacloud), or take it out
    Bar {
        #[command(subcommand)]
        action: BarCmd,
    },
    /// Show a link, and its code for a phone's camera, that opens your files
    /// in a browser at omacloud.computer/files. It works for five minutes;
    /// nothing is typed or pasted
    WebLink {
        /// Leave it open for its five minutes instead of waiting for Enter
        #[arg(long, conflicts_with = "close")]
        keep: bool,
        /// Close the link that's open, if one is
        #[arg(long)]
        close: bool,
    },
    /// Print everything needed to restore without omacloud; with `--to`,
    /// first copy the repository somewhere of your own
    Export {
        /// Copy the repository to this path, then describe the copy
        #[arg(long)]
        to: Option<String>,
    },
    /// Print the agent skill (SKILL.md) built into omacloud, or install it
    /// for your coding agents
    Skill {
        #[command(subcommand)]
        action: Option<SkillCmd>,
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
                .hint("reinstall the omacloud package")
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
enum SubscriptionCmd {
    /// Show Stripe's page for changing the card or ending the subscription
    Manage,
}

#[derive(Subcommand)]
enum AgentsCmd {
    /// List the connectors this computer set up
    List,
    /// Put a connector up and show its address and passphrase, once. With a
    /// subscription (`omacloud subscribe`) Omacloud runs it; without, it goes
    /// in your own Cloudflare account (which needs the Workers Paid plan):
    /// you allow that in your browser, or where there's none give an API
    /// token (permission Workers Scripts: Edit) in OMACLOUD_CLOUDFLARE_TOKEN
    /// or when asked. Either way it holds the keys
    /// to your storage and files sealed under the passphrase, opened once
    /// an agent signs in with it. Connecting again
    /// replaces it, and ends every sign-in to the one before
    Connect {
        /// The folders agents may reach, like `Documents/Notes`; nothing
        /// outside these is shown or written [default: every folder that
        /// syncs here]
        #[arg(value_name = "FOLDER")]
        folders: Vec<String>,
        /// Agents read, and write nothing
        #[arg(long)]
        read_only: bool,
        /// What to call it; also in its address
        #[arg(long, default_value = "agents")]
        name: String,
        /// Your Cloudflare account id, if the token reaches more than one
        /// (an account in R2 says it already)
        #[arg(long)]
        account: Option<String>,
        /// How long agents may write before you connect again
        #[arg(long, default_value_t = 90)]
        days: u64,
        /// Use your own Cloudflare account even with a subscription
        #[arg(long)]
        own_cloudflare: bool,
    },
    /// Take a connector down: no agent reaches anything through it
    /// afterwards
    Disconnect {
        #[arg(default_value = "agents")]
        name: String,
    },
}

#[derive(Subcommand)]
enum BrowsersCmd {
    /// List them
    List,
    /// It's lost, or no longer yours: move to a new encryption key and a new
    /// key to your storage, as for a lost computer. Every browser that stays
    /// signed in has to be paired again; your computers switch by themselves
    Remove {
        /// Its id (or the start of it), from `omacloud browsers`
        id: String,
        /// Don't ask; needed where nobody can be asked
        #[arg(long)]
        yes: bool,
    },
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum Provider {
    /// Storage Omacloud runs for you, with a subscription: nothing to set
    /// up at a provider (`init` only)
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
                return Err(fail::usage("--path goes with --provider folder"));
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
            return Err(fail::usage("a folder takes only --path: no bucket, key or root"));
        }
        let path = self
            .path
            .as_ref()
            .ok_or_else(|| fail::usage("this provider needs the folder: --path"))?;
        let path = std::path::absolute(path).map_err(|e| fail::usage(format!("{}: {e}", path.display())))?;
        if !path.is_dir() {
            return Err(
                fail::unavailable(format!("{} isn't a folder that's there", path.display()))
                    .hint("plug in or mount the drive, and make the folder, first"),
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
                 (storage Omacloud keeps, by subscription), a bucket (`--provider r2 --account <id> --bucket <name> \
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
                ));
            }
            Provider::Dropbox => {
                if self.bucket.is_some() || self.access_key_id.is_some() || self.coordination_bucket.is_some() {
                    return Err(fail::usage(
                        "Dropbox takes no bucket or key: it asks you to allow it in the browser",
                    ));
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
                    ));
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

const SKILL: agent_skill::Skill = agent_skill::Skill {
    name: "omacloud",
    body: include_str!("../../../plugin/skills/omacloud/SKILL.md"),
    cli: "omacloud",
    version: env!("CARGO_PKG_VERSION"),
    adopts_legacy: false,
};

#[derive(Subcommand)]
enum PackagesCmd {
    /// Show the devices whose package lists are known
    List,
    /// Install what another device has and this one doesn't
    Restore {
        /// The device to copy from
        #[arg(long)]
        from: String,
        /// Run pacman (it still asks before installing); otherwise only show
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum SecretsCmd {
    /// Show the devices that saved a secrets bundle
    List,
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

#[derive(Subcommand)]
enum RecoveryCmd {
    /// Split the recovery code into shares; any `threshold` of them rebuild
    /// it, fewer reveal nothing. Give each person one share
    Split {
        /// Shares needed to rebuild the code
        #[arg(long)]
        threshold: u8,
        /// Shares to make
        #[arg(long)]
        shares: u8,
    },
    /// Rebuild the recovery code from shares, one per line on stdin
    Combine,
}

#[derive(Subcommand)]
enum SettingsCmd {
    /// Show whether settings sync is on, and anything waiting to be resolved
    Status,
    /// Sync settings on this device
    On,
    /// Stop syncing settings on this device (files stay as they are)
    Off,
    /// Leave a group of settings out on this device (`choose <group> off`)
    #[command(hide = true)]
    Skip { group: String },
    /// Sync a skipped group of settings here again (`choose <group> sync`)
    #[command(hide = true)]
    Unskip { group: String },
    /// Settle a setting that changed here and on another device
    Resolve {
        /// The setting, like ~/.config/hypr/bindings.lua
        path: PathBuf,
        /// Which version to keep
        #[arg(long, value_enum)]
        keep: Keep,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Keep {
    /// This device's version
    Local,
    /// The other device's version
    Remote,
    /// Each computer's: this one's is backed up only from here, and the
    /// others' stays synced
    Each,
}

#[derive(Subcommand)]
enum BarCmd {
    /// Put Omacloud's cloud in the bar
    On,
    /// Take it out, and don't put it back
    Off,
}

#[derive(Subcommand)]
enum FoldersCmd {
    /// Show the folders syncing here, and the ones this device skips
    List,
    /// Sync a folder of home on every device (`Music`, `Videos`, ...)
    Add { name: String },
    /// Stop syncing a folder on this device (`choose <folder> off`)
    #[command(hide = true)]
    Skip { name: String },
    /// Sync a skipped folder here again (`choose <folder> sync`)
    #[command(hide = true)]
    Unskip { name: String },
    /// Leave a subfolder out on this device (`choose <subfolder> off`)
    #[command(hide = true)]
    Exclude { path: String },
    /// Sync an excluded subfolder here again (`choose <subfolder> sync`)
    #[command(hide = true)]
    Include { path: String },
    /// Take a folder out of the cloud: no device deletes its files, each stops
    /// syncing it, and its earlier versions go within 30 days. `folders add`
    /// brings it back
    Remove {
        name: String,
        /// Don't ask; needed where nobody can be asked
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum DevicesCmd {
    /// Show devices and join requests
    List,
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
}

#[derive(Serialize, Deserialize, Clone)]
struct Config {
    device: String,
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
    /// Sync chosen folders of home (then `folder` is home); without it, all
    /// of `folder`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folders: Option<FolderChoice>,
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

/// `coordinator` of a computer set up on the Omacloud network, which is gone.
const OLD_NETWORK: &str = "network";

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
                .hint("give one like Music")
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
    /// The connectors for agents this computer set up: what they reach, not
    /// their secrets.
    fn agents(&self) -> PathBuf {
        self.data.join("agents.json")
    }
    /// This computer's key at omacloud.computer (`plan.rs`): what a passkey
    /// kept there and a subscription go by. Made when first needed.
    fn subscription(&self) -> PathBuf {
        self.data.join("subscription.key")
    }
    /// There once `omacloud subscribe` was run here: the key above is in
    /// every web link, so it alone doesn't say anyone asked the site for
    /// anything, and nobody who didn't has the site asked about them.
    fn subscribing(&self) -> PathBuf {
        self.data.join("subscribing")
    }
    /// There when this account's storage is the one Omacloud runs: the key
    /// above then goes to the account's other computers in a join code, and
    /// the daemon asks the site how full the storage is.
    fn hosted(&self) -> PathBuf {
        self.data.join("hosted")
    }
    /// There once the site took what the recovery code needs to reach that
    /// storage (`leave_for_recovery`).
    fn recovery_left(&self) -> PathBuf {
        self.data.join("recovery-left")
    }
    /// The browsers that stay signed in, as last listed: what `status` shows
    /// without asking the storage each time.
    fn browsers(&self) -> PathBuf {
        self.data.join("browsers.json")
    }
    /// The files the daemon found noisy, as it last wrote them, for
    /// `status` (and so for the window and agents) to show.
    fn noisy(&self) -> PathBuf {
        self.data.join("noisy.json")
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
    Ok(toml_edit::de::from_str(&text)?)
}

/// What a config kept its files on, if that's storage Omacloud dropped: the
/// network, the earlier Dropbox (its token in the keyring, for an app that's gone)
/// and Omacloud storage. The computer needs setting up again.
fn storage_gone(config: &Config) -> Option<&'static str> {
    if config.coordinator == OLD_NETWORK {
        return Some("the Omacloud network");
    }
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

/// What a computer on the network kept in its data directory: others' blobs
/// and its own keys and records for a network that's gone.
const OLD_NETWORK_FILES: &[&str] = &[
    "node",
    "node.key",
    "account.seed",
    "wallet.json",
    "mirror.db",
    "mirror.db-wal",
    "mirror.db-shm",
    "shares.json",
    "holders.json",
    "suspects.json",
    "space.json",
    "renewed",
];

/// Before setting up again over a config on storage that's gone: keep it and
/// its sync state aside, under `.before-bucket`, and drop what the network left
/// here. True if there was one.
fn set_aside_old_setup(paths: &Paths) -> Result<bool> {
    let Some(old) = read_config(paths).ok().filter(|c| storage_gone(c).is_some()) else {
        return Ok(false);
    };
    if old.coordinator == OLD_NETWORK {
        for name in OLD_NETWORK_FILES {
            let path = paths.data.join(name);
            let gone = if path.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            if let Err(e) = gone
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e).with_context(|| format!("removing {}", path.display()));
            }
        }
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

/// What a join code carries: where the account is, and the key to reach it.
/// With no `account` it's an invite: the first to use it creates the account.
#[derive(Serialize, Deserialize)]
struct JoinCode {
    repo: RepoSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coordination_bucket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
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
/// password. One line with no spaces, so a terminal's wrapping can't break
/// a copy of it.
#[derive(Serialize)]
struct WebCode {
    v: u8,
    endpoint: String,
    bucket: String,
    root: String,
    region: String,
    key: String,
    secret: String,
    password: String,
    /// Where a browser that stays signed in says so (`omacloud_core::Browsers`).
    browsers: String,
    /// For an account in Dropbox, in place of the bucket's fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    dropbox: Option<DropboxKey>,
    /// What lets the page upload, in a web link only: a pasted code opens
    /// files to read.
    #[serde(skip_serializing_if = "Option::is_none")]
    upload: Option<UploadKey>,
    /// This computer's key at omacloud.computer (`plan.rs`), in a web link
    /// only: with it the page can leave a passkey's sealed note there, for
    /// the person's other devices, if they choose to.
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<String>,
}

/// How a page reaches an account's folder in Dropbox: the app it's allowed
/// as, the token that says so, and the repository's folder there.
#[derive(Serialize)]
struct DropboxKey {
    app_key: String,
    refresh_token: String,
    root: String,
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

impl WebCode {
    const PREFIX: &str = "omacloud-web-";

    /// This account's, with the configuration it was read from.
    /// With what lets the page upload too, vouched for by this computer.
    fn with_upload(paths: &Paths) -> Result<(Config, Self)> {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let (config, engine, mut code) = Self::read(paths)?;
        let (seed, public) = omacloud_core::inbox::session_key();
        let until = (std::time::SystemTime::now() + UPLOAD_KEY_VALID)
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        code.upload = Some(UploadKey {
            inbox: omacloud_core::Inbox::beside(&config.repo)?.prefix().to_string(),
            seed: URL_SAFE_NO_PAD.encode(seed),
            endorsement: engine.endorse_upload_key(&public, until),
        });
        // made here if it never was: a passkey needs no subscription
        code.plan = plan::Plan::make(&paths.subscription())
            .ok()
            .map(|p| p.key().to_string());
        Ok((config, code))
    }

    fn of(paths: &Paths) -> Result<(Config, Self)> {
        let (config, _, code) = Self::read(paths)?;
        Ok((config, code))
    }

    fn read(paths: &Paths) -> Result<(Config, Engine, Self)> {
        let config = load(paths)?;
        let mut e = engine(paths, &config)?;
        e.sync()?; // pick up any key rotation first
        let (spec, secret, _) = e.repository()?;
        if !spec.supports_browser() {
            return Err(not_in_a_browser(&spec).into());
        }
        let opt = |k: &str| spec.options.get(k).cloned().unwrap_or_default();
        let dropbox = spec.is_dropbox().then(|| DropboxKey {
            app_key: opt("client_id"),
            refresh_token: opt("refresh_token"),
            root: opt("root"),
        });
        let code = Self {
            v: 1,
            endpoint: opt("endpoint"),
            bucket: opt("bucket"),
            root: opt("root").trim_matches('/').to_string(),
            region: opt("region"),
            key: opt("access_key_id"),
            secret: opt("secret_access_key"),
            password: secret.password,
            browsers: omacloud_core::Browsers::beside(&config.repo)?.prefix().to_string(),
            dropbox,
            upload: None,
            plan: None,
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

/// What storage an account can't open in a browser is told.
fn not_in_a_browser(spec: &RepoSpec) -> CliError {
    if spec.is_gdrive() {
        fail::unsupported("Omacloud in a browser reads a bucket or a Dropbox; Google Drive isn't supported there yet")
            .hint("`omacloud mount` shows every file on a computer, and `omacloud agents connect` reaches them from an agent")
    } else {
        fail::unsupported("Omacloud in a browser reads a bucket or a Dropbox")
            .hint("this account's files are in neither; `omacloud mount` shows them on a computer")
    }
}

/// How the connector for agents (`connector/files.js`) reaches `spec`'s storage.
fn connector_storage(spec: &RepoSpec) -> Result<Value> {
    if !spec.is_remote() {
        return Err(
            fail::unsupported("the connector for agents reads a bucket, Dropbox or Google Drive")
                .hint("this account's files are in a local folder")
                .into(),
        );
    }
    let opt = |k: &str| spec.options.get(k).cloned().unwrap_or_default();
    if spec.is_dropbox() {
        return Ok(json!({
            "dropbox": {
                "app_key": opt("client_id"),
                "refresh_token": opt("refresh_token"),
                "root": opt("root"),
            }
        }));
    }
    if spec.is_gdrive() {
        let mut gdrive = json!({
            "client_id": opt("client_id"),
            "client_secret": opt("client_secret"),
            "refresh_token": opt("refresh_token"),
            "root": opt("root"),
        });
        if let Some(api) = spec.options.get("api_url") {
            gdrive["api_url"] = json!(api);
        }
        if let Some(token) = spec.options.get("token_url") {
            gdrive["token_url"] = json!(token);
        }
        return Ok(json!({ "gdrive": gdrive }));
    }
    Ok(json!({
        "endpoint": opt("endpoint"),
        "bucket": opt("bucket"),
        "root": opt("root").trim_matches('/'),
        "region": opt("region"),
        "key": opt("access_key_id"),
        "secret": opt("secret_access_key"),
    }))
}

/// Where Omacloud in a browser is served; `OMACLOUD_WEB_URL` names another
/// copy of the page, for trying one.
fn web_page() -> String {
    std::env::var("OMACLOUD_WEB_URL").unwrap_or_else(|_| "https://omacloud.computer/files/".into())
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
/// Call [`mount::block_signals`] before starting threads so Ctrl-C wakes this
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
        if mount::signalled(left.min(Duration::from_millis(200))) {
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
            })
        } else {
            None
        },
        choices: Some(paths.data.join("choices")),
        folders: config.folders.as_ref().map(|f| omacloud_core::Folders {
            add: f.add.clone(),
            skip: f.skip.clone(),
            local_names: xdg_names(&config.folder),
            exclude: f.exclude.clone(),
            include_held: f.include_held.clone(),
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
}

fn already_set_up(paths: &Paths) -> CliError {
    CliError::new(
        "already_set_up",
        Kind::Usage,
        format!("{} exists; this device is already set up", paths.config.display()),
    )
    .hint("give another --config to set up a second account here")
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
            return Err(fail::usage("a join code is for a bucket, not a shared directory").into());
        }
        if bucket.given() {
            return Err(fail::usage("a bucket needs no --coordinator").into());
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
        return Err(fail::usage("--repo goes with --coordinator; a bucket needs neither").into());
    }
    if let Some(base) = bucket.folder()? {
        if join_code.is_some() {
            return Err(fail::usage("a join code is for a bucket; a folder is joined by naming it again").into());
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
            return Err(fail::usage("a join code says where the bucket is already").into());
        }
        let joined = JoinCode::parse(code).ok_or_else(|| {
            fail::setup("join_code_rejected", "that join code is damaged")
                .hint("copy the whole code again from `omacloud join-code` (or Show Join Code in the app)")
        })?;
        return Ok(InitTarget {
            coordinator: BUCKET.to_string(),
            repo: joined.repo,
            coordination_bucket: joined.coordination_bucket,
            account: joined.account,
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
/// charges for each.
const STORAGE_PLANS: [(&str, &str, &str); 2] = [("100gb", "100 GB", "$3.99"), ("500gb", "500 GB", "$9.99")];

fn storage_plan(name: Option<&str>) -> Result<(&'static str, &'static str, &'static str), CliError> {
    let name = name.unwrap_or(STORAGE_PLANS[0].0);
    STORAGE_PLANS
        .into_iter()
        .find(|(plan, ..)| *plan == name)
        .ok_or_else(|| fail::usage(format!("no plan is called {name}")).hint("`--plan 100gb` or `--plan 500gb`"))
}

/// Storage Omacloud runs (`--provider omacloud`): the site makes a bucket
/// for this account and a key to it alone, once the subscription is paid
/// for, which this waits for. From there it's a bucket like any other: the
/// arguments naming it, its key's secret, and this account's key at the
/// site. With a recovery code, that key is the one the account left sealed
/// at the site when it was made, and the bucket the one it had.
fn hosted(
    paths: &Paths,
    given: &BucketArgs,
    plan_name: Option<&str>,
    recovery: Option<&str>,
) -> Result<(BucketArgs, String, plan::Plan)> {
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
    let (name, size, price) = storage_plan(plan_name)?;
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
                .hint("a subscription that ended took its storage with it")
            })?;
            let key: String = omacloud_core::epoch::open(&root, &sealed)
                .map_err(|e| fail::recovery_code_rejected(format!("{e:#}")))?;
            plan::Plan::adopt(&paths.subscription(), &key)?
        }
        None => plan::Plan::make(&paths.subscription())?,
    };
    fs::write(paths.subscribing(), "")?;
    if plan.storage_paid() == 0 {
        if recovery.is_some() {
            return Err(
                fail::setup("not_subscribed", "that account's subscription isn't paid for")
                    .hint("`omacloud subscribe --plan 100gb` starts one again; what was stored is gone")
                    .into(),
            );
        }
        eprintln!(
            "Storage at Omacloud is a subscription: {price} a month for {size}, paid through Stripe. It renews \
             each month until you end it. When it ends, what is stored there is deleted: `omacloud export --to` \
             copies it to storage of your own first.\n\nOpen this to subscribe, and setting up goes on by \
             itself:\n\n     {}\n",
            plan.subscribe_url_for(name)
        );
        // the window runs this too, with nobody reading the terminal
        if loopback::on_desktop() {
            loopback::open_browser(&plan.subscribe_url_for(name));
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
    let said = |name: &str| {
        made[name]
            .as_str()
            .map(str::to_string)
            .with_context(|| format!("omacloud.computer gave no {name}"))
    };
    let args = BucketArgs {
        provider: Some(Provider::S3),
        endpoint: Some(said("endpoint")?),
        region: Some(said("region")?),
        bucket: Some(said("bucket")?),
        access_key_id: Some(said("access_key_id")?),
        ..BucketArgs::default()
    };
    let secret = said("secret_access_key")?;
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
    Ok((args, secret, plan))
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

/// `account`: the account a join code named, which the bucket must hold.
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

fn init(paths: &Paths, mut config: Config, recovery: Option<String>, account: Option<String>) -> Out {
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
             Other computers join with a code from `omacloud join-code`.",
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
    say!(out, "\naccount root: {}", fingerprint(&config.root));
    if paths.is_default() {
        if start_unit() {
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

/// How long a computer whose key is refused waits before asking again: it may
/// come back, but it isn't worth a request every poll.
const REFUSED_WAIT: Duration = Duration::from_secs(300);

/// Why the daemon stopped.
enum Ended {
    /// Stopped cleanly on SIGINT/SIGTERM (e.g. `systemctl --user stop`).
    Interrupted,
    /// Removed from the account, or the account can't be verified.
    Stopped,
    /// The package replaced the binary, or settings sync or the bucket's key
    /// changed: restart into the new one.
    Upgraded,
}

/// Acquire a non-blocking exclusive lock so only one `watch` daemon runs per
/// config. Held until the returned `File` is dropped.
fn acquire_watch_lock(paths: &Paths) -> Result<fs::File> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    create_private_dir(&paths.data)?;
    let lock_path = paths.data.join("watch.lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("opening {}", lock_path.display()))?;
    // SAFETY: flock on a valid open file descriptor
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            return Err(fail::usage("another omacloud watch daemon is already running for this config").into());
        }
        return Err(err).with_context(|| format!("locking {}", lock_path.display()));
    }
    Ok(file)
}

/// Exit status to be restarted (an upgrade, a changed config): a failure to
/// the unit, so `Restart=` starts it again (2 is the status it doesn't
/// restart).
const UPGRADED: i32 = 75;

/// Keep the folders in sync, until sync must stop or an upgrade replaced
/// this binary.
fn watch(paths: &Paths, config: &Config, poll: Duration) -> Result<Ended> {
    let _watch_lock = acquire_watch_lock(paths)?;
    power::be_nice();
    let mut engine = engine(paths, config)?;
    let exe = Exe::running();
    let mut refused_at: Option<Instant> = None;
    // a path changed, or `None`: events were lost, look at everything
    let (files, rx) = mpsc::channel();
    let bell_wake = files.clone();
    let sig_wake = files.clone();
    let stop_signal = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = stop_signal.clone();
    std::thread::spawn(move || {
        while !mount::signalled(Duration::from_secs(1)) {}
        stop_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        _ = sig_wake.send(Some(Vec::new()));
    });
    // changes only: a file or folder opened or read changes nothing, and asked for those too,
    // inotify wakes this daemon for every read on the computer, its own looks included
    let watcher = notify::RecommendedWatcher::new(
        move |res: notify::Result<notify::Event>| {
            _ = files.send(match res {
                Ok(event) if !event.need_rescan() => Some(event.paths),
                Ok(_) => None,
                Err(e) => {
                    warn!("watching files: {e}");
                    None
                }
            });
        },
        notify::Config::default().with_event_kinds(notify::EventKindMask::CORE),
    )?;
    let mut watches = Watches::new(watcher);
    // another computer that pushed rings this one, over Tailscale or the
    // local network: it looks at once instead of at the next poll
    let version = |e: &Engine| e.state().base.as_ref().map_or(0, |b| b.seq);
    let password = |e: &Engine| {
        e.state()
            .secret
            .as_ref()
            .map(|(_, s)| s.password.clone())
            .unwrap_or_default()
    };
    let doorbell = doorbell::port(paths.is_default()).and_then(|port| {
        doorbell::Doorbell::start(
            port,
            password(&engine),
            engine.device_key(),
            version(&engine),
            move || {
                // an empty change: wakes the loop, which asks the bell why
                _ = bell_wake.send(Some(Vec::new()));
            },
        )
        .map_err(|e| info!("no doorbell: {e}"))
        .ok()
    });
    // how long to wait between looks: twice a day when every other computer
    // rings this one; otherwise the poll while anything moved in the last ten
    // minutes, then a minute, then fifteen, as an idle computer needn't ask
    // the storage every few seconds
    let mut active_at = Instant::now();
    let wait = |active_at: Instant, all_heard: bool| {
        // every other computer rings this one, and its greetings carry its
        // newest version: polling only guards against a write none of them
        // made, and waking from sleep looks too
        if all_heard {
            return poll.max(Duration::from_secs(12 * 3600));
        }
        match active_at.elapsed().as_secs() {
            0..600 => poll,
            600..1800 => poll.max(Duration::from_secs(60)),
            _ => poll.max(Duration::from_secs(900)),
        }
    };
    // the full sync: every ten minutes, backing off with the polling to an
    // hour, or twice a day when every other computer rings this one
    let full_every = |wait: Duration, all_heard: bool| {
        if all_heard {
            wait
        } else {
            FULL_SYNC.max(wait * 6).min(Duration::from_secs(3600))
        }
    };
    let all_heard = |engine: &Engine, bell: Option<&doorbell::Doorbell>| {
        let others = engine.state().devices.members().valid.len().saturating_sub(1);
        bell.is_some_and(|b| others > 0 && b.heard() >= others)
    };
    // waking from sleep counts as activity: the wall clock jumps, the
    // monotonic one doesn't
    let mut clocks = (Instant::now(), std::time::SystemTime::now());
    let mut hearing = false;
    info!("watching {}", config.folder.display());

    // wait for a second of quiet before pushing, but no longer than ten
    let (quiet, longest) = (Duration::from_secs(1), Duration::from_secs(10));
    // and a folder that never goes quiet goes up in batches
    let mut pace = Pace::new(Instant::now());
    let pace_file = paths.data.join("pace.json");
    pace.load(&pace_file);
    // storage at Omacloud that's full: asked hourly, and pushes wait for room
    let mut over = false;
    let (mut quota_at, mut adding): (Option<Instant>, bool) = (None, false);
    // none until the daemon finds one: what was noted before is over
    let mut last_noisy: Vec<omacloud_core::Noisy> = Vec::new();
    _ = fs::remove_file(paths.noisy());
    let (mut paused, mut waiting) = (false, false);
    let mut packages_at: Option<Instant> = None;
    let mut tidied_at: Option<Instant> = None;
    let mut alerts = config
        .notifications
        .then(|| alerts::Alerts::new((!paths.is_default()).then_some(paths.config.as_path())));
    let mut uploads = uploads::Uploads::new(&config.repo, poll);
    let mut bar = bar::Bar::new(&paths.data, paths.is_default());
    // in Omarchy's bar from the first run on, as its other sync shows there;
    // once only, so taking it out stays taken out. One that failed isn't
    // decided: the shell may not have been up yet, and the next start asks
    if paths.is_default() && !paths.bar_decided().exists() {
        match bar::show(&Paths::config_home()) {
            Ok(()) => {
                _ = fs::write(paths.bar_decided(), "");
                info!("Omacloud is in the bar; `omacloud bar off` takes it out");
            }
            Err(e) => info!("not in the bar: {e:#}"),
        }
    }
    let stamp = |p: &Path| {
        use std::os::unix::fs::MetadataExt as _;
        fs::metadata(p).ok().map(|m| (m.modified().ok(), m.len(), m.ino()))
    };
    let config_mtime = || stamp(&paths.config);
    let ignore_mtime = || stamp(&paths.ignore());
    let mut config_seen = config_mtime();
    let mut ignore_seen = ignore_mtime();
    let mut current_folders = config.folders.clone();
    let (mut seen_marker, mut full_at, mut folders_changed) = (None, None, false);
    // the change marker, looked at no more than once a poll: a browser's
    // files wake this loop every second or two, and need no storage request
    let (mut marker_at, mut last_marker): (Option<Instant>, Option<String>) = (None, None);
    // when everything was last looked over, whether or not that sync went
    // through: a sync that keeps failing mustn't walk every file each poll
    let mut rescan_at: Option<Instant> = None;
    loop {
        if stop_signal.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(Ended::Interrupted);
        }
        let (mono, wall) = (clocks.0.elapsed(), clocks.1.elapsed().unwrap_or_default());
        clocks = (Instant::now(), std::time::SystemTime::now());
        let slept = wall > mono + Duration::from_secs(30);
        if slept || doorbell.as_ref().is_some_and(|b| b.was_rung()) {
            if slept {
                info!("awake again: looking for changes");
            }
            marker_at = None;
            active_at = Instant::now();
        }
        // the config was edited: folders are followed as they are; settings
        // sync, limits, notifications, or a new bucket key restarts into it
        // (exit 75, as for an upgrade, which the unit restarts)
        let now = config_mtime();
        if now != config_seen {
            config_seen = now;
            if let Ok(c) = load(paths) {
                if c.settings != config.settings
                    || c.settings_skip != config.settings_skip
                    || c.settings_files != config.settings_files
                    || c.repo != config.repo
                    || c.limits != config.limits
                    || c.notifications != config.notifications
                    || c.device != config.device
                    || c.folder != config.folder
                    || c.coordinator != config.coordinator
                    || c.coordination_bucket != config.coordination_bucket
                    || c.folders.is_some() != config.folders.is_some()
                {
                    info!("config changed; restarting into it");
                    return Ok(Ended::Upgraded);
                }
                if c.folders != current_folders {
                    current_folders = c.folders.clone();
                    if let Some(choice) = c.folders {
                        info!("folder choice changed");
                        engine.set_folders(choice.add, choice.skip, choice.exclude, choice.include_held);
                        folders_changed = true;
                    }
                }
            }
        }
        // user ignore rules edited: reload without restarting
        let now_ignore = ignore_mtime();
        if now_ignore != ignore_seen {
            ignore_seen = now_ignore;
            let rules = match fs::read_to_string(paths.ignore()) {
                Ok(text) => text.lines().map(str::to_string).collect(),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(err) => {
                    warn!("reading ignore rules: {err}");
                    Vec::new()
                }
            };
            info!("ignore rules changed");
            engine.set_ignore_rules(rules);
            engine.request_rescan();
        }
        bar.beat();
        // between syncs: an upgrade restarts into the new binary
        if exe.as_ref().is_some_and(Exe::replaced) {
            info!("omacloud was upgraded; restarting into the new version");
            return Ok(Ended::Upgraded);
        }
        // syncing folders of home: watch those, never all of home. Folders
        // appear as the account adds them, and one deleted and made again
        // is watched again
        let mut wanted: Vec<(PathBuf, RecursiveMode)> = if config.folders.is_none() {
            vec![(config.folder.clone(), RecursiveMode::Recursive)]
        } else {
            engine
                .synced_folders()
                .into_iter()
                .map(|d| (d, RecursiveMode::Recursive))
                .collect()
        };
        // settings live in a few directories under home; watch just those
        wanted.extend(engine.settings_watch_dirs().into_iter().map(|(d, deep)| {
            let mode = if deep {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            (d, mode)
        }));
        if watches.follow(&wanted) {
            // what changed before the watch began went unseen
            engine.request_rescan();
        }
        // the package list, at start and hourly; and any web link left
        // open past its minutes (the app that showed it was killed)
        if packages_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600)) {
            if config.repo.supports_browser()
                && let Err(e) = Links::beside(&config.repo).and_then(|links| links.clear_older(2 * WEB_LINK_VALID))
            {
                warn!("closing old web links: {e:#}");
            }
            record_packages(config, &mut engine);
            _ = record_choices(paths, config, &mut engine, None);
            if config.repo.supports_browser()
                && let Err(e) = browsers_now(paths, &mut engine, config)
            {
                warn!("listing the browsers that stay signed in: {e:#}");
            }
            packages_at = Some(Instant::now());
        }
        // how full storage at Omacloud is: asked hourly, and every ten
        // minutes while this computer is adding to it, so a long upload
        // stops near the plan's size and not an hour past it
        let quota_due =
            quota_at.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(if adding { 600 } else { 3600 }));
        if quota_due {
            quota_at = Some(Instant::now());
            adding = false;
        }
        if quota_due
            && paths.hosted().exists()
            && let Some(plan) = plan::Plan::read(&paths.subscription())
        {
            match plan.storage_standing() {
                Ok(said) => {
                    let (used, quota) = (
                        said["used"].as_f64().unwrap_or(0.0),
                        said["quota"].as_f64().unwrap_or(0.0),
                    );
                    let now = quota > 0.0 && used >= quota;
                    if now != over {
                        over = now;
                        engine.set_full(over);
                        if over {
                            warn!(
                                "the storage at Omacloud is full ({:.0} of {:.0} GB): changes made here wait; \
                                 others' still come in. `omacloud subscribe --plan 500gb` makes room",
                                used / 1e9,
                                quota / 1e9
                            );
                        } else {
                            info!("the storage at Omacloud has room again");
                        }
                    }
                }
                Err(e) => debug!("asking how full the storage is: {e:#}"),
            }
        }
        // changes noticed while paused stay pending and go out on resume
        let pause = power::should_pause(power::battery(), config.limits.pause_on_battery_below);
        if pause != paused {
            paused = pause;
            info!("{} sync (battery)", if paused { "pausing" } else { "resuming" });
        }
        if paused {
            bar.say(bar::Standing::Paused, "paused on battery");
        }
        // whether every other computer rings this one, once a pass
        let heard = all_heard(&engine, doorbell.as_ref());
        if heard != hearing {
            hearing = heard;
            info!(
                "{}",
                if heard {
                    "every other computer rings this one: looking at the storage twice a day"
                } else {
                    "not every other computer rings this one: looking at the storage as usual"
                }
            );
        }
        // idle: one look at the change marker instead of a sync, with a full
        // sync now and then in case a write didn't mark itself
        let refused = refused_at.is_some_and(|t: Instant| t.elapsed() < REFUSED_WAIT);
        let marker = if paused || refused {
            None
        } else if marker_at.is_some_and(|t| t.elapsed() < wait(active_at, heard)) {
            last_marker.clone()
        } else {
            marker_at = Some(Instant::now());
            last_marker = engine.remote_marker().ok().flatten();
            last_marker.clone()
        };
        // apps that wrote files: a cheap local look, at most once a minute
        engine.look_at_apps();
        let idle = !engine.has_pending()
            && !folders_changed
            && marker.is_some()
            && marker == seen_marker
            // and the full sync backs off with the polling
            && full_at.is_some_and(|t: Instant| t.elapsed() < full_every(wait(active_at, heard), heard));
        // changes that keep coming wait for their turn, unless there's
        // news to bring in anyway
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut moved = false;
        let paced = pace.saw(Instant::now(), wall, version(&engine), &mut moved);
        if moved {
            pace.save(&pace_file);
        }
        if let Some(every) = paced {
            info!(
                "pushing changes that keep coming every {} minutes: {}",
                every.as_secs() / 60,
                if every > Pace::EVERY {
                    "the account made hundreds of versions today"
                } else {
                    "the day's versions are few again"
                }
            );
        }
        // noisy files whose turn came go up with the rest
        _ = engine.noisy_due();
        let turn = if over {
            Some(Duration::from_secs(3600))
        } else {
            pace.wait(Instant::now())
        };
        let held = turn.filter(|_| {
            engine.has_pending() && !folders_changed && marker.is_some() && marker == seen_marker && full_at.is_some()
        });
        if !paused && !refused && !idle && held.is_none() {
            folders_changed = false;
            // now and then, look at everything: a watcher can miss changes
            if rescan_at.is_none_or(|t| t.elapsed() >= FULL_SYNC) {
                engine.request_rescan();
                rescan_at = Some(Instant::now());
            }
            // a look that finds nothing is over at once: not worth a flicker
            if engine.has_pending() || marker != seen_marker {
                bar.say(bar::Standing::Syncing, "syncing");
            }
            let mut moved = omacloud_core::Stats::default();
            let synced = run_sync(&mut engine, &mut waiting, alerts.as_mut(), &mut moved);
            if moved != omacloud_core::Stats::default() || marker != seen_marker {
                active_at = Instant::now();
            }
            if moved.pushed > 0 {
                pace.spend(Instant::now());
                adding = true;
            }
            if let Some(bell) = &doorbell {
                bell.set_secret(password(&engine));
                bell.set_latest(version(&engine));
                if moved.pushed > 0 {
                    bell.ring();
                }
                let published = engine
                    .choices()
                    .values()
                    .filter_map(|c| c["doorbell"].as_str()?.parse().ok())
                    .collect();
                bell.set_published(published);
            }
            let has_held = !engine.held_settings().is_empty();
            match &synced {
                Synced::Ok if has_held => bar.say(
                    bar::Standing::Attention,
                    "a setting changed on two computers: choose one",
                ),
                Synced::Ok if over => bar.say(bar::Standing::Attention, "storage is full: changes here wait"),
                Synced::Ok => bar.say(bar::Standing::Synced, "up to date"),
                Synced::Failed if waiting => {
                    bar.say(bar::Standing::Attention, "waiting to be approved on another computer");
                }
                Synced::Failed => bar.say(bar::Standing::Syncing, "couldn't sync, trying again"),
                Synced::Refused => bar.say(bar::Standing::Attention, "your storage refused this computer's key"),
                Synced::Stop => bar.say_sticky(bar::Standing::Attention, "stopped: open Omacloud to see why"),
            }
            match synced {
                Synced::Stop => {
                    // what it says stays after this ends
                    std::mem::forget(bar);
                    return Ok(Ended::Stopped);
                }
                Synced::Ok => {
                    if let (Some(a), Some(arrived)) = (alerts.as_ref(), engine.take_arrived()) {
                        a.arrived(&config.folder, &arrived);
                    }
                    // a file found noisy: told once, to the person and, through
                    // the notification, to their agent
                    for n in engine.take_newly_noisy() {
                        if let Some(a) = alerts.as_ref() {
                            a.noisy(&n);
                        }
                    }
                    // the marker as this sync left it, or else as read
                    // before syncing: anything written since moves it
                    // again, and this computer's own news isn't news to it
                    seen_marker = match engine.take_own_marker() {
                        Some(own) => {
                            last_marker = Some(own.clone());
                            Some(own)
                        }
                        None => marker,
                    };
                    full_at = Some(Instant::now());
                    // daily: versions past the window go (one computer of
                    // the account does it)
                    if tidied_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(24 * 3600)) {
                        tidied_at = Some(Instant::now());
                        if let Err(e) = engine.tidy(omacloud_core::VERSIONS_KEPT) {
                            warn!("letting old versions go: {e:#}");
                        }
                    }
                }
                Synced::Failed => seen_marker = None,
                Synced::Refused => {
                    seen_marker = None;
                    refused_at = Some(Instant::now());
                }
            }
            // the account's new bucket key: saved, restart immediately into it. A
            // key just refused can't read one
            if refused_at.is_none_or(|t: Instant| t.elapsed() >= REFUSED_WAIT) {
                match follow_bucket_key(paths, &mut engine) {
                    Ok(true) => return Ok(Ended::Upgraded),
                    Ok(false) => {
                        if let Err(e) = retire_old_token(paths, &mut engine) {
                            warn!("retiring the old token: {e:#}");
                        }
                    }
                    Err(e) => warn!("checking for a new bucket key: {e:#}"),
                }
            }
        }
        // check join requests and held settings even while idle
        if !paused
            && !refused
            && let Some(a) = alerts.as_mut()
        {
            a.check(&mut engine);
        }
        // what a browser uploaded: saved here, for the next sync to carry
        if let (Some(u), false) = (uploads.as_mut(), paused || refused) {
            let names: Option<Vec<String>> = config
                .folders
                .is_some()
                .then(|| engine.folder_list().into_iter().map(|(name, _)| name).collect());
            u.take_in(&mut engine, &config.folder, names.as_deref());
        }
        // a folder made in home: offer to sync it, once
        if let (Some(a), true) = (alerts.as_mut(), config.folders.is_some()) {
            let synced: Vec<String> = engine.folder_list().into_iter().map(|(name, _)| name).collect();
            a.new_folders(&config.folder, &paths.data, &home_folders(&config.folder), &synced);
        }
        let until = held.map_or(wait(active_at, heard), |turn| turn.min(wait(active_at, heard)));
        let until = engine
            .next_noisy_due()
            .map_or(until, |due| due.max(Duration::from_secs(1)).min(until));
        // wake at least once a bar beat, for the beat itself and the rest the loop looks at
        // (uploads, new folders, config and ignore reloads, the battery, an upgrade)
        let until = until.min(bar::AGAIN);
        // what `status` shows of them, when it changed
        let now_noisy = engine.noisy();
        if now_noisy != last_noisy {
            match serde_json::to_vec(&now_noisy) {
                Ok(bytes) => _ = fs::write(paths.noisy(), bytes),
                Err(e) => debug!("noting the noisy files: {e}"),
            }
            last_noisy = now_noisy;
        }
        let mut notice = |changed: Option<Vec<PathBuf>>| match changed {
            // what matters is pending now; the rest needs nothing
            Some(paths) => _ = engine.notice(paths),
            None => engine.request_rescan(),
        };
        match rx.recv_timeout(until) {
            Ok(changed) => {
                if stop_signal.load(std::sync::atomic::Ordering::SeqCst) {
                    return Ok(Ended::Interrupted);
                }
                // the doorbell's empty wake isn't a change here
                if changed.as_ref().is_none_or(|c| !c.is_empty()) {
                    active_at = Instant::now();
                }
                notice(changed);
                let first = Instant::now();
                loop {
                    if stop_signal.load(std::sync::atomic::Ordering::SeqCst) {
                        return Ok(Ended::Interrupted);
                    }
                    match rx.recv_timeout(quiet) {
                        Ok(more) => {
                            notice(more);
                            if first.elapsed() >= longest {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// How often a folder that keeps changing is pushed: five pushes at once,
/// and one more every three minutes after. Each push costs the storage a
/// dozen requests and every other computer a sync of its own, so a file
/// written every second (a log, a build) would otherwise be thousands of
/// versions a day that nobody wants.
///
/// And the account has a day's worth, a backstop against something gone
/// wrong (one noisy file is held back on its own: `Engine::noisy`): past
/// 200 versions in a day, from all its computers, a push waits fifteen
/// minutes, and past 400 an hour. An ordinary busy day is a few dozen.
/// Changes made meanwhile aren't lost: they go up together at the next
/// turn. The day's count is kept on disk, so a restart doesn't reset it. The count
/// is the version number's climb as this daemon saw it, which costs no
/// request.
struct Pace {
    turns: f64,
    at: Instant,
    every: Duration,
    /// the account's version number, as it stood at moments (seconds since
    /// the epoch) in the last day
    seen: std::collections::VecDeque<(u64, u64)>,
}

impl Pace {
    const MOST: f64 = 5.0;
    const EVERY: Duration = Duration::from_secs(180);
    const DAY: u64 = 24 * 3600;
    /// versions in a day after which pushes slow, and how far
    const BUSY: [(u64, Duration); 2] = [(400, Duration::from_secs(3600)), (200, Duration::from_secs(900))];

    fn new(now: Instant) -> Self {
        Self {
            turns: Self::MOST,
            at: now,
            every: Self::EVERY,
            seen: std::collections::VecDeque::new(),
        }
    }

    fn earned(&mut self, now: Instant) {
        let more = now.saturating_duration_since(self.at).as_secs_f64() / self.every.as_secs_f64();
        self.turns = (self.turns + more).min(Self::MOST);
        self.at = now;
    }

    /// The day's count as kept at `path`; none if it doesn't read.
    fn load(&mut self, path: &Path) {
        if let Some(seen) = fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()) {
            self.seen = seen;
        }
    }

    fn save(&self, path: &Path) {
        if let Ok(bytes) = serde_json::to_vec(&self.seen) {
            _ = fs::write(path, bytes);
        }
    }

    /// The account stands at version `seq` at `wall` (seconds since the
    /// epoch): slow down when the day was busy. Says so when the pace
    /// changes; `moved` says whether the count did, to keep.
    fn saw(&mut self, now: Instant, wall: u64, seq: u64, moved: &mut bool) -> Option<Duration> {
        self.earned(now);
        // a version number lower than before is another account's, or a
        // count gone wrong: begin again from here
        if self.seen.back().is_some_and(|&(_, last)| last > seq) {
            self.seen.clear();
        }
        if self.seen.back().is_none_or(|&(_, last)| last != seq) {
            self.seen.push_back((wall, seq));
            *moved = true;
        }
        // keep one from before the day began, to count from
        while self.seen.len() > 1 && wall.saturating_sub(self.seen[1].0) >= Self::DAY {
            _ = self.seen.pop_front();
        }
        let today = seq.saturating_sub(self.seen.front().map_or(seq, |&(_, first)| first));
        let every = Self::BUSY
            .iter()
            .find(|(most, _)| today >= *most)
            .map_or(Self::EVERY, |&(_, every)| every);
        let changed = every != self.every;
        if every > self.every {
            // the turns saved up were for a quieter day
            self.turns = self.turns.min(1.0);
        }
        self.every = every;
        changed.then_some(every)
    }

    /// How long until a push may go; `None` when one may now.
    fn wait(&mut self, now: Instant) -> Option<Duration> {
        self.earned(now);
        (self.turns < 1.0).then(|| self.every.mul_f64(1.0 - self.turns))
    }

    /// A push went.
    fn spend(&mut self, now: Instant) {
        self.earned(now);
        self.turns = (self.turns - 1.0).max(0.0);
    }
}

/// The directories being watched, each with its identity when the watch
/// began: a directory deleted and made again is a new one, which a watch on
/// the old one doesn't see. Its birth time tells them apart where the inode
/// number is reused.
struct Watches<W> {
    watcher: W,
    dirs: BTreeMap<PathBuf, (u64, u64, Option<std::time::SystemTime>)>,
    /// directories a watch failed on, said once rather than every poll
    failing: std::collections::BTreeSet<PathBuf>,
}

impl<W: Watcher> Watches<W> {
    fn new(watcher: W) -> Self {
        Self {
            watcher,
            dirs: BTreeMap::new(),
            failing: std::collections::BTreeSet::new(),
        }
    }

    /// Watch each of `wanted` that exists, again where it was made anew.
    /// Returns whether a watch began.
    fn follow(&mut self, wanted: &[(PathBuf, RecursiveMode)]) -> bool {
        use std::os::unix::fs::MetadataExt;
        let mut began = false;
        for (dir, mode) in wanted {
            let now = fs::metadata(dir)
                .ok()
                .filter(fs::Metadata::is_dir)
                .map(|m| (m.dev(), m.ino(), m.created().ok()));
            let was = self.dirs.get(dir).copied();
            if now == was {
                continue;
            }
            if was.is_some() {
                _ = self.watcher.unwatch(dir);
                _ = self.dirs.remove(dir);
            }
            let Some(id) = now else { continue };
            match self.watcher.watch(dir, *mode) {
                Ok(()) => {
                    info!("watching {}", dir.display());
                    _ = self.dirs.insert(dir.clone(), id);
                    _ = self.failing.remove(dir);
                    began = true;
                }
                Err(e) => {
                    if self.failing.insert(dir.clone()) {
                        warn!(
                            "watching {}: {e} (the ten-minute look over everything still finds its changes)",
                            dir.display()
                        );
                    }
                }
            }
        }
        began
    }
}

/// The binary this process runs, to notice a package upgrade replacing it.
struct Exe {
    path: PathBuf,
    id: (u64, u64),
}

impl Exe {
    fn running() -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let path = fs::read_link("/proc/self/exe").ok()?;
        // the running file itself, even once unlinked
        let m = fs::metadata("/proc/self/exe").ok()?;
        Some(Self {
            path,
            id: (m.dev(), m.ino()),
        })
    }

    /// Whether another file is at the binary's path now: an upgrade. Only
    /// removed is not replaced; there'd be nothing to restart into.
    fn replaced(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(&self.path).is_ok_and(|m| (m.dev(), m.ino()) != self.id)
    }
}

/// How long an idle device goes without a full sync, change marker or not.
const FULL_SYNC: Duration = Duration::from_secs(600);

/// What came of a sync.
enum Synced {
    Ok,
    /// Try again at the next check.
    Failed,
    /// The storage refuses this computer's key: only a new one helps, and
    /// saving it restarts the daemon.
    Refused,
    /// Sync must stop until a human looks.
    Stop,
}

/// One sync.
fn run_sync(
    engine: &mut Engine,
    waiting: &mut bool,
    alerts: Option<&mut alerts::Alerts>,
    moved: &mut omacloud_core::Stats,
) -> Synced {
    match engine.sync() {
        Ok(st) => {
            *waiting = false;
            *moved = st;
            if let Some(a) = alerts {
                a.synced();
            }
            if st != omacloud_core::Stats::default() {
                info!("synced: {st:?}");
            }
            return Synced::Ok;
        }
        Err(e) if e.downcast_ref::<Membership>() == Some(&Membership::NotApproved) => {
            if !*waiting {
                info!(
                    "waiting for approval: run `omacloud devices approve {}` on another device",
                    fingerprint(&engine.device_key())
                );
                *waiting = true;
            }
        }
        // a key change this computer missed: it may yet come back, but only
        // a person can give it the new key
        // this computer's clock is off (just after waking, before it's set
        // again): try again, and say so if it goes on
        Err(e) if clock_wrong(&e) => {
            warn!("the storage turns down requests signed at this computer's time, which is off: {e:#}");
            if let Some(a) = alerts {
                a.clock_wrong();
            }
        }
        Err(e) if key_refused(&e) => {
            warn!("the storage refused this computer's key, will retry: {e:#}");
            if let Some(a) = alerts {
                let kind = engine
                    .repository()
                    .map(|(spec, ..)| {
                        if spec.is_dropbox() {
                            "dropbox"
                        } else if spec.is_gdrive() {
                            "gdrive"
                        } else {
                            "bucket"
                        }
                    })
                    .unwrap_or("bucket");
                a.key_refused(kind);
            }
            return Synced::Refused;
        }
        // a rotation in progress, or a grant not written yet: wait
        Err(e) if fail::is_waiting(&e) => {
            info!("waiting: {e}");
        }
        // removed from the account, or a coordinator we can't verify: stop
        // until a human looks
        Err(e) if e.downcast_ref::<Membership>().is_some() || fail::is_unverified(&e) => {
            log::error!("refusing to sync: {e}");
            if e.downcast_ref::<Membership>() == Some(&Membership::Revoked)
                && let Some(a) = alerts
            {
                a.removed();
            }
            return Synced::Stop;
        }
        Err(e) => warn!("sync failed, will retry: {e:#}"),
    }
    Synced::Failed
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
    let cli = match output::parse::<Cli>() {
        Ok(cli) => cli,
        Err(code) => return code.into(),
    };
    let daemon = matches!(cli.cmd, Cmd::Watch { .. });
    // the daemon's stdout and stderr are its journal: text, unless asked
    let mode = if daemon { cli.out.asked_mode() } else { cli.out.mode() };
    _ = MODE.set(mode);
    // a program reading the output gets warnings, not progress; the
    // daemon's journal gets both. OpenDAL's retries are left out: one that
    // finally fails is an error. So are its services' warnings, such as the
    // missing config a new account is checked for: one that matters comes
    // back as an error
    let filter = if mode.is_machine() && !daemon {
        "warn,opendal::layers::retry=error,opendal::services=error,tracing=warn"
    } else {
        "info,rustic_core=warn,opendal::layers::retry=error,opendal::services=error,tracing=warn"
    };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(filter)).init();
    if let Some(home) = agent_skill::home() {
        agent_skill::refresh(&home, &SKILL);
    }
    if let Cmd::Watch { poll } = cli.cmd {
        // block SIGINT/SIGTERM before spawning any threads so clean stops
        // unwind through `Bar::drop` and update `bar.json`
        mount::block_signals();
        // the daemon: systemd acts on these exit codes (contrib/omacloud.service)
        let ended = Paths::new(cli.config).and_then(|paths| watch(&paths, &load(&paths)?, Duration::from_secs(poll)));
        match ended {
            Ok(Ended::Interrupted) => return std::process::ExitCode::SUCCESS,
            Ok(Ended::Upgraded) => std::process::exit(UPGRADED),
            // the account stopped (this device was removed): a human looks
            Ok(Ended::Stopped) => std::process::exit(2),
            Err(e) => {
                let e = fail::classify(&e);
                // set up on storage that's gone: restarting won't help
                let stop = e.code == "storage_gone";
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
/// elsewhere `--yes` is needed.
fn confirm(yes: bool, what: &str, question: &str) -> Result<()> {
    if yes {
        return Ok(());
    }
    if !output::interactive(mode()) {
        return Err(fail::confirmation_required(what).into());
    }
    eprint!("{question} [y/N] ");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    if matches!(line.trim(), "y" | "Y" | "yes") {
        Ok(())
    } else {
        Err(CliError::new("cancelled", Kind::Error, "cancelled").into())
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
        SkillCmd::Install => (agent_skill::install(&home, &SKILL)?, "Installed"),
        SkillCmd::Remove => (agent_skill::remove(&home, &SKILL)?, "Removed"),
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
            folder,
            bucket,
            plan: plan_name,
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
                return Err(fail::usage("--repo takes a path; a bucket is --provider and --bucket").into());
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
            let (bucket, key_secret, hosted_plan) = if bucket.provider == Some(Provider::Omacloud)
                && join_code.is_none()
            {
                if coordinator.is_some() || repo.is_some() {
                    return Err(fail::usage("storage at Omacloud takes no --coordinator or --repo").into());
                }
                let (bucket, secret, plan) = hosted(&paths, &bucket, plan_name.as_deref(), recovery_code.as_deref())?;
                (bucket, Some(secret), Some(plan))
            } else if plan_name.is_some() {
                return Err(fail::usage("--plan goes with --provider omacloud").into());
            } else {
                (bucket, None, None)
            };
            let target = init_target(coordinator, repo, &bucket, join_code.as_deref(), recovering, key_secret)?;
            let (folder, folders) = match folder {
                Some(f) => (absolute(&f)?, None),
                None => {
                    // folders this computer points at home itself don't exist
                    let home = home_dir()?;
                    let at_home = xdg_at_home(&home);
                    // chosen: those sync here, and the other usual ones are
                    // skipped here even if the account has them
                    let skip = chosen.as_ref().map_or_else(Default::default, |c| {
                        USUAL_FOLDERS
                            .iter()
                            .filter(|u| !c.iter().any(|n| n == *u))
                            .filter(|u| !at_home.iter().any(|h| h == *u))
                            .map(|u| (*u).to_string())
                            .collect()
                    });
                    let add = chosen
                        .map_or_else(
                            || DEFAULT_FOLDERS.iter().map(|s| (*s).to_string()).collect(),
                            |c| c.into_iter().collect::<std::collections::BTreeSet<_>>(),
                        )
                        .into_iter()
                        .filter(|n| !at_home.contains(n))
                        .collect();
                    (
                        home,
                        Some(FolderChoice {
                            add,
                            skip,
                            exclude: std::collections::BTreeSet::new(),
                            include_held: std::collections::BTreeSet::new(),
                        }),
                    )
                }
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
                folder,
                coordinator: target.coordinator,
                repo: target.repo,
                root: String::new(),
                limits: Limits::default(),
                settings: !no_settings,
                settings_skip: std::collections::BTreeSet::new(),
                settings_files: BTreeMap::new(),
                notifications: true,
                folders,
                coordination_bucket: target.coordination_bucket,
                bucket_key_seq: 0,
            };
            let done = init(&paths, config, recovery_code, target.account);
            // storage at Omacloud, set up here or named by a join code: this
            // computer is the account's subscriber too, and asks how full it is
            if done.is_ok() {
                if let Some(key) = &site_key {
                    _ = plan::Plan::adopt(&paths.subscription(), key);
                    _ = fs::write(paths.subscribing(), "");
                }
                if hosted_plan.is_some() || site_key.is_some() {
                    _ = fs::write(paths.hosted(), "");
                }
            }
            // a new account in storage at Omacloud: its key there is left
            // with the site, sealed for the recovery code, or that code
            // alone couldn't get back into the storage
            if let (Some(plan), Ok(_), false) = (&hosted_plan, &done, recovering)
                && let Err(e) = leave_for_recovery(&paths, plan)
            {
                eprintln!(
                    "warning: omacloud.computer didn't take what the recovery code needs to reach this \
                     storage ({e:#}); `omacloud subscription` tries again. Until then, keep this computer"
                );
            }
            // the package can't write into a home, so the agent skill comes
            // with the first setup, as this person; a test account's never
            // reaches the real home. It's best effort, as refresh is
            if done.is_ok()
                && paths.is_default()
                && let Some(home) = agent_skill::home()
            {
                _ = agent_skill::install(&home, &SKILL);
            }
            done
        }
        Cmd::Sync => {
            let config = load(&paths)?;
            let mut e = engine(&paths, &config)?;
            record_packages(&config, &mut e);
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
                other => other?,
            };
            let summary = format!("pushed {}, pulled {}, conflicts {}", st.pushed, st.pulled, st.conflicts);
            _ = follow_bucket_key(&paths, &mut e)?;
            let data = json!({
                "pushed": st.pushed,
                "pulled": st.pulled,
                "conflicts": st.conflicts,
            });
            Ok(Response::new(data, summary))
        }
        Cmd::Watch { .. } => unreachable!("handled before the other commands"),
        Cmd::Skill { .. } | Cmd::Open { .. } => unreachable!("handled before loading the config"),
        Cmd::Status => status(&paths),
        Cmd::DeviceKey => {
            let key = public_hex(&load_or_create_key(&paths.device_key())?);
            let fp = fingerprint(&key);
            Ok(Response::new(
                json!({ "public_key": key, "fingerprint": fp }),
                format!("fingerprint {fp}"),
            )
            .human(format!("{key}\nfingerprint {fp}"))
            .ids(vec![fp]))
        }
        Cmd::Devices { action } => devices(&paths, action.unwrap_or(DevicesCmd::List)),
        Cmd::Browsers { action } => browsers(&paths, action.unwrap_or(BrowsersCmd::List)),
        Cmd::Agents { action } => agents(&paths, action.unwrap_or(AgentsCmd::List)),
        Cmd::Subscribe { plan: plan_name, yes } => {
            // only a plan named moves a subscription there is
            let named = plan_name.is_some();
            let (name, size, price) = storage_plan(plan_name.as_deref())?;
            let plan = plan::Plan::make(&paths.subscription())?;
            fs::write(paths.subscribing(), "")?;
            let standing = plan.status().ok();
            let is_active = standing.as_ref().is_some_and(|s| s["active"] == json!(true));
            // subscribed already, and another plan named: move to it
            if named && is_active {
                if standing.as_ref().is_some_and(|s| s["plan"] == json!(name)) {
                    return Ok(
                        Response::new(json!({ "plan": name, "changed": false }), "already on that plan")
                            .human(format!("You're on the {size} plan already.")),
                    );
                }
                confirm(
                    yes,
                    "changing the plan",
                    &format!(
                        "Move your subscription to {size} of storage at {price} a month? Stripe charges or credits \
                         the difference for the rest of this month."
                    ),
                )?;
                let said = plan.change(name)?;
                return Ok(Response::new(said, format!("on the {size} plan")).human(format!(
                    "Your subscription is now {size} of storage at {price} a month."
                )));
            }
            if is_active {
                return Ok(Response::new(json!({ "active": true }), "already subscribed")
                    .human("You're subscribed already. `omacloud subscription` shows where it stands."));
            }
            let url = plan.subscribe_url_for(name);
            Ok(
                Response::new(json!({ "url": url, "plan": name }), "open the address to subscribe").human(format!(
                    "Storage at Omacloud: {size} for {price} a month, paid through Stripe, and Omacloud runs your \
                     connector for agents too. It renews each month until you end it (`omacloud subscription \
                     manage`). When it ends, what is stored there is deleted: `omacloud export --to` copies it to \
                     storage of your own first.\n\n     {url}\n\nThen `omacloud init --provider omacloud` sets a \
                     computer up on it. `--plan 500gb` is 500 GB for $9.99."
                )),
            )
        }
        Cmd::Subscription { action } => {
            // nobody who never ran `subscribe` has one, and the site isn't asked
            let plan = plan::Plan::read(&paths.subscription()).filter(|_| paths.subscribing().exists());
            let Some(plan) = plan else {
                return Ok(
                    Response::new(json!({ "active": false, "status": "none" }), "not subscribed").human(
                        "No subscription. Your own storage needs none, and a passkey on your other devices is free. \
                     `omacloud subscribe` starts storage at Omacloud, which runs your connector for agents too.",
                    ),
                );
            };
            match action {
                Some(SubscriptionCmd::Manage) => {
                    let url = plan.portal()?;
                    // said before the page that ends it: what ends with it
                    let stored = paths.hosted().exists() || plan.storage_paid() > 0;
                    let warning = if stored {
                        "Your files are kept in storage at Omacloud. If you end the subscription, that storage is \
                         deleted when the month you paid for is over, and the files in it can't be brought back. \
                         The files on your computers stay. To keep the versions and deleted files too, copy \
                         everything to storage of your own first: `omacloud export --to`.\n\n"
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
                    // what the recovery code needs, if the site didn't take
                    // it when the account was made
                    if paths.hosted().exists() && !paths.recovery_left().exists() {
                        match leave_for_recovery(&paths, &plan) {
                            Ok(()) => eprintln!(
                                "omacloud.computer now has what your recovery code needs to reach your storage."
                            ),
                            Err(e) => eprintln!(
                                "warning: omacloud.computer still hasn't what your recovery code needs to reach your \
                                 storage ({e:#})"
                            ),
                        }
                    }
                    let said = plan.status()?;
                    let connectors: Vec<String> = said["connectors"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|c| format!("{}  {}/mcp", text_of(&c["name"]), text_of(&c["url"])))
                        .collect();
                    let mut human = if said["active"] == json!(true) {
                        "Subscribed.".to_string()
                    } else if said["status"] == json!("none") {
                        format!("Not paid for yet. Open {} to subscribe.", plan.subscribe_url())
                    } else {
                        format!(
                            "The subscription has ended ({}). `omacloud subscribe` starts it again.",
                            text_of(&said["status"])
                        )
                    };
                    for c in &connectors {
                        human.push_str(&format!("\n{c}"));
                    }
                    let passkeys = usize::try_from(said["passkeys"].as_u64().unwrap_or(0)).unwrap_or(0);
                    if passkeys > 0 {
                        human.push_str(&format!(
                            "\n{} open{} your files in a browser",
                            counted(passkeys, "passkey"),
                            if passkeys == 1 { "s" } else { "" }
                        ));
                    }
                    let summary = if said["active"] == json!(true) {
                        "subscribed"
                    } else {
                        "not subscribed"
                    };
                    Ok(Response::new(said, summary).human(human))
                }
            }
        }
        Cmd::Versions { path } => {
            let config = load(&paths)?;
            let mut e = engine(&paths, &config)?;
            let rel = relative(&config, &mut e, &path)?;
            let versions = e.versions(&rel)?;
            if versions.is_empty() {
                return Err(fail::not_found(format!("no versions of {}", rel.display()))
                    .hint("give a path inside the synced folder, as it was synced")
                    .into());
            }
            let mut out = String::new();
            let mut data = Vec::new();
            for v in &versions {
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
            let ids = versions.iter().map(|v| v.seq.to_string()).collect();
            Ok(Response::new(
                data,
                format!("{} of {}", counted(versions.len(), "version"), rel.display()),
            )
            .human(out.trim_end())
            .ids(ids))
        }
        Cmd::Deleted { days } => {
            let config = load(&paths)?;
            let now = omacloud_core::jiff::Timestamp::now();
            let secs = i64::from(days).saturating_mul(86_400);
            let since = omacloud_core::jiff::Timestamp::from_second(now.as_second().saturating_sub(secs).max(0))?;
            let mut e = engine(&paths, &config)?;
            e.load_folders()?;
            let mut gone = e.deleted(since)?;
            // only what syncs here: a folder skipped here has none to put back
            gone.retain(|d| e.syncs(&d.path));
            let mut out = String::new();
            let mut data = Vec::new();
            for d in &gone {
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
            if let Some(d) = gone.first() {
                let path = e.on_disk(&d.path);
                say!(
                    out,
                    "\nput one back: omacloud restore {p} --at {} --to {p}",
                    d.last,
                    p = path.display()
                );
            }
            let ids = gone.iter().map(|d| d.path.display().to_string()).collect();
            Ok(Response::new(
                data,
                format!("{} deleted in the last {days} days", counted(gone.len(), "file")),
            )
            .human(if gone.is_empty() {
                format!("nothing deleted in the last {days} days")
            } else {
                out.trim_end().to_string()
            })
            .ids(ids))
        }
        Cmd::Mount { dir } => {
            // before any thread starts, so Ctrl-C reaches the unmount
            mount::block_signals();
            let config = load(&paths)?;
            let dir = absolute(&dir)?;
            let mut e = engine(&paths, &config)?;
            e.load_folders()?;
            let inside = if config.folders.is_some() {
                e.synced_folders().iter().any(|f| dir.starts_with(f))
            } else {
                dir.starts_with(&config.folder)
            };
            if inside {
                return Err(fail::usage(format!("{} is inside a synced folder", dir.display()))
                    .hint("mount outside the folders that sync, such as /tmp/all")
                    .into());
            }
            fs::create_dir_all(&dir)?;
            if fs::read_dir(&dir)?.next().is_some() {
                return Err(fail::usage(format!("{} isn't empty", dir.display()))
                    .hint("give an empty folder, or a new one")
                    .into());
            }
            let browse = e.browse()?;
            let mut seq = browse.seq;
            eprintln!(
                "{} shows every file as of version {seq}, read-only; each is fetched when opened.\n\
                 Ctrl-C (or `fusermount3 -u {}`) unmounts it.",
                dir.display(),
                dir.display()
            );
            // the marker is one small read; the history is read again only
            // when it changed
            let mut marker = e.remote_marker().ok().flatten();
            mount::run(
                mount::View::new(browse),
                &dir,
                std::time::Duration::from_secs(60),
                &mut || {
                    let now = e.remote_marker().ok().flatten();
                    if now.is_some() && now == marker {
                        return None;
                    }
                    match e.browse() {
                        Ok(b) => {
                            marker = now;
                            (b.seq != seq).then(|| {
                                seq = b.seq;
                                b
                            })
                        }
                        Err(err) => {
                            warn!("couldn't refresh the view: {err:#}");
                            None
                        }
                    }
                },
            )?;
            Ok(Response::new(
                json!({ "dir": dir }),
                format!("unmounted {}", dir.display()),
            ))
        }
        Cmd::Restore { path, at, to, yes } => {
            let config = load(&paths)?;
            let mut e = engine(&paths, &config)?;
            let rel = relative(&config, &mut e, &path)?;
            let dest = to.unwrap_or_else(|| {
                let name = rel.file_name().map_or_else(Default::default, |n| n.to_string_lossy());
                PathBuf::from(format!("{name}.v{at}"))
            });
            if dest.exists() && !yes {
                if !output::interactive(mode()) {
                    return Err(
                        CliError::new("exists", Kind::Usage, format!("{} already exists", dest.display()))
                            .hint("pass --yes to replace it, or --to another path")
                            .into(),
                    );
                }
                confirm(false, "replacing it", &format!("replace {}?", dest.display()))?;
            }
            e.restore_version(&rel, at, &dest)
                .map_err(|e| missing_version(e, &rel, at))?;
            Ok(Response::new(
                json!({ "path": rel, "at": at, "written": dest }),
                format!("wrote {}", dest.display()),
            ))
        }
        Cmd::Settings { action } => settings(&paths, action.unwrap_or(SettingsCmd::Status)),
        Cmd::Secrets { action } => secrets(&paths, action.unwrap_or(SecretsCmd::List)),
        Cmd::JoinCode => {
            if !output::to_terminal(mode()) {
                return Err(fail::terminal_required("a join code (it holds the key to your storage)").into());
            }
            let config = load(&paths)?;
            if config.coordinator != BUCKET {
                return Err(
                    fail::unsupported("this account keeps in step through a shared directory, not a bucket")
                        .hint("other computers join with `omacloud init --repo <path> --coordinator <directory>`")
                        .into(),
                );
            }
            let code = JoinCode {
                repo: config.repo.clone(),
                coordination_bucket: config.coordination_bucket.clone(),
                account: Some(config.root.clone()),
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
        Cmd::Invite { bucket } => {
            let mut repo = bucket.repo()?;
            if repo.is_dropbox() {
                return Err(fail::usage("Dropbox needs no invite")
                    .hint("each person runs `omacloud init --provider dropbox` and signs in to their own Dropbox")
                    .into());
            }
            if repo.is_gdrive() {
                return Err(fail::usage("Google Drive needs no invite")
                    .hint("each person runs `omacloud init --provider gdrive` and signs in to their own Google account")
                    .into());
            }
            if !output::to_terminal(mode()) {
                return Err(fail::terminal_required("an invite (it holds the bucket's key)").into());
            }
            _ = repo.options.insert("secret_access_key".into(), read_key_secret()?);
            let coord = BucketCoordinator::beside(&repo, bucket.coordination_bucket.as_deref())?;
            check_bucket(&coord)?;
            if anchor_of(&coord)?.is_some() {
                return Err(CliError::new(
                    "exists",
                    Kind::Usage,
                    "this bucket already holds an account",
                )
                .hint("each person gets a bucket and key of their own; another computer of theirs uses `omacloud join-code`")
                .into());
            }
            let code = JoinCode {
                repo,
                coordination_bucket: bucket.coordination_bucket.clone(),
                account: None,
                site_key: None,
            }
            .encode()?;
            eprintln!(
                "Pass it privately: it holds this bucket's key. They run `omacloud init` with it in\n\
                 OMACLOUD_JOIN_CODE (or paste it under Or Use a Code in the app) and get a recovery code only they hold:\n\
                 you can't read their files, nor they yours."
            );
            Ok(Response::new(Value::Null, "invite").human(code))
        }
        Cmd::Folders { action } => folders(&paths, action.unwrap_or(FoldersCmd::List)),
        Cmd::Bucket { action } => bucket(&paths, action.unwrap_or(BucketCmd::Status)),
        Cmd::Recovery { action } => recovery(&paths, action),
        Cmd::Packages { action } => packages(&paths, action.unwrap_or(PackagesCmd::List)),
        Cmd::Choose { what, choice } => choose(&paths, what, choice),
        Cmd::RestoreMachine { from, replacing, yes } => {
            let mut config = load(&paths)?;
            if replacing && from == config.device {
                return Err(fail::usage("a computer can't take its own place")
                    .hint("name the computer this one replaces with --from")
                    .into());
            }
            if !config.settings {
                config.settings = true;
                save(&paths, &config)?;
            }
            let mut e = engine(&paths, &config)?;
            let settings_st = e.settings_status();
            let mut out = settings_text(&settings_st);
            record_packages(&config, &mut e);
            _ = record_choices(&paths, &config, &mut e, Some(&settings_st.own));
            let st = e.sync()?;
            say!(out, "files and settings: pulled {}", st.pulled);
            // only a computer taking another's place gets what it backed up only
            let mut taken = Vec::new();
            if replacing {
                // files it backed up only that sync here become backed up
                // only first, so none goes out as the synced version
                let keep = e.files_to_back_up_for(&from)?;
                if !keep.is_empty() {
                    config
                        .settings_files
                        .extend(keep.into_iter().map(|p| (p, Choice::Backup)));
                    save(&paths, &config)?;
                    e = engine(&paths, &config)?;
                }
                taken = e.take_machine_files(&from)?;
                if !taken.is_empty() {
                    _ = e.sync()?;
                }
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
            let packages = packages(
                &paths,
                PackagesCmd::Restore {
                    from: from.clone(),
                    yes,
                },
            )?;
            say!(out, "{}", packages.text());
            // secrets only ever on request, with the recovery code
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
                say!(out, "keeping in sync from now on (systemd user unit omacloud)");
            } else {
                say!(
                    out,
                    "to keep in sync, run `omacloud watch` (or install the package for its unit)"
                );
            }
            let data = json!({
                "from": from,
                "pulled": st.pulled,
                "replacing": replacing,
                "backed_up_only": taken,
                "packages": packages.data(),
                "secrets_bundle": has_secrets,
                "daemon_started": started,
            });
            let response = Response::new(data, format!("set up from {from}")).human(out.trim_end());
            // everything but the daemon is done: the result, and that as a
            // failure (exit 1, `unavailable` on stderr)
            Ok(if started {
                response
            } else {
                response.fell_short(
                    CliError::new(
                        "unavailable",
                        Kind::Unavailable,
                        "the systemd user unit omacloud did not start",
                    )
                    .hint("run `omacloud watch` to keep in sync, or install the package for its unit"),
                )
            })
        }
        Cmd::Rotate { yes } => {
            let config = load(&paths)?;
            confirm(
                yes,
                "rotating the repository key",
                "move to a new repository key? This uploads everything again and deletes the old repository",
            )?;
            let mut e = engine(&paths, &config)?;
            let with_site = left_with_site(&paths, &mut e, &config);
            let r = e.rotate()?;
            forget_browsers(&paths, &config, with_site);
            let summary = format!(
                "moved to repository epoch {} ({} snapshots copied)",
                r.epoch, r.snapshots
            );
            let data = json!({ "epoch": r.epoch, "snapshots": r.snapshots, "left": r.left });
            Ok(Response::new(data, summary.clone()).human(format!("{summary}\n{}", leftover_text(&r))))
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
        Cmd::WebCode => {
            if !output::to_terminal(mode()) {
                return Err(fail::terminal_required("a web code (it opens your files)").into());
            }
            let code = WebCode::of(&paths)?.1.encode()?;
            eprintln!(
                "Paste it at {} to open your files in a browser. Keep it\n\
                 private: it holds the key to your storage and the password to your files, so whoever has\n\
                 it can read them. It stops working when the bucket's key is changed.",
                web_page()
            );
            Ok(Response::new(Value::Null, "web code").human(code))
        }
        Cmd::WebLink { close: true, .. } => {
            let config = load(&paths)?;
            if !config.repo.supports_browser() {
                return Err(not_in_a_browser(&config.repo).into());
            }
            Links::beside(&config.repo)?.clear()?;
            Ok(Response::new(Value::Null, "web link closed"))
        }
        Cmd::WebLink { keep, .. } => {
            if !output::to_terminal(mode()) {
                return Err(fail::terminal_required("a web link (it opens your files)").into());
            }
            if !keep {
                // block SIGINT/SIGTERM before any background threads start so Ctrl-C closes the link cleanly
                mount::block_signals();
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
                eprintln!("{warning} `omacloud web-link --close` closes it sooner.");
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
            .hint(format!("list them with `omacloud versions {}`", rel.display()))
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

fn devices(paths: &Paths, action: DevicesCmd) -> Out {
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
                .hint("run `omacloud devices list`")
                .into()),
            _ => Err(
                CliError::new("ambiguous", Kind::Usage, format!("{fp} matches several devices"))
                    .hint("give more of the fingerprint")
                    .into(),
            ),
        }
    };
    match action {
        DevicesCmd::List => {
            let requests = e.requests()?;
            let mut out = String::new();
            say!(out, "account root {}", fingerprint(&chain.root));
            say!(out, "\ndevices:");
            for (k, name) in &members.valid {
                let this = if *k == me { "  (this device)" } else { "" };
                say!(out, "  {}  {name}{this}", fingerprint(k));
            }
            if !members.revoked.is_empty() {
                say!(out, "\nremoved:");
                for (k, name) in &members.revoked {
                    say!(out, "  {}  {name}", fingerprint(k));
                }
            }
            if !requests.is_empty() {
                say!(out, "\nasking to join (compare with the fingerprint the device shows):");
                for r in &requests {
                    say!(out, "  {}  {}", fingerprint(&r.device), r.name);
                }
            }
            let data = json!({
                "account_fingerprint": fingerprint(&chain.root),
                "devices": device_list(&members.valid, &me),
                "removed": device_list(&members.revoked, &me),
                "requests": request_list(&requests),
            });
            let ids: Vec<String> = members.valid.keys().map(|k| fingerprint(k)).collect();
            let summary = format!(
                "{}, {} asking to join",
                counted(members.valid.len(), "device"),
                requests.len()
            );
            Ok(Response::new(data, summary).human(out.trim_end()).ids(ids))
        }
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
                    .hint("remove this device from another one")
                    .into());
            }
            confirm(
                yes,
                "removing a device",
                &format!("remove {name} ({}) from the account?", fingerprint(&key)),
            )?;
            e.revoke(&key)?;
            let mut out = String::new();
            say!(out, "removed {name} ({}). It can't push anymore.", fingerprint(&key));
            let mut rotated = Value::Null;
            if rotate || lost {
                let with_site = left_with_site(paths, &mut e, &config);
                let r = e.rotate()?;
                forget_browsers(paths, &config, with_site);
                say!(
                    out,
                    "moved to repository epoch {} ({} snapshots copied); {name} can't read it",
                    r.epoch,
                    r.snapshots
                );
                say!(out, "{}", leftover_text(&r));
                rotated = json!({ "epoch": r.epoch, "snapshots": r.snapshots, "left": r.left });
            } else {
                say!(
                    out,
                    "It still holds the repository key it had, and the key to your storage. If the device is \
                     lost or not trusted, run `omacloud rotate` and `omacloud bucket set-key`."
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
                     `omacloud restore-machine --from {name} --replacing` still brings them"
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

/// The connector's modules, compiled in: its own (`connector/`) and the ones
/// it shares with the browser page (`web/`). The one that runs comes first.
const CONNECTOR: [(&str, &str); 8] = [
    ("worker.js", include_str!("../../../connector/worker.js")),
    ("files.js", include_str!("../../../connector/files.js")),
    ("mcp.js", include_str!("../../../connector/mcp.js")),
    ("oauth.js", include_str!("../../../connector/oauth.js")),
    ("gdrive.js", include_str!("../../../connector/gdrive.js")),
    ("reader.js", include_str!("../../../web/reader.js")),
    ("s3.js", include_str!("../../../web/s3.js")),
    ("dropbox.js", include_str!("../../../web/dropbox.js")),
];

/// The reader the connector decrypts with, built to WebAssembly.
const CONNECTOR_READER: &str = "omacloud_web.wasm";

/// The connector as Cloudflare takes it: each module's name and bytes, the
/// one that runs first. The modules are this program's own. The reader isn't
/// built with it (a package's builder has no WebAssembly target everywhere),
/// so it's the one the browser page runs, fetched from where that page is
/// served, and looked at before it's used. `OMACLOUD_CONNECTOR` names a
/// folder holding a build of all of it instead (`scripts/build-connector.sh`).
fn connector_modules() -> Result<Vec<(String, Vec<u8>)>> {
    if let Some(dir) = std::env::var_os("OMACLOUD_CONNECTOR").map(PathBuf::from) {
        let missing = || fail::unsupported(format!("the connector's files aren't at {}", dir.display()));
        let mut modules = Vec::new();
        for entry in fs::read_dir(&dir).map_err(|_| missing())?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".js") || name.ends_with(".wasm") {
                modules.push((name, fs::read(entry.path())?));
            }
        }
        modules.sort_by_key(|(name, _)| (name != "worker.js", name.clone()));
        if modules.first().is_none_or(|(name, _)| name != "worker.js") {
            return Err(missing().into());
        }
        return Ok(modules);
    }
    let mut modules: Vec<(String, Vec<u8>)> = CONNECTOR
        .iter()
        // side by side there, where connector/ names them in web/
        .map(|(name, text)| {
            (
                (*name).to_string(),
                text.replace("from \"../web/", "from \"./").into_bytes(),
            )
        })
        .collect();
    let address = format!("{}/{CONNECTOR_READER}", web_page().trim_end_matches('/'));
    let reader = reqwest::blocking::Client::builder()
        .user_agent(concat!("omacloud/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(60))
        .build()?
        .get(&address)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .and_then(|r| r.bytes())
        .map_err(|e| fail::unavailable(format!("the connector's reader didn't come from {address}: {e}")))?;
    // a WebAssembly module, and one that opens with the repository's key,
    // which the connector needs and an older one doesn't do
    let has = |name: &[u8]| reader.windows(name.len()).any(|w| w == name);
    if !reader.starts_with(b"\0asm") || !has(b"open_key") {
        return Err(fail::unavailable(format!(
            "what {address} serves isn't the reader this version's connector needs"
        ))
        .hint("the site may not have this version yet: try again later")
        .into());
    }
    modules.push((CONNECTOR_READER.to_string(), reader.to_vec()));
    Ok(modules)
}

/// A folder as an agent's connector names it: its path in the synced folder,
/// with nothing hidden in it.
fn granted_folder(config: &Config, given: &str) -> Result<String> {
    let expanded = given.strip_prefix("~/").map_or_else(
        || PathBuf::from(given),
        |rest| home_dir().map_or_else(|_| PathBuf::from(given), |h| h.join(rest)),
    );
    let rel = if expanded.is_absolute() {
        expanded
            .strip_prefix(&config.folder)
            .map(Path::to_path_buf)
            .map_err(|_| fail::usage(format!("{given} isn't in the folder that syncs")))?
    } else {
        expanded
    };
    let plain = rel.components().count() > 0
        && rel
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(name) if !name.to_string_lossy().starts_with('.')));
    if !plain {
        return Err(fail::usage(format!("{given} isn't a folder an agent can be given"))
            .hint("name one inside what syncs, like `Documents/Notes`")
            .into());
    }
    if !config.folder.join(&rel).is_dir() {
        return Err(fail::not_found(format!("{} isn't a folder here", config.folder.join(&rel).display())).into());
    }
    Ok(rel.to_string_lossy().into_owned())
}

fn text_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// What `agents` remembers of the connectors it set up.
fn agents_known(paths: &Paths) -> Vec<Value> {
    fs::read_to_string(paths.agents())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn agents(paths: &Paths, action: AgentsCmd) -> Out {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    match action {
        AgentsCmd::List => {
            let known = agents_known(paths);
            let mut out = String::new();
            for c in &known {
                let folders: Vec<&str> = c["folders"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                say!(
                    out,
                    "{}  {}/mcp  {} {}",
                    text_of(&c["name"]),
                    text_of(&c["url"]),
                    if c["write"] == json!(true) {
                        "reads and writes"
                    } else {
                        "reads"
                    },
                    folders.join(", ")
                );
            }
            if known.is_empty() {
                say!(out, "no connector for agents is set up from this computer");
            }
            let n = known.len();
            Ok(Response::new(
                json!({ "agents": known }),
                format!("{n} connector{}", if n == 1 { "" } else { "s" }),
            )
            .human(out.trim_end()))
        }
        AgentsCmd::Connect {
            folders,
            read_only,
            name,
            account,
            days,
            own_cloudflare,
        } => {
            // its passphrase is shown once, to a person
            if !output::to_terminal(mode()) {
                return Err(fail::terminal_required("the connector's passphrase").into());
            }
            if name.is_empty()
                || name.len() > 40
                || !name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            {
                return Err(fail::usage("a connector's name is lowercase letters, digits and dashes").into());
            }
            let config = load(paths)?;
            let mut e = engine(paths, &config)?;
            e.sync()?; // pick up any key rotation first
            let (spec, secret, _) = e.repository()?;
            let storage = connector_storage(&spec)?;
            // none named: every folder that syncs here (Desktop, Documents,
            // ...), or what's in the one folder that syncs whole; nothing
            // else of home, and no settings
            let named = if folders.is_empty() {
                let all: Vec<String> = if config.folders.is_some() {
                    e.folder_list().into_iter().map(|(name, _)| name).collect()
                } else {
                    let mut inside: Vec<String> = fs::read_dir(&config.folder)?
                        .filter_map(Result::ok)
                        .filter(|d| d.file_type().is_ok_and(|t| t.is_dir()))
                        .map(|d| d.file_name().to_string_lossy().into_owned())
                        .filter(|n| !n.starts_with('.'))
                        .collect();
                    inside.sort();
                    inside
                };
                let here: Vec<String> = all.into_iter().filter(|n| config.folder.join(n).is_dir()).collect();
                if here.is_empty() {
                    return Err(fail::usage("no folder syncs here to give an agent")
                        .hint("name one: `omacloud agents connect Documents`")
                        .into());
                }
                here
            } else {
                folders
            };
            let folders = named
                .iter()
                .map(|f| granted_folder(&config, f))
                .collect::<Result<Vec<_>>>()?;
            let until = (std::time::SystemTime::now() + Duration::from_secs(days.clamp(1, 366) * 86400))
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let upload = if read_only {
                Value::Null
            } else {
                let (seed, public) = omacloud_core::inbox::session_key();
                let agent = omacloud_core::inbox::Agent {
                    name: name.clone(),
                    folders: folders.clone(),
                };
                json!({
                    "inbox": omacloud_core::Inbox::beside(&config.repo)?.prefix(),
                    "seed": URL_SAFE_NO_PAD.encode(seed),
                    "endorsement": e.endorse_agent_key(&public, until, agent),
                })
            };
            // typed once on the connector's own page; it keeps only its hash
            let passphrase: String = omacloud_core::devices::random_secret().chars().take(20).collect();
            let shown = passphrase
                .as_bytes()
                .chunks(4)
                .map(|c| String::from_utf8_lossy(c).into_owned())
                .collect::<Vec<_>>()
                .join("-");
            // the keys rest sealed under the passphrase: the settings alone,
            // wherever they're kept, open nothing (connector/oauth.js)
            let opener = Sha256::digest(format!("omacloud connector key 1{passphrase}").as_bytes());
            let sealed = omacloud_web::link::seal(
                &opener,
                rand::random(),
                &serde_json::to_vec(&json!({ "storage": storage, "key": secret.key, "upload": upload }))?,
            )
            .map_err(anyhow::Error::msg)?;
            let settings = json!({
                "v": 2,
                "version": env!("CARGO_PKG_VERSION"),
                "name": name,
                "sealed": URL_SAFE_NO_PAD.encode(sealed),
                "folders": folders,
                "write": !read_only,
                "secret": hex::encode(rand::random::<[u8; 32]>()),
                "passphrase_hash": hex::encode(Sha256::digest(passphrase.as_bytes())),
            })
            .to_string();
            let script = format!("omacloud-{name}");
            // with a subscription Omacloud runs it, and the settings it's sent
            // hold no key it can open. Only someone who ran `subscribe` here
            // has the site asked; if it can't say, that's said and passed over.
            let subscribed = match plan::Plan::read(&paths.subscription()) {
                Some(plan)
                    if !own_cloudflare
                        && paths.subscribing().exists()
                        && std::env::var_os("OMACLOUD_CONNECTOR_OUT").is_none() =>
                {
                    match plan.status() {
                        Ok(said) => (said["active"] == json!(true)).then_some(plan),
                        Err(e) => {
                            eprintln!(
                                "omacloud.computer couldn't say whether you subscribe ({e}), so this uses your own \
                                 Cloudflare account. With a subscription, stop here and try again later."
                            );
                            None
                        }
                    }
                }
                _ => None,
            };
            let hosted = subscribed.is_some();
            let (url, account) = if let Some(out) = std::env::var_os("OMACLOUD_CONNECTOR_OUT") {
                // for trying the connector without Cloudflare: its settings, to a private file
                write_private(Path::new(&out), settings.as_bytes())?;
                ("http://127.0.0.1".to_string(), String::new())
            } else if let Some(plan) = &subscribed {
                (plan.connect(&name, &settings)?, String::new())
            } else {
                // the reader is fetched last: nothing is asked of anyone until
                // all that could be refused here has been
                let modules = connector_modules()?;
                let api = cloudflare::Api::with_leave()?;
                // an account in R2 is in the Cloudflare account its address names
                let in_r2 = spec
                    .options
                    .get("endpoint")
                    .and_then(|e| e.strip_prefix("https://"))
                    .and_then(|host| host.strip_suffix(".r2.cloudflarestorage.com"))
                    .map(|account| account.trim_end_matches(".eu").to_string());
                let account = api.account(account.or(in_r2).as_deref())?;
                (api.deploy(&account, &script, &modules, &settings)?, account)
            };
            let mut known = agents_known(paths);
            known.retain(|c| c["name"] != json!(name));
            known.push(json!({ "name": name, "url": url, "account": account, "hosted": hosted, "folders": folders, "write": !read_only, "until": until }));
            fs::write(paths.agents(), Value::Array(known).to_string())?;
            let human = format!(
                "The connector is {}. It {} {}.\n\n1. In your agent, add a connector with this \
                 address (in claude.ai: Settings, Connectors, Add custom connector):\n\n     {url}/mcp\n\n2. When it \
                 asks, allow it with this passphrase, shown only now:\n\n     {shown}\n\n{} `omacloud agents disconnect{}` takes it out.",
                if hosted {
                    "running at Omacloud"
                } else {
                    "in your Cloudflare account"
                },
                if read_only { "reads" } else { "reads and writes" },
                folders.join(", "),
                if hosted {
                    "Its keys are sealed under that passphrase, which Omacloud never sees."
                } else {
                    "It needs Cloudflare's Workers Paid plan to open your files."
                },
                if name == "agents" {
                    String::new()
                } else {
                    format!(" {name}")
                },
            );
            Ok(Response::new(Value::Null, "connector set up").human(human))
        }
        AgentsCmd::Disconnect { name } => {
            let mut known = agents_known(paths);
            let Some(found) = known.iter().find(|c| c["name"] == json!(name)).cloned() else {
                return Err(
                    fail::not_found(format!("no connector called {name} was set up from this computer"))
                        .hint("`omacloud agents` lists them")
                        .into(),
                );
            };
            let account = text_of(&found["account"]);
            if found["hosted"] == json!(true) {
                let Some(plan) = plan::Plan::read(&paths.subscription()) else {
                    return Err(fail::setup(
                        "not_subscribed",
                        "Omacloud runs this connector, and the subscription's key isn't on this computer",
                    )
                    .hint("run this on the computer that subscribed; ending the subscription takes it down too")
                    .into());
                };
                plan.disconnect(&name)?;
            } else if !account.is_empty() {
                let api = cloudflare::Api::with_leave()?;
                api.remove(&account, &format!("omacloud-{name}"))?;
            }
            known.retain(|c| c["name"] != json!(name));
            fs::write(paths.agents(), Value::Array(known).to_string())?;
            Ok(Response::new(json!({ "removed": name }), format!("removed the connector {name}")).human(format!(
                "The connector {name} is gone: no agent reaches anything through it. It held the keys to your storage \
                 and files sealed under its passphrase; if that passphrase may have leaked, change them: `omacloud \
                 rotate` and `omacloud bucket set-key`."
            )))
        }
    }
}

/// After the account moved to a new repository key: no browser that stayed
/// signed in opens anything, so their notes go. Best effort, as the key has
/// changed either way; an account in a folder has none.
/// Whether a browser that stays signed in left its passkey's note with
/// omacloud.computer (Use on My Other Devices): its note here says so. Asked
/// before the keys change, while the notes still open.
fn left_with_site(paths: &Paths, e: &mut Engine, config: &Config) -> bool {
    browsers_now(paths, e, config).is_ok_and(|(_, found)| found.iter().any(|(_, note)| note.anywhere))
}

/// After the keys changed: every browser's are old. `with_site` (asked
/// before, `left_with_site`) says the site holds a passkey's note to drop
/// too; nobody else's computer speaks to the site here.
fn forget_browsers(paths: &Paths, config: &Config, with_site: bool) {
    if let Ok(notes) = omacloud_core::Browsers::beside(&config.repo) {
        match notes.clear() {
            Ok(()) => _ = fs::write(paths.browsers(), "[]"),
            Err(e) => warn!("clearing the list of browsers that stayed signed in: {e:#}"),
        }
    }
    // what a passkey sealed at omacloud.computer opens nothing now either
    if with_site
        && let Some(plan) = plan::Plan::read(&paths.subscription())
        && let Err(e) = plan.forget_passkeys()
    {
        warn!("forgetting the passkeys kept at omacloud.computer: {e:#}");
    }
}

/// What a browser that stays signed in said of itself (`web/app.js`, `record`).
#[derive(Deserialize)]
struct BrowserNote {
    v: u8,
    name: String,
    #[serde(default)]
    lock: String,
    #[serde(default)]
    at: u64,
    #[serde(default)]
    gone: bool,
    /// Its passkey's note was left with omacloud.computer too.
    #[serde(default)]
    anywhere: bool,
}

/// The browsers that stay signed in, as (id, note). A note that says its
/// browser stopped is removed on the way; one this repository's key doesn't
/// open (older than a key change that didn't clear it) is left out.
fn browsers_now(
    paths: &Paths,
    e: &mut Engine,
    config: &Config,
) -> Result<(omacloud_core::Browsers, Vec<(String, BrowserNote)>)> {
    let notes = omacloud_core::Browsers::beside(&config.repo).map_err(|_| {
        fail::unsupported("a browser stays signed in to an account in a bucket or a Dropbox")
            .hint("this account's files are in neither")
    })?;
    let sealed = notes.notes()?;
    let mut found = Vec::new();
    if sealed.is_empty() {
        _ = fs::write(paths.browsers(), "[]");
        return Ok((notes, found));
    }
    let (_, secret, _) = e.repository()?;
    let master = serde_json::to_vec(&secret.key)?;
    let reader = omacloud_web::Reader::with_key(&master)
        .map_err(anyhow::Error::msg)
        .context("the repository's key didn't open")?;
    for (id, sealed) in sealed {
        let Some(note) = reader
            .unseal(&sealed)
            .ok()
            .and_then(|plain| serde_json::from_slice::<BrowserNote>(&plain).ok())
            .filter(|note| note.v == 1)
        else {
            continue;
        };
        if note.gone {
            notes.remove(&id)?;
        } else {
            found.push((id, note));
        }
    }
    found.sort_by(|a, b| (a.1.at, &a.0).cmp(&(b.1.at, &b.0)));
    _ = fs::write(paths.browsers(), browser_list(&found).to_string());
    Ok((notes, found))
}

fn browser_list(found: &[(String, BrowserNote)]) -> Value {
    found
        .iter()
        .map(|(id, n)| json!({ "id": id, "name": n.name, "lock": n.lock, "since": n.at }))
        .collect()
}

fn browsers(paths: &Paths, action: BrowsersCmd) -> Out {
    let config = load(paths)?;
    let mut e = engine(paths, &config)?;
    e.sync()?; // pick up any key rotation first
    let (_, found) = browsers_now(paths, &mut e, &config)?;
    match action {
        BrowsersCmd::List => {
            let mut out = String::new();
            for (id, note) in &found {
                let lock = if note.lock == "passkey" {
                    "behind a passkey"
                } else {
                    "behind the device's lock"
                };
                say!(
                    out,
                    "{}  {}  ({lock})",
                    prefix_chars(id, 8),
                    output::terminal_safe(&note.name)
                );
            }
            if found.is_empty() {
                say!(out, "no browser stays signed in");
            }
            let ids = found.iter().map(|(id, _)| id.clone()).collect();
            Ok(Response::new(
                json!({ "browsers": browser_list(&found) }),
                format!(
                    "{} browser{} signed in",
                    found.len(),
                    if found.len() == 1 { " stays" } else { "s stay" }
                ),
            )
            .human(out.trim_end())
            .ids(ids))
        }
        BrowsersCmd::Remove { id, yes } => {
            let mut matching = found.iter().filter(|(full, _)| full.starts_with(&id));
            let (full, note) = match (matching.next(), matching.next()) {
                (Some(one), None) => one,
                (None, _) => {
                    return Err(fail::not_found(format!("no browser's id starts with {id}"))
                        .hint("`omacloud browsers` lists them")
                        .into());
                }
                (Some(_), Some(_)) => {
                    return Err(
                        CliError::new("ambiguous", Kind::Usage, format!("{id} matches several browsers"))
                            .hint("give more of the id from `omacloud browsers`")
                            .into(),
                    );
                }
            };
            let name = output::terminal_safe(&note.name);
            confirm(
                yes,
                "removing a browser",
                &format!(
                    "remove {name}? This moves to a new encryption key, which uploads everything again, and \
                     every browser that stays signed in has to be paired again"
                ),
            )?;
            let full = full.clone();
            let r = e.rotate()?;
            // every browser's keys are old now, this one's among them
            forget_browsers(paths, &config, found.iter().any(|(_, n)| n.anywhere));
            let mut out = String::new();
            say!(
                out,
                "moved to repository epoch {} ({} snapshots copied); {name} can't read it",
                r.epoch,
                r.snapshots
            );
            say!(out, "{}", leftover_text(&r));
            if config.repo.is_dropbox() {
                drop(e);
                bucket(
                    paths,
                    BucketCmd::SetKey {
                        access_key_id: None,
                        here_only: false,
                    },
                )
                .map_err(|err| {
                    with_recovery_note(err, format!("{name} is removed; finish with `omacloud bucket set-key`"))
                })?;
                say!(
                    out,
                    "The old Dropbox token is revoked once your computers have switched."
                );
            } else {
                say!(
                    out,
                    "It still holds the bucket's key: make a new one at your provider, and run `omacloud bucket set-key`."
                );
            }
            let data = json!({ "removed": { "id": full, "name": note.name }, "rotated": { "epoch": r.epoch, "snapshots": r.snapshots, "left": r.left } });
            Ok(Response::new(data, format!("removed {name}"))
                .human(out.trim_end())
                .ids(vec![full]))
        }
    }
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

/// Record this device's package list when settings sync is on.
fn record_packages(config: &Config, e: &mut Engine) {
    if !config.settings {
        return;
    }
    if let Some(list) = package_list(&config.device)
        && let Err(err) = e.update_package_list(&list)
    {
        warn!("recording the package list: {err:#}");
    }
}

fn packages(paths: &Paths, action: PackagesCmd) -> Out {
    let config = load(paths)?;
    if !config.settings {
        return Err(fail::settings_off("package lists").into());
    }
    let mut e = engine(paths, &config)?;
    record_packages(&config, &mut e);
    e.sync()?;
    let dir = paths.data.join("packages");
    let read = |device: &str| -> Result<(Vec<String>, Vec<String>)> {
        let mut comps = Path::new(device).components();
        if !matches!(
            (comps.next(), comps.next()),
            (Some(std::path::Component::Normal(_)), None)
        ) {
            return Err(fail::usage(format!("{device:?} isn't a device name")).into());
        }
        let text = match fs::read_to_string(dir.join(format!("{device}.txt"))) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(fail::not_found(format!("no package list from {device}"))
                    .hint("run `omacloud packages list` for the devices that have one")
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
        PackagesCmd::List => {
            let mut devices: Vec<String> = fs::read_dir(&dir)
                .map(|it| {
                    it.flatten()
                        .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".txt").map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            devices.sort();
            let (mut out, mut data) = (String::new(), Vec::new());
            for d in &devices {
                let (repo, foreign) = read(d)?;
                say!(out, "{d:<16} {} packages, {} from the AUR", repo.len(), foreign.len());
                data.push(json!({ "device": d, "packages": repo.len(), "aur": foreign.len() }));
            }
            Ok(
                Response::new(data, format!("{} with package lists", counted(devices.len(), "device")))
                    .human(if out.is_empty() {
                        "no package lists yet".to_string()
                    } else {
                        out.trim_end().to_string()
                    })
                    .ids(devices),
            )
        }
        PackagesCmd::Restore { from, yes } => {
            let (repo, foreign) = read(&from)?;
            let installed: std::collections::BTreeSet<String> = std::process::Command::new("pacman")
                .arg("-Qq")
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect())
                .unwrap_or_default();
            let missing: Vec<&String> = repo.iter().filter(|p| !installed.contains(*p)).collect();
            let missing_aur: Vec<&String> = foreign.iter().filter(|p| !installed.contains(*p)).collect();
            let mut data = json!({ "from": from, "missing": missing, "missing_aur": missing_aur, "installed": false });
            if missing.is_empty() && missing_aur.is_empty() {
                return Ok(Response::new(data, format!("everything {from} has is installed here")));
            }
            let mut out = String::new();
            let list = |v: &[&String]| v.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" ");
            if !missing.is_empty() {
                say!(out, "from the repositories ({}): {}", missing.len(), list(&missing));
            }
            if !missing_aur.is_empty() {
                say!(
                    out,
                    "from the AUR ({}), install these yourself: {}",
                    missing_aur.len(),
                    list(&missing_aur)
                );
            }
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
                    })?;
                if !status.success() {
                    return Err(CliError::new("command_failed", Kind::Error, "pacman did not finish").into());
                }
                data["installed"] = json!(true);
                say!(out, "installed {} packages from the repositories", missing.len());
            } else if !missing.is_empty() {
                say!(out, "install with: omacloud packages restore --from {from} --yes");
            }
            let summary = format!(
                "{} packages and {} from the AUR missing here",
                missing.len(),
                missing_aur.len()
            );
            Ok(Response::new(data, summary)
                .human(out.trim_end())
                .count(missing.len() + missing_aur.len()))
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

fn settings(paths: &Paths, action: SettingsCmd) -> Out {
    let mut config = load(paths)?;
    let skipping = matches!(action, SettingsCmd::Skip { .. });
    match action {
        SettingsCmd::On | SettingsCmd::Off => {
            config.settings = matches!(action, SettingsCmd::On);
            save(paths, &config)?;
            let e = engine(paths, &config)?;
            let st = e.settings_status();
            let mut out = settings_text(&st);
            if config.settings {
                say!(
                    out,
                    "they sync at the next `omacloud sync`, or right away if the daemon runs"
                );
            }
            let summary = if config.settings {
                "settings sync is on"
            } else {
                "settings sync is off"
            };
            Ok(Response::new(settings_json(&st, &config), summary).human(out.trim_end()))
        }
        SettingsCmd::Skip { group } | SettingsCmd::Unskip { group } if !SETTINGS_GROUPS.contains(&group.as_str()) => {
            Err(fail::usage(format!("{group} isn't a group of settings"))
                .hint(format!("the groups are {}", SETTINGS_GROUPS.join(", ")))
                .into())
        }
        SettingsCmd::Skip { group } | SettingsCmd::Unskip { group } => {
            let summary = if skipping {
                _ = config.settings_skip.insert(group.clone());
                format!("{group} stays on this computer")
            } else {
                _ = config.settings_skip.remove(&group);
                format!("{group} syncs again")
            };
            save(paths, &config)?;
            let st = engine(paths, &config)?.settings_status();
            Ok(Response::new(settings_json(&st, &config), summary).human(settings_text(&st).trim_end()))
        }
        SettingsCmd::Status => {
            let st = engine(paths, &config)?.settings_status();
            let summary = match (st.on, &st.dormant) {
                (false, _) => "settings sync is off".to_string(),
                (true, Some(_)) => "settings sync stands down".to_string(),
                (true, None) => format!("settings sync is on, {} waiting to be resolved", st.held.len()),
            };
            Ok(Response::new(settings_json(&st, &config), summary).human(settings_text(&st).trim_end()))
        }
        SettingsCmd::Resolve { path, keep } => {
            let rel = under_home(&path)?;
            let rel = rel.as_path();
            let mut e = engine(paths, &config)?;
            if !e.held_settings().iter().any(|p| p.as_path() == rel) {
                return Err(
                    fail::not_found(format!("~/{} is not waiting to be resolved", rel.display()))
                        .hint("`omacloud settings status` lists what is")
                        .into(),
                );
            }
            // each computer's: this one's is backed up only from here
            if matches!(keep, Keep::Each) && set_file_choice(&mut config, rel, Choice::Backup)? {
                save(paths, &config)?;
                e = engine(paths, &config)?;
            }
            e.resolve_setting(rel, matches!(keep, Keep::Remote))?;
            let kept = match keep {
                Keep::Local => "local",
                Keep::Remote => "remote",
                Keep::Each => "each",
            };
            e.sync()?;
            Ok(Response::new(
                json!({ "resolved": format!("~/{}", rel.display()), "kept": kept }),
                format!("resolved {}", rel.display()),
            ))
        }
    }
}

/// A settings file given on the command line, relative to home.
fn under_home(path: &Path) -> Result<PathBuf> {
    let home = home_dir()?;
    let abs = if path.is_absolute() {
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

/// `omacloud choose`: what syncs on each computer, or a change to this one's.
fn choose(paths: &Paths, what: Option<String>, choice: Option<Choice>) -> Out {
    let (what, choice) = match (what, choice) {
        (None, _) => return choices(paths),
        (Some(what), None) => {
            return Err(fail::usage(format!("say what {what} should do: sync, backup or off"))
                .hint(format!("`omacloud choose {what} sync`"))
                .into());
        }
        (Some(what), Some(choice)) => (what, choice),
    };
    let mut config = load(paths)?;
    let chosen = chosen(paths, &config, &what)?;
    if choice == Choice::Backup && !matches!(chosen, Chosen::File(_)) {
        return Err(fail::usage("only a settings file can be backed up only")
            .hint("folders and groups sync or are off; for a file: `omacloud choose ~/.gitconfig backup`")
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
            if config.folders.is_some() && (top || abs.is_dir()) {
                // adding takes a skipped folder back too, and also one that
                // was left out here and never synced (Music, at setup)
                let action = match (top, on) {
                    (true, true) => FoldersCmd::Add { name: name.clone() },
                    (true, false) => FoldersCmd::Skip { name: name.clone() },
                    (false, true) => FoldersCmd::Include { path: name.clone() },
                    (false, false) => FoldersCmd::Exclude { path: name.clone() },
                };
                folders(paths, action)?;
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
    if let Some(f) = &config.folders {
        names.extend(f.skip.iter().cloned());
    }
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
            config.folders.is_none() || in_account(account) || new_folder || held_sub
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

/// Leave one path of the synced folder out here, or take it back, through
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
    if let Some(f) = &config.folders {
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
fn choices(paths: &Paths) -> Out {
    let config = load(paths)?;
    let mut e = engine(paths, &config)?;
    let (data, text) = choice_table(paths, &config, &mut e);
    let n = data["devices"].as_array().map_or(0, Vec::len);
    Ok(Response::new(
        data,
        format!("what syncs on {n} computer{}", if n == 1 { "" } else { "s" }),
    )
    .human(text))
}

/// Every computer's choices: as data (`devices`, `items`), and as a table.
/// This computer's are recorded first, as they stand now.
fn choice_table(paths: &Paths, config: &Config, e: &mut Engine) -> (Value, String) {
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
    let width = rows.iter().map(|(_, n)| n.chars().count()).max().unwrap_or(0).max(8);
    let mut header = format!("{:width$}", "");
    for (k, name) in &devices {
        let this = if *k == me { " (this one)" } else { "" };
        header.push_str(&format!("  {:<18}", format!("{name}{this}")));
    }
    say!(out, "{}", header.trim_end());
    let mut last = "";
    let mut table = Vec::new();
    for (kind, name) in &rows {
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
    (
        json!({ "devices": names, "this_device": config.device, "items": table }),
        out.trim_end().to_string(),
    )
}

fn settings_json(st: &omacloud_core::SettingsStatus, config: &Config) -> Value {
    json!({
        "on": st.on,
        "skipped": config.settings_skip,
        "dormant": st.dormant,
        "held": st.held,
        "own": st.own,
        "groups": st.groups,
        "source": settings_source(),
    })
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
        (false, _) => say!(out, "settings sync is off (`omacloud settings on`)"),
        (true, Some(why)) => say!(out, "settings sync stands down: {why}"),
        (true, None) => say!(out, "settings sync is on, following {}", settings_source()),
    }
    out.push_str(&groups_text(&st.groups, "  "));
    if !st.own.is_empty() {
        say!(out, "  backed up only, from this computer:");
        for p in &st.own {
            say!(out, "    ~/{}", p.display());
        }
    }
    for p in &st.held {
        say!(
            out,
            "  waiting: ~/{} changed here and on another device; `omacloud settings resolve ~/{} --keep local|remote|each`",
            p.display(),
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

/// A path given on the command line, relative to the synced folder, or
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
        // with folders the folder is home: what's outside them is settings
        if let Some(path) = e.account_path(rel) {
            // a folder skipped here is still the account's folder
            let skipped = config.folders.as_ref().is_some_and(|f| {
                path.components()
                    .next()
                    .and_then(|c| c.as_os_str().to_str())
                    .is_some_and(|n| f.skip.contains(n))
            });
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
            .hint("give a path inside the synced folder")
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

fn secrets(paths: &Paths, action: SecretsCmd) -> Out {
    use omacloud_core::secrets;
    let config = load(paths)?;
    if !config.settings {
        return Err(fail::settings_off("secrets bundles").into());
    }
    let mut e = engine(paths, &config)?;
    let home = home_dir()?;
    match action {
        SecretsCmd::List => {
            e.sync()?;
            let devices = e.secrets_devices();
            let human = if devices.is_empty() {
                "no secrets bundles; save this device's with `omacloud secrets save`".to_string()
            } else {
                devices.join("\n")
            };
            Ok(Response::new(
                &devices,
                format!("{} saved a secrets bundle", counted(devices.len(), "device")),
            )
            .human(human)
            .ids(devices.clone()))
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
                    .hint(format!("list the paths to save in {}", list_file.display()))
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
                    .hint("`omacloud secrets list` shows the devices that saved one")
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
                return Ok(Response::new(data, format!("this device already has {from}'s secrets")).count(0));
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
            if !yes {
                say!(out, "write these with: omacloud secrets restore --from {from} --yes");
                return Ok(
                    Response::new(data, format!("{} would change", counted(changes.len(), "file")))
                        .human(out.trim_end())
                        .count(changes.len()),
                );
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
            .hint(format!("set {var} in the environment, or run this in a terminal"))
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

fn recovery(paths: &Paths, action: RecoveryCmd) -> Out {
    use omacloud_core::shamir;
    // both print the recovery code or a part of it; combine reads its
    // shares from stdin, which may be a pipe
    let to_terminal = if matches!(action, RecoveryCmd::Combine) {
        output::stdout_to_terminal(mode())
    } else {
        output::to_terminal(mode())
    };
    if !to_terminal {
        let what = match action {
            RecoveryCmd::Split { .. } => "shares of your recovery code",
            RecoveryCmd::Combine => "your recovery code",
        };
        return Err(fail::terminal_required(what).into());
    }
    match action {
        RecoveryCmd::Split { threshold, shares } => {
            let code = read_recovery_code()?;
            let root =
                omacloud_core::devices::root_key(&code).map_err(|e| fail::recovery_code_rejected(format!("{e:#}")))?;
            // on a set up device, make sure it's this account's code
            if let Ok(config) = load(paths)
                && config.root != public_hex(&root)
            {
                return Err(fail::recovery_code_rejected("that recovery code belongs to another account").into());
            }
            let parts = shamir::split(&code, threshold, shares).map_err(|e| fail::usage(format!("{e:#}")))?;
            eprintln!(
                "any {threshold} of these {shares} shares rebuild the recovery code \
                 (`omacloud recovery combine`). Give each to a different person; keep none \
                 together with the others"
            );
            Ok(Response::new(Value::Null, "recovery code shares").human(parts.join("\n")))
        }
        RecoveryCmd::Combine => {
            use std::io::IsTerminal;
            let asking = std::io::stdin().is_terminal();
            if asking {
                eprintln!("paste shares, one per line:");
            }
            let mut got: Vec<String> = Vec::new();
            for line in std::io::stdin().lines() {
                let line = line?;
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let k = match shamir::needed(line) {
                    Ok(k) => k,
                    Err(e) => {
                        // by position: the share itself stays off stderr
                        eprintln!("share {}: {e:#}; try that one again", got.len() + 1);
                        continue;
                    }
                };
                got.push(line.to_string());
                if got.len() >= usize::from(k) {
                    break;
                }
                if asking {
                    eprintln!("{} of {k}", got.len());
                }
            }
            let code = shamir::combine(&got).map_err(|e| fail::setup("shares_rejected", format!("{e:#}")))?;
            Ok(Response::new(Value::Null, "recovery code").human(code))
        }
    }
}

/// `status`: what the Omacloud app shows. Reads only; no sync. A computer
/// not set up yet is a state to show (`set_up: false`), not a failure.
fn status(paths: &Paths) -> Out {
    if !paths.config.exists() {
        return Ok(Response::new(json!({ "set_up": false }), "this computer isn't set up")
            .human("this computer isn't set up: run `omacloud init`, or set it up in the Omacloud app"));
    }
    let config = read_config(paths)?;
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
    // storage out of reach (a laptop offline): what this computer last heard, said to be that, rather than nothing
    let offline = match e.refresh_devices() {
        Ok(_) => false,
        Err(err) if fail::classify(&err).kind == Kind::Unavailable => true,
        Err(err) => return Err(err),
    };
    let chain = e.state().devices.clone();
    let members = chain.members();
    let me = e.device_key();
    if !offline {
        _ = e.load_folders();
    }
    let st = e.state();
    let repo = e.repository().map_or_else(|_| config.repo.clone(), |r| r.0);
    let bucket_name = repo.options.get("bucket");
    let kind = if repo.is_dropbox() {
        "dropbox"
    } else if repo.is_gdrive() {
        "gdrive"
    } else if repo.is_remote() {
        "bucket"
    } else {
        "path"
    };
    let role = if members.valid.contains_key(&me) {
        "member"
    } else if members.revoked.contains_key(&me) {
        "removed"
    } else {
        "waiting"
    };
    let requests = request_list(&if offline {
        Vec::new()
    } else {
        e.requests().unwrap_or_default()
    });
    let settings = e.settings_status();
    let daemon = std::process::Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "omacloud"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let synced = e.folder_list();

    let mut out = String::new();
    say!(out, "device   {}", config.device);
    say!(out, "account  {}", config.root);
    if config.folders.is_some() {
        let dirs: Vec<String> = synced
            .iter()
            .map(|(_, d)| format!("~/{}", d.file_name().unwrap_or_default().to_string_lossy()))
            .collect();
        say!(out, "folders  {}", dirs.join(", "));
    } else {
        say!(out, "folder   {}", config.folder.display());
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
    // only while the daemon runs: it alone holds them back
    let noisy: Vec<omacloud_core::Noisy> = daemon
        .then(|| fs::read(paths.noisy()).ok())
        .flatten()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    for n in &noisy {
        say!(
            out,
            "noisy    {} changes all the time: it goes up every {} minutes (`omacloud choose <path> off` stops syncing it)",
            n.on_disk.as_deref().unwrap_or(&n.path).display(),
            omacloud_core::NOISY_EVERY.as_secs() / 60
        );
    }
    say!(out, "daemon   {}", if daemon { "running" } else { "not running" });

    let summary = format!(
        "{} ({role}), {}, {}",
        config.device,
        counted(members.valid.len(), "device"),
        st.base.as_ref().map_or_else(
            || "nothing synced yet".to_string(),
            |b| format!("synced head {}", b.seq)
        )
    );
    let data = json!({
        "set_up": true,
        "device": config.device,
        "account": config.root,
        "account_fingerprint": fingerprint(&config.root),
        "folder": config.folder,
        "folders": config.folders.as_ref().map(|f| {
            // the usual folders this computer doesn't sync, with where they'd be
            let dirs = UserDirs::load(&config.folder);
            let here = |name: &str| folder_here(&config.folder, &dirs.names, name);
            let others: Vec<_> = other_folders(&dirs, &synced, &f.skip)
                .into_iter()
                .map(here)
                .collect();
            let skipped: Vec<_> = f.skip.iter().map(|s| here(s)).collect();
            let held: Vec<_> = held_folders(&config.folder, &dirs, &synced, f)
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
                    .map(|(name, path)| json!({ "name": name, "path": path }))
                    .collect::<Vec<_>>(),
                "skipped": skipped,
                "others": others,
                "more": more_folders(&config.folder, &dirs, &synced, &f.skip)
                    .iter()
                    .map(|n| here(n))
                    .collect::<Vec<_>>(),
                "held": held,
            })
        }),
        "repo": {
            "kind": kind,
            "repository": repo.repository,
            "bucket": bucket_name,
            "endpoint": repo.options.get("endpoint"),
        },
        "synced_head": st.base.as_ref().map(|b| b.seq),
        "synced_at": (st.synced_at > 0).then_some(st.synced_at),
        "epoch": st.secret.as_ref().map(|s| s.0),
        "this_device": { "fingerprint": fingerprint(&me), "role": role },
        "devices": device_list(&members.valid, &me),
        "removed": device_list(&members.revoked, &me),
        "requests": requests,
        // as last listed (`omacloud browsers`, and the daemon hourly)
        "browsers": fs::read_to_string(paths.browsers())
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or_else(|| json!([])),
        "settings": {
            "on": settings.on,
            "dormant": settings.dormant,
            "held": settings.held,
            "own": settings.own,
            "groups": settings.groups,
        },
        "secrets": e.secrets_devices(),
        "noisy": noisy,
        "daemon": daemon,
        // the daemon's own line, as the bar shows it: paused, storage full, waiting to be approved...
        "daemon_says": daemon.then(|| bar::said(&paths.data, paths.is_default())).flatten(),
        "offline": offline,
    });
    Ok(Response::new(data, summary).human(out.trim_end()))
}

fn folders(paths: &Paths, action: FoldersCmd) -> Out {
    let mut config = load(paths)?;
    // folders the account or this computer has by a name: kept as given,
    // though it's also another's name here (an account folder `Bilder`
    // where Pictures is `~/Bilder`)
    let known: std::collections::BTreeSet<String> = match &action {
        FoldersCmd::Skip { .. } | FoldersCmd::Include { .. } if config.folders.is_some() => {
            let mut e = engine(paths, &config)?;
            e.load_folders()?;
            e.folder_list().into_iter().map(|(name, _)| name).collect()
        }
        _ => Default::default(),
    };
    let Some(choice) = config.folders.as_mut() else {
        return Err(fail::unsupported(format!(
            "this device syncs all of {}; folders are for setups that sync folders of home",
            config.folder.display()
        ))
        .into());
    };
    let (mut back, mut removing) = (None, None);
    // what's weighed is for choosing: not after every change
    let weigh = matches!(action, FoldersCmd::List);
    let dirs = UserDirs::load(&config.folder);
    let local = &dirs.names;
    let here_of = |name: &str| local.get(name).cloned().unwrap_or_else(|| name.to_string());
    let held_marker = |p: &Path| p.join(omacloud_core::sync::HELD_MARKER).is_file();
    let changed = match action {
        FoldersCmd::List => false,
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
        FoldersCmd::Unskip { ref name } => {
            let name2 = dirs.folder_name(&config.folder, name)?;
            let dir = config.folder.join(here_of(&name2));
            let mut ch = choice.skip.remove(name.trim()) || choice.skip.remove(&name2);
            if held_marker(&dir) {
                ch |= choice.include_held.insert(name2.clone());
            }
            back = Some(name2);
            ch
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
                    .hint(format!("turn it on first: `omacloud choose {parent} sync`"))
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
            confirm(
                yes,
                "taking a folder out of the cloud",
                &format!(
                    "take {name} out of the cloud? No computer deletes its files; each stops syncing it, and its earlier versions go within 30 days."
                ),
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
    // last synced, which pushes nothing and takes no round of storage requests
    let mut e = engine(paths, &config)?;
    if let Some(name) = &back {
        e.take_back(name);
    }
    if let Some(name) = &removing {
        e.remove_from_cloud(name)?;
    } else if weigh {
        e.load_folders()?;
    } else {
        e.sync()?;
    }
    let synced = e.folder_list();
    let mut out = String::new();
    for (_, dir) in &synced {
        say!(out, "{}", dir.display());
    }
    let choice = config.folders.as_ref().expect("checked above");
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

    // with sizes, for whoever is choosing
    let home = &config.folder;
    let size = |path: &Path| weigh.then(|| tree_size(path));
    let sized = |name: &str| {
        let path = e.on_disk(Path::new(name));
        json!({ "name": name, "path": path, "size": size(&path) })
    };
    let others = other_folders(&dirs, &synced, skipped);
    let data = json!({
        "synced": synced.iter().map(|(name, path)| json!({ "name": name, "path": path, "size": size(path) })).collect::<Vec<_>>(),
        "skipped": skipped.iter().map(|s| sized(s)).collect::<Vec<_>>(),
        "others": others.iter().map(|n| sized(n)).collect::<Vec<_>>(),
        // not weighed: these can be most of home
        "more": more_folders(home, &dirs, &synced, skipped)
            .iter()
            .map(|n| json!({ "name": n, "path": e.on_disk(Path::new(n)) }))
            .collect::<Vec<_>>(),
        "held": held.iter().map(|(name, path, syncing, parent_synced)| json!({
            "name": name,
            "path": path,
            "syncing": syncing,
            "parent_synced": parent_synced,
            "size": size(path),
        })).collect::<Vec<_>>(),
        "excluded": excluded.iter().map(|p| json!({ "path": p, "size": size(&e.on_disk(Path::new(p))) })).collect::<Vec<_>>(),
        "removed_from_cloud": e.dropped_folders(),
        "changed": changed,
    });
    let ids = synced.iter().map(|(name, _)| name.clone()).collect();
    Ok(
        Response::new(data, format!("{} sync here", counted(synced.len(), "folder")))
            .human(out.trim_end())
            .ids(ids)
            .count(synced.len()),
    )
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
        return Err(fail::unsupported("only accounts that keep in step through their bucket have a bucket key").into());
    }
    match action {
        BucketCmd::Status => {
            let mut e = engine(paths, &config)?;
            let members = e.refresh_devices()?.members();
            let Some((seq, acked)) = e.bucket_key_status()? else {
                return Ok(Response::new(
                    json!({ "seq": null, "computers": [], "waiting": 0 }),
                    "the bucket key was never changed through omacloud",
                ));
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
                return Err(fail::setup("no_account", "the new key reaches storage with no account in it").into());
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
    fn a_folder_that_keeps_changing_is_pushed_in_batches() {
        let start = Instant::now();
        let mut pace = Pace::new(start);
        // five pushes go at once
        for _ in 0..5 {
            assert_eq!(pace.wait(start), None);
            pace.spend(start);
        }
        // the sixth waits its three minutes, and no longer
        assert_eq!(pace.wait(start), Some(Duration::from_secs(180)));
        assert_eq!(
            pace.wait(start + Duration::from_secs(60)),
            Some(Duration::from_secs(120))
        );
        assert_eq!(pace.wait(start + Duration::from_secs(180)), None);
        pace.spend(start + Duration::from_secs(180));
        assert!(pace.wait(start + Duration::from_secs(181)).is_some());
        // a quiet hour earns the five back, and no more
        let later = start + Duration::from_secs(3600);
        for _ in 0..5 {
            assert_eq!(pace.wait(later), None);
            pace.spend(later);
        }
        assert!(pace.wait(later).is_some());
    }

    #[test]
    fn an_account_that_made_hundreds_of_versions_today_is_pushed_more_slowly() {
        let start = Instant::now();
        let mut pace = Pace::new(start);
        let at = |minutes: u64| start + Duration::from_secs(60 * minutes);
        let mut moved = false;
        let mut saw = |pace: &mut Pace, minutes: u64, seq: u64| {
            pace.saw(at(minutes), 1_800_000_000 + 60 * minutes, seq, &mut moved)
        };
        assert_eq!(saw(&mut pace, 0, 1000), None);
        // 199 versions in the day, whoever made them: as before
        assert_eq!(saw(&mut pace, 60, 1199), None);
        // the 200th slows it to a push every fifteen minutes, with one turn in hand
        assert_eq!(saw(&mut pace, 61, 1200), Some(Duration::from_secs(900)));
        assert_eq!(pace.wait(at(61)), None);
        pace.spend(at(61));
        assert_eq!(pace.wait(at(61)), Some(Duration::from_secs(900)));
        assert_eq!(pace.wait(at(76)), None);
        // the 400th to one an hour
        assert_eq!(saw(&mut pace, 120, 1400), Some(Duration::from_secs(3600)));
        // a day on, those versions are yesterday's
        assert_eq!(saw(&mut pace, 120 + 24 * 60, 1400), Some(Duration::from_secs(180)));
        assert_eq!(saw(&mut pace, 121 + 24 * 60, 1401), None);

        // the count kept on disk carries over a restart: a busy day stays busy
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("pace.json");
        let mut busy = Pace::new(start);
        let mut moved = false;
        assert_eq!(busy.saw(start, 1_800_000_000, 5000, &mut moved), None);
        assert!(moved);
        busy.save(&file);
        let mut restarted = Pace::new(start);
        restarted.load(&file);
        assert_eq!(
            restarted.saw(start, 1_800_000_600, 5250, &mut moved),
            Some(Duration::from_secs(900))
        );
        // a lower version number is another count: it begins again
        assert_eq!(
            restarted.saw(start, 1_800_000_700, 10, &mut moved),
            Some(Duration::from_secs(180))
        );
    }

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
    fn an_upgrade_is_noticed() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("omacloud");
        fs::write(&path, "old")?;
        let m = fs::metadata(&path)?;
        let exe = Exe {
            path: path.clone(),
            id: (m.dev(), m.ino()),
        };
        assert!(!exe.replaced());
        // as pacman installs: the new file renamed over the old
        let new = tmp.path().join("omacloud.new");
        fs::write(&new, "new")?;
        let old = fs::File::open(&path)?; // keep the old inode alive
        fs::rename(&new, &path)?;
        assert!(exe.replaced());
        drop(old);
        fs::remove_file(&path)?;
        assert!(!exe.replaced());
        Ok(())
    }

    #[test]
    fn a_folder_made_again_is_watched_again() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("Documents");
        let (tx, rx) = mpsc::channel();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(e) = res {
                _ = tx.send(e.paths);
            }
        })?;
        let mut watches = Watches::new(watcher);
        let wanted = [(dir.clone(), RecursiveMode::Recursive)];
        assert!(!watches.follow(&wanted)); // not there yet
        fs::create_dir(&dir)?;
        assert!(watches.follow(&wanted));
        assert!(!watches.follow(&wanted));
        fs::remove_dir(&dir)?;
        fs::create_dir(&dir)?;
        assert!(watches.follow(&wanted));
        while rx.try_recv().is_ok() {}
        fs::write(dir.join("new.txt"), "hi")?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = false;
        while !seen && Instant::now() < deadline {
            if let Ok(paths) = rx.recv_timeout(Duration::from_millis(100)) {
                seen = paths.contains(&dir.join("new.txt"));
            }
        }
        assert!(seen, "no event from the folder made again");
        Ok(())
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
}
