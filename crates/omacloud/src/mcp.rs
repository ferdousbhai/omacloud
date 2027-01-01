//! Built-in Streamable HTTP + OAuth 2.1 MCP server for tunneling your Omarchy
//! computer's Omacloud synced folders to remote AI clients (Gemini mobile/web,
//! Claude mobile/web, ChatGPT, etc.) while staying 100% zero-knowledge E2EE.
//!
//! Binds loopback-only (`127.0.0.1:7432` by default) and is meant to be exposed
//! through an HTTPS tunnel you control (such as `tailscale funnel` or
//! `cloudflared tunnel`). Keys never leave this machine.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream, ToSocketAddrs},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64_STD};
use log::{info, warn};
use omacloud_core::{head::write_private, ignore::TEMP_PREFIX, sync::HELD_MARKER};
use rand::{Rng as _, RngExt as _, rand_core::UnwrapErr, rngs::SysRng};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::{fail, loopback};

pub const DEFAULT_BIND: &str = "127.0.0.1:7432";
const MCP_SCOPE: &str = "omacloud";
const MAX_CONCURRENT_CONNS: usize = 32;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_OAUTH_BODY_BYTES: usize = 64 * 1024;
const MAX_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADERS_COUNT: usize = 128;
const MAX_HEADERS_BYTES: usize = 64 * 1024;
const MAX_READ_BYTES: usize = 512 * 1024;
const MAX_WRITE_BYTES: usize = 10 * 1024 * 1024;
const MAX_DCR_CLIENTS: usize = 100;
const MAX_DCR_PER_WINDOW: usize = 20;
const DCR_WINDOW: Duration = Duration::from_secs(60);
const MAX_CSRF_TOKENS: usize = 256;
const MAX_CIMD_CACHE: usize = 128;
const CIMD_CACHE_TTL: Duration = Duration::from_secs(600);
const BUSY_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
const ACCESS_TOKEN_TTL: u64 = 7 * 86_400;
const REFRESH_TOKEN_TTL: u64 = 90 * 86_400;
const AUTH_CODE_TTL: u64 = 300;
const PAIR_CODE_TTL: u64 = 600;
const CSRF_TTL: u64 = 900;
const PASS_ITERS: u32 = 100_000;
const ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct McpConfig {
    pub bind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    #[serde(default)]
    pub read_only: bool,
    pub pass_salt: String,
    pub pass_hash: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct McpState {
    #[serde(default)]
    pub clients: Vec<OAuthClient>,
    #[serde(default)]
    pub codes: Vec<AuthCode>,
    #[serde(default)]
    pub tokens: Vec<TokenRecord>,
    #[serde(default)]
    pub pair_codes: Vec<PairCode>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct OAuthClient {
    pub client_id: String,
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    pub token_endpoint_auth_method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret_hash: Option<String>,
    pub created_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AuthCode {
    pub code_hash: String,
    pub client_id: String,
    pub client_name: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub scope: String,
    pub read_only: bool,
    pub expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret_hash: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TokenRecord {
    pub id: String,
    pub client_id: String,
    pub client_name: String,
    pub access_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_hash: Option<String>,
    pub access_expires_at: u64,
    pub refresh_expires_at: u64,
    pub created_at: u64,
    pub last_used_at: u64,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret_hash: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PairCode {
    pub hash: String,
    pub expires_at: u64,
}

#[derive(Clone, Debug)]
pub struct McpPaths {
    pub dir: PathBuf,
    pub omacloud_config: Option<PathBuf>,
}

impl McpPaths {
    pub fn new(data_dir: &Path, omacloud_config: Option<PathBuf>) -> Self {
        Self {
            dir: data_dir.join("mcp"),
            omacloud_config,
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.dir.join("config.json")
    }

    pub fn state_file(&self) -> PathBuf {
        self.dir.join("state.json")
    }

    pub fn state_lock_file(&self) -> PathBuf {
        self.dir.join("state.lock")
    }

    /// Path to the Omacloud user ignore rules file (`~/.config/omacloud/ignore`
    /// for the default config, or `<config>.ignore` for a custom `--config`).
    pub fn ignore_file(&self) -> Option<PathBuf> {
        if let Some(cfg) = &self.omacloud_config {
            return Some(cfg.with_extension("ignore"));
        }
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .map(|c| c.join("omacloud/ignore"))
    }
}

fn lock_unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn sha256_hex(input: &[u8]) -> String {
    hex::encode(Sha256::digest(input))
}

fn hash_secret(salt_hex: &str, secret: &str) -> String {
    let salt = hex::decode(salt_hex).unwrap_or_default();
    let norm = normalize_code(secret);
    let mut acc = Sha256::new()
        .chain_update(&salt)
        .chain_update(b":")
        .chain_update(norm.as_bytes())
        .finalize();
    for _ in 1..PASS_ITERS {
        acc = Sha256::new()
            .chain_update(acc)
            .chain_update(&salt)
            .chain_update(norm.as_bytes())
            .finalize();
    }
    hex::encode(acc)
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn normalize_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn generate_human_code(groups: usize) -> String {
    let mut rng = UnwrapErr(SysRng);
    (0..groups)
        .map(|_| {
            (0..4)
                .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("-")
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    UnwrapErr(SysRng).fill_bytes(&mut buf);
    hex::encode(buf)
}

pub fn load_config(paths: &McpPaths) -> Result<Option<McpConfig>> {
    let file = paths.config_file();
    if !file.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    let cfg: McpConfig = serde_json::from_str(&raw).with_context(|| format!("parsing {}", file.display()))?;
    Ok(Some(cfg))
}

fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))
}

struct StateLock {
    _file: fs::File,
}

/// Acquire an exclusive advisory lock (`mcp/state.lock`, mode `0600`) serializing
/// `state.json` read-modify-write cycles across threads and processes.
fn lock_state_file(paths: &McpPaths) -> Result<StateLock> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    create_private_dir(&paths.dir)?;
    let lock_path = paths.state_lock_file();
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("opening {}", lock_path.display()))?;
    _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));
    loop {
        // SAFETY: `file` owns a valid open file descriptor for the lifetime of `StateLock`.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(StateLock { _file: file });
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != ErrorKind::Interrupted {
            return Err(err).with_context(|| format!("locking {}", lock_path.display()));
        }
    }
}

fn save_config(paths: &McpPaths, cfg: &McpConfig) -> Result<()> {
    create_private_dir(&paths.dir)?;
    let bytes = serde_json::to_vec_pretty(cfg)?;
    write_private(&paths.config_file(), &bytes)
}

pub fn load_state(paths: &McpPaths) -> Result<McpState> {
    let file = paths.state_file();
    if !file.exists() {
        return Ok(McpState::default());
    }
    let raw = fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    let state: McpState = serde_json::from_str(&raw).with_context(|| format!("parsing {}", file.display()))?;
    Ok(state)
}

fn save_state(paths: &McpPaths, state: &McpState) -> Result<()> {
    create_private_dir(&paths.dir)?;
    let bytes = serde_json::to_vec_pretty(state)?;
    write_private(&paths.state_file(), &bytes)
}

/// Initialize or update `omacloud mcp` configuration.
/// When `pair_only` is true, no static access code is created (`pass_hash` is empty),
/// so every OAuth approval requires a fresh 10-minute code from `omacloud mcp pair`.
/// Returns `(config, optional_plaintext_passphrase)`.
pub fn init_mcp(
    paths: &McpPaths,
    bind: Option<String>,
    public_url: Option<String>,
    read_only: Option<bool>,
    pair_only: bool,
) -> Result<(McpConfig, Option<String>)> {
    let prev = load_config(paths)?;
    let (passphrase, salt, pass_hash) = if pair_only {
        (None, String::new(), String::new())
    } else {
        let code = generate_human_code(4);
        let salt = random_hex(16);
        let hash = hash_secret(&salt, &code);
        (Some(code), salt, hash)
    };
    let bind = bind
        .or_else(|| prev.as_ref().map(|c| c.bind.clone()))
        .unwrap_or_else(|| DEFAULT_BIND.to_string());
    let public_url = public_url
        .map(|u| u.trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
        .or_else(|| prev.as_ref().and_then(|c| c.public_url.clone()));
    let read_only = read_only.unwrap_or_else(|| prev.as_ref().is_some_and(|c| c.read_only));
    let cfg = McpConfig {
        bind,
        public_url,
        read_only,
        pass_salt: salt,
        pass_hash,
    };
    save_config(paths, &cfg)?;
    Ok((cfg, passphrase))
}

/// Mint a 10-minute single-use pairing code (`XXXX-XXXX`) for authorizing an AI client.
pub fn create_pair_code(paths: &McpPaths) -> Result<(String, u64)> {
    ensure!(
        load_config(paths)?.is_some(),
        "MCP is not initialized yet (run `omacloud mcp init`)"
    );
    let code = generate_human_code(2);
    let now = unix_now();
    let expires = now + PAIR_CODE_TTL;
    let _lock = lock_state_file(paths)?;
    let mut state = load_state(paths)?;
    state.pair_codes.retain(|p| p.expires_at > now);
    state.pair_codes.push(PairCode {
        hash: sha256_hex(normalize_code(&code).as_bytes()),
        expires_at: expires,
    });
    save_state(paths, &state)?;
    Ok((code, expires))
}

/// Mint a long-lived personal Bearer token for MCP clients that use static headers.
pub fn mint_static_token(paths: &McpPaths, name: &str, read_only: bool) -> Result<(String, TokenRecord)> {
    let cfg = load_config(paths)?.ok_or_else(|| {
        fail::setup("mcp_not_initialized", "MCP is not set up on this computer")
            .hint("Try: omacloud mcp init --pair-only --enable")
    })?;
    let now = unix_now();
    let raw = format!("omc_{}", loopback::random_url_safe(32));
    let record = TokenRecord {
        id: random_hex(4),
        client_id: "personal".to_string(),
        client_name: name.to_string(),
        access_hash: sha256_hex(raw.as_bytes()),
        refresh_hash: None,
        access_expires_at: now + 365 * 86_400,
        refresh_expires_at: now + 365 * 86_400,
        created_at: now,
        last_used_at: now,
        read_only: read_only || cfg.read_only,
        client_secret_hash: None,
    };
    let _lock = lock_state_file(paths)?;
    let mut state = load_state(paths)?;
    state.tokens.push(record.clone());
    save_state(paths, &state)?;
    Ok((raw, record))
}

/// Revoke one token by unique ID (or unique ID prefix) or all tokens. Returns number revoked.
pub fn revoke_tokens(paths: &McpPaths, id: Option<&str>, all: bool) -> Result<usize> {
    let target = if all {
        None
    } else {
        let t = id.map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| {
            fail::usage("give a token id from `omacloud mcp status`, or `--all`")
                .hint("Try: omacloud mcp status  (then `omacloud mcp revoke <id>` or `omacloud mcp revoke --all`)")
        })?;
        Some(t)
    };
    let _lock = lock_state_file(paths)?;
    let mut state = load_state(paths)?;
    if all {
        let removed = state.tokens.len();
        state.tokens.clear();
        state.codes.clear();
        save_state(paths, &state)?;
        return Ok(removed);
    }
    let target = target.expect("validated above");
    let matches: Vec<usize> = state
        .tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| t.id.starts_with(target))
        .map(|(i, _)| i)
        .collect();
    let idx = match matches.as_slice() {
        [] => {
            return Err(fail::not_found(format!("no MCP token with id {target}"))
                .hint("Try: omacloud mcp status")
                .into());
        }
        [idx] => *idx,
        many => {
            let exact: Vec<usize> = many.iter().copied().filter(|&i| state.tokens[i].id == target).collect();
            if exact.len() == 1 {
                exact[0]
            } else {
                return Err(fail::CliError::new(
                    "ambiguous",
                    crate::output::Kind::Usage,
                    format!("{target} matches {} MCP tokens", many.len()),
                )
                .hint("Try: omacloud mcp status  (then pass a longer token id)")
                .into());
            }
        }
    };
    _ = state.tokens.remove(idx);
    save_state(paths, &state)?;
    Ok(1)
}

/// Install a systemd user unit `omacloud-mcp.service` pointing to the current `omacloud` binary.
pub fn install_systemd_unit(paths: &McpPaths) -> Result<PathBuf> {
    let exe = std::env::current_exe().context("finding omacloud binary")?;
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or_else(|| anyhow!("cannot determine systemd user unit directory"))?;
    let unit_dir = config_home.join("systemd/user");
    fs::create_dir_all(&unit_dir)?;
    let unit_path = unit_dir.join("omacloud-mcp.service");
    let config_flag = paths
        .omacloud_config
        .as_ref()
        .map(|p| format!(" --config {}", shell_escape(&p.display().to_string())))
        .unwrap_or_default();
    let content = format!(
        "[Unit]\n\
         Description=Omacloud MCP server (local tunnel endpoint for AI apps)\n\
         Documentation=https://github.com/ferdousbhai/omacloud\n\
         After=network-online.target\n\
         ConditionPathExists={}\n\n\
         [Service]\n\
         ExecStart={}{config_flag} mcp serve\n\
         Environment=MALLOC_ARENA_MAX=2\n\
         Restart=on-failure\n\
         RestartSec=5\n\n\
         [Install]\n\
         WantedBy=default.target\n",
        paths.config_file().display(),
        exe.display(),
    );
    fs::write(&unit_path, content)?;
    _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Ok(unit_path)
}

/// Remove the user systemd unit `omacloud-mcp.service` if present.
pub fn remove_systemd_unit() -> Result<Option<PathBuf>> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or_else(|| anyhow!("cannot determine systemd user unit directory"))?;
    let unit_path = config_home.join("systemd/user/omacloud-mcp.service");
    _ = Command::new("systemctl")
        .args(["--user", "disable", "--now", "omacloud-mcp.service"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if unit_path.exists() {
        fs::remove_file(&unit_path)?;
        _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        Ok(Some(unit_path))
    } else {
        Ok(None)
    }
}

/// Enable and restart `omacloud-mcp.service` via `systemctl --user` so updated
/// config (`--read-only`, `--pair-only`, rotated codes) takes effect immediately.
pub fn enable_systemd_unit() -> Result<()> {
    enable_systemd_unit_with(Path::new("systemctl"))
}

fn enable_systemd_unit_with(systemctl: &Path) -> Result<()> {
    let enabled = Command::new(systemctl)
        .args(["--user", "enable", "omacloud-mcp.service"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("running systemctl --user enable")?;
    ensure!(enabled.success(), "systemctl --user enable omacloud-mcp.service failed");
    let restarted = Command::new(systemctl)
        .args(["--user", "restart", "omacloud-mcp.service"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("running systemctl --user restart")?;
    ensure!(
        restarted.success(),
        "systemctl --user restart omacloud-mcp.service failed"
    );
    Ok(())
}

/// Quick loopback probe to check whether an MCP listener is currently accepting connections.
pub fn is_listening(bind: &str) -> bool {
    let Ok(mut addrs) = std::net::ToSocketAddrs::to_socket_addrs(&bind) else {
        return false;
    };
    addrs
        .next()
        .is_some_and(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok())
}

fn write_file_atomic(path: &Path, data: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(
        "{TEMP_PREFIX}{name}-{}-{:016x}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let res = (|| -> Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        _ = fs::remove_file(&tmp);
    }
    res
}

fn shell_escape(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_'))
    {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('"', "\\\""))
    }
}

type FileStamp = Option<(Option<SystemTime>, u64, u64)>;

fn path_stamp(path: &Path) -> FileStamp {
    use std::os::unix::fs::MetadataExt as _;
    fs::metadata(path).ok().map(|m| (m.modified().ok(), m.len(), m.ino()))
}

/// Cached view of the synced folder roots, excluded subfolders, opted-in held
/// folders, and `omacloud_core` ignore rules (`~/.config/omacloud/ignore` +
/// `.omacloudignore` + built-in defaults).
#[derive(Clone, Debug)]
struct Sandbox {
    folder_root: Option<PathBuf>,
    synced: BTreeMap<String, PathBuf>,
    excluded: Vec<PathBuf>,
    include_held: HashSet<PathBuf>,
    ignores: omacloud_core::Ignores,
    ignore_stamps: (FileStamp, FileStamp),
    loaded_at: Instant,
}

impl Sandbox {
    fn is_protected_name(name: &str) -> bool {
        name.is_empty() || name.starts_with('.') || name.ends_with(".nosync")
    }

    fn is_held_dir(&self, rel: &Path, disk: &Path) -> bool {
        !self.include_held.contains(rel) && fs::symlink_metadata(disk.join(HELD_MARKER)).is_ok()
    }

    fn load_ignores(
        paths: &McpPaths,
        folder_root: Option<&Path>,
    ) -> Result<(omacloud_core::Ignores, (FileStamp, FileStamp))> {
        let user_file = paths.ignore_file();
        let user_stamp = user_file.as_deref().and_then(path_stamp);
        let folder_file = folder_root.map(|r| r.join(".omacloudignore"));
        let folder_stamp = folder_file.as_deref().and_then(path_stamp);
        let extra: Vec<String> = match &user_file {
            Some(path) => match fs::read_to_string(path) {
                Ok(text) => text.lines().map(str::to_string).collect(),
                Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(e).with_context(|| format!("reading ignore rules {}", path.display())),
            },
            None => Vec::new(),
        };
        let ignores = match folder_root {
            Some(root) => omacloud_core::Ignores::load(root, &extra)?,
            None if extra.is_empty() => omacloud_core::Ignores::defaults(),
            None => omacloud_core::Ignores::load(Path::new("/nonexistent"), &extra)?,
        };
        Ok((ignores, (user_stamp, folder_stamp)))
    }

    fn is_ignored_path(&self, rel: &Path, disk: &Path, is_dir: bool) -> bool {
        if self.ignores.is_ignored(rel, is_dir) {
            return true;
        }
        if let Some(root) = &self.folder_root
            && let Ok(disk_rel) = disk.strip_prefix(root)
            && disk_rel != rel
            && self.ignores.is_ignored(disk_rel, is_dir)
        {
            return true;
        }
        false
    }

    fn accepts_path(&self, rel: &Path, disk: &Path, is_dir: bool) -> bool {
        let mut has_component = false;
        for comp in rel.components() {
            match comp {
                Component::Normal(seg) => {
                    has_component = true;
                    if Self::is_protected_name(&seg.to_string_lossy()) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        if !has_component || self.excluded.iter().any(|ex| rel.starts_with(ex)) {
            return false;
        }
        if is_dir && self.is_held_dir(rel, disk) {
            return false;
        }
        if self.is_ignored_path(rel, disk, is_dir) {
            return false;
        }
        true
    }
}

#[derive(Clone, Debug)]
struct CachedCimd {
    client: OAuthClient,
    fetched_at: Instant,
}

struct ServerState {
    paths: McpPaths,
    config: McpConfig,
    /// Pending CSRF tokens for `/oauth/authorize` form submissions `(token, expires_at)`.
    csrf: Mutex<VecDeque<(String, u64)>>,
    /// Sliding-window failed auth timestamps for brute-force protection.
    auth_failures: Mutex<VecDeque<Instant>>,
    /// Sliding-window timestamps for `/oauth/register` rate limiting.
    dcr_requests: Mutex<VecDeque<Instant>>,
    /// Bounded in-memory cache of fetched HTTPS CIMD client documents (never persisted to `state.json`).
    cimd_cache: Mutex<HashMap<String, CachedCimd>>,
    /// In-process serialization paired with `mcp/state.lock` (`flock`) for `state.json`.
    store_lock: Mutex<()>,
    /// Cached synced-folder roots from `omacloud status --json`.
    sandbox: Mutex<Option<Sandbox>>,
    /// Optional override for tests (skips calling `omacloud` subprocess).
    test_sandbox: Option<Sandbox>,
}

impl ServerState {
    fn lock_state(&self) -> Result<(MutexGuard<'_, ()>, StateLock)> {
        let mem = lock_unpoisoned(&self.store_lock);
        let file = lock_state_file(&self.paths)?;
        Ok((mem, file))
    }

    fn resolve_sandbox(&self) -> Result<Sandbox> {
        if let Some(fixed) = &self.test_sandbox {
            return Ok(fixed.clone());
        }
        {
            let guard = lock_unpoisoned(&self.sandbox);
            if let Some(sb) = guard.as_ref()
                && sb.loaded_at.elapsed() < Duration::from_secs(10)
            {
                let cur_user = self.paths.ignore_file().as_deref().and_then(path_stamp);
                let cur_folder = sb
                    .folder_root
                    .as_deref()
                    .map(|r| r.join(".omacloudignore"))
                    .as_deref()
                    .and_then(path_stamp);
                if sb.ignore_stamps == (cur_user, cur_folder) {
                    return Ok(sb.clone());
                }
            }
        }
        let data = self.run_self_json(&["status"])?;
        let mut synced = BTreeMap::new();
        if let Some(arr) = data["folders"]["synced"].as_array() {
            for f in arr {
                if let (Some(name), Some(path)) = (f["name"].as_str(), f["path"].as_str()) {
                    _ = synced.insert(name.to_string(), PathBuf::from(path));
                }
            }
        }
        let folder_root = data["folder"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| synced.values().next().and_then(|p| p.parent()).map(Path::to_path_buf));
        let mut excluded: Vec<PathBuf> = data["folders"]["excluded"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(PathBuf::from))
            .collect();
        let mut include_held = HashSet::new();
        if let Some(held) = data["folders"]["held"].as_array() {
            for h in held {
                if let Some(name) = h["name"].as_str() {
                    match h["syncing"].as_bool() {
                        Some(false) => excluded.push(PathBuf::from(name)),
                        Some(true) => {
                            _ = include_held.insert(PathBuf::from(name));
                        }
                        None => {}
                    }
                }
            }
        }
        let (ignores, ignore_stamps) = Sandbox::load_ignores(&self.paths, folder_root.as_deref())?;
        let sb = Sandbox {
            folder_root,
            synced,
            excluded,
            include_held,
            ignores,
            ignore_stamps,
            loaded_at: Instant::now(),
        };
        *lock_unpoisoned(&self.sandbox) = Some(sb.clone());
        Ok(sb)
    }

    fn run_self_json(&self, args: &[&str]) -> Result<Value> {
        let exe = std::env::current_exe().context("locating omacloud binary")?;
        let mut cmd = Command::new(exe);
        if let Some(cfg) = &self.paths.omacloud_config {
            cmd.arg("--config").arg(cfg);
        }
        cmd.arg("--json").args(args);
        cmd.stdin(Stdio::null());
        let out = cmd.output().context("running omacloud")?;
        if !out.status.success() {
            let err_text = String::from_utf8_lossy(&out.stderr);
            if let Ok(v) = serde_json::from_str::<Value>(err_text.trim())
                && let Some(msg) = v["error"]["message"].as_str()
            {
                bail!("{msg}");
            }
            bail!("omacloud failed: {}", err_text.trim());
        }
        let v: Value = serde_json::from_slice(&out.stdout).context("parsing omacloud output")?;
        Ok(v["data"].clone())
    }

    /// Resolve a user-supplied relative path (e.g. `Documents/notes.md`) inside the synced sandbox.
    /// Rejects `..`, absolute paths, hidden segments (`.ssh`, `.omacloud`, `.git`), `*.nosync` names,
    /// excluded subfolders, `.nosync`-held directories, `omacloud_core` ignore rules
    /// (`~/.config/omacloud/ignore` and `.omacloudignore`), and any symlink along the path.
    fn resolve_path(&self, raw: &str, require_inside_folder: bool) -> Result<(String, PathBuf, PathBuf)> {
        self.resolve_path_with(raw, require_inside_folder, false)
    }

    fn resolve_path_with(
        &self,
        raw: &str,
        require_inside_folder: bool,
        expect_dir: bool,
    ) -> Result<(String, PathBuf, PathBuf)> {
        let trimmed = raw.trim().trim_start_matches("~/").trim_matches('/');
        ensure!(!trimmed.is_empty(), "path is required");
        let rel = Path::new(trimmed);
        let mut parts: Vec<String> = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(seg) => {
                    let s = seg.to_string_lossy();
                    ensure!(
                        !Sandbox::is_protected_name(&s),
                        "hidden or local-only path component: {s}"
                    );
                    parts.push(s.into_owned());
                }
                _ => bail!("path must be relative and stay inside a synced folder"),
            }
        }
        if require_inside_folder {
            ensure!(
                parts.len() >= 2,
                "cannot modify a top-level synced folder root; specify a path inside a folder"
            );
        }
        let sb = self.resolve_sandbox()?;
        let root_name = &parts[0];
        let root_disk = sb
            .synced
            .get(root_name)
            .ok_or_else(|| anyhow!("folder `{root_name}` is not synced on this computer"))?
            .clone();
        let clean_rel = PathBuf::from(parts.join("/"));
        for ex in &sb.excluded {
            ensure!(
                !clean_rel.starts_with(ex),
                "path `{}` is in an excluded subfolder",
                clean_rel.display()
            );
        }
        let mut cur_rel = PathBuf::from(root_name);
        let mut cur = root_disk.clone();
        ensure!(
            !sb.is_held_dir(&cur_rel, &cur),
            "folder `{root_name}` is held out by `.nosync`"
        );
        let mut target_is_dir = expect_dir || parts.len() == 1;
        for seg in &parts[1..] {
            cur_rel.push(seg);
            cur.push(seg);
            if let Ok(meta) = fs::symlink_metadata(&cur) {
                if meta.file_type().is_symlink() {
                    bail!("refusing to follow symlink `{}`", clean_rel.display());
                }
                if meta.is_dir() && sb.is_held_dir(&cur_rel, &cur) {
                    bail!("path `{}` is inside a `.nosync`-held folder", clean_rel.display());
                }
                if cur_rel == clean_rel && meta.is_dir() {
                    target_is_dir = true;
                }
            }
        }
        ensure!(
            !sb.is_ignored_path(&clean_rel, &cur, target_is_dir),
            "path `{}` is ignored by Omacloud ignore rules",
            clean_rel.display()
        );
        Ok((clean_rel.display().to_string(), root_disk, cur))
    }

    fn verify_owner_secret(&self, input: &str) -> Result<bool> {
        // Rate-limit failed auth attempts: max 5 failures per 60 seconds.
        let now_inst = Instant::now();
        {
            let mut fails = lock_unpoisoned(&self.auth_failures);
            while fails
                .front()
                .is_some_and(|t| now_inst.duration_since(*t) > Duration::from_secs(60))
            {
                _ = fails.pop_front();
            }
            if fails.len() >= 5 {
                bail!("too many failed attempts — wait a minute and try again");
            }
        }
        if !self.config.pass_hash.is_empty() {
            let computed = hash_secret(&self.config.pass_salt, input);
            if ct_eq(&computed, &self.config.pass_hash) {
                return Ok(true);
            }
        }
        // Also check single-use 10-minute pairing codes (`omacloud mcp pair`).
        let _lock = self.lock_state()?;
        let mut state = load_state(&self.paths)?;
        let now = unix_now();
        state.pair_codes.retain(|p| p.expires_at > now);
        let cand_hash = sha256_hex(normalize_code(input).as_bytes());
        if let Some(pos) = state.pair_codes.iter().position(|p| ct_eq(&p.hash, &cand_hash)) {
            _ = state.pair_codes.remove(pos);
            save_state(&self.paths, &state)?;
            return Ok(true);
        }
        lock_unpoisoned(&self.auth_failures).push_back(now_inst);
        Ok(false)
    }

    fn check_dcr_rate_limit(&self) -> bool {
        let now = Instant::now();
        let mut reqs = lock_unpoisoned(&self.dcr_requests);
        while reqs.front().is_some_and(|t| now.duration_since(*t) > DCR_WINDOW) {
            _ = reqs.pop_front();
        }
        if reqs.len() >= MAX_DCR_PER_WINDOW {
            return false;
        }
        reqs.push_back(now);
        true
    }

    fn issue_csrf(&self) -> String {
        let token = loopback::random_url_safe(24);
        let now = unix_now();
        let mut queue = lock_unpoisoned(&self.csrf);
        queue.retain(|(_, exp)| *exp > now);
        while queue.len() >= MAX_CSRF_TOKENS {
            _ = queue.pop_front();
        }
        queue.push_back((token.clone(), now + CSRF_TTL));
        token
    }

    fn consume_csrf(&self, token: &str) -> bool {
        let now = unix_now();
        let mut queue = lock_unpoisoned(&self.csrf);
        queue.retain(|(_, exp)| *exp > now);
        if let Some(pos) = queue.iter().position(|(t, _)| ct_eq(t, token)) {
            let (_, exp) = queue.remove(pos).unwrap();
            exp > now
        } else {
            false
        }
    }
}

/// Start the Streamable HTTP + OAuth 2.1 MCP server and block until interrupted.
pub fn serve(
    paths: McpPaths,
    bind_override: Option<String>,
    public_url_override: Option<String>,
    read_only_override: bool,
) -> Result<()> {
    let mut cfg = load_config(&paths)?.ok_or_else(|| {
        fail::setup("mcp_not_initialized", "MCP is not initialized yet")
            .hint("Try: omacloud mcp init --pair-only --enable")
    })?;
    if let Some(b) = bind_override {
        cfg.bind = b;
    }
    if let Some(u) = public_url_override {
        cfg.public_url = Some(u.trim_end_matches('/').to_string());
    }
    if read_only_override {
        cfg.read_only = true;
    }
    let listener = TcpListener::bind(&cfg.bind).with_context(|| format!("listening on {}", cfg.bind))?;
    info!(
        "omacloud MCP listening on http://{} (mode: {})",
        cfg.bind,
        if cfg.read_only { "read-only" } else { "read-write" }
    );
    let state = Arc::new(ServerState {
        paths,
        config: cfg,
        csrf: Mutex::new(VecDeque::new()),
        auth_failures: Mutex::new(VecDeque::new()),
        dcr_requests: Mutex::new(VecDeque::new()),
        cimd_cache: Mutex::new(HashMap::new()),
        store_lock: Mutex::new(()),
        sandbox: Mutex::new(None),
        test_sandbox: None,
    });
    run_listener(listener, state)
}

struct ActiveGuard(Arc<AtomicUsize>);

impl ActiveGuard {
    fn try_acquire(counter: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        let mut cur = counter.load(Ordering::Acquire);
        loop {
            if cur >= limit {
                return None;
            }
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(Self(counter.clone())),
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Write a 503 overload response without ever stalling the accept thread.
fn write_busy(mut stream: TcpStream) {
    _ = stream.set_write_timeout(Some(BUSY_WRITE_TIMEOUT));
    _ = stream.set_nonblocking(true);
    let body = b"server busy\n";
    let resp = format!(
        "HTTP/1.1 503 Service Unavailable\r\ncontent-length: {}\r\nconnection: close\r\n\
         content-type: text/plain; charset=utf-8\r\nx-content-type-options: nosniff\r\n\r\n",
        body.len()
    );
    let mut buf = Vec::with_capacity(resp.len() + body.len());
    buf.extend_from_slice(resp.as_bytes());
    buf.extend_from_slice(body);
    _ = stream.write_all(&buf);
}

/// Once a package upgrade has replaced this binary, exit between requests with
/// the status the unit restarts on, into the new version.
fn exit_when_upgraded(active: Arc<AtomicUsize>) -> Result<()> {
    let Some(exe) = crate::daemon::Exe::running() else {
        return Ok(());
    };
    std::thread::Builder::new().spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(5));
            if exe.replaced() && active.load(Ordering::Acquire) == 0 {
                info!("omacloud was upgraded; restarting into the new version");
                std::process::exit(crate::daemon::UPGRADED);
            }
        }
    })?;
    Ok(())
}

fn run_listener(listener: TcpListener, state: Arc<ServerState>) -> Result<()> {
    let active = Arc::new(AtomicUsize::new(0));
    exit_when_upgraded(active.clone())?;
    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(s) => s,
            Err(e) => {
                warn!("accept error: {e}");
                continue;
            }
        };
        let Some(guard) = ActiveGuard::try_acquire(&active, MAX_CONCURRENT_CONNS) else {
            write_busy(stream);
            continue;
        };
        let st = state.clone();
        if let Err(e) = std::thread::Builder::new().spawn(move || {
            let _guard = guard;
            handle_connection(stream, &st);
        }) {
            warn!("spawning connection handler failed: {e}");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency HTTP/1.1 parser & response writer
// ---------------------------------------------------------------------------

struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    fn public_origin(&self, cfg: &McpConfig) -> String {
        if let Some(explicit) = &cfg.public_url {
            return explicit.trim_end_matches('/').to_string();
        }
        let raw_host = self
            .header("x-forwarded-host")
            .or_else(|| self.header("host"))
            .unwrap_or(&cfg.bind)
            .split(',')
            .next()
            .unwrap_or(&cfg.bind)
            .trim();
        let host = if !raw_host.is_empty()
            && raw_host.len() <= 253
            && raw_host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
        {
            raw_host
        } else {
            &cfg.bind
        };
        let proto = self
            .header("x-forwarded-proto")
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|p| matches!(*p, "http" | "https"))
            .unwrap_or_else(|| {
                if host.starts_with("127.0.0.1") || host.starts_with("localhost") || host.starts_with("[::1]") {
                    "http"
                } else {
                    "https"
                }
            });
        format!("{proto}://{host}")
    }
}

struct HttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn new(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: vec![
                ("content-type".into(), content_type.into()),
                ("x-content-type-options".into(), "nosniff".into()),
            ],
            body: body.into(),
        }
    }

    fn text(status: u16, body: &str) -> Self {
        Self::new(status, "text/plain; charset=utf-8", body.as_bytes().to_vec())
    }

    fn json(status: u16, value: &Value) -> Self {
        let mut r = Self::new(
            status,
            "application/json; charset=utf-8",
            serde_json::to_vec(value).unwrap_or_default(),
        );
        r.header("cache-control", "no-store");
        r.with_cors()
    }

    fn html(status: u16, body: String) -> Self {
        let mut r = Self::new(status, "text/html; charset=utf-8", body.into_bytes());
        r.header("cache-control", "no-store");
        r.header("x-frame-options", "DENY");
        r.header("referrer-policy", "no-referrer");
        r.header(
            "content-security-policy",
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self' https: http://127.0.0.1:* http://localhost:*; frame-ancestors 'none'",
        );
        r
    }

    fn empty(status: u16) -> Self {
        Self {
            status,
            headers: vec![("x-content-type-options".into(), "nosniff".into())],
            body: Vec::new(),
        }
    }

    fn header(&mut self, k: &str, v: impl Into<String>) {
        self.headers.push((k.to_string(), v.into()));
    }

    fn with_cors(mut self) -> Self {
        self.header("access-control-allow-origin", "*");
        self.header("access-control-allow-methods", "GET, POST, DELETE, OPTIONS");
        self.header(
            "access-control-allow-headers",
            "Authorization, Content-Type, Accept, MCP-Protocol-Version, Mcp-Session-Id",
        );
        self.header("access-control-expose-headers", "WWW-Authenticate, Mcp-Session-Id");
        self
    }
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

enum HttpReadError {
    BadRequest(String),
    PayloadTooLarge(String),
    HeaderFieldsTooLarge(String),
    Io(std::io::Error),
}

enum LineError {
    TooLong,
    InvalidUtf8,
    Io(std::io::Error),
}

/// Read one `\n`-terminated line up to `max_bytes` without ever buffering more than `max_bytes`.
fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<Option<String>, LineError> {
    let mut buf = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(LineError::Io(e)),
        };
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return String::from_utf8(buf).map(Some).map_err(|_| LineError::InvalidUtf8);
        }
        let (take, done) = match available.iter().position(|&b| b == b'\n') {
            Some(at) => (at + 1, true),
            None => (available.len(), false),
        };
        if buf.len() + take > max_bytes {
            return Err(LineError::TooLong);
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        if done {
            return String::from_utf8(buf).map(Some).map_err(|_| LineError::InvalidUtf8);
        }
    }
}

fn read_http_request(stream: &TcpStream) -> Result<Option<HttpRequest>, HttpReadError> {
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .map_err(HttpReadError::Io)?;
    stream
        .set_write_timeout(Some(Duration::from_secs(15)))
        .map_err(HttpReadError::Io)?;
    let mut reader = BufReader::new(stream);

    let Some(req_line) = (match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
        Ok(line) => line,
        Err(LineError::TooLong) => {
            return Err(HttpReadError::HeaderFieldsTooLarge("request line too large".into()));
        }
        Err(LineError::InvalidUtf8) => {
            return Err(HttpReadError::BadRequest("invalid UTF-8 in request line".into()));
        }
        Err(LineError::Io(e)) => return Err(HttpReadError::Io(e)),
    }) else {
        return Ok(None);
    };
    let mut total_head_bytes = req_line.len();
    let mut parts = req_line.trim_end_matches(['\r', '\n']).split_whitespace();
    let Some(method_raw) = parts.next() else {
        return Err(HttpReadError::BadRequest("missing HTTP method".into()));
    };
    let Some(target) = parts.next() else {
        return Err(HttpReadError::BadRequest("missing request target".into()));
    };
    let method = method_raw.to_uppercase();
    let (path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q),
        None => (target.to_string(), ""),
    };
    let query = parse_form(raw_query);

    let mut headers = HashMap::new();
    let mut header_count = 0usize;
    let mut content_length: Option<usize> = None;
    let mut seen_te = false;
    loop {
        let remaining_head = MAX_HEADERS_BYTES.saturating_sub(total_head_bytes);
        if remaining_head == 0 {
            return Err(HttpReadError::HeaderFieldsTooLarge("headers too large".into()));
        }
        let line_cap = MAX_LINE_BYTES.min(remaining_head);
        let line = match read_bounded_line(&mut reader, line_cap) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(LineError::TooLong) => {
                return Err(HttpReadError::HeaderFieldsTooLarge("headers too large".into()));
            }
            Err(LineError::InvalidUtf8) => {
                return Err(HttpReadError::BadRequest("invalid UTF-8 in headers".into()));
            }
            Err(LineError::Io(e)) => return Err(HttpReadError::Io(e)),
        };
        total_head_bytes += line.len();
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        header_count += 1;
        if header_count > MAX_HEADERS_COUNT {
            return Err(HttpReadError::HeaderFieldsTooLarge("too many headers".into()));
        }
        let Some((k, v)) = trimmed.split_once(':') else {
            return Err(HttpReadError::BadRequest("malformed header".into()));
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().to_string();
        if key == "content-length" {
            let parsed = val
                .parse::<usize>()
                .map_err(|_| HttpReadError::BadRequest("invalid content-length".into()))?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(HttpReadError::BadRequest("conflicting content-length headers".into()));
            }
            content_length = Some(parsed);
        } else if key == "transfer-encoding" {
            if seen_te {
                return Err(HttpReadError::BadRequest("duplicate transfer-encoding header".into()));
            }
            seen_te = true;
        }
        _ = headers.insert(key, val);
    }

    let max_body = if path == "/mcp" {
        MAX_BODY_BYTES
    } else {
        MAX_OAUTH_BODY_BYTES
    };
    let te = headers.get("transfer-encoding").map(|v| v.to_ascii_lowercase());
    let is_chunked = match te.as_deref() {
        Some(v) if v.contains("chunked") => {
            if content_length.is_some() {
                return Err(HttpReadError::BadRequest(
                    "conflicting transfer-encoding and content-length".into(),
                ));
            }
            true
        }
        Some(_) => return Err(HttpReadError::BadRequest("unsupported transfer-encoding".into())),
        None => false,
    };

    let body = if is_chunked {
        let mut out = Vec::new();
        loop {
            let size_line = match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
                Ok(Some(l)) => l,
                Ok(None) => return Err(HttpReadError::BadRequest("truncated chunked body".into())),
                Err(LineError::TooLong) => {
                    return Err(HttpReadError::BadRequest("chunk size line too large".into()));
                }
                Err(LineError::InvalidUtf8) => {
                    return Err(HttpReadError::BadRequest("invalid chunk size line".into()));
                }
                Err(LineError::Io(e)) => return Err(HttpReadError::Io(e)),
            };
            let hex_part = size_line
                .trim_end_matches(['\r', '\n'])
                .split(';')
                .next()
                .unwrap_or("")
                .trim();
            if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(HttpReadError::BadRequest("invalid chunk size".into()));
            }
            let size = usize::from_str_radix(hex_part, 16)
                .map_err(|_| HttpReadError::BadRequest("invalid chunk size".into()))?;
            if size == 0 {
                let mut trailer_bytes = 0usize;
                let mut trailer_lines = 0usize;
                loop {
                    let rem = MAX_HEADERS_BYTES.saturating_sub(trailer_bytes);
                    if rem == 0 {
                        return Err(HttpReadError::HeaderFieldsTooLarge("chunk trailers too large".into()));
                    }
                    match read_bounded_line(&mut reader, MAX_LINE_BYTES.min(rem)) {
                        Ok(Some(t)) => {
                            trailer_bytes += t.len();
                            if t.trim_end_matches(['\r', '\n']).is_empty() {
                                break;
                            }
                            trailer_lines += 1;
                            if trailer_lines > MAX_HEADERS_COUNT {
                                return Err(HttpReadError::HeaderFieldsTooLarge("too many chunk trailers".into()));
                            }
                        }
                        Ok(None) => break,
                        Err(LineError::TooLong) => {
                            return Err(HttpReadError::HeaderFieldsTooLarge("chunk trailers too large".into()));
                        }
                        Err(LineError::InvalidUtf8) => {
                            return Err(HttpReadError::BadRequest("invalid chunk trailer".into()));
                        }
                        Err(LineError::Io(e)) => return Err(HttpReadError::Io(e)),
                    }
                }
                break;
            }
            if out.len().saturating_add(size) > max_body {
                return Err(HttpReadError::PayloadTooLarge("body too large".into()));
            }
            let before = out.len();
            let got = (&mut reader)
                .take(size as u64)
                .read_to_end(&mut out)
                .map_err(HttpReadError::Io)?;
            if got != size || out.len() != before + size {
                return Err(HttpReadError::BadRequest("truncated chunk data".into()));
            }
            let mut crlf = [0u8; 2];
            reader
                .read_exact(&mut crlf)
                .map_err(|_| HttpReadError::BadRequest("missing chunk terminator".into()))?;
            if crlf != *b"\r\n" {
                return Err(HttpReadError::BadRequest("invalid chunk terminator".into()));
            }
        }
        out
    } else if let Some(len) = content_length {
        if len > max_body {
            return Err(HttpReadError::PayloadTooLarge("body too large".into()));
        }
        let mut buf = Vec::with_capacity(len.min(64 * 1024));
        let got = (&mut reader)
            .take(len as u64)
            .read_to_end(&mut buf)
            .map_err(HttpReadError::Io)?;
        if got != len {
            return Err(HttpReadError::BadRequest("incomplete request body".into()));
        }
        buf
    } else {
        Vec::new()
    };

    Ok(Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    }))
}

