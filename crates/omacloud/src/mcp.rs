//! Built-in Streamable HTTP + OAuth 2.1 MCP server for tunneling your Omarchy
//! computer's Omacloud synced folders to remote AI clients (Gemini mobile/web,
//! Claude mobile/web, ChatGPT, etc.) while staying 100% zero-knowledge E2EE.
//!
//! Binds loopback-only (`127.0.0.1:7432` by default) and is meant to be exposed
//! through an HTTPS tunnel you control (such as `tailscale funnel` or
//! `cloudflared tunnel`). Keys never leave this machine.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{IpAddr, TcpListener, TcpStream},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64_STD};
use log::{info, warn};
use omacloud_core::{head::write_private, ignore::TEMP_PREFIX};
use rand::{Rng as _, RngExt as _, rand_core::UnwrapErr, rngs::SysRng};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::{fail, loopback};

pub const DEFAULT_BIND: &str = "127.0.0.1:7432";
const MCP_SCOPE: &str = "omacloud";
const MAX_CONCURRENT_CONNS: usize = 32;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_READ_BYTES: usize = 512 * 1024;
const MAX_WRITE_BYTES: usize = 10 * 1024 * 1024;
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

fn save_config(paths: &McpPaths, cfg: &McpConfig) -> Result<()> {
    fs::create_dir_all(&paths.dir)?;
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
    fs::create_dir_all(&paths.dir)?;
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
    };
    let mut state = load_state(paths)?;
    state.tokens.push(record.clone());
    save_state(paths, &state)?;
    Ok((raw, record))
}