fn write_response(stream: &mut TcpStream, resp: &HttpResponse) {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\ncontent-length: {}\r\nconnection: close\r\n",
        resp.status,
        status_reason(resp.status),
        resp.body.len()
    );
    for (k, v) in &resp.headers {
        let clean_v = v.replace(['\r', '\n'], "");
        head.push_str(&format!("{k}: {clean_v}\r\n"));
    }
    head.push_str("\r\n");
    _ = stream.write_all(head.as_bytes());
    if !resp.body.is_empty() {
        _ = stream.write_all(&resp.body);
    }
    _ = stream.flush();
}

fn handle_connection(mut stream: TcpStream, state: &ServerState) {
    let req = match read_http_request(&stream) {
        Ok(Some(req)) => req,
        Ok(None) => return,
        Err(HttpReadError::HeaderFieldsTooLarge(msg)) => {
            write_response(&mut stream, &HttpResponse::text(431, &format!("{msg}\n")));
            return;
        }
        Err(HttpReadError::PayloadTooLarge(msg)) => {
            write_response(&mut stream, &HttpResponse::text(413, &format!("{msg}\n")));
            return;
        }
        Err(HttpReadError::BadRequest(msg)) => {
            write_response(&mut stream, &HttpResponse::text(400, &format!("{msg}\n")));
            return;
        }
        Err(HttpReadError::Io(e)) => {
            write_response(&mut stream, &HttpResponse::text(400, &format!("{e}\n")));
            return;
        }
    };
    let resp = dispatch(&req, state);
    write_response(&mut stream, &resp);
}

// ---------------------------------------------------------------------------
// URL / Form / HTML helpers
// ---------------------------------------------------------------------------

fn url_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
                    && let Ok(val) = u8::from_str_radix(hex_str, 16)
                {
                    out.push(val);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn url_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn parse_form(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        _ = map.insert(url_decode(k), url_decode(v));
    }
    map
}

fn html_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

// ---------------------------------------------------------------------------
// Router: OAuth 2.1 + PKCE + DCR + CIMD + Streamable HTTP MCP
// ---------------------------------------------------------------------------

fn dispatch(req: &HttpRequest, state: &ServerState) -> HttpResponse {
    if req.method == "OPTIONS" {
        let mut r = HttpResponse::empty(204).with_cors();
        r.header("access-control-max-age", "86400");
        return r;
    }
    let origin = req.public_origin(&state.config);
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/" | "/health") => HttpResponse::json(
            200,
            &json!({
                "service": "omacloud-mcp",
                "ok": true,
                "mcp": format!("{origin}/mcp"),
                "read_only": state.config.read_only,
            }),
        ),
        ("GET", "/.well-known/oauth-protected-resource" | "/.well-known/oauth-protected-resource/mcp") => {
            HttpResponse::json(
                200,
                &json!({
                    "resource": format!("{origin}/mcp"),
                    "authorization_servers": [origin],
                    "bearer_methods_supported": ["header"],
                    "scopes_supported": [MCP_SCOPE],
                    "resource_name": "Omacloud",
                }),
            )
        }
        (
            "GET",
            "/.well-known/oauth-authorization-server"
            | "/.well-known/oauth-authorization-server/mcp"
            | "/.well-known/openid-configuration"
            | "/.well-known/openid-configuration/mcp"
            | "/mcp/.well-known/openid-configuration",
        ) => HttpResponse::json(
            200,
            &json!({
                "issuer": origin,
                "authorization_endpoint": format!("{origin}/oauth/authorize"),
                "token_endpoint": format!("{origin}/oauth/token"),
                "registration_endpoint": format!("{origin}/oauth/register"),
                "response_types_supported": ["code"],
                "response_modes_supported": ["query"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
                "token_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
                "code_challenge_methods_supported": ["S256"],
                "scopes_supported": [MCP_SCOPE],
                "client_id_metadata_document_supported": true,
            }),
        ),
        ("POST", "/oauth/register") => handle_register(req, state),
        ("GET", "/oauth/authorize") => handle_authorize_get(req, state, &origin),
        ("POST", "/oauth/authorize") => handle_authorize_post(req, state, &origin),
        ("POST", "/oauth/token") => handle_token(req, state, &origin),
        ("POST", "/mcp") => handle_mcp_post(req, state, &origin),
        ("GET", "/mcp") => {
            if req
                .header("authorization")
                .is_none_or(|a| !a.to_ascii_lowercase().starts_with("bearer "))
            {
                let mut r = HttpResponse::json(
                    401,
                    &json!({ "error": "unauthorized", "error_description": "OAuth Bearer token required." }),
                )
                .with_cors();
                r.header(
                    "www-authenticate",
                    format!("Bearer resource_metadata=\"{origin}/.well-known/oauth-protected-resource\", scope=\"{MCP_SCOPE}\""),
                );
                return r;
            }
            let mut r = HttpResponse::text(405, "Use POST for Streamable HTTP MCP requests.\n").with_cors();
            r.header("allow", "POST, DELETE, OPTIONS");
            r
        }
        ("DELETE", "/mcp") => HttpResponse::empty(204).with_cors(),
        _ => HttpResponse::text(404, "Not found\n"),
    }
}

fn is_allowed_redirect_uri(uri: &str) -> bool {
    let Ok(u) = omacloud_core::http::Url::parse(uri) else {
        return false;
    };
    if u.fragment().is_some() {
        return false;
    }
    match u.scheme() {
        "https" => u.host_str().is_some_and(|h| !h.is_empty()),
        "http" => matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")),
        "claude" | "cursor" | "antigravity" | "codex" | "gemini" => true,
        _ => false,
    }
}

/// RFC 8252 §7.3: loopback `http://127.0.0.1/...`, `http://localhost/...`, and `http://[::1]/...`
/// redirect URIs registered without an explicit port match any ephemeral loopback port at runtime.
fn redirect_uri_matches(registered: &str, requested: &str) -> bool {
    if registered == requested {
        return true;
    }
    let (Ok(a), Ok(b)) = (
        omacloud_core::http::Url::parse(registered),
        omacloud_core::http::Url::parse(requested),
    ) else {
        return false;
    };
    let is_loopback = |u: &omacloud_core::http::Url| {
        u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    };
    is_loopback(&a)
        && is_loopback(&b)
        && a.host_str() == b.host_str()
        && a.path() == b.path()
        && a.query() == b.query()
        && b.fragment().is_none()
        && (a.port().is_none() || a.port() == b.port())
}

/// RFC 8707 Resource Indicators: optional `resource` must match this MCP server when provided.
fn allowed_resource_param(raw: Option<&str>, origin: &str) -> bool {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let norm = raw.trim_end_matches('/');
    let base = origin.trim_end_matches('/');
    norm == format!("{base}/mcp") || norm == base
}

fn infer_client_name(redirect_uri: &str) -> String {
    let Ok(u) = omacloud_core::http::Url::parse(redirect_uri) else {
        return "AI Client".to_string();
    };
    let host = u.host_str().unwrap_or_default().to_ascii_lowercase();
    if host.contains("gemini") || host.contains("google") {
        "Gemini".into()
    } else if host.contains("claude") || host.contains("anthropic") || u.scheme() == "claude" {
        "Claude".into()
    } else if host.contains("chatgpt") || host.contains("openai") || u.scheme() == "codex" {
        "ChatGPT".into()
    } else if u.scheme() == "antigravity" {
        "Antigravity".into()
    } else if u.scheme() == "cursor" {
        "Cursor".into()
    } else if !host.is_empty() {
        host
    } else {
        "AI Client".into()
    }
}

fn oauth_error(status: u16, err: &str, desc: &str) -> HttpResponse {
    HttpResponse::json(status, &json!({ "error": err, "error_description": desc }))
}

fn client_has_active_grant(st: &McpState, client_id: &str, now: u64) -> bool {
    st.codes.iter().any(|c| c.client_id == client_id && c.expires_at > now)
        || st.tokens.iter().any(|t| {
            t.client_id == client_id
                && (t.access_expires_at > now || (t.refresh_hash.is_some() && t.refresh_expires_at > now))
        })
}

fn handle_register(req: &HttpRequest, state: &ServerState) -> HttpResponse {
    if !state.check_dcr_rate_limit() {
        let mut r = oauth_error(
            429,
            "too_many_requests",
            "Too many client registrations — wait a minute and try again.",
        );
        r.header("retry-after", "60");
        return r;
    }
    let Ok(body) = serde_json::from_slice::<Value>(&req.body) else {
        return oauth_error(400, "invalid_client_metadata", "Expected JSON body.");
    };
    let Some(uris_raw) = body["redirect_uris"].as_array() else {
        return oauth_error(400, "invalid_client_metadata", "Provide redirect_uris.");
    };
    let redirect_uris: Vec<String> = uris_raw
        .iter()
        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect();
    if redirect_uris.is_empty() || redirect_uris.len() > 10 || !redirect_uris.iter().all(|u| is_allowed_redirect_uri(u))
    {
        return oauth_error(
            400,
            "invalid_redirect_uri",
            "Redirect URIs must use https, localhost http, or a supported desktop app scheme.",
        );
    }
    let client_name = body["client_name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(80).collect::<String>())
        .unwrap_or_else(|| infer_client_name(&redirect_uris[0]));
    let method = match body["token_endpoint_auth_method"].as_str() {
        Some("client_secret_post") => "client_secret_post",
        Some("client_secret_basic") => "client_secret_basic",
        _ => "none",
    };
    let client_id = format!("omc_client_{}", loopback::random_url_safe(18));
    let secret = (method != "none").then(|| format!("omc_sec_{}", loopback::random_url_safe(24)));
    let now = unix_now();
    let rec = OAuthClient {
        client_id: client_id.clone(),
        client_name: client_name.clone(),
        redirect_uris: redirect_uris.clone(),
        token_endpoint_auth_method: method.to_string(),
        client_secret_hash: secret.as_deref().map(|s| sha256_hex(s.as_bytes())),
        created_at: now,
    };
    {
        let _lock = match state.lock_state() {
            Ok(l) => l,
            Err(e) => return oauth_error(500, "server_error", &e.to_string()),
        };
        let mut st = match load_state(&state.paths) {
            Ok(s) => s,
            Err(e) => return oauth_error(500, "server_error", &e.to_string()),
        };
        st.codes.retain(|c| c.expires_at > now);
        while st.clients.len() >= MAX_DCR_CLIENTS {
            // Never evict a client with active authorization codes or tokens.
            let Some(evict_pos) = st
                .clients
                .iter()
                .position(|c| !client_has_active_grant(&st, &c.client_id, now))
            else {
                return oauth_error(
                    429,
                    "too_many_requests",
                    "Client registration limit reached with active sessions.",
                );
            };
            _ = st.clients.remove(evict_pos);
        }
        st.clients.push(rec);
        if let Err(e) = save_state(&state.paths, &st) {
            return oauth_error(500, "server_error", &e.to_string());
        }
    }
    let mut out = json!({
        "client_id": client_id,
        "client_id_issued_at": now,
        "client_name": client_name,
        "redirect_uris": redirect_uris,
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": method,
    });
    if let Some(sec) = secret {
        out["client_secret"] = json!(sec);
        out["client_secret_expires_at"] = json!(0);
    }
    HttpResponse::json(201, &out)
}

fn is_global_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0 // 0.0.0.0/8 unspecified / "this network"
        || ip.is_private() // 10/8, 172.16/12, 192.168/16
        || ip.is_loopback() // 127/8
        || ip.is_link_local() // 169.254/16
        || ip.is_broadcast()
        || ip.is_documentation() // 192.0.2/24, 198.51.100/24, 203.0.113/24
        || ip.is_multicast() // 224/4
        || (a == 100 && (b & 0xc0) == 64) // 100.64.0.0/10 CGNAT / Tailscale
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 IETF protocol assignments
        || (a == 192 && b == 88 && c == 99) // 192.88.99.0/24 deprecated 6to4
        || (a == 198 && matches!(b, 18 | 19)) // 198.18.0.0/15 benchmarking
        || a >= 240) // 240.0.0.0/4 reserved
}

fn is_global_v6(ip: Ipv6Addr) -> bool {
    let [s0, s1, ..] = ip.segments();
    // Only IANA Global Unicast (2000::/3) is globally routable; this excludes
    // ::, ::1, ::ffff:0:0/96 (IPv4-mapped), 64:ff9b::/96 (NAT64), 100::/64,
    // fc00::/7 (ULA), fe80::/10 (link-local), fec0::/10 (site-local), ff00::/8 (multicast).
    if (s0 & 0xe000) != 0x2000 {
        return false;
    }
    // Exclude non-global sub-allocations inside 2000::/3.
    !((s0 == 0x2001 && s1 < 0x0200) // 2001::/23 (Teredo, benchmarking, ORCHID)
        || (s0 == 0x2001 && s1 == 0x0db8) // 2001:db8::/32 documentation
        || s0 == 0x2002 // 2002::/16 6to4 (can embed private/loopback IPv4)
        || (s0 == 0x3fff && s1 < 0x1000)) // 3fff::/20 documentation (RFC 9637)
}

fn is_global_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_v4(v4),
        IpAddr::V6(v6) => is_global_v6(v6),
    }
}

fn is_safe_cimd_url(raw: &str) -> bool {
    if !raw.starts_with("https://") || raw.len() > 512 {
        return false;
    }
    let after_scheme = &raw["https://".len()..];
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    let Ok(u) = omacloud_core::http::Url::parse(raw) else {
        return false;
    };
    if u.scheme() != "https" || u.fragment().is_some() || u.path().len() <= 1 {
        return false;
    }
    let Some(connect_host) = u.connect_host() else {
        return false;
    };
    let lower = connect_host.to_ascii_lowercase();
    let trimmed = lower.trim_end_matches('.');
    if trimmed.is_empty()
        || trimmed == "localhost"
        || trimmed.ends_with(".localhost")
        || trimmed.ends_with(".local")
        || trimmed.ends_with(".internal")
        || trimmed.ends_with(".home.arpa")
    {
        return false;
    }
    if let Ok(ip) = connect_host.parse::<IpAddr>() {
        return is_global_ip(ip);
    }
    true
}

fn resolve_cimd_addrs_global(url: &omacloud_core::http::Url) -> bool {
    let (Some(host), Some(port)) = (url.connect_host(), url.effective_port()) else {
        return false;
    };
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    let mut saw_any = false;
    for addr in addrs {
        saw_any = true;
        if !is_global_ip(addr.ip()) {
            return false;
        }
    }
    saw_any
}

fn cache_cimd_client(state: &ServerState, rec: OAuthClient) {
    let now = Instant::now();
    let mut cache = lock_unpoisoned(&state.cimd_cache);
    cache.retain(|_, v| now.duration_since(v.fetched_at) < CIMD_CACHE_TTL);
    if !cache.contains_key(&rec.client_id)
        && cache.len() >= MAX_CIMD_CACHE
        && let Some(oldest_key) = cache.iter().min_by_key(|(_, v)| v.fetched_at).map(|(k, _)| k.clone())
    {
        _ = cache.remove(&oldest_key);
    }
    _ = cache.insert(
        rec.client_id.clone(),
        CachedCimd {
            client: rec,
            fetched_at: now,
        },
    );
}