/// Revoke one token by ID prefix or all tokens. Returns number revoked.
pub fn revoke_tokens(paths: &McpPaths, id: Option<&str>, all: bool) -> Result<usize> {
    let mut state = load_state(paths)?;
    let before = state.tokens.len();
    if all {
        state.tokens.clear();
        state.codes.clear();
    } else if let Some(target) = id {
        state.tokens.retain(|t| t.id != target && !t.id.starts_with(target));
    }
    let removed = before.saturating_sub(state.tokens.len());
    if removed > 0 || all {
        save_state(paths, &state)?;
    }
    Ok(removed)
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

/// Enable and start `omacloud-mcp.service` via `systemctl --user`.
pub fn enable_systemd_unit() -> Result<()> {
    let status = Command::new("systemctl")
        .args(["--user", "enable", "--now", "omacloud-mcp.service"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("running systemctl --user")?;
    ensure!(
        status.success(),
        "systemctl --user enable --now omacloud-mcp.service failed"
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

/// Cached view of the synced folder roots and excluded subfolders.
#[derive(Clone, Debug)]
struct Sandbox {
    synced: BTreeMap<String, PathBuf>,
    excluded: Vec<PathBuf>,
    loaded_at: Instant,
}

struct ServerState {
    paths: McpPaths,
    config: McpConfig,
    /// Pending CSRF tokens for `/oauth/authorize` form submissions (token -> expires_at).
    csrf: Mutex<HashMap<String, u64>>,
    /// Sliding-window failed auth timestamps for brute-force protection.
    auth_failures: Mutex<VecDeque<Instant>>,
    /// Serializes reads/writes to `state.json`.
    store_lock: Mutex<()>,
    /// Cached synced-folder roots from `omacloud status --json`.
    sandbox: Mutex<Option<Sandbox>>,
    /// Optional override for tests (skips calling `omacloud` subprocess).
    test_sandbox: Option<(BTreeMap<String, PathBuf>, Vec<PathBuf>)>,
}

impl ServerState {
    fn resolve_sandbox(&self) -> Result<(BTreeMap<String, PathBuf>, Vec<PathBuf>)> {
        if let Some(fixed) = &self.test_sandbox {
            return Ok(fixed.clone());
        }
        {
            let guard = self.sandbox.lock().unwrap();
            if let Some(sb) = guard.as_ref()
                && sb.loaded_at.elapsed() < Duration::from_secs(10)
            {
                return Ok((sb.synced.clone(), sb.excluded.clone()));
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
        let mut excluded: Vec<PathBuf> = data["folders"]["excluded"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(PathBuf::from))
            .collect();
        if let Some(held) = data["folders"]["held"].as_array() {
            for h in held {
                if h["syncing"].as_bool() == Some(false)
                    && let Some(name) = h["name"].as_str()
                {
                    excluded.push(PathBuf::from(name));
                }
            }
        }
        *self.sandbox.lock().unwrap() = Some(Sandbox {
            synced: synced.clone(),
            excluded: excluded.clone(),
            loaded_at: Instant::now(),
        });
        Ok((synced, excluded))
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
    /// Rejects `..`, absolute paths, hidden segments (`.ssh`, `.omacloud`, `.git`), excluded subfolders,
    /// and any symlink along the path.
    fn resolve_path(&self, raw: &str, require_inside_folder: bool) -> Result<(String, PathBuf, PathBuf)> {
        let trimmed = raw.trim().trim_start_matches("~/").trim_matches('/');
        ensure!(!trimmed.is_empty(), "path is required");
        let rel = Path::new(trimmed);
        let mut parts: Vec<String> = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(seg) => {
                    let s = seg.to_string_lossy();
                    ensure!(
                        !s.is_empty() && !s.starts_with('.'),
                        "hidden or invalid path component: {s}"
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
        let (synced, excluded) = self.resolve_sandbox()?;
        let root_name = &parts[0];
        let root_disk = synced
            .get(root_name)
            .ok_or_else(|| anyhow!("folder `{root_name}` is not synced on this computer"))?
            .clone();
        let clean_rel = PathBuf::from(parts.join("/"));
        for ex in &excluded {
            ensure!(
                !clean_rel.starts_with(ex),
                "path `{}` is in an excluded subfolder",
                clean_rel.display()
            );
        }
        let mut cur = root_disk.clone();
        for seg in &parts[1..] {
            cur.push(seg);
            if let Ok(meta) = fs::symlink_metadata(&cur)
                && meta.file_type().is_symlink()
            {
                bail!("refusing to follow symlink `{}`", clean_rel.display());
            }
        }
        Ok((clean_rel.display().to_string(), root_disk, cur))
    }

    fn verify_owner_secret(&self, input: &str) -> Result<bool> {
        // Rate-limit failed auth attempts: max 5 failures per 60 seconds.
        let now_inst = Instant::now();
        {
            let mut fails = self.auth_failures.lock().unwrap();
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
        let _lock = self.store_lock.lock().unwrap();
        let mut state = load_state(&self.paths)?;
        let now = unix_now();
        state.pair_codes.retain(|p| p.expires_at > now);
        let cand_hash = sha256_hex(normalize_code(input).as_bytes());
        if let Some(pos) = state.pair_codes.iter().position(|p| ct_eq(&p.hash, &cand_hash)) {
            _ = state.pair_codes.remove(pos);
            save_state(&self.paths, &state)?;
            return Ok(true);
        }
        self.auth_failures.lock().unwrap().push_back(now_inst);
        Ok(false)
    }

    fn issue_csrf(&self) -> String {
        let token = loopback::random_url_safe(24);
        let now = unix_now();
        let mut map = self.csrf.lock().unwrap();
        map.retain(|_, exp| *exp > now);
        _ = map.insert(token.clone(), now + CSRF_TTL);
        token
    }

    fn consume_csrf(&self, token: &str) -> bool {
        let now = unix_now();
        let mut map = self.csrf.lock().unwrap();
        map.retain(|_, exp| *exp > now);
        map.remove(token).is_some_and(|exp| exp > now)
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
        csrf: Mutex::new(HashMap::new()),
        auth_failures: Mutex::new(VecDeque::new()),
        store_lock: Mutex::new(()),
        sandbox: Mutex::new(None),
        test_sandbox: None,
    });
    run_listener(listener, state)
}

fn run_listener(listener: TcpListener, state: Arc<ServerState>) -> Result<()> {
    let active = Arc::new(AtomicUsize::new(0));
    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(s) => s,
            Err(e) => {
                warn!("accept error: {e}");
                continue;
            }
        };
        if active.load(Ordering::Relaxed) >= MAX_CONCURRENT_CONNS {
            let mut s = stream;
            write_response(&mut s, &HttpResponse::text(503, "server busy\n"));
            continue;
        }
        let st = state.clone();
        let act = active.clone();
        act.fetch_add(1, Ordering::Relaxed);
        std::thread::spawn(move || {
            handle_connection(stream, &st);
            act.fetch_sub(1, Ordering::Relaxed);
        });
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
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

fn read_http_request(stream: &TcpStream) -> Result<Option<HttpRequest>> {
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;
    let mut reader = BufReader::new(stream);
    let mut req_line = String::new();
    let n = reader.read_line(&mut req_line)?;
    if n == 0 {
        return Ok(None);
    }
    let mut parts = req_line.trim_end_matches(['\r', '\n']).split_whitespace();
    let method = parts.next().unwrap_or_default().to_uppercase();
    let target = parts.next().unwrap_or("/");
    let (path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q),
        None => (target.to_string(), ""),
    };
    let query = parse_form(raw_query);

    let mut headers = HashMap::new();
    for _ in 0..128 {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            _ = headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let body = if is_chunked {
        let mut out = Vec::new();
        loop {
            let mut size_line = String::new();
            if reader.read_line(&mut size_line)? == 0 {
                break;
            }
            let hex_part = size_line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(hex_part, 16).unwrap_or(0);
            if size == 0 {
                let mut trailing = String::new();
                _ = reader.read_line(&mut trailing);
                break;
            }
            ensure!(out.len().saturating_add(size) <= MAX_BODY_BYTES, "body too large");
            let mut chunk = vec![0u8; size];
            reader.read_exact(&mut chunk)?;
            out.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            _ = reader.read_exact(&mut crlf);
        }
        out
    } else if let Some(len) = headers.get("content-length").and_then(|v| v.parse::<usize>().ok()) {
        ensure!(len <= MAX_BODY_BYTES, "body too large");
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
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
        Err(e) => {
            let code = if e.to_string().contains("too large") { 413 } else { 400 };
            write_response(&mut stream, &HttpResponse::text(code, &format!("{e}\n")));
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

fn handle_register(req: &HttpRequest, state: &ServerState) -> HttpResponse {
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
        let _lock = state.store_lock.lock().unwrap();
        let mut st = match load_state(&state.paths) {
            Ok(s) => s,
            Err(e) => return oauth_error(500, "server_error", &e.to_string()),
        };
        if st.clients.len() >= 100 {
            _ = st.clients.remove(0);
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

fn is_safe_cimd_url(raw: &str) -> bool {
    if !raw.starts_with("https://") || raw.len() > 512 {
        return false;
    }
    let Ok(u) = omacloud_core::http::Url::parse(raw) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".local") || lower.ends_with(".internal") {
        return false;
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => !v4.is_private() && !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified(),
            IpAddr::V6(v6) => !v6.is_loopback() && !v6.is_unspecified(),
        };
    }
    u.path().len() > 1
}

/// Resolve an OAuth client from local DCR store or HTTPS Client ID Metadata Document (CIMD).
fn resolve_oauth_client(state: &ServerState, client_id: &str) -> Result<Option<OAuthClient>> {
    {
        let _lock = state.store_lock.lock().unwrap();
        let st = load_state(&state.paths)?;
        if let Some(c) = st.clients.into_iter().find(|c| c.client_id == client_id) {
            return Ok(Some(c));
        }
    }
    if !is_safe_cimd_url(client_id) {
        return Ok(None);
    }
    let client = loopback::http_client(Duration::from_secs(5))?;
    let resp = client.send_stream("GET", client_id, &[], None, None)?;
    if !resp.is_success() {
        return Ok(None);
    }
    let mut raw = Vec::new();
    resp.take(64 * 1024).read_to_end(&mut raw)?;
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
    if uris.is_empty() {
        return Ok(None);
    }
    let name = doc["client_name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| infer_client_name(&uris[0]));
    let rec = OAuthClient {
        client_id: client_id.to_string(),
        client_name: name,
        redirect_uris: uris,
        token_endpoint_auth_method: "none".to_string(),
        client_secret_hash: None,
        created_at: unix_now(),
    };
    let _lock = state.store_lock.lock().unwrap();
    let mut st = load_state(&state.paths)?;
    if !st.clients.iter().any(|c| c.client_id == client_id) {
        st.clients.push(rec.clone());
        save_state(&state.paths, &st)?;
    }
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
        let _lock = state.store_lock.lock().unwrap();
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

    let _lock = state.store_lock.lock().unwrap();
    let mut st = match load_state(&state.paths) {
        Ok(s) => s,
        Err(e) => return oauth_error(500, "server_error", &e.to_string()),
    };
    st.codes.retain(|c| c.expires_at > now);

    // Verify client secret if this client registered with one.
    if let Some(c) = st.clients.iter().find(|c| c.client_id == client_id)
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
            let entry = st.codes.remove(pos);
            if entry.client_id != client_id || entry.redirect_uri != redirect_uri {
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
            let Some(tok) = st.tokens.iter_mut().find(|t| {
                t.refresh_hash.as_deref().is_some_and(|h| ct_eq(h, &refresh_hash))
                    && t.refresh_expires_at > now
                    && (client_id.is_empty() || t.client_id == client_id)
            }) else {
                return oauth_error(400, "invalid_grant", "Refresh token is invalid or expired.");
            };
            let new_access = format!("omc_{}", loopback::random_url_safe(32));
            let new_refresh = format!("omr_{}", loopback::random_url_safe(32));
            tok.access_hash = sha256_hex(new_access.as_bytes());
            tok.refresh_hash = Some(sha256_hex(new_refresh.as_bytes()));
            tok.access_expires_at = now + ACCESS_TOKEN_TTL;
            tok.refresh_expires_at = now + REFRESH_TOKEN_TTL;
            tok.last_used_at = now;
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
    let _lock = state.store_lock.lock().unwrap();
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
                let data = state.run_self_json(&["deleted", "--days", &days])?;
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
        let (synced, _) = state.resolve_sandbox()?;
        let items: Vec<Value> = synced
            .keys()
            .map(|name| json!({ "name": name, "type": "dir", "path": name }))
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
    let (clean_rel, _, disk) = state.resolve_path(trimmed, false)?;
    ensure!(disk.is_dir(), "`{clean_rel}` is not a directory");
    let (_, excluded) = state.resolve_sandbox()?;
    let mut items = Vec::new();
    for entry in fs::read_dir(&disk)? {
        let entry = entry?;
        let fname = entry.file_name().to_string_lossy().into_owned();
        if fname.starts_with('.') {
            continue;
        }
        let child_rel = PathBuf::from(&clean_rel).join(&fname);
        if excluded.iter().any(|ex| child_rel.starts_with(ex)) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.file_type().is_symlink() {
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
    let (synced, excluded) = state.resolve_sandbox()?;

    if args["semantic"].as_bool() == Some(true)
        && let Ok(out) = Command::new("recall")
            .args(["search", "--json", "--limit", &limit.to_string(), "--", query])
            .stdin(Stdio::null())
            .output()
        && out.status.success()
        && let Ok(v) = serde_json::from_slice::<Value>(&out.stdout)
    {
        // Filter Recall results strictly to paths inside synced, non-excluded folders.
        let allowed_roots: Vec<(&String, &PathBuf)> = synced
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
                        if !rel
                            .components()
                            .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
                            && !excluded.iter().any(|ex| rel.starts_with(ex))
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
    let mut stack: Vec<(PathBuf, PathBuf)> = synced
        .iter()
        .filter(|(name, _)| folder_filter.is_none_or(|f| *name == f))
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
            if fname.starts_with('.') || matches!(fname.as_str(), "node_modules" | "target" | "__pycache__") {
                continue;
            }
            let child_rel = rel.join(&fname);
            if excluded.iter().any(|ex| child_rel.starts_with(ex)) {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push((child_rel, path));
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

fn tool_manage_path(args: &Value, state: &ServerState) -> Result<String> {
    let op = args["op"].as_str().context("missing op")?;
    let raw = args["path"].as_str().context("missing path")?;
    let (clean_rel, _, disk) = state.resolve_path(raw, true)?;
    match op {
        "mkdir" => {
            fs::create_dir_all(&disk)?;
            Ok(serde_json::to_string_pretty(
                &json!({ "op": "mkdir", "path": clean_rel }),
            )?)
        }
        "delete" => {
            let meta = fs::symlink_metadata(&disk).with_context(|| format!("`{clean_rel}` not found"))?;
            ensure!(!meta.file_type().is_symlink(), "refusing to delete symlink");
            if meta.is_dir() {
                fs::remove_dir_all(&disk)?;
            } else {
                fs::remove_file(&disk)?;
            }
            Ok(serde_json::to_string_pretty(
                &json!({ "op": "delete", "path": clean_rel }),
            )?)
        }
        "rename" => {
            let raw_to = args["to"].as_str().context("missing `to` for rename")?;
            let (clean_to, dest_root, mut dest) = state.resolve_path(raw_to, true)?;
            ensure!(fs::symlink_metadata(&disk).is_ok(), "`{clean_rel}` not found");
            let mut reported_to = clean_to;
            if fs::symlink_metadata(&dest).is_ok() {
                dest = free_target_name(&dest);
                if let Ok(rest) = dest.strip_prefix(&dest_root)
                    && let Some(folder) = reported_to.split('/').next()
                {
                    reported_to = Path::new(folder).join(rest).display().to_string();
                }
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(&disk, &dest)?;
            Ok(serde_json::to_string_pretty(&json!({
                "op": "rename",
                "from": clean_rel,
                "to": reported_to,
            }))?)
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
            csrf: Mutex::new(HashMap::new()),
            auth_failures: Mutex::new(VecDeque::new()),
            store_lock: Mutex::new(()),
            sandbox: Mutex::new(None),
            test_sandbox: Some((synced, vec![PathBuf::from("Documents/Private")])),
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
}