/// Resolve an OAuth client from local DCR store or HTTPS Client ID Metadata Document (CIMD).
fn resolve_oauth_client(state: &ServerState, client_id: &str) -> Result<Option<OAuthClient>> {
    {
        let _lock = state.lock_state()?;
        let st = load_state(&state.paths)?;
        if let Some(c) = st.clients.into_iter().find(|c| c.client_id == client_id) {
            return Ok(Some(c));
        }
    }
    {
        let now = Instant::now();
        let mut cache = lock_unpoisoned(&state.cimd_cache);
        cache.retain(|_, v| now.duration_since(v.fetched_at) < CIMD_CACHE_TTL);
        if let Some(cached) = cache.get(client_id) {
            return Ok(Some(cached.client.clone()));
        }
    }
    if !is_safe_cimd_url(client_id) {
        return Ok(None);
    }
    let Ok(parsed) = omacloud_core::http::Url::parse(client_id) else {
        return Ok(None);
    };
    if !resolve_cimd_addrs_global(&parsed) {
        return Ok(None);
    }
    let client = loopback::http_client(Duration::from_secs(5))?.without_redirects();
    let resp = client.send_stream("GET", client_id, &[], None, None)?;
    if !resp.is_success() {
        return Ok(None);
    }
    if let Some(peer) = resp.peer_addr()
        && !is_global_ip(peer.ip())
    {
        return Ok(None);
    }
    let raw = resp.into_bytes(64 * 1024)?;
    let doc: Value = serde_json::from_slice(&raw)?;
    if doc["client_id"].as_str() != Some(client_id) {
        return Ok(None);
    }
    let uris: Vec<String> = doc["redirect_uris"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .filter(|u| is_allowed_redirect_uri(u))
        .collect();
    if uris.is_empty() || uris.len() > 10 {
        return Ok(None);
    }
    let name = doc["client_name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(80).collect::<String>())
        .unwrap_or_else(|| infer_client_name(&uris[0]));
    let rec = OAuthClient {
        client_id: client_id.to_string(),
        client_name: name,
        redirect_uris: uris,
        token_endpoint_auth_method: "none".to_string(),
        client_secret_hash: None,
        created_at: unix_now(),
    };
    cache_cimd_client(state, rec.clone());
    Ok(Some(rec))
}

fn valid_pkce_challenge(ch: &str) -> bool {
    (43..=128).contains(&ch.len()) && ch.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

struct AuthorizeView<'a> {
    client_name: &'a str,
    redirect_uri: &'a str,
    client_id: &'a str,
    code_challenge: &'a str,
    state_param: &'a str,
    scope: &'a str,
    csrf: &'a str,
    read_only: bool,
    pair_only: bool,
    error_msg: Option<&'a str>,
}

fn render_authorize_page(v: &AuthorizeView<'_>) -> String {
    let perms = if v.read_only {
        "Read and search your synced Omacloud folders, status, and version history (read-only)."
    } else {
        "Read, search, create, edit, rename, delete, and restore files inside your synced Omacloud folders. Secrets, SSH/GPG keys, and hidden files are always blocked."
    };
    let prompt_label = if v.pair_only {
        "One-time pairing code (run <code>omacloud mcp pair</code> on your computer)"
    } else {
        "Access code or one-time pairing code (<code>omacloud mcp pair</code>)"
    };
    let err_html = v
        .error_msg
        .map(|m| format!("<p class=\"err\">{}</p>", html_escape(m)))
        .unwrap_or_default();
    let host = omacloud_core::http::Url::parse(v.redirect_uri)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| v.redirect_uri.to_string());
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Allow {} — Omacloud</title>\
         <style>\
         :root{{color-scheme:dark;--bg:#050609;--card:#0c0f16;--line:rgba(255,255,255,.12);--ink:#eef0f5;--soft:#8d93a3;--accent:#7aa2f7;--err:#f7768e}}\
         *{{box-sizing:border-box}}body{{margin:0;min-height:100dvh;display:grid;place-items:center;padding:1.25rem;background:var(--bg);color:var(--ink);font:15px/1.5 system-ui,sans-serif}}\
         .card{{width:min(100%,26rem);padding:1.5rem;background:var(--card);border:1px solid var(--line);border-radius:1rem}}\
         h1{{margin:0 0 .35rem;font-size:1.15rem;font-weight:600}}p{{margin:.4rem 0;color:var(--soft);font-size:.9rem}}\
         .host{{font-family:ui-monospace,monospace;font-size:.8rem;color:var(--ink)}}\
         .err{{color:var(--err);font-weight:500}}label{{display:grid;gap:.35rem;margin:1rem 0;font-size:.85rem;color:var(--soft)}}\
         input{{width:100%;padding:.65rem .75rem;border-radius:.6rem;border:1px solid var(--line);background:var(--bg);color:var(--ink);font:16px ui-monospace,monospace}}\
         input:focus{{outline:none;border-color:var(--accent)}}\
         .row{{display:flex;gap:.65rem;margin-top:1rem}}button{{flex:1;height:2.5rem;border-radius:999px;border:1px solid var(--line);background:none;color:var(--ink);font:500 .9rem system-ui,sans-serif;cursor:pointer}}\
         .primary{{background:var(--ink);color:var(--bg);border-color:transparent}}\
         </style></head><body><form class=\"card\" method=\"POST\" action=\"/oauth/authorize\">\
         <h1>Allow {} to access Omacloud?</h1>\
         <p class=\"host\">Redirect: {}</p>\
         <p>{}</p>{err_html}\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <input type=\"hidden\" name=\"client_id\" value=\"{}\">\
         <input type=\"hidden\" name=\"redirect_uri\" value=\"{}\">\
         <input type=\"hidden\" name=\"code_challenge\" value=\"{}\">\
         <input type=\"hidden\" name=\"state\" value=\"{}\">\
         <input type=\"hidden\" name=\"scope\" value=\"{}\">\
         <label>{prompt_label}\
         <input name=\"passphrase\" type=\"password\" autocomplete=\"off\" autofocus required placeholder=\"XXXX-XXXX\"></label>\
         <div class=\"row\"><button type=\"submit\" name=\"decision\" value=\"deny\" formnovalidate>Deny</button>\
         <button type=\"submit\" name=\"decision\" value=\"allow\" class=\"primary\">Allow</button></div>\
         </form></body></html>",
        html_escape(v.client_name),
        html_escape(v.client_name),
        html_escape(&host),
        html_escape(perms),
        html_escape(v.csrf),
        html_escape(v.client_id),
        html_escape(v.redirect_uri),
        html_escape(v.code_challenge),
        html_escape(v.state_param),
        html_escape(v.scope),
    )
}

fn validate_authorize_params(
    params: &HashMap<String, String>,
    state: &ServerState,
    origin: &str,
) -> Result<(OAuthClient, String, String, String, String), HttpResponse> {
    let client_id = params.get("client_id").map(String::as_str).unwrap_or("");
    let redirect_uri = params.get("redirect_uri").map(String::as_str).unwrap_or("");
    let response_type = params.get("response_type").map(String::as_str).unwrap_or("code");
    let code_challenge = params.get("code_challenge").map(String::as_str).unwrap_or("");
    let method = params
        .get("code_challenge_method")
        .map(String::as_str)
        .unwrap_or("S256");
    let state_param = params.get("state").cloned().unwrap_or_default();
    let scope = params
        .get("scope")
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| MCP_SCOPE.to_string());

    if !allowed_resource_param(params.get("resource").map(String::as_str), origin) {
        return Err(HttpResponse::text(400, "Unsupported resource indicator.\n"));
    }
    let client = match resolve_oauth_client(state, client_id) {
        Ok(Some(c)) => c,
        _ => return Err(HttpResponse::text(400, "Unknown or invalid client_id.\n")),
    };
    if !client
        .redirect_uris
        .iter()
        .any(|u| redirect_uri_matches(u, redirect_uri))
    {
        return Err(HttpResponse::text(
            400,
            "redirect_uri is not registered for this client.\n",
        ));
    }
    if response_type != "code" {
        return Err(HttpResponse::text(400, "Only response_type=code is supported.\n"));
    }
    if method != "S256" || !valid_pkce_challenge(code_challenge) {
        return Err(HttpResponse::text(400, "PKCE S256 code_challenge is required.\n"));
    }
    Ok((
        client,
        redirect_uri.to_string(),
        code_challenge.to_string(),
        state_param,
        scope,
    ))
}

fn handle_authorize_get(req: &HttpRequest, state: &ServerState, origin: &str) -> HttpResponse {
    let (client, redirect_uri, code_challenge, state_param, scope) =
        match validate_authorize_params(&req.query, state, origin) {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let csrf = state.issue_csrf();
    HttpResponse::html(
        200,
        render_authorize_page(&AuthorizeView {
            client_name: &client.client_name,
            redirect_uri: &redirect_uri,
            client_id: &client.client_id,
            code_challenge: &code_challenge,
            state_param: &state_param,
            scope: &scope,
            csrf: &csrf,
            read_only: state.config.read_only,
            pair_only: state.config.pass_hash.is_empty(),
            error_msg: None,
        }),
    )
}

fn redirect_with_query(base: &str, params: &[(&str, &str)]) -> HttpResponse {
    let sep = if base.contains('?') { '&' } else { '?' };
    let qs = params
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let mut r = HttpResponse::empty(302);
    r.header("location", format!("{base}{sep}{qs}"));
    r.header("cache-control", "no-store");
    r.header("referrer-policy", "no-referrer");
    r
}

fn handle_authorize_post(req: &HttpRequest, state: &ServerState, origin: &str) -> HttpResponse {
    let form = parse_form(&String::from_utf8_lossy(&req.body));
    let (client, redirect_uri, code_challenge, state_param, scope) =
        match validate_authorize_params(&form, state, origin) {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let retry_page = |status: u16, msg: &str| {
        let next_csrf = state.issue_csrf();
        HttpResponse::html(
            status,
            render_authorize_page(&AuthorizeView {
                client_name: &client.client_name,
                redirect_uri: &redirect_uri,
                client_id: &client.client_id,
                code_challenge: &code_challenge,
                state_param: &state_param,
                scope: &scope,
                csrf: &next_csrf,
                read_only: state.config.read_only,
                pair_only: state.config.pass_hash.is_empty(),
                error_msg: Some(msg),
            }),
        )
    };
    let csrf = form.get("csrf").map(String::as_str).unwrap_or("");
    if !state.consume_csrf(csrf) {
        return retry_page(400, "Form expired — please try again.");
    }
    if form.get("decision").map(String::as_str) != Some("allow") {
        return redirect_with_query(&redirect_uri, &[("error", "access_denied"), ("state", &state_param)]);
    }
    let pass = form.get("passphrase").map(String::as_str).unwrap_or("");
    match state.verify_owner_secret(pass) {
        Ok(true) => {}
        Ok(false) => {
            return retry_page(
                403,
                "Wrong access code. Run `omacloud mcp pair` on your computer for a fresh one-time code.",
            );
        }
        Err(e) => {
            return retry_page(429, &e.to_string());
        }
    }

    let raw_code = loopback::random_url_safe(32);
    let now = unix_now();
    {
        let _lock = match state.lock_state() {
            Ok(l) => l,
            Err(e) => return HttpResponse::text(500, &format!("{e}\n")),
        };
        let mut st = match load_state(&state.paths) {
            Ok(s) => s,
            Err(e) => return HttpResponse::text(500, &format!("{e}\n")),
        };
        st.codes.retain(|c| c.expires_at > now);
        st.codes.push(AuthCode {
            code_hash: sha256_hex(raw_code.as_bytes()),
            client_id: client.client_id,
            client_name: client.client_name,
            redirect_uri: redirect_uri.clone(),
            code_challenge,
            scope,
            read_only: state.config.read_only,
            expires_at: now + AUTH_CODE_TTL,
            client_secret_hash: client.client_secret_hash,
        });
        if let Err(e) = save_state(&state.paths, &st) {
            return HttpResponse::text(500, &format!("{e}\n"));
        }
    }
    redirect_with_query(&redirect_uri, &[("code", &raw_code), ("state", &state_param)])
}

fn parse_basic_auth(req: &HttpRequest) -> Option<(String, String)> {
    let (scheme, raw) = req.header("authorization")?.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let bytes = B64_STD.decode(raw.trim()).ok()?;
    let decoded = String::from_utf8(bytes).ok()?;
    let (id, sec) = decoded.split_once(':')?;
    Some((url_decode(id), url_decode(sec)))
}

/// Authenticate the OAuth client tied to a matched `AuthCode` or `TokenRecord`.
/// Confidential clients must always present matching `client_id` + `client_secret`;
/// unknown/evicted non-CIMD clients are rejected so evicted confidential clients
/// can never fall through without secret verification.
fn authenticate_matched_client(
    st: &McpState,
    record_client_id: &str,
    record_secret_hash: Option<&str>,
    req_client_id: &str,
    req_client_secret: Option<&str>,
) -> Result<Option<String>, HttpResponse> {
    let registered = st.clients.iter().find(|c| c.client_id == record_client_id);
    let expected_hash = record_secret_hash.or_else(|| registered.and_then(|c| c.client_secret_hash.as_deref()));
    let is_confidential = expected_hash.is_some() || registered.is_some_and(|c| c.token_endpoint_auth_method != "none");
    if is_confidential {
        let Some(hash) = expected_hash else {
            return Err(oauth_error(401, "invalid_client", "Invalid client_secret."));
        };
        let Some(provided) = req_client_secret else {
            return Err(oauth_error(401, "invalid_client", "client_secret is required."));
        };
        if req_client_id != record_client_id || !ct_eq(&sha256_hex(provided.as_bytes()), hash) {
            return Err(oauth_error(401, "invalid_client", "Invalid client_secret."));
        }
        return Ok(Some(hash.to_string()));
    }
    if registered.is_none() && !is_safe_cimd_url(record_client_id) {
        return Err(oauth_error(401, "invalid_client", "Unknown or evicted OAuth client."));
    }
    Ok(None)
}

fn handle_token(req: &HttpRequest, state: &ServerState, origin: &str) -> HttpResponse {
    let params = if req
        .header("content-type")
        .is_some_and(|ct| ct.contains("application/json"))
    {
        serde_json::from_slice::<Value>(&req.body)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .map(|obj| {
                obj.into_iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        parse_form(&String::from_utf8_lossy(&req.body))
    };

    if !allowed_resource_param(params.get("resource").map(String::as_str), origin) {
        return oauth_error(400, "invalid_target", "Unsupported resource indicator.");
    }

    let basic = parse_basic_auth(req);
    if let Some((b_id, b_sec)) = &basic
        && (params.get("client_id").is_some_and(|p| p != b_id)
            || params.get("client_secret").is_some_and(|p| p != b_sec))
    {
        return oauth_error(401, "invalid_client", "Conflicting client credentials.");
    }
    let client_id = params
        .get("client_id")
        .cloned()
        .or_else(|| basic.as_ref().map(|(id, _)| id.clone()))
        .unwrap_or_default();
    let client_secret = params
        .get("client_secret")
        .cloned()
        .or_else(|| basic.as_ref().map(|(_, sec)| sec.clone()));

    let grant_type = params.get("grant_type").map(String::as_str).unwrap_or("");
    let now = unix_now();

    let _lock = match state.lock_state() {
        Ok(l) => l,
        Err(e) => return oauth_error(500, "server_error", &e.to_string()),
    };
    let mut st = match load_state(&state.paths) {
        Ok(s) => s,
        Err(e) => return oauth_error(500, "server_error", &e.to_string()),
    };
    st.codes.retain(|c| c.expires_at > now);

    // If the caller identified a registered confidential client, validate its secret up front too.
    if !client_id.is_empty()
        && let Some(c) = st.clients.iter().find(|c| c.client_id == client_id)
        && let Some(expected_hash) = &c.client_secret_hash
    {
        let provided = client_secret.as_deref().unwrap_or("");
        if !ct_eq(&sha256_hex(provided.as_bytes()), expected_hash) {
            return oauth_error(401, "invalid_client", "Invalid client_secret.");
        }
    }

    match grant_type {
        "authorization_code" => {
            let code = params.get("code").map(String::as_str).unwrap_or("");
            let redirect_uri = params.get("redirect_uri").map(String::as_str).unwrap_or("");
            let verifier = params.get("code_verifier").map(String::as_str).unwrap_or("");
            let code_hash = sha256_hex(code.as_bytes());
            let Some(pos) = st.codes.iter().position(|c| ct_eq(&c.code_hash, &code_hash)) else {
                return oauth_error(400, "invalid_grant", "Authorization code is invalid or expired.");
            };
            let matched_client_id = st.codes[pos].client_id.clone();
            let matched_secret_hash = st.codes[pos].client_secret_hash.clone();
            if matched_client_id != client_id {
                _ = st.codes.remove(pos);
                _ = save_state(&state.paths, &st);
                return oauth_error(400, "invalid_grant", "client_id or redirect_uri mismatch.");
            }
            let secret_hash = match authenticate_matched_client(
                &st,
                &matched_client_id,
                matched_secret_hash.as_deref(),
                &client_id,
                client_secret.as_deref(),
            ) {
                Ok(h) => h,
                Err(resp) => return resp,
            };
            let entry = st.codes.remove(pos);
            if entry.redirect_uri != redirect_uri {
                _ = save_state(&state.paths, &st);
                return oauth_error(400, "invalid_grant", "client_id or redirect_uri mismatch.");
            }
            if verifier.len() < 43 || !ct_eq(&loopback::challenge(verifier), &entry.code_challenge) {
                _ = save_state(&state.paths, &st);
                return oauth_error(400, "invalid_grant", "PKCE code_verifier mismatch.");
            }
            let access = format!("omc_{}", loopback::random_url_safe(32));
            let refresh = format!("omr_{}", loopback::random_url_safe(32));
            st.tokens.push(TokenRecord {
                id: random_hex(4),
                client_id: entry.client_id,
                client_name: entry.client_name,
                access_hash: sha256_hex(access.as_bytes()),
                refresh_hash: Some(sha256_hex(refresh.as_bytes())),
                access_expires_at: now + ACCESS_TOKEN_TTL,
                refresh_expires_at: now + REFRESH_TOKEN_TTL,
                created_at: now,
                last_used_at: now,
                read_only: entry.read_only,
                client_secret_hash: secret_hash,
            });
            if let Err(e) = save_state(&state.paths, &st) {
                return oauth_error(500, "server_error", &e.to_string());
            }
            HttpResponse::json(
                200,
                &json!({
                    "access_token": access,
                    "token_type": "Bearer",
                    "expires_in": ACCESS_TOKEN_TTL,
                    "refresh_token": refresh,
                    "scope": entry.scope,
                }),
            )
        }
        "refresh_token" => {
            let refresh_in = params.get("refresh_token").map(String::as_str).unwrap_or("");
            let refresh_hash = sha256_hex(refresh_in.as_bytes());
            let Some(pos) = st.tokens.iter().position(|t| {
                t.refresh_hash.as_deref().is_some_and(|h| ct_eq(h, &refresh_hash))
                    && t.refresh_expires_at > now
                    && (client_id.is_empty() || t.client_id == client_id)
            }) else {
                return oauth_error(400, "invalid_grant", "Refresh token is invalid or expired.");
            };
            let matched_client_id = st.tokens[pos].client_id.clone();
            let matched_secret_hash = st.tokens[pos].client_secret_hash.clone();
            let secret_hash = match authenticate_matched_client(
                &st,
                &matched_client_id,
                matched_secret_hash.as_deref(),
                &client_id,
                client_secret.as_deref(),
            ) {
                Ok(h) => h,
                Err(resp) => return resp,
            };
            let tok = &mut st.tokens[pos];
            let new_access = format!("omc_{}", loopback::random_url_safe(32));
            let new_refresh = format!("omr_{}", loopback::random_url_safe(32));
            tok.access_hash = sha256_hex(new_access.as_bytes());
            tok.refresh_hash = Some(sha256_hex(new_refresh.as_bytes()));
            tok.access_expires_at = now + ACCESS_TOKEN_TTL;
            tok.refresh_expires_at = now + REFRESH_TOKEN_TTL;
            tok.last_used_at = now;
            if tok.client_secret_hash.is_none() {
                tok.client_secret_hash = secret_hash;
            }
            if let Err(e) = save_state(&state.paths, &st) {
                return oauth_error(500, "server_error", &e.to_string());
            }
            HttpResponse::json(
                200,
                &json!({
                    "access_token": new_access,
                    "token_type": "Bearer",
                    "expires_in": ACCESS_TOKEN_TTL,
                    "refresh_token": new_refresh,
                    "scope": MCP_SCOPE,
                }),
            )
        }
        _ => oauth_error(
            400,
            "unsupported_grant_type",
            "Use authorization_code or refresh_token.",
        ),
    }
}

fn authenticate_bearer(req: &HttpRequest, state: &ServerState) -> Option<bool> {
    let (scheme, rest) = req.header("authorization")?.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let bearer = rest.trim();
    if bearer.is_empty() {
        return None;
    }
    let hash = sha256_hex(bearer.as_bytes());
    let now = unix_now();
    let _lock = state.lock_state().ok()?;
    let mut st = load_state(&state.paths).ok()?;
    let tok = st
        .tokens
        .iter_mut()
        .find(|t| ct_eq(&t.access_hash, &hash) && t.access_expires_at > now)?;
    let read_only = tok.read_only || state.config.read_only;
    if now.saturating_sub(tok.last_used_at) >= 60 {
        tok.last_used_at = now;
        _ = save_state(&state.paths, &st);
    }
    Some(read_only)
}

// ---------------------------------------------------------------------------
// Streamable HTTP MCP JSON-RPC 2.0 handler
// ---------------------------------------------------------------------------

fn handle_mcp_post(req: &HttpRequest, state: &ServerState, origin: &str) -> HttpResponse {
    let Some(read_only) = authenticate_bearer(req, state) else {
        let mut r = HttpResponse::json(
            401,
            &json!({ "error": "unauthorized", "error_description": "Bearer token required." }),
        );
        r.header(
            "www-authenticate",
            format!(
                "Bearer resource_metadata=\"{origin}/.well-known/oauth-protected-resource\", scope=\"{MCP_SCOPE}\""
            ),
        );
        return r;
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
        return HttpResponse::json(
            400,
            &json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "Invalid JSON" } }),
        );
    };
    if let Some(batch) = payload.as_array() {
        let replies: Vec<Value> = batch
            .iter()
            .filter_map(|msg| handle_rpc(msg, state, read_only))
            .collect();
        if replies.is_empty() {
            return HttpResponse::empty(202).with_cors();
        }
        return HttpResponse::json(200, &Value::Array(replies));
    }
    match handle_rpc(&payload, state, read_only) {
        Some(reply) => HttpResponse::json(200, &reply),
        None => HttpResponse::empty(202).with_cors(),
    }
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_err(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

fn handle_rpc(msg: &Value, state: &ServerState, read_only: bool) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg["method"].as_str().unwrap_or("");
    let params = &msg["params"];

    // JSON-RPC notifications have no `id` and expect no reply (202 Accepted).
    if id.is_none() || id.as_ref().is_some_and(Value::is_null) && method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap_or(Value::Null);
    Some(match method {
        "initialize" => {
            let requested = params["protocolVersion"].as_str().unwrap_or("2025-06-18");
            let version = match requested {
                "2025-06-18" | "2025-03-26" | "2024-11-05" => requested,
                _ => "2025-06-18",
            };
            rpc_ok(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "omacloud", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "Access the user's Omacloud synced folders on their Omarchy computer. Call list_files with an empty path to see synced folders and sync status.",
                }),
            )
        }
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, json!({ "tools": tool_definitions(read_only) })),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let args = &params["arguments"];
            match call_tool(name, args, state, read_only) {
                Ok(text) => rpc_ok(
                    id,
                    json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
                ),
                Err(e) => rpc_ok(
                    id,
                    json!({ "content": [{ "type": "text", "text": format!("Error: {e}") }], "isError": true }),
                ),
            }
        }
        _ => rpc_err(id, -32601, format!("Method not found: {method}")),
    })
}

fn tool_definitions(read_only: bool) -> Vec<Value> {
    let ro = json!({ "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false });
    let mut tools = vec![
        json!({
            "name": "list_files",
            "description": "List synced root folders and sync status (when path is empty), or entries inside a folder such as 'Documents' or 'Documents/Notes'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Folder path relative to Omacloud root, or omit for top-level synced folders and status." }
                }
            },
            "annotations": ro,
        }),
        json!({
            "name": "read_file",
            "description": "Read a UTF-8 text file inside a synced Omacloud folder (up to 512 KiB). Optionally slice by 1-based line offset and limit.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "File path inside a synced folder, e.g. 'Documents/notes.md'." },
                    "offset_lines": { "type": "integer", "minimum": 1, "description": "1-based starting line number." },
                    "limit_lines": { "type": "integer", "minimum": 1, "maximum": 2000, "description": "Maximum lines to return." }
                }
            },
            "annotations": ro,
        }),
        json!({
            "name": "search_files",
            "description": "Search filenames and text content across synced Omacloud folders. Set semantic=true to also query local Recall (for photos, PDFs, OCR) when installed.",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": { "type": "string", "description": "Search text or filename substring." },
                    "folder": { "type": "string", "description": "Optional synced folder name to narrow search (e.g. 'Documents')." },
                    "semantic": { "type": "boolean", "description": "Use Recall semantic/OCR index for media and PDFs when installed." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Max matches (default 30)." }
                }
            },
            "annotations": ro,
        }),
        json!({
            "name": "file_history",
            "description": "Inspect 30-day history: pass path to list saved versions of a file (with version numbers), or omit path to list recently deleted files.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Optional file path for saved versions; omit to list recently deleted files." },
                    "days": { "type": "integer", "minimum": 1, "maximum": 365, "description": "Days back when listing recently deleted files (default 30)." }
                }
            },
            "annotations": ro,
        }),
    ];
    if !read_only {
        tools.extend([
            json!({
                "name": "write_file",
                "description": "Create or update a file inside a synced Omacloud folder (picked up immediately by Omacloud sync). Supports plain UTF-8 text or base64 for binary uploads up to 10 MiB.",
                "inputSchema": {
                    "type": "object",
                    "required": ["path", "content"],
                    "properties": {
                        "path": { "type": "string", "description": "Target file path inside a synced folder, e.g. 'Documents/todo.md'." },
                        "content": { "type": "string", "description": "UTF-8 file content, or base64-encoded bytes when base64=true." },
                        "base64": { "type": "boolean", "description": "Decode content as base64 bytes (default false)." },
                        "create_only": { "type": "boolean", "description": "Fail if the file already exists (default false)." }
                    }
                },
                "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false },
            }),
            json!({
                "name": "manage_files",
                "description": "Create a folder (mkdir), rename/move (rename, needs to), delete (delete), or restore an earlier file version (restore, needs version from file_history; writes a copy unless replace=true). Never touches top-level synced roots or hidden files.",
                "inputSchema": {
                    "type": "object",
                    "required": ["op", "path"],
                    "properties": {
                        "op": { "type": "string", "enum": ["mkdir", "rename", "delete", "restore"] },
                        "path": { "type": "string", "description": "Target path inside a synced folder." },
                        "to": { "type": "string", "description": "Destination path inside a synced folder (required for rename)." },
                        "version": { "type": "integer", "minimum": 1, "description": "Version number from file_history (required for restore)." },
                        "replace": { "type": "boolean", "description": "For restore: overwrite existing file instead of restoring as a copy (default false)." }
                    }
                },
                "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false },
            }),
        ]);
    }
    tools
}

fn call_tool(name: &str, args: &Value, state: &ServerState, read_only: bool) -> Result<String> {
    match name {
        "list_files" => tool_list_files(args["path"].as_str().unwrap_or(""), state, read_only),
        "read_file" => tool_read_file(args, state),
        "search_files" => tool_search_files(args, state),
        "file_history" => {
            if let Some(raw) = args["path"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let (_, _, disk) = state.resolve_path(raw, true)?;
                let data = state.run_self_json(&["versions", "--", &disk.display().to_string()])?;
                Ok(serde_json::to_string_pretty(&data)?)
            } else {
                let days = args["days"].as_u64().unwrap_or(30).clamp(1, 365).to_string();
                let data = state.run_self_json(&["versions", "--deleted", "--days", &days])?;
                Ok(serde_json::to_string_pretty(&data)?)
            }
        }
        "write_file" => {
            ensure!(!read_only, "this MCP connection is read-only");
            tool_write_file(args, state)
        }
        "manage_files" => {
            ensure!(!read_only, "this MCP connection is read-only");
            if args["op"].as_str() == Some("restore") {
                tool_restore_file(args, state)
            } else {
                tool_manage_path(args, state)
            }
        }
        other => bail!("unknown tool `{other}`"),
    }
}

fn tool_list_files(raw_path: &str, state: &ServerState, read_only: bool) -> Result<String> {
    let trimmed = raw_path.trim().trim_matches('/');
    if trimmed.is_empty() {
        let sb = state.resolve_sandbox()?;
        let items: Vec<Value> = sb
            .synced
            .iter()
            .filter(|(name, root)| sb.accepts_path(Path::new(name), root, true))
            .map(|(name, _)| json!({ "name": name, "type": "dir", "path": name }))
            .collect();
        let mut out = json!({
            "path": "",
            "access": if read_only { "read-only" } else { "read-write" },
            "folders": items,
        });
        if let Ok(data) = state.run_self_json(&["status"]) {
            out["device"] = data["device"].clone();
            out["daemon"] = data["daemon"].clone();
            out["synced_at"] = data["synced_at"].clone();
            out["offline"] = data["offline"].clone();
            out["storage"] = data["storage"].clone();
        }
        return Ok(serde_json::to_string_pretty(&out)?);
    }
    let (clean_rel, _, disk) = state.resolve_path_with(trimmed, false, true)?;
    ensure!(disk.is_dir(), "`{clean_rel}` is not a directory");
    let sb = state.resolve_sandbox()?;
    let mut items = Vec::new();
    for entry in fs::read_dir(&disk)? {
        let entry = entry?;
        let fname = entry.file_name().to_string_lossy().into_owned();
        if Sandbox::is_protected_name(&fname) {
            continue;
        }
        let child_rel = PathBuf::from(&clean_rel).join(&fname);
        let child_path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&child_path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !sb.accepts_path(&child_rel, &child_path, meta.is_dir()) {
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        items.push(json!({
            "name": fname,
            "path": child_rel.display().to_string(),
            "type": if meta.is_dir() { "dir" } else { "file" },
            "size": if meta.is_file() { Some(meta.len()) } else { None },
            "modified": modified,
        }));
    }
    items.sort_by(|a, b| {
        let ad = a["type"] != "dir";
        let bd = b["type"] != "dir";
        ad.cmp(&bd).then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
    });
    Ok(serde_json::to_string_pretty(
        &json!({ "path": clean_rel, "items": items }),
    )?)
}

fn tool_read_file(args: &Value, state: &ServerState) -> Result<String> {
    let raw = args["path"].as_str().context("missing path")?;
    let (clean_rel, _, disk) = state.resolve_path(raw, true)?;
    let meta = fs::symlink_metadata(&disk).with_context(|| format!("`{clean_rel}` not found"))?;
    ensure!(meta.is_file(), "`{clean_rel}` is not a regular file");
    ensure!(
        meta.len() <= MAX_READ_BYTES as u64,
        "`{clean_rel}` is {} bytes (over the {} KiB inline read limit)",
        meta.len(),
        MAX_READ_BYTES / 1024
    );
    let bytes = fs::read(&disk)?;
    let text = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => {
            return Ok(serde_json::to_string_pretty(&json!({
                "path": clean_rel,
                "binary": true,
                "size": meta.len(),
                "note": "Binary file — open on omacloud.computer or use search_files(semantic=true) for indexed media/PDFs.",
            }))?);
        }
    };
    let offset = args["offset_lines"].as_u64().unwrap_or(1).max(1) as usize;
    let limit = args["limit_lines"].as_u64().unwrap_or(1000).clamp(1, 2000) as usize;
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    let slice: Vec<&str> = lines.into_iter().skip(offset - 1).take(limit).collect();
    let mut out = format!(
        "# {clean_rel} (lines {}-{} of {total_lines})\n\n",
        offset,
        (offset - 1) + slice.len()
    );
    out.push_str(&slice.join("\n"));
    Ok(out)
}

fn tool_search_files(args: &Value, state: &ServerState) -> Result<String> {
    let query = args["query"].as_str().map(str::trim).unwrap_or("");
    ensure!(!query.is_empty(), "query is required");
    let limit = args["limit"].as_u64().unwrap_or(30).clamp(1, 100) as usize;
    let folder_filter = args["folder"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let sb = state.resolve_sandbox()?;

    if args["semantic"].as_bool() == Some(true)
        && let Ok(out) = Command::new("recall")
            .args(["search", "--json", "--limit", &limit.to_string(), "--", query])
            .stdin(Stdio::null())
            .output()
        && out.status.success()
        && let Ok(v) = serde_json::from_slice::<Value>(&out.stdout)
    {
        // Filter Recall results strictly to paths inside synced, non-excluded folders.
        let allowed_roots: Vec<(&String, &PathBuf)> = sb
            .synced
            .iter()
            .filter(|(name, _)| folder_filter.is_none_or(|f| *name == f))
            .collect();
        let hits: Vec<Value> = v
            .as_array()
            .or_else(|| v["results"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let p = Path::new(item["path"].as_str()?);
                for (name, root) in &allowed_roots {
                    if let Ok(rest) = p.strip_prefix(root) {
                        let rel = Path::new(name).join(rest);
                        if sb.accepts_path(&rel, p, false)
                            && state.resolve_path(&rel.display().to_string(), true).is_ok()
                        {
                            let mut clone = item.clone();
                            clone["path"] = json!(rel.display().to_string());
                            return Some(clone);
                        }
                    }
                }
                None
            })
            .take(limit)
            .collect();
        return Ok(serde_json::to_string_pretty(
            &json!({ "source": "recall", "matches": hits }),
        )?);
    }

    let q_lower = query.to_ascii_lowercase();
    let mut matches = Vec::new();
    let mut visited = 0usize;
    let mut stack: Vec<(PathBuf, PathBuf)> = sb
        .synced
        .iter()
        .filter(|(name, _)| folder_filter.is_none_or(|f| *name == f))
        .filter(|(name, root)| sb.accepts_path(Path::new(name), root, true))
        .map(|(name, root)| (PathBuf::from(name), root.clone()))
        .collect();

    while let Some((rel, disk)) = stack.pop() {
        if matches.len() >= limit || visited >= 15_000 {
            break;
        }
        let Ok(entries) = fs::read_dir(&disk) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if matches.len() >= limit || visited >= 15_000 {
                break;
            }
            let fname = entry.file_name().to_string_lossy().into_owned();
            if Sandbox::is_protected_name(&fname) || matches!(fname.as_str(), "node_modules" | "target" | "__pycache__")
            {
                continue;
            }
            let child_rel = rel.join(&fname);
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !sb.accepts_path(&child_rel, &path, meta.is_dir()) {
                continue;
            }
            if meta.is_dir() {
                stack.push((child_rel, path));
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let rel_str = child_rel.display().to_string();
            if fname.to_ascii_lowercase().contains(&q_lower) {
                matches.push(json!({ "path": rel_str, "match": "filename", "size": meta.len() }));
                continue;
            }
            if meta.len() <= 256 * 1024
                && let Ok(bytes) = fs::read(&path)
                && !bytes.contains(&0)
                && let Ok(text) = std::str::from_utf8(&bytes)
                && let Some((line_no, line)) = text
                    .lines()
                    .enumerate()
                    .find(|(_, l)| l.to_ascii_lowercase().contains(&q_lower))
            {
                let snippet: String = line.trim().chars().take(160).collect();
                matches.push(json!({
                    "path": rel_str,
                    "match": "content",
                    "line": line_no + 1,
                    "snippet": snippet,
                }));
            }
        }
    }
    Ok(serde_json::to_string_pretty(
        &json!({ "source": "local", "matches": matches }),
    )?)
}

fn tool_write_file(args: &Value, state: &ServerState) -> Result<String> {
    let raw = args["path"].as_str().context("missing path")?;
    let content_str = args["content"].as_str().context("missing content")?;
    let is_b64 = args["base64"].as_bool().unwrap_or(false);
    let create_only = args["create_only"].as_bool().unwrap_or(false);
    let (clean_rel, _, disk) = state.resolve_path(raw, true)?;
    if create_only && fs::symlink_metadata(&disk).is_ok() {
        bail!("`{clean_rel}` already exists (create_only=true)");
    }
    let bytes = if is_b64 {
        B64_STD.decode(content_str.trim()).context("invalid base64 content")?
    } else {
        content_str.as_bytes().to_vec()
    };
    ensure!(
        bytes.len() <= MAX_WRITE_BYTES,
        "file exceeds {} MiB write limit",
        MAX_WRITE_BYTES / (1024 * 1024)
    );
    if let Some(parent) = disk.parent() {
        fs::create_dir_all(parent)?;
    }
    // Re-check symlink chain after parent creation.
    let _ = state.resolve_path(raw, true)?;
    write_file_atomic(&disk, &bytes)?;
    Ok(serde_json::to_string_pretty(&json!({
        "path": clean_rel,
        "written_bytes": bytes.len(),
    }))?)
}

fn free_target_name(path: &Path) -> PathBuf {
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

fn reject_symlinks(root: &Path, target: &Path) -> Result<()> {
    let rel = target
        .strip_prefix(root)
        .with_context(|| format!("path {} is outside {}", target.display(), root.display()))?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            bail!("refusing to traverse symlink {}", cur.display());
        }
    }
    Ok(())
}

/// Recursively delete only sandbox-allowed files and directories under `disk`,
/// preserving excluded subfolders, `.nosync`-held directories, `*.nosync` entries,
/// hidden files/directories, symlinks, and non-regular files.
/// Returns `true` when `disk` itself was completely removed.
fn delete_subtree(root: &Path, rel: &Path, disk: &Path, sb: &Sandbox) -> Result<bool> {
    reject_symlinks(root, disk)?;
    let meta = fs::symlink_metadata(disk).with_context(|| format!("`{}` not found", rel.display()))?;
    ensure!(!meta.file_type().is_symlink(), "refusing to delete symlink");
    ensure!(
        sb.accepts_path(rel, disk, meta.is_dir()),
        "path `{}` is protected by sandbox policy",
        rel.display()
    );
    if meta.is_file() {
        match fs::remove_file(disk) {
            Ok(()) => return Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(e).with_context(|| format!("removing {}", disk.display())),
        }
    }
    ensure!(
        meta.is_dir(),
        "refusing to delete non-regular entry `{}`",
        rel.display()
    );
    delete_dir_subtree(rel, disk, sb)
}

fn delete_dir_subtree(rel: &Path, disk: &Path, sb: &Sandbox) -> Result<bool> {
    let mut all_removed = true;
    for entry in fs::read_dir(disk).with_context(|| format!("reading {}", disk.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let child_disk = disk.join(&name);
        let child_rel = rel.join(&name);
        let Ok(child_meta) = fs::symlink_metadata(&child_disk) else {
            continue;
        };
        if Sandbox::is_protected_name(&name_str)
            || child_meta.file_type().is_symlink()
            || !sb.accepts_path(&child_rel, &child_disk, child_meta.is_dir())
        {
            all_removed = false;
            continue;
        }
        if child_meta.is_dir() {
            if !delete_dir_subtree(&child_rel, &child_disk, sb)? {
                all_removed = false;
            }
        } else if child_meta.is_file() {
            match fs::remove_file(&child_disk) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("removing {}", child_disk.display())),
            }
        } else {
            all_removed = false;
        }
    }
    if all_removed {
        match fs::remove_dir(disk) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => all_removed = false,
            Err(e) => return Err(e).with_context(|| format!("removing {}", disk.display())),
        }
    }
    Ok(all_removed)
}

fn pick_rename_target(dst: &Path, to_rel: &Path, is_dir: bool, sb: &Sandbox) -> Result<(PathBuf, PathBuf)> {
    let mut landed = dst.to_path_buf();
    let mut landed_rel = to_rel.to_path_buf();
    if fs::symlink_metadata(&landed).is_ok() {
        landed = free_target_name(&landed);
        let name = landed.file_name().context("invalid destination path")?;
        landed_rel = to_rel.with_file_name(name);
    }
    ensure!(
        sb.accepts_path(&landed_rel, &landed, is_dir),
        "destination `{}` is protected by sandbox policy",
        landed_rel.display()
    );
    Ok((landed, landed_rel))
}

fn move_approved_file(
    dest_root: &Path,
    src: &Path,
    to_rel: &Path,
    dst: &Path,
    sb: &Sandbox,
) -> Result<(PathBuf, PathBuf)> {
    let (landed, landed_rel) = pick_rename_target(dst, to_rel, false, sb)?;
    if let Some(parent) = landed.parent() {
        reject_symlinks(dest_root, parent)?;
        fs::create_dir_all(parent)?;
    }
    reject_symlinks(dest_root, &landed)?;
    fs::rename(src, &landed).with_context(|| format!("renaming {} -> {}", src.display(), landed.display()))?;
    Ok((landed, landed_rel))
}

/// Recursively move only sandbox-allowed files and directories from `src` to `dst`,
/// leaving excluded subfolders, `.nosync`-held dirs, `*.nosync` entries, hidden
/// entries, symlinks, and non-regular files in place so they never escape exclusions.
fn rename_subtree(
    src_root: &Path,
    from_rel: &Path,
    src: &Path,
    dest_root: &Path,
    to_rel: &Path,
    dst: &Path,
    sb: &Sandbox,
) -> Result<(PathBuf, bool)> {
    ensure!(
        from_rel != to_rel && !to_rel.starts_with(from_rel),
        "cannot rename `{}` into itself",
        from_rel.display()
    );
    reject_symlinks(src_root, src)?;
    reject_symlinks(dest_root, dst)?;
    let meta = fs::symlink_metadata(src).with_context(|| format!("`{}` not found", from_rel.display()))?;
    ensure!(!meta.file_type().is_symlink(), "refusing to rename symlink");
    ensure!(
        sb.accepts_path(from_rel, src, meta.is_dir()) && sb.accepts_path(to_rel, dst, meta.is_dir()),
        "rename crosses a protected sandbox path"
    );
    if meta.is_file() {
        let (_, landed_rel) = move_approved_file(dest_root, src, to_rel, dst, sb)?;
        return Ok((landed_rel, true));
    }
    ensure!(
        meta.is_dir(),
        "refusing to rename non-regular entry `{}`",
        from_rel.display()
    );
    let (dst_root, to_root_rel) = pick_rename_target(dst, to_rel, true, sb)?;
    reject_symlinks(dest_root, &dst_root)?;
    let (moved_any, all_cleared) = rename_dir_entries(dest_root, from_rel, src, &to_root_rel, &dst_root, sb)?;
    ensure!(
        moved_any,
        "nothing movable in `{}` (excluded, held, hidden, or symlinked entries were preserved)",
        from_rel.display()
    );
    Ok((to_root_rel, all_cleared))
}

fn rename_dir_entries(
    dest_root: &Path,
    from_rel: &Path,
    src: &Path,
    to_rel: &Path,
    dst: &Path,
    sb: &Sandbox,
) -> Result<(bool, bool)> {
    let mut moved_any = false;
    let mut all_cleared = true;
    for entry in fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let child_src = src.join(&name);
        let child_dst = dst.join(&name);
        let child_from_rel = from_rel.join(&name);
        let child_to_rel = to_rel.join(&name);
        let Ok(child_meta) = fs::symlink_metadata(&child_src) else {
            continue;
        };
        if Sandbox::is_protected_name(&name_str)
            || child_meta.file_type().is_symlink()
            || !sb.accepts_path(&child_from_rel, &child_src, child_meta.is_dir())
            || !sb.accepts_path(&child_to_rel, &child_dst, child_meta.is_dir())
        {
            all_cleared = false;
            continue;
        }
        if child_meta.is_dir() {
            let (sub_moved, sub_cleared) =
                rename_dir_entries(dest_root, &child_from_rel, &child_src, &child_to_rel, &child_dst, sb)?;
            moved_any |= sub_moved;
            all_cleared &= sub_cleared;
        } else if child_meta.is_file() {
            _ = move_approved_file(dest_root, &child_src, &child_to_rel, &child_dst, sb)?;
            moved_any = true;
        } else {
            all_cleared = false;
        }
    }
    if !moved_any && all_cleared {
        reject_symlinks(dest_root, dst)?;
        fs::create_dir_all(dst).with_context(|| format!("creating {}", dst.display()))?;
        reject_symlinks(dest_root, dst)?;
        moved_any = true;
    }
    if moved_any && all_cleared {
        match fs::remove_dir(src) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => all_cleared = false,
            Err(e) => return Err(e).with_context(|| format!("removing {}", src.display())),
        }
    }
    Ok((moved_any, all_cleared))
}

fn tool_manage_path(args: &Value, state: &ServerState) -> Result<String> {
    let op = args["op"].as_str().context("missing op")?;
    let raw = args["path"].as_str().context("missing path")?;
    let (clean_rel, src_root, disk) = state.resolve_path_with(raw, true, op == "mkdir")?;
    let sb = state.resolve_sandbox()?;
    match op {
        "mkdir" => {
            reject_symlinks(&src_root, &disk)?;
            fs::create_dir_all(&disk)?;
            reject_symlinks(&src_root, &disk)?;
            Ok(serde_json::to_string_pretty(
                &json!({ "op": "mkdir", "path": clean_rel }),
            )?)
        }
        "delete" => {
            let all_removed = delete_subtree(&src_root, Path::new(&clean_rel), &disk, &sb)?;
            let mut out = json!({ "op": "delete", "path": clean_rel });
            if !all_removed {
                out["partial"] = json!(true);
            }
            Ok(serde_json::to_string_pretty(&out)?)
        }
        "rename" => {
            let raw_to = args["to"].as_str().context("missing `to` for rename")?;
            let (clean_to, dest_root, dest) = state.resolve_path(raw_to, true)?;
            let (landed_rel, all_cleared) = rename_subtree(
                &src_root,
                Path::new(&clean_rel),
                &disk,
                &dest_root,
                Path::new(&clean_to),
                &dest,
                &sb,
            )?;
            let mut out = json!({
                "op": "rename",
                "from": clean_rel,
                "to": landed_rel.display().to_string(),
            });
            if !all_cleared {
                out["partial"] = json!(true);
            }
            Ok(serde_json::to_string_pretty(&out)?)
        }
        other => bail!("unsupported op `{other}` (use mkdir, rename, or delete)"),
    }
}

fn tool_restore_file(args: &Value, state: &ServerState) -> Result<String> {
    let raw = args["path"].as_str().context("missing path")?;
    let version = args["version"].as_u64().context("missing version")?.to_string();
    let replace = args["replace"].as_bool().unwrap_or(false);
    let (clean_rel, _, disk) = state.resolve_path(raw, true)?;
    let target = if !replace && fs::symlink_metadata(&disk).is_ok() {
        free_target_name(&disk)
    } else {
        disk.clone()
    };
    let disk_s = disk.display().to_string();
    let target_s = target.display().to_string();
    let mut cli_args = vec!["restore", "--at", &version, "--to", &target_s];
    if replace {
        cli_args.push("--yes");
    }
    cli_args.push("--");
    cli_args.push(&disk_s);
    let data = state.run_self_json(&cli_args)?;
    Ok(serde_json::to_string_pretty(&json!({
        "path": clean_rel,
        "version": version,
        "restored_to": target_s,
        "result": data,
    }))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_server() -> (tempfile::TempDir, PathBuf, Arc<ServerState>, String) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = McpPaths::new(tmp.path(), None);
        let docs = tmp.path().join("home/Documents");
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("notes.md"), "line 1\nhello from omacloud\nline 3\n").unwrap();
        let (cfg, pass) = init_mcp(
            &paths,
            Some("127.0.0.1:0".into()),
            Some("https://alarm.tail58bdd3.ts.net:8443".into()),
            Some(false),
            false,
        )
        .unwrap();
        let pass = pass.unwrap();
        let mut synced = BTreeMap::new();
        _ = synced.insert("Documents".to_string(), docs.clone());
        let state = Arc::new(ServerState {
            paths,
            config: cfg,
            csrf: Mutex::new(VecDeque::new()),
            auth_failures: Mutex::new(VecDeque::new()),
            dcr_requests: Mutex::new(VecDeque::new()),
            cimd_cache: Mutex::new(HashMap::new()),
            store_lock: Mutex::new(()),
            sandbox: Mutex::new(None),
            test_sandbox: Some(Sandbox {
                folder_root: docs.parent().map(Path::to_path_buf),
                synced,
                excluded: vec![PathBuf::from("Documents/Private")],
                include_held: HashSet::new(),
                ignores: omacloud_core::Ignores::defaults(),
                ignore_stamps: (None, None),
                loaded_at: Instant::now(),
            }),
        });
        (tmp, docs, state, pass)
    }

    fn req(method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> HttpRequest {
        let (p, q) = path.split_once('?').unwrap_or((path, ""));
        HttpRequest {
            method: method.into(),
            path: p.into(),
            query: parse_form(q),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), (*v).to_string()))
                .collect(),
            body: body.to_vec(),
        }
    }

    #[test]
    fn oauth_2_1_pkce_dcr_refresh_and_mcp_tools_end_to_end() {
        let (_tmp, docs, state, pass) = test_server();

        // 1. Discovery metadata advertises public origin and PKCE S256 + CIMD + refresh_token
        let prm = dispatch(&req("GET", "/.well-known/oauth-protected-resource", &[], b""), &state);
        assert_eq!(prm.status, 200);
        let prm_json: Value = serde_json::from_slice(&prm.body).unwrap();
        assert_eq!(prm_json["resource"], "https://alarm.tail58bdd3.ts.net:8443/mcp");

        let as_meta = dispatch(&req("GET", "/.well-known/oauth-authorization-server", &[], b""), &state);
        assert_eq!(as_meta.status, 200);
        let as_json: Value = serde_json::from_slice(&as_meta.body).unwrap();
        assert_eq!(as_json["client_id_metadata_document_supported"], true);

        // 2. Unauthenticated POST /mcp returns 401 with RFC 9728 WWW-Authenticate header
        let unauth = dispatch(&req("POST", "/mcp", &[], b"{}"), &state);
        assert_eq!(unauth.status, 401);
        assert!(
            unauth
                .headers
                .iter()
                .any(|(k, v)| k == "www-authenticate" && v.contains("oauth-protected-resource"))
        );

        // 3. Dynamic Client Registration (RFC 7591)
        let reg_body = json!({
            "client_name": "Gemini",
            "redirect_uris": ["https://gemini.google.com/oauth/callback"],
            "token_endpoint_auth_method": "none",
        })
        .to_string();
        let reg = dispatch(&req("POST", "/oauth/register", &[], reg_body.as_bytes()), &state);
        assert_eq!(reg.status, 201);
        let client_id = serde_json::from_slice::<Value>(&reg.body).unwrap()["client_id"]
            .as_str()
            .unwrap()
            .to_string();

        // 4. Authorize GET -> CSRF + POST with passphrase -> 302 with code
        let verifier = "v".repeat(64);
        let ch = loopback::challenge(&verifier);
        let auth_get = dispatch(
            &req(
                "GET",
                &format!(
                    "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&code_challenge={ch}&code_challenge_method=S256&state=xyz",
                    url_encode(&client_id),
                    url_encode("https://gemini.google.com/oauth/callback")
                ),
                &[],
                b"",
            ),
            &state,
        );
        assert_eq!(auth_get.status, 200);
        let html = String::from_utf8(auth_get.body).unwrap();
        let csrf = html
            .split("name=\"csrf\" value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_string();

        let post_body = format!(
            "csrf={}&client_id={}&redirect_uri={}&code_challenge={ch}&state=xyz&scope=omacloud&decision=allow&passphrase={}",
            url_encode(&csrf),
            url_encode(&client_id),
            url_encode("https://gemini.google.com/oauth/callback"),
            url_encode(&pass),
        );
        let auth_post = dispatch(&req("POST", "/oauth/authorize", &[], post_body.as_bytes()), &state);
        assert_eq!(auth_post.status, 302);
        let loc = auth_post
            .headers
            .iter()
            .find(|(k, _)| k == "location")
            .unwrap()
            .1
            .clone();
        let code = parse_form(loc.split_once('?').unwrap().1).remove("code").unwrap();

        // 5. Exchange code + PKCE verifier for access + refresh tokens
        let tok_body = format!(
            "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={verifier}",
            url_encode(&code),
            url_encode("https://gemini.google.com/oauth/callback"),
            url_encode(&client_id),
        );
        let tok = dispatch(&req("POST", "/oauth/token", &[], tok_body.as_bytes()), &state);
        assert_eq!(tok.status, 200);
        let tok_json: Value = serde_json::from_slice(&tok.body).unwrap();
        let access = tok_json["access_token"].as_str().unwrap().to_string();
        let refresh = tok_json["refresh_token"].as_str().unwrap().to_string();

        // 6. MCP initialize, list_files, read_file, search_files, write_file, manage_path
        let auth_hdr = format!("Bearer {access}");
        let mcp = |body: Value| {
            let r = dispatch(
                &req(
                    "POST",
                    "/mcp",
                    &[("authorization", &auth_hdr)],
                    body.to_string().as_bytes(),
                ),
                &state,
            );
            assert_eq!(r.status, 200);
            serde_json::from_slice::<Value>(&r.body).unwrap()
        };
        let init = mcp(
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } }),
        );
        assert_eq!(init["result"]["serverInfo"]["name"], "omacloud");

        let read = mcp(json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "read_file", "arguments": { "path": "Documents/notes.md" } }
        }));
        assert_eq!(read["result"]["isError"], false);
        assert!(
            read["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("hello from omacloud")
        );

        let write = mcp(json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "write_file", "arguments": { "path": "Documents/from-phone.md", "content": "hi from Gemini\n" } }
        }));
        assert_eq!(write["result"]["isError"], false);
        assert_eq!(
            fs::read_to_string(docs.join("from-phone.md")).unwrap(),
            "hi from Gemini\n"
        );

        // 7. Sandbox blocks traversal, hidden files, excluded subfolders, and top-level deletes
        for bad in [
            "../etc/passwd",
            ".ssh/id_ed25519",
            "Documents/.hidden",
            "Documents/Private/secret.txt",
        ] {
            let res = mcp(json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": { "name": "read_file", "arguments": { "path": bad } }
            }));
            assert_eq!(res["result"]["isError"], true, "should block {bad}");
        }
        let del_root = mcp(json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": { "name": "manage_files", "arguments": { "op": "delete", "path": "Documents" } }
        }));
        assert_eq!(del_root["result"]["isError"], true);

        // 8. Refresh token rotates cleanly and invalidates the old access token
        let ref_body = format!(
            "grant_type=refresh_token&refresh_token={}&client_id={}",
            url_encode(&refresh),
            url_encode(&client_id),
        );
        let refreshed = dispatch(&req("POST", "/oauth/token", &[], ref_body.as_bytes()), &state);
        assert_eq!(refreshed.status, 200);
        let new_access = serde_json::from_slice::<Value>(&refreshed.body).unwrap()["access_token"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(new_access, access);
        let old_rejected = dispatch(
            &req(
                "POST",
                "/mcp",
                &[("authorization", &auth_hdr)],
                b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}",
            ),
            &state,
        );
        assert_eq!(old_rejected.status, 401);
    }

    #[test]
    fn pairing_code_works_once_and_sandbox_rejects_symlinks() {
        let (tmp, docs, state, _) = test_server();
        let (pair, _) = create_pair_code(&state.paths).unwrap();
        assert!(state.verify_owner_secret(&pair).unwrap());
        assert!(
            !state.verify_owner_secret(&pair).unwrap(),
            "pair code must be single-use"
        );

        let outside = tmp.path().join("outside.txt");
        fs::write(&outside, "top secret").unwrap();
        std::os::unix::fs::symlink(&outside, docs.join("escape.txt")).unwrap();
        assert!(state.resolve_path("Documents/escape.txt", true).is_err());
    }

    #[test]
    fn live_tcp_http_and_chunked_mcp_roundtrip() {
        let (_tmp, _docs, state, _) = test_server();
        let (token, _) = mint_static_token(&state.paths, "phone-test", false).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_state = state.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((stream, _)) = listener.accept() {
                    handle_connection(stream, &srv_state);
                }
            }
        });

        // 1. Plain GET /health over TCP
        let mut s1 = TcpStream::connect(addr).unwrap();
        s1.write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        let mut out1 = String::new();
        s1.read_to_string(&mut out1).unwrap();
        assert!(out1.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(out1.contains("\"service\":\"omacloud-mcp\""));

        // 2. Chunked POST /mcp with Bearer token
        let payload = r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"list_files","arguments":{"path":"Documents"}}}"#;
        let (a, b) = payload.split_at(payload.len() / 2);
        let req_bytes = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: bearer {token}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
            a.len(),
            b.len(),
        );
        let mut s2 = TcpStream::connect(addr).unwrap();
        s2.write_all(req_bytes.as_bytes()).unwrap();
        let mut out2 = String::new();
        s2.read_to_string(&mut out2).unwrap();
        assert!(out2.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(out2.contains("notes.md"));
        handle.join().unwrap();
    }

    #[test]
    fn rfc8252_loopback_ports_and_rfc8707_resource_indicators() {
        assert!(redirect_uri_matches(
            "http://127.0.0.1/callback/codex",
            "http://127.0.0.1:45165/callback/codex"
        ));
        assert!(redirect_uri_matches("http://localhost/cb", "http://localhost:8080/cb"));
        assert!(!redirect_uri_matches(
            "http://127.0.0.1/callback/codex",
            "http://127.0.0.1:45165/other"
        ));
        assert!(!redirect_uri_matches(
            "http://127.0.0.1:9000/cb",
            "http://127.0.0.1:9001/cb"
        ));
        assert!(!redirect_uri_matches(
            "https://claude.ai/cb",
            "https://claude.ai:8443/cb"
        ));
        assert!(allowed_resource_param(None, "https://example.ts.net"));
        assert!(allowed_resource_param(
            Some("https://example.ts.net/mcp"),
            "https://example.ts.net"
        ));
        assert!(!allowed_resource_param(
            Some("https://evil.example/mcp"),
            "https://example.ts.net"
        ));
    }

    #[test]
    fn public_origin_rejects_malformed_forwarded_host() {
        let cfg = McpConfig {
            bind: DEFAULT_BIND.to_string(),
            public_url: None,
            read_only: false,
            pass_salt: String::new(),
            pass_hash: String::new(),
        };
        let mut headers = HashMap::new();
        _ = headers.insert("x-forwarded-host".into(), "evil.example/path\", injected".into());
        _ = headers.insert("x-forwarded-proto".into(), "https".into());
        let req = HttpRequest {
            method: "GET".into(),
            path: "/health".into(),
            query: HashMap::new(),
            headers,
            body: Vec::new(),
        };
        assert_eq!(req.public_origin(&cfg), format!("https://{DEFAULT_BIND}"));

        let mut ok_headers = HashMap::new();
        _ = ok_headers.insert("x-forwarded-host".into(), "box.tail123.ts.net".into());
        let ok_req = HttpRequest {
            method: "GET".into(),
            path: "/health".into(),
            query: HashMap::new(),
            headers: ok_headers,
            body: Vec::new(),
        };
        assert_eq!(ok_req.public_origin(&cfg), "https://box.tail123.ts.net");
    }

    fn send_raw_http(state: &Arc<ServerState>, raw: &[u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = state.clone();
        let handle = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                handle_connection(stream, &srv);
            }
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        client.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        _ = client.write_all(raw);
        _ = client.shutdown(std::net::Shutdown::Write);
        let mut resp = String::new();
        _ = client.read_to_string(&mut resp);
        handle.join().unwrap();
        resp
    }

    fn authorize_and_get_code(
        state: &ServerState,
        client_id: &str,
        redirect_uri: &str,
        pass: &str,
        verifier: &str,
    ) -> String {
        let ch = loopback::challenge(verifier);
        let auth_get = dispatch(
            &req(
                "GET",
                &format!(
                    "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&code_challenge={ch}&code_challenge_method=S256&state=s1",
                    url_encode(client_id),
                    url_encode(redirect_uri),
                ),
                &[],
                b"",
            ),
            state,
        );
        assert_eq!(auth_get.status, 200);
        let html = String::from_utf8(auth_get.body).unwrap();
        let csrf = html
            .split("name=\"csrf\" value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_string();
        let post_body = format!(
            "csrf={}&client_id={}&redirect_uri={}&code_challenge={ch}&state=s1&scope=omacloud&decision=allow&passphrase={}",
            url_encode(&csrf),
            url_encode(client_id),
            url_encode(redirect_uri),
            url_encode(pass),
        );
        let auth_post = dispatch(&req("POST", "/oauth/authorize", &[], post_body.as_bytes()), state);
        assert_eq!(auth_post.status, 302);
        let loc = auth_post
            .headers
            .iter()
            .find(|(k, _)| k == "location")
            .unwrap()
            .1
            .clone();
        parse_form(loc.split_once('?').unwrap().1).remove("code").unwrap()
    }

    #[test]
    fn manage_files_delete_directory_preserves_excluded_held_hidden_and_symlinks() {
        let (tmp, docs, state, _) = test_server();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "outside-secret").unwrap();

        let project = docs.join("Project");
        fs::create_dir_all(project.join("Sub")).unwrap();
        fs::create_dir_all(project.join("EmptyAllowed")).unwrap();
        fs::create_dir_all(project.join("ExcludedSub")).unwrap();
        fs::create_dir_all(project.join("HeldDir")).unwrap();
        fs::create_dir_all(project.join("raw.nosync")).unwrap();
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::write(project.join("allowed.txt"), "delete me").unwrap();
        fs::write(project.join("Sub/nested.txt"), "delete nested").unwrap();
        fs::write(project.join("ExcludedSub/secret.txt"), "excluded").unwrap();
        fs::write(project.join("HeldDir/.nosync"), "").unwrap();
        fs::write(project.join("HeldDir/local.txt"), "held-local").unwrap();
        fs::write(project.join("raw.nosync/frame.raw"), "raw").unwrap();
        fs::write(project.join("cache.nosync"), "cache").unwrap();
        fs::write(project.join(".env"), "API_KEY=1").unwrap();
        fs::write(project.join(".git/HEAD"), "ref: refs/heads/main").unwrap();
        std::os::unix::fs::symlink(&outside, project.join("escape_link")).unwrap();

        // Also test a clean directory with only allowed entries.
        fs::create_dir_all(docs.join("Clean/Inner")).unwrap();
        fs::write(docs.join("Clean/Inner/file.txt"), "ok").unwrap();

        let mut synced = BTreeMap::new();
        _ = synced.insert("Documents".to_string(), docs.clone());
        let state = ServerState {
            paths: state.paths.clone(),
            config: state.config.clone(),
            csrf: Mutex::new(VecDeque::new()),
            auth_failures: Mutex::new(VecDeque::new()),
            dcr_requests: Mutex::new(VecDeque::new()),
            cimd_cache: Mutex::new(HashMap::new()),
            store_lock: Mutex::new(()),
            sandbox: Mutex::new(None),
            test_sandbox: Some(Sandbox {
                folder_root: docs.parent().map(Path::to_path_buf),
                synced,
                excluded: vec![
                    PathBuf::from("Documents/Private"),
                    PathBuf::from("Documents/Project/ExcludedSub"),
                ],
                include_held: HashSet::new(),
                ignores: omacloud_core::Ignores::defaults(),
                ignore_stamps: (None, None),
                loaded_at: Instant::now(),
            }),
        };

        // Direct access to `.nosync`-held dirs or `*.nosync` entries is refused.
        assert!(state.resolve_path("Documents/Project/HeldDir", true).is_err());
        assert!(state.resolve_path("Documents/Project/HeldDir/local.txt", true).is_err());
        assert!(
            state
                .resolve_path("Documents/Project/raw.nosync/frame.raw", true)
                .is_err()
        );

        let del_res: Value = serde_json::from_str(
            &tool_manage_path(&json!({ "op": "delete", "path": "Documents/Project" }), &state).unwrap(),
        )
        .unwrap();
        assert_eq!(del_res["partial"], true);

        // Allowed entries are removed; every protected entry remains intact.
        assert!(!project.join("allowed.txt").exists());
        assert!(!project.join("Sub").exists());
        assert!(!project.join("EmptyAllowed").exists());
        assert_eq!(
            fs::read_to_string(project.join("ExcludedSub/secret.txt")).unwrap(),
            "excluded"
        );
        assert!(project.join("HeldDir/.nosync").is_file());
        assert_eq!(
            fs::read_to_string(project.join("HeldDir/local.txt")).unwrap(),
            "held-local"
        );
        assert_eq!(fs::read_to_string(project.join("raw.nosync/frame.raw")).unwrap(), "raw");
        assert_eq!(fs::read_to_string(project.join("cache.nosync")).unwrap(), "cache");
        assert_eq!(fs::read_to_string(project.join(".env")).unwrap(), "API_KEY=1");
        assert_eq!(
            fs::read_to_string(project.join(".git/HEAD")).unwrap(),
            "ref: refs/heads/main"
        );
        assert!(
            fs::symlink_metadata(project.join("escape_link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(outside.join("keep.txt")).unwrap(), "outside-secret");

        // Deleting a directory with only allowed entries removes it completely.
        let clean_res: Value = serde_json::from_str(
            &tool_manage_path(&json!({ "op": "delete", "path": "Documents/Clean" }), &state).unwrap(),
        )
        .unwrap();
        assert!(clean_res.get("partial").is_none());
        assert!(!docs.join("Clean").exists());
    }

    #[test]
    fn manage_files_rename_directory_preserves_protected_entries_and_blocks_escape() {
        let (tmp, docs, state, _) = test_server();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "outside").unwrap();

        let project = docs.join("Project");
        fs::create_dir_all(project.join("Sub")).unwrap();
        fs::create_dir_all(project.join("EmptyAllowed")).unwrap();
        fs::create_dir_all(project.join("ExcludedSub")).unwrap();
        fs::create_dir_all(project.join("HeldDir")).unwrap();
        fs::create_dir_all(project.join("raw.nosync")).unwrap();
        fs::create_dir_all(project.join("TargetBlocked")).unwrap();
        fs::write(project.join("allowed.txt"), "move me").unwrap();
        fs::write(project.join("Sub/nested.txt"), "nested").unwrap();
        fs::write(project.join("ExcludedSub/secret.txt"), "excluded").unwrap();
        fs::write(project.join("HeldDir/.nosync"), "").unwrap();
        fs::write(project.join("HeldDir/local.txt"), "held").unwrap();
        fs::write(project.join("raw.nosync/frame.raw"), "raw").unwrap();
        fs::write(project.join("TargetBlocked/x.txt"), "dest-excluded").unwrap();
        fs::write(project.join(".env"), "SECRET=1").unwrap();
        std::os::unix::fs::symlink(&outside, project.join("escape_link")).unwrap();

        let mut synced = BTreeMap::new();
        _ = synced.insert("Documents".to_string(), docs.clone());
        let state = ServerState {
            paths: state.paths.clone(),
            config: state.config.clone(),
            csrf: Mutex::new(VecDeque::new()),
            auth_failures: Mutex::new(VecDeque::new()),
            dcr_requests: Mutex::new(VecDeque::new()),
            cimd_cache: Mutex::new(HashMap::new()),
            store_lock: Mutex::new(()),
            sandbox: Mutex::new(None),
            test_sandbox: Some(Sandbox {
                folder_root: docs.parent().map(Path::to_path_buf),
                synced,
                excluded: vec![
                    PathBuf::from("Documents/Project/ExcludedSub"),
                    PathBuf::from("Documents/Archive/TargetBlocked"),
                ],
                include_held: HashSet::new(),
                ignores: omacloud_core::Ignores::defaults(),
                ignore_stamps: (None, None),
                loaded_at: Instant::now(),
            }),
        };

        let res: Value = serde_json::from_str(
            &tool_manage_path(
                &json!({ "op": "rename", "path": "Documents/Project", "to": "Documents/Archive" }),
                &state,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(res["to"], "Documents/Archive");
        assert_eq!(res["partial"], true);

        // Allowed entries moved to Documents/Archive.
        assert_eq!(fs::read_to_string(docs.join("Archive/allowed.txt")).unwrap(), "move me");
        assert_eq!(
            fs::read_to_string(docs.join("Archive/Sub/nested.txt")).unwrap(),
            "nested"
        );
        assert!(docs.join("Archive/EmptyAllowed").is_dir());
        assert!(!project.join("allowed.txt").exists());
        assert!(!project.join("Sub").exists());
        assert!(!project.join("EmptyAllowed").exists());

        // Excluded, held, *.nosync, hidden, symlink, and destination-excluded entries stayed behind.
        for absent in [
            "Archive/ExcludedSub",
            "Archive/HeldDir",
            "Archive/raw.nosync",
            "Archive/TargetBlocked",
            "Archive/.env",
            "Archive/escape_link",
        ] {
            assert!(
                fs::symlink_metadata(docs.join(absent)).is_err(),
                "{absent} must not move"
            );
        }
        assert_eq!(
            fs::read_to_string(project.join("ExcludedSub/secret.txt")).unwrap(),
            "excluded"
        );
        assert_eq!(fs::read_to_string(project.join("HeldDir/local.txt")).unwrap(), "held");
        assert_eq!(fs::read_to_string(project.join("raw.nosync/frame.raw")).unwrap(), "raw");
        assert_eq!(
            fs::read_to_string(project.join("TargetBlocked/x.txt")).unwrap(),
            "dest-excluded"
        );
        assert_eq!(fs::read_to_string(project.join(".env")).unwrap(), "SECRET=1");
        assert!(
            fs::symlink_metadata(project.join("escape_link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // Remove the destination-only blocked subdir so Documents/Project contains ONLY protected entries.
        fs::remove_dir_all(project.join("TargetBlocked")).unwrap();
        assert!(
            tool_manage_path(
                &json!({ "op": "rename", "path": "Documents/Project", "to": "Documents/Exposed" }),
                &state,
            )
            .is_err()
        );
        assert!(!docs.join("Exposed").exists());

        // Self/recursive rename is refused.
        assert!(
            tool_manage_path(
                &json!({ "op": "rename", "path": "Documents/Archive", "to": "Documents/Archive/Nested" }),
                &state,
            )
            .is_err()
        );
    }

    #[test]
    fn confidential_client_requires_secret_on_refresh_and_code_exchange() {
        let (_tmp, _docs, state, pass) = test_server();
        let redirect = "https://client.example/cb";
        let reg_body = json!({
            "client_name": "ConfidentialApp",
            "redirect_uris": [redirect],
            "token_endpoint_auth_method": "client_secret_post",
        })
        .to_string();
        let reg = dispatch(&req("POST", "/oauth/register", &[], reg_body.as_bytes()), &state);
        assert_eq!(reg.status, 201);
        let reg_json: Value = serde_json::from_slice(&reg.body).unwrap();
        let client_id = reg_json["client_id"].as_str().unwrap().to_string();
        let client_secret = reg_json["client_secret"].as_str().unwrap().to_string();

        let verifier = "x".repeat(64);
        let code = authorize_and_get_code(&state, &client_id, redirect, &pass, &verifier);

        // Code exchange without client_secret or with wrong client_secret returns 401.
        let no_sec = format!(
            "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={verifier}",
            url_encode(&code),
            url_encode(redirect),
            url_encode(&client_id),
        );
        assert_eq!(
            dispatch(&req("POST", "/oauth/token", &[], no_sec.as_bytes()), &state).status,
            401
        );
        let bad_sec = format!("{no_sec}&client_secret=wrong");
        assert_eq!(
            dispatch(&req("POST", "/oauth/token", &[], bad_sec.as_bytes()), &state).status,
            401
        );

        // Valid code exchange with client_secret succeeds.
        let ok_code = format!("{no_sec}&client_secret={}", url_encode(&client_secret));
        let tok = dispatch(&req("POST", "/oauth/token", &[], ok_code.as_bytes()), &state);
        assert_eq!(tok.status, 200);
        let tok_json: Value = serde_json::from_slice(&tok.body).unwrap();
        let refresh = tok_json["refresh_token"].as_str().unwrap().to_string();

        // HIGH-12 regression: omitting client_id on refresh_token MUST NOT skip client_secret check.
        let omit_both = format!("grant_type=refresh_token&refresh_token={}", url_encode(&refresh));
        assert_eq!(
            dispatch(&req("POST", "/oauth/token", &[], omit_both.as_bytes()), &state).status,
            401
        );
        let omit_id = format!("{omit_both}&client_secret={}", url_encode(&client_secret));
        assert_eq!(
            dispatch(&req("POST", "/oauth/token", &[], omit_id.as_bytes()), &state).status,
            401
        );
        let wrong_sec = format!("{omit_both}&client_id={}&client_secret=wrong", url_encode(&client_id));
        assert_eq!(
            dispatch(&req("POST", "/oauth/token", &[], wrong_sec.as_bytes()), &state).status,
            401
        );

        // Conflicting Basic auth vs form client_id is rejected.
        let basic_val = format!("Basic {}", B64_STD.encode(format!("{client_id}:{client_secret}")));
        let conflict = format!("{omit_both}&client_id=other_client");
        assert_eq!(
            dispatch(
                &req(
                    "POST",
                    "/oauth/token",
                    &[("authorization", &basic_val)],
                    conflict.as_bytes(),
                ),
                &state,
            )
            .status,
            401
        );

        // Valid refresh via HTTP Basic auth succeeds and rotates refresh token.
        let refreshed = dispatch(
            &req(
                "POST",
                "/oauth/token",
                &[("authorization", &basic_val)],
                omit_both.as_bytes(),
            ),
            &state,
        );
        assert_eq!(refreshed.status, 200);
        let refresh2 = serde_json::from_slice::<Value>(&refreshed.body).unwrap()["refresh_token"]
            .as_str()
            .unwrap()
            .to_string();

        // Even if the client record is removed from state.clients AND legacy client_secret_hash is None,
        // unknown non-CIMD clients must be refused (never fall through unauthenticated).
        {
            let _lock = state.lock_state().unwrap();
            let mut st = load_state(&state.paths).unwrap();
            st.clients.clear();
            st.tokens[0].client_secret_hash = None;
            save_state(&state.paths, &st).unwrap();
        }
        let evicted_req = format!("grant_type=refresh_token&refresh_token={}", url_encode(&refresh2));
        assert_eq!(
            dispatch(&req("POST", "/oauth/token", &[], evicted_req.as_bytes()), &state).status,
            401
        );
    }

    #[test]
    fn dcr_rate_limits_and_never_evicts_clients_with_active_codes_or_tokens() {
        let (_tmp, _docs, state, _) = test_server();
        let now = unix_now();

        // Pre-populate MAX_DCR_CLIENTS clients: #0 has an active code, #1 has an active token, #2..#99 inactive.
        {
            let _lock = state.lock_state().unwrap();
            let mut st = load_state(&state.paths).unwrap();
            for i in 0..MAX_DCR_CLIENTS {
                st.clients.push(OAuthClient {
                    client_id: format!("omc_client_{i:03}"),
                    client_name: format!("App {i}"),
                    redirect_uris: vec!["https://app.example/cb".into()],
                    token_endpoint_auth_method: "client_secret_post".into(),
                    client_secret_hash: Some(sha256_hex(b"sec")),
                    created_at: now,
                });
            }
            st.codes.push(AuthCode {
                code_hash: sha256_hex(b"code0"),
                client_id: "omc_client_000".into(),
                client_name: "App 0".into(),
                redirect_uri: "https://app.example/cb".into(),
                code_challenge: "c".repeat(43),
                scope: MCP_SCOPE.into(),
                read_only: false,
                expires_at: now + 300,
                client_secret_hash: Some(sha256_hex(b"sec")),
            });
            st.tokens.push(TokenRecord {
                id: "tok1".into(),
                client_id: "omc_client_001".into(),
                client_name: "App 1".into(),
                access_hash: sha256_hex(b"acc1"),
                refresh_hash: Some(sha256_hex(b"ref1")),
                access_expires_at: now + 3600,
                refresh_expires_at: now + 86_400,
                created_at: now,
                last_used_at: now,
                read_only: false,
                client_secret_hash: Some(sha256_hex(b"sec")),
            });
            save_state(&state.paths, &st).unwrap();
        }

        let reg_body = json!({ "redirect_uris": ["https://new.example/cb"] }).to_string();
        let reg = dispatch(&req("POST", "/oauth/register", &[], reg_body.as_bytes()), &state);
        assert_eq!(reg.status, 201);
        let st = load_state(&state.paths).unwrap();
        assert_eq!(st.clients.len(), MAX_DCR_CLIENTS);
        assert!(st.clients.iter().any(|c| c.client_id == "omc_client_000"));
        assert!(st.clients.iter().any(|c| c.client_id == "omc_client_001"));
        assert!(
            !st.clients.iter().any(|c| c.client_id == "omc_client_002"),
            "oldest inactive client should be evicted instead of active clients"
        );

        // When every client has an active token, DCR refuses instead of evicting any active client.
        {
            let _lock = state.lock_state().unwrap();
            let mut st = load_state(&state.paths).unwrap();
            for c in &st.clients {
                st.tokens.push(TokenRecord {
                    id: format!("t_{}", c.client_id),
                    client_id: c.client_id.clone(),
                    client_name: c.client_name.clone(),
                    access_hash: sha256_hex(c.client_id.as_bytes()),
                    refresh_hash: None,
                    access_expires_at: now + 3600,
                    refresh_expires_at: now + 3600,
                    created_at: now,
                    last_used_at: now,
                    read_only: false,
                    client_secret_hash: c.client_secret_hash.clone(),
                });
            }
            save_state(&state.paths, &st).unwrap();
        }
        let full = dispatch(&req("POST", "/oauth/register", &[], reg_body.as_bytes()), &state);
        assert_eq!(full.status, 429);
        assert_eq!(load_state(&state.paths).unwrap().clients.len(), MAX_DCR_CLIENTS);

        // Rate limit rejects bursts exceeding MAX_DCR_PER_WINDOW within DCR_WINDOW.
        let (_tmp2, _docs2, fresh, _) = test_server();
        for _ in 0..MAX_DCR_PER_WINDOW {
            let r = dispatch(&req("POST", "/oauth/register", &[], reg_body.as_bytes()), &fresh);
            assert_eq!(r.status, 201);
        }
        let limited = dispatch(&req("POST", "/oauth/register", &[], reg_body.as_bytes()), &fresh);
        assert_eq!(limited.status, 429);
        assert!(limited.headers.iter().any(|(k, v)| k == "retry-after" && v == "60"));
    }

    #[test]
    fn http_reader_enforces_line_header_oauth_body_and_chunk_bounds() {
        let (_tmp, _docs, state, _) = test_server();

        // 1. Oversized request line (> 8 KiB) -> 431
        let huge_line = format!(
            "GET /{} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "a".repeat(MAX_LINE_BYTES + 16)
        );
        assert!(
            send_raw_http(&state, huge_line.as_bytes()).starts_with("HTTP/1.1 431 "),
            "oversized request line must return 431"
        );

        // 2. Oversized single header line (> 8 KiB) -> 431
        let huge_hdr = format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Big: {}\r\n\r\n",
            "b".repeat(MAX_LINE_BYTES + 16)
        );
        assert!(
            send_raw_http(&state, huge_hdr.as_bytes()).starts_with("HTTP/1.1 431 "),
            "oversized header line must return 431"
        );

        // 3. Total headers > 64 KiB -> 431
        let mut many_big = String::from("GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n");
        for i in 0..40 {
            many_big.push_str(&format!("X-H{i}: {}\r\n", "c".repeat(2048)));
        }
        many_big.push_str("\r\n");
        assert!(
            send_raw_http(&state, many_big.as_bytes()).starts_with("HTTP/1.1 431 "),
            "total headers > 64 KiB must return 431"
        );

        // 4. Too many headers (> 128) -> 431
        let mut too_many = String::from("GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n");
        for i in 0..=MAX_HEADERS_COUNT {
            too_many.push_str(&format!("X-N{i}: 1\r\n"));
        }
        too_many.push_str("\r\n");
        assert!(
            send_raw_http(&state, too_many.as_bytes()).starts_with("HTTP/1.1 431 "),
            "more than 128 headers must return 431"
        );

        // 5. /oauth/* body > 64 KiB (Content-Length) -> 413
        let big_oauth = format!(
            "POST /oauth/token HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n",
            MAX_OAUTH_BODY_BYTES + 1
        );
        assert!(
            send_raw_http(&state, big_oauth.as_bytes()).starts_with("HTTP/1.1 413 "),
            "/oauth/* body > 64 KiB must return 413"
        );

        // 6. /oauth/* chunked body > 64 KiB -> 413
        let big_chunk = format!(
            "POST /oauth/register HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            MAX_OAUTH_BODY_BYTES + 1,
            "z".repeat(MAX_OAUTH_BODY_BYTES + 1),
        );
        assert!(
            send_raw_http(&state, big_chunk.as_bytes()).starts_with("HTTP/1.1 413 "),
            "/oauth/* chunked body > 64 KiB must return 413"
        );

        // 7. Invalid chunk size -> 400
        let bad_chunk = b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\nZZZZ\r\n";
        assert!(
            send_raw_http(&state, bad_chunk).starts_with("HTTP/1.1 400 "),
            "invalid chunk size must return 400"
        );

        // 8. Oversized chunk trailer -> 431
        let huge_trailer = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX-T: {}\r\n\r\n",
            "t".repeat(MAX_LINE_BYTES + 16)
        );
        assert!(
            send_raw_http(&state, huge_trailer.as_bytes()).starts_with("HTTP/1.1 431 "),
            "oversized chunk trailer must return 431"
        );

        // 9. Conflicting Transfer-Encoding + Content-Length -> 400
        let conflict =
            b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\n";
        assert!(
            send_raw_http(&state, conflict).starts_with("HTTP/1.1 400 "),
            "conflicting framing headers must return 400"
        );
    }

    #[test]
    fn active_guard_recovers_on_panic_busy_sends_503_and_poisoned_mutex_recovers() {
        // RAII ActiveGuard enforces limit and decrements even when a handler thread panics.
        let active = Arc::new(AtomicUsize::new(0));
        let g1 = ActiveGuard::try_acquire(&active, 1).expect("first slot");
        assert!(ActiveGuard::try_acquire(&active, 1).is_none());
        let a2 = active.clone();
        let panic_res = std::thread::spawn(move || {
            let _moved = g1;
            assert_eq!(a2.load(Ordering::Acquire), 1);
            panic!("simulated handler panic");
        })
        .join();
        assert!(panic_res.is_err());
        assert_eq!(active.load(Ordering::Acquire), 0);
        assert!(ActiveGuard::try_acquire(&active, 1).is_some());

        // write_busy delivers 503 promptly without stalling.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            write_busy(stream);
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut out = String::new();
        client.read_to_string(&mut out).unwrap();
        srv.join().unwrap();
        assert!(out.starts_with("HTTP/1.1 503 Service Unavailable\r\n"));
        assert!(out.ends_with("server busy\n"));

        // Poisoned mutexes recover cleanly instead of panicking subsequent requests.
        let (_tmp, _docs, state, _) = test_server();
        let s2 = state.clone();
        let _ = std::thread::spawn(move || {
            let _g = s2.csrf.lock().unwrap();
            panic!("poison csrf");
        })
        .join();
        assert!(state.csrf.is_poisoned());
        let tok = state.issue_csrf();
        assert!(state.consume_csrf(&tok));
    }

    #[test]
    fn state_lock_serializes_concurrent_updates_and_preserves_revocations() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_tmp, _docs, state, _) = test_server();
        let (_raw_a, rec_a) = mint_static_token(&state.paths, "client-a", false).unwrap();
        let (raw_b, rec_b) = mint_static_token(&state.paths, "client-b", false).unwrap();

        // Force token B's last_used_at to be stale so authenticate_bearer performs a state write.
        {
            let _lock = state.lock_state().unwrap();
            let mut st = load_state(&state.paths).unwrap();
            st.tokens.iter_mut().find(|t| t.id == rec_b.id).unwrap().last_used_at = 0;
            save_state(&state.paths, &st).unwrap();
        }

        // Verify state.lock has mode 0600.
        let mode = fs::metadata(state.paths.state_lock_file())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "state.lock must be mode 0600");

        // Hold an independent flock handle (simulating another process) while CLI revoke, CLI pair,
        // and server authenticate_bearer all race to update state.json.
        let paths_t1 = state.paths.clone();
        let paths_t2 = state.paths.clone();
        let paths_t3 = state.paths.clone();
        let state_t4 = state.clone();
        let id_a = rec_a.id.clone();
        let auth_hdr = format!("Bearer {raw_b}");
        let (tx, rx) = std::sync::mpsc::channel();

        let t1 = std::thread::spawn(move || {
            let _lock = lock_state_file(&paths_t1).unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(80));
            let mut st = load_state(&paths_t1).unwrap();
            st.pair_codes.push(PairCode {
                hash: sha256_hex(b"T1CODE"),
                expires_at: unix_now() + 600,
            });
            save_state(&paths_t1, &st).unwrap();
        });
        rx.recv().unwrap();

        let t2 = std::thread::spawn(move || revoke_tokens(&paths_t2, Some(&id_a), false).unwrap());
        let t3 = std::thread::spawn(move || create_pair_code(&paths_t3).unwrap());
        let t4 = std::thread::spawn(move || {
            authenticate_bearer(&req("POST", "/mcp", &[("authorization", &auth_hdr)], b"{}"), &state_t4)
        });

        t1.join().unwrap();
        assert_eq!(t2.join().unwrap(), 1);
        let (pair_code, _) = t3.join().unwrap();
        assert_eq!(t4.join().unwrap(), Some(false));

        let final_st = load_state(&state.paths).unwrap();
        assert!(
            !final_st.tokens.iter().any(|t| t.id == rec_a.id),
            "revoked token must not be resurrected by concurrent last_used_at write"
        );
        let tok_b = final_st
            .tokens
            .iter()
            .find(|t| t.id == rec_b.id)
            .expect("token B must remain");
        assert!(tok_b.last_used_at > 0, "token B last_used_at must be updated");
        assert!(
            final_st.pair_codes.iter().any(|p| p.hash == sha256_hex(b"T1CODE")),
            "pair code from first locker must survive"
        );
        assert!(
            final_st
                .pair_codes
                .iter()
                .any(|p| p.hash == sha256_hex(normalize_code(&pair_code).as_bytes())),
            "pair code from CLI helper must survive"
        );
    }

    #[test]
    fn cimd_blocks_non_global_ips_dns_stays_in_memory_and_csrf_is_capped() {
        // Non-global IPv4 and IPv6 addresses must all be rejected.
        for bad_ip in [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "100.100.100.100",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:8.8.8.8",
            "64:ff9b::127.0.0.1",
            "100::1",
            "fc00::1",
            "fd7a:115c:a1e0::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:0001::1",
            "3fff::1",
        ] {
            let ip: IpAddr = bad_ip.parse().unwrap();
            assert!(!is_global_ip(ip), "{bad_ip} must be rejected as non-global");
        }
        for good_ip in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "2001:4860:4860::8888",
            "2606:4700:4700::1111",
        ] {
            let ip: IpAddr = good_ip.parse().unwrap();
            assert!(is_global_ip(ip), "{good_ip} must be accepted as global");
        }

        // URL validation rejects HTTP, loopback/local/internal hosts, userinfo, fragments, root paths, and non-global IPs.
        for bad_url in [
            "http://example.com/meta.json",
            "https://localhost/meta.json",
            "https://localhost./meta.json",
            "https://sub.localhost/meta.json",
            "https://box.local/meta.json",
            "https://svc.internal/meta.json",
            "https://nas.home.arpa/meta.json",
            "https://user@example.com/meta.json",
            "https://example.com/",
            "https://example.com/meta.json#frag",
            "https://127.0.0.1/meta.json",
            "https://100.64.0.1/meta.json",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/meta.json",
            "https://[fc00::1]/meta.json",
            "https://[fe80::1]/meta.json",
            "https://[::ffff:127.0.0.1]/meta.json",
        ] {
            assert!(!is_safe_cimd_url(bad_url), "{bad_url} must be rejected");
        }
        assert!(is_safe_cimd_url("https://claude.ai/oauth/client.json"));

        // DNS check rejects hostnames and alternate IP notations that resolve to loopback.
        for dns_loopback in [
            "https://localhost/meta.json",
            "https://2130706433/meta.json",
            "https://0177.0.0.1/meta.json",
        ] {
            let parsed = omacloud_core::http::Url::parse(dns_loopback).unwrap();
            assert!(
                !resolve_cimd_addrs_global(&parsed),
                "{dns_loopback} must be rejected after DNS resolution"
            );
        }

        // In-memory CIMD cache is bounded at MAX_CIMD_CACHE, never writes to state.json,
        // and still supports the full authorize -> token -> refresh lifecycle.
        let (_tmp, _docs, state, pass) = test_server();
        for i in 0..(MAX_CIMD_CACHE + 25) {
            cache_cimd_client(
                &state,
                OAuthClient {
                    client_id: format!("https://client-{i}.example/meta.json"),
                    client_name: format!("CIMD {i}"),
                    redirect_uris: vec!["https://client.example/cb".into()],
                    token_endpoint_auth_method: "none".into(),
                    client_secret_hash: None,
                    created_at: unix_now(),
                },
            );
        }
        assert_eq!(lock_unpoisoned(&state.cimd_cache).len(), MAX_CIMD_CACHE);
        assert!(
            load_state(&state.paths).unwrap().clients.is_empty(),
            "CIMD clients must never be persisted to state.json"
        );

        let cimd_id = format!("https://client-{}.example/meta.json", MAX_CIMD_CACHE + 24);
        let verifier = "c".repeat(64);
        let code = authorize_and_get_code(&state, &cimd_id, "https://client.example/cb", &pass, &verifier);
        let tok_body = format!(
            "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={verifier}",
            url_encode(&code),
            url_encode("https://client.example/cb"),
            url_encode(&cimd_id),
        );
        let tok = dispatch(&req("POST", "/oauth/token", &[], tok_body.as_bytes()), &state);
        assert_eq!(tok.status, 200);
        let refresh = serde_json::from_slice::<Value>(&tok.body).unwrap()["refresh_token"]
            .as_str()
            .unwrap()
            .to_string();
        // Clear in-memory CIMD cache (simulating server restart) and verify refresh still works.
        lock_unpoisoned(&state.cimd_cache).clear();
        let ref_body = format!(
            "grant_type=refresh_token&refresh_token={}&client_id={}",
            url_encode(&refresh),
            url_encode(&cimd_id),
        );
        assert_eq!(
            dispatch(&req("POST", "/oauth/token", &[], ref_body.as_bytes()), &state).status,
            200
        );
        assert!(load_state(&state.paths).unwrap().clients.is_empty());

        // CSRF queue is capped at MAX_CSRF_TOKENS with FIFO eviction.
        let mut issued = Vec::new();
        for _ in 0..(MAX_CSRF_TOKENS + 32) {
            issued.push(state.issue_csrf());
        }
        assert_eq!(lock_unpoisoned(&state.csrf).len(), MAX_CSRF_TOKENS);
        assert!(!state.consume_csrf(&issued[0]), "oldest CSRF token must be evicted");
        assert!(
            state.consume_csrf(issued.last().unwrap()),
            "newest CSRF token must remain valid"
        );
    }

    #[test]
    fn sandbox_enforces_user_ignore_folder_ignore_and_deep_nosync_across_all_tools() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let docs = home.join("Documentos"); // localized on-disk name mapped from account `Documents`
        fs::create_dir_all(docs.join("Project/A/B/DeepHeld")).unwrap();
        fs::create_dir_all(docs.join("Project/Build")).unwrap();
        fs::create_dir_all(docs.join("Project/Keep")).unwrap();
        fs::write(docs.join("Project/allowed.txt"), "visible needle").unwrap();
        fs::write(docs.join("Project/chosen-off.txt"), "chosen off needle").unwrap();
        fs::write(docs.join("Project/debug.log"), "log needle").unwrap();
        fs::write(docs.join("Project/keep.log"), "keep log needle").unwrap();
        fs::write(docs.join("Project/local-disk.txt"), "localized needle").unwrap();
        fs::write(docs.join("Project/Build/out.o"), "build needle").unwrap();
        fs::write(docs.join("Project/Keep/sub.txt"), "nested ok").unwrap();
        fs::write(docs.join("Project/A/B/DeepHeld/.nosync"), "").unwrap();
        fs::write(docs.join("Project/A/B/DeepHeld/secret.txt"), "deep held needle").unwrap();

        // User ignore file (`choose <file> off` writes anchored rules to `<config>.ignore`)
        let cfg_path = tmp.path().join("acct.toml");
        let mcp_paths = McpPaths::new(&tmp.path().join("acct.d"), Some(cfg_path.clone()));
        fs::write(
            mcp_paths.ignore_file().unwrap(),
            "/Documents/Project/chosen-off.txt\n/Documents/IgnoredNewDir/\n",
        )
        .unwrap();
        // Folder `.omacloudignore` in home root
        fs::write(
            home.join(".omacloudignore"),
            "*.log\n!keep.log\nBuild/\nDocumentos/Project/local-disk.txt\n",
        )
        .unwrap();

        let (cfg, _) = init_mcp(&mcp_paths, Some("127.0.0.1:0".into()), None, Some(false), true).unwrap();
        let (ignores, ignore_stamps) = Sandbox::load_ignores(&mcp_paths, Some(&home)).unwrap();
        let mut synced = BTreeMap::new();
        _ = synced.insert("Documents".to_string(), docs.clone());
        let state = ServerState {
            paths: mcp_paths,
            config: cfg,
            csrf: Mutex::new(VecDeque::new()),
            auth_failures: Mutex::new(VecDeque::new()),
            dcr_requests: Mutex::new(VecDeque::new()),
            cimd_cache: Mutex::new(HashMap::new()),
            store_lock: Mutex::new(()),
            sandbox: Mutex::new(None),
            test_sandbox: Some(Sandbox {
                folder_root: Some(home.clone()),
                synced,
                excluded: Vec::new(),
                include_held: HashSet::new(),
                ignores,
                ignore_stamps,
                loaded_at: Instant::now(),
            }),
        };

        // 1. resolve_path blocks user-ignored, .omacloudignore-matched, localized-disk-ignored, and deep .nosync paths
        for blocked in [
            "Documents/Project/chosen-off.txt",
            "Documents/Project/debug.log",
            "Documents/Project/Build",
            "Documents/Project/Build/out.o",
            "Documents/Project/local-disk.txt",
            "Documents/Project/A/B/DeepHeld",
            "Documents/Project/A/B/DeepHeld/secret.txt",
        ] {
            assert!(
                state.resolve_path(blocked, true).is_err(),
                "resolve_path must block {blocked}"
            );
        }
        // Negated `!keep.log` and normal files remain accessible.
        assert!(state.resolve_path("Documents/Project/keep.log", true).is_ok());
        assert!(state.resolve_path("Documents/Project/allowed.txt", true).is_ok());
        // mkdir into an ignored directory pattern (`/Documents/IgnoredNewDir/`) is blocked too.
        assert!(
            tool_manage_path(&json!({ "op": "mkdir", "path": "Documents/IgnoredNewDir" }), &state).is_err(),
            "mkdir must reject directory-only ignore rule"
        );
        assert!(!docs.join("IgnoredNewDir").exists());

        // 2. tool_list_files hides ignored files, ignored dirs, and deep .nosync dirs
        let listed: Value =
            serde_json::from_str(&tool_list_files("Documents/Project", &state, false).unwrap()).unwrap();
        let names: Vec<&str> = listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["name"].as_str())
            .collect();
        assert!(names.contains(&"allowed.txt"), "{names:?}");
        assert!(names.contains(&"keep.log"), "{names:?}");
        assert!(!names.contains(&"chosen-off.txt"), "{names:?}");
        assert!(!names.contains(&"debug.log"), "{names:?}");
        assert!(!names.contains(&"Build"), "{names:?}");
        assert!(!names.contains(&"local-disk.txt"), "{names:?}");
        let deep_list: Value =
            serde_json::from_str(&tool_list_files("Documents/Project/A/B", &state, false).unwrap()).unwrap();
        assert!(
            deep_list["items"].as_array().unwrap().is_empty(),
            "deep .nosync dir must be hidden from list_files"
        );

        // 3. tool_search_files skips ignored files, ignored dirs, and deep .nosync dirs
        let searched: Value = serde_json::from_str(
            &tool_search_files(&json!({ "query": "needle", "folder": "Documents" }), &state).unwrap(),
        )
        .unwrap();
        let hit_paths: Vec<&str> = searched["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["path"].as_str())
            .collect();
        assert!(hit_paths.contains(&"Documents/Project/allowed.txt"), "{hit_paths:?}");
        assert!(hit_paths.contains(&"Documents/Project/keep.log"), "{hit_paths:?}");
        assert_eq!(
            hit_paths.len(),
            2,
            "must not leak ignored or deep .nosync hits: {hit_paths:?}"
        );

        // 4. rename_subtree leaves ignored and deep .nosync entries behind (never moves them out of rules)
        let ren: Value = serde_json::from_str(
            &tool_manage_path(
                &json!({ "op": "rename", "path": "Documents/Project", "to": "Documents/Moved" }),
                &state,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(ren["partial"], true);
        assert!(docs.join("Moved/allowed.txt").is_file());
        assert!(docs.join("Moved/keep.log").is_file());
        assert!(docs.join("Moved/Keep/sub.txt").is_file());
        for stayed in [
            "Project/chosen-off.txt",
            "Project/debug.log",
            "Project/Build/out.o",
            "Project/local-disk.txt",
            "Project/A/B/DeepHeld/secret.txt",
        ] {
            assert!(docs.join(stayed).is_file(), "{stayed} must stay in place");
        }
        for absent in [
            "Moved/chosen-off.txt",
            "Moved/debug.log",
            "Moved/Build",
            "Moved/local-disk.txt",
            "Moved/A/B/DeepHeld",
        ] {
            assert!(!docs.join(absent).exists(), "{absent} must not move into Moved/");
        }

        // 5. delete_subtree preserves ignored and deep .nosync entries
        fs::write(docs.join("Project/disposable.txt"), "rm me").unwrap();
        let del: Value = serde_json::from_str(
            &tool_manage_path(&json!({ "op": "delete", "path": "Documents/Project" }), &state).unwrap(),
        )
        .unwrap();
        assert_eq!(del["partial"], true);
        assert!(!docs.join("Project/disposable.txt").exists());
        for preserved in [
            "Project/chosen-off.txt",
            "Project/debug.log",
            "Project/Build/out.o",
            "Project/local-disk.txt",
            "Project/A/B/DeepHeld/secret.txt",
        ] {
            assert!(docs.join(preserved).is_file(), "{preserved} must survive delete");
        }
    }

    #[test]
    fn search_files_skips_fifos_without_hanging() {
        use std::ffi::CString;

        let (_tmp, docs, state, _) = test_server();
        let fifo_nonmatch = docs.join("zebra.fifo");
        let fifo_match = docs.join("omacloud.fifo");
        for fifo in [&fifo_nonmatch, &fifo_match] {
            let c_path = CString::new(fifo.to_str().unwrap()).unwrap();
            // SAFETY: valid NUL-terminated path with mode 0600
            assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        }

        let res: Value = serde_json::from_str(
            &tool_search_files(&json!({ "query": "omacloud", "folder": "Documents" }), &state).unwrap(),
        )
        .unwrap();
        let hits: Vec<&str> = res["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["path"].as_str())
            .collect();
        assert_eq!(hits, vec!["Documents/notes.md"]);
    }

    #[test]
    fn enable_systemd_unit_runs_enable_then_restart() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("systemctl.log");
        let fake_ok = tmp.path().join("fake-systemctl-ok");
        fs::write(
            &fake_ok,
            format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n", log.display()),
        )
        .unwrap();
        fs::set_permissions(&fake_ok, fs::Permissions::from_mode(0o755)).unwrap();

        enable_systemd_unit_with(&fake_ok).unwrap();
        let calls: Vec<String> = fs::read_to_string(&log).unwrap().lines().map(str::to_string).collect();
        assert_eq!(
            calls,
            vec![
                "--user enable omacloud-mcp.service",
                "--user restart omacloud-mcp.service",
            ]
        );

        // Failing restart returns Err.
        let fake_fail_restart = tmp.path().join("fake-systemctl-fail-restart");
        fs::write(
            &fake_fail_restart,
            "#!/bin/sh\nif [ \"$2\" = \"restart\" ]; then exit 1; fi\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&fake_fail_restart, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(enable_systemd_unit_with(&fake_fail_restart).is_err());
    }

    #[test]
    fn revoke_tokens_rejects_empty_missing_and_ambiguous_ids() {
        let (_tmp, _docs, state, _) = test_server();
        // Insert two tokens sharing a prefix ("ab") and a third distinct token ("cd").
        {
            let _lock = state.lock_state().unwrap();
            let mut st = load_state(&state.paths).unwrap();
            let now = unix_now();
            for (id, name) in [("ab110000", "App 1"), ("ab220000", "App 2"), ("cd330000", "App 3")] {
                st.tokens.push(TokenRecord {
                    id: id.into(),
                    client_id: "personal".into(),
                    client_name: name.into(),
                    access_hash: sha256_hex(id.as_bytes()),
                    refresh_hash: None,
                    access_expires_at: now + 3600,
                    refresh_expires_at: now + 3600,
                    created_at: now,
                    last_used_at: now,
                    read_only: false,
                    client_secret_hash: None,
                });
            }
            save_state(&state.paths, &st).unwrap();
        }

        // Empty / whitespace / None id without --all must fail with usage and touch 0 tokens.
        for bad in [None, Some(""), Some("   ")] {
            let err = revoke_tokens(&state.paths, bad, false).unwrap_err();
            assert_eq!(fail::classify(&err).code, "usage");
        }
        assert_eq!(load_state(&state.paths).unwrap().tokens.len(), 3);

        // Missing token id fails with not_found.
        let err = revoke_tokens(&state.paths, Some("zzzz"), false).unwrap_err();
        assert_eq!(fail::classify(&err).code, "not_found");
        assert_eq!(load_state(&state.paths).unwrap().tokens.len(), 3);

        // Ambiguous prefix fails with ambiguous (Kind::Usage) and touches 0 tokens.
        let err = revoke_tokens(&state.paths, Some("ab"), false).unwrap_err();
        let classified = fail::classify(&err);
        assert_eq!(classified.code, "ambiguous");
        assert_eq!(classified.kind, crate::output::Kind::Usage);
        assert_eq!(load_state(&state.paths).unwrap().tokens.len(), 3);

        // Unique prefix revokes exactly that token.
        assert_eq!(revoke_tokens(&state.paths, Some("ab11"), false).unwrap(), 1);
        let ids: Vec<String> = load_state(&state.paths)
            .unwrap()
            .tokens
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, vec!["ab220000", "cd330000"]);

        // --all revokes all remaining tokens.
        assert_eq!(revoke_tokens(&state.paths, None, true).unwrap(), 2);
        assert!(load_state(&state.paths).unwrap().tokens.is_empty());
    }
}
