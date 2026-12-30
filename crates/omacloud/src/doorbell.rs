//! The doorbell: a computer that pushed says so straight to the account's
//! other computers, over Tailscale or the local network, and they look at
//! the storage at once instead of at their next poll. It carries no file
//! data, only that something changed, which computer says so and the newest
//! version it has: the storage stays the only place anything is read from,
//! and a computer the bell doesn't reach still finds the change by polling.
//!
//! Omarchy's firewall refuses what comes in unasked, so each computer
//! greets the others every 20 seconds from the same port it listens on:
//! a greeting both ways makes the other's packets replies, which the
//! firewall lets through. Every packet is a fresh nonce and a tag made
//! with the account's repository password, so a stranger on the network
//! can neither ring it nor tell whose computer sent it. Inside, masked
//! afresh each time, is which computer sent it: so each knows which of the
//! others it can hear, and the newest version of the files it has: one
//! that has seen an older version syncs at once, so a ring that was lost,
//! or made while out of reach, is made up within 20 seconds. When it hears
//! all the others, a computer barely polls.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::{debug, info};
use sha2::{Digest, Sha256};

/// Where it listens, unless `OMACLOUD_DOORBELL_PORT` says otherwise.
const PORT: u16 = 41760;
const GREET_EVERY: Duration = Duration::from_secs(20);
const TAILSCALE_TTL: Duration = Duration::from_secs(300);
const MAX_SEEN_NONCES: usize = 256;
const HELLO: u8 = 0;
const CHANGED: u8 = 1;
const LEN: usize = 2 + 1 + 16 + 16 + 8 + 16;
/// A computer not heard from for this long may not hear this one either.
const HEARD_WITHIN: Duration = Duration::from_secs(70);
/// The port this daemon's doorbell listens on, 0 for none.
static LISTENING: AtomicU16 = AtomicU16::new(0);

/// Where this computer's doorbell can be reached on its network, to
/// publish with its choices: none when it has none.
#[must_use]
pub fn reach() -> Option<String> {
    let port = LISTENING.load(Ordering::Relaxed);
    (port != 0).then(|| lan_ip().map(|ip| SocketAddr::new(ip, port).to_string()))?
}

/// A running doorbell; its two threads share it.
pub struct Doorbell(Arc<Shared>);

#[derive(Default)]
struct NonceWindow {
    order: VecDeque<[u8; 16]>,
    set: HashSet<[u8; 16]>,
}

impl NonceWindow {
    /// Returns `true` if `nonce` is fresh; `false` if replayed.
    fn accept(&mut self, nonce: [u8; 16]) -> bool {
        if !self.set.insert(nonce) {
            return false;
        }
        self.order.push_back(nonce);
        if self.order.len() > MAX_SEEN_NONCES
            && let Some(old) = self.order.pop_front()
        {
            _ = self.set.remove(&old);
        }
        true
    }

    fn clear(&mut self) {
        self.order.clear();
        self.set.clear();
    }
}

pub struct Shared {
    socket: UdpSocket,
    secret: Mutex<String>,
    /// Addresses the other computers published (`ip:port`).
    published: Mutex<Vec<SocketAddr>>,
    /// Cached online Linux Tailscale peers, refreshed in the greeter thread so
    /// `ring()` never blocks the daemon loop on a subprocess.
    tailscale: Mutex<(Option<Instant>, Vec<IpAddr>)>,
    rung: AtomicBool,
    /// Each computer heard from, by its masked-in id, and when.
    heard: Mutex<HashMap<[u8; 16], Instant>>,
    /// Recent verified packet nonces, to drop replays.
    nonces: Mutex<NonceWindow>,
    /// This computer's device key, which its id comes from.
    me: String,
    /// The newest version (head) this computer has.
    latest: AtomicU64,
    port: u16,
}

impl std::ops::Deref for Doorbell {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        &self.0
    }
}

/// The port to use, or none: the default account uses [`PORT`]; a test
/// account only when given one.
#[must_use]
pub fn port(default_account: bool) -> Option<u16> {
    match std::env::var("OMACLOUD_DOORBELL_PORT") {
        Ok(p) => p.parse().ok(),
        Err(_) => default_account.then_some(PORT),
    }
}

impl Doorbell {
    /// Listen, and greet the others every 20 seconds. `wake` is called when
    /// another computer rings.
    pub fn start(
        port: u16,
        secret: String,
        me: String,
        latest: u64,
        wake: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            socket: UdpSocket::bind(("0.0.0.0", port))?,
            secret: Mutex::new(secret),
            published: Mutex::new(Vec::new()),
            tailscale: Mutex::new((None, Vec::new())),
            rung: AtomicBool::new(false),
            heard: Mutex::new(HashMap::new()),
            nonces: Mutex::new(NonceWindow::default()),
            me,
            latest: AtomicU64::new(latest),
            port,
        });
        let listener = shared.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                let Ok((n, from)) = listener.socket.recv_from(&mut buf) else {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                };
                if let Some(seq) = listener.receive(&buf[..n]) {
                    debug!("rung by {from}, which has version {seq}");
                    wake();
                }
            }
        });
        let greeter = shared.clone();
        std::thread::spawn(move || {
            loop {
                greeter.refresh_tailscale();
                greeter.send(HELLO);
                std::thread::sleep(GREET_EVERY);
            }
        });
        LISTENING.store(port, Ordering::Relaxed);
        info!("doorbell on port {port}");
        Ok(Self(shared))
    }
}

impl Shared {
    fn key(&self) -> String {
        self.secret.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// Verify and record one incoming packet. Returns `Some(seq)` when the
    /// daemon should wake immediately (a `CHANGED` ring or a newer version).
    fn receive(&self, packet: &[u8]) -> Option<u64> {
        let key = self.key();
        let (kind, nonce, id, seq) = verify(&key, packet)?;
        if id == device_id(&key, &self.me) {
            return None;
        }
        let fresh = self.nonces.lock().is_ok_and(|mut w| w.accept(nonce));
        if !fresh {
            return None;
        }
        if let Ok(mut h) = self.heard.lock() {
            let now = Instant::now();
            h.retain(|_, t| now.saturating_duration_since(*t) < HEARD_WITHIN);
            _ = h.insert(id, now);
        }
        if kind == CHANGED || seq > self.latest.load(Ordering::SeqCst) {
            self.rung.store(true, Ordering::SeqCst);
            return Some(seq);
        }
        None
    }

    /// How many other active member computers (whose keys are in `active_keys`,
    /// excluding this computer) were heard from lately: they hear this one ring
    /// too. Revoked peers still holding an unrotated repo password are excluded.
    #[must_use]
    pub fn heard<'a>(&self, active_keys: impl IntoIterator<Item = &'a str>) -> usize {
        let key = self.key();
        if key.is_empty() {
            return 0;
        }
        let active_ids: HashSet<[u8; 16]> = active_keys
            .into_iter()
            .filter(|k| *k != self.me)
            .map(|k| device_id(&key, k))
            .collect();
        if active_ids.is_empty() {
            return 0;
        }
        self.heard
            .lock()
            .map(|h| {
                h.iter()
                    .filter(|(id, t)| active_ids.contains(*id) && t.elapsed() < HEARD_WITHIN)
                    .count()
            })
            .unwrap_or(0)
    }

    /// Tell the others something changed.
    pub fn ring(&self) {
        self.send(CHANGED);
    }

    /// Whether another computer rang since this was last asked.
    pub fn was_rung(&self) -> bool {
        self.rung.swap(false, Ordering::SeqCst)
    }

    /// The newest version this computer has, after a sync.
    pub fn set_latest(&self, seq: u64) {
        self.latest.store(seq, Ordering::SeqCst);
    }

    /// The account's password changed (a new epoch).
    pub fn set_secret(&self, secret: String) {
        let changed = self.secret.lock().is_ok_and(|mut s| {
            let diff = *s != secret;
            *s = secret;
            diff
        });
        if changed {
            if let Ok(mut h) = self.heard.lock() {
                h.clear();
            }
            if let Ok(mut n) = self.nonces.lock() {
                n.clear();
            }
        }
    }

    /// The addresses other computers published.
    pub fn set_published(&self, addrs: Vec<SocketAddr>) {
        if let Ok(mut p) = self.published.lock() {
            *p = addrs;
        }
    }

    fn refresh_tailscale(&self) {
        let stale = self
            .tailscale
            .lock()
            .is_ok_and(|t| t.0.is_none_or(|at| at.elapsed() >= TAILSCALE_TTL));
        if !stale {
            return;
        }
        let peers = tailscale_peers();
        if let Ok(mut t) = self.tailscale.lock() {
            *t = (Some(Instant::now()), peers);
        }
    }

    fn send(&self, kind: u8) {
        let key = self.key();
        if key.is_empty() {
            return;
        }
        let packet = make(&key, kind, &self.me, self.latest.load(Ordering::SeqCst));
        let mine = lan_ip();
        // a published address only on this network: one from a network
        // this computer left may be someone else's now
        let mut to: Vec<SocketAddr> = self
            .published
            .lock()
            .map(|p| p.iter().filter(|a| same_network(mine, a.ip())).copied().collect())
            .unwrap_or_default();
        if let Ok(ts) = self.tailscale.lock() {
            to.extend(ts.1.iter().map(|&ip| SocketAddr::new(ip, self.port)));
        }
        to.sort();
        to.dedup();
        for addr in to {
            if Some(addr.ip()) == mine && addr.port() == self.port {
                continue;
            }
            _ = self.socket.send_to(&packet, addr);
        }
    }
}

fn hash16(parts: &[&[u8]]) -> [u8; 16] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.finalize()[..16]);
    out
}

/// Which computer this is, as only the account can tell.
fn device_id(key: &str, me: &str) -> [u8; 16] {
    hash16(&[b"omacloud doorbell id\0", key.as_bytes(), me.as_bytes()])
}

fn mask(key: &str, nonce: &[u8]) -> [u8; 16] {
    hash16(&[b"omacloud doorbell mask\0", key.as_bytes(), nonce])
}

fn seq_mask(key: &str, nonce: &[u8]) -> [u8; 16] {
    hash16(&[b"omacloud doorbell version\0", key.as_bytes(), nonce])
}

fn tag(key: &str, body: &[u8]) -> [u8; 16] {
    hash16(&[b"omacloud doorbell\0", key.as_bytes(), body])
}

/// `OC`, the kind, a nonce, the sender's id and newest version masked with
/// it, and a tag.
fn make(key: &str, kind: u8, me: &str, seq: u64) -> Vec<u8> {
    let nonce: [u8; 16] = rand::random();
    let (id, m) = (device_id(key, me), mask(key, &nonce));
    let mut p = Vec::with_capacity(LEN);
    p.extend_from_slice(b"OC");
    p.push(kind);
    p.extend_from_slice(&nonce);
    p.extend(id.iter().zip(m).map(|(a, b)| a ^ b));
    p.extend(seq.to_le_bytes().iter().zip(seq_mask(key, &nonce)).map(|(a, b)| a ^ b));
    let t = tag(key, &p[2..]);
    p.extend_from_slice(&t);
    p
}

/// The kind, nonce, sender and sender's newest version of a genuine packet.
fn verify(key: &str, p: &[u8]) -> Option<(u8, [u8; 16], [u8; 16], u64)> {
    if key.is_empty() || p.len() != LEN || &p[..2] != b"OC" {
        return None;
    }
    let expected = tag(key, &p[2..LEN - 16]);
    let diff = expected
        .iter()
        .zip(&p[LEN - 16..])
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    if diff != 0 {
        return None;
    }
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&p[3..19]);
    let masked = &p[19..35];
    let mut id = [0u8; 16];
    for ((o, a), b) in id.iter_mut().zip(masked).zip(mask(key, &nonce)) {
        *o = a ^ b;
    }
    let mut seq = [0u8; 8];
    for ((o, a), b) in seq.iter_mut().zip(&p[35..43]).zip(seq_mask(key, &nonce)) {
        *o = a ^ b;
    }
    Some((p[2], nonce, id, u64::from_le_bytes(seq)))
}

/// This computer's address on its local network: the one it would send
/// from (nothing is sent).
fn lan_ip() -> Option<IpAddr> {
    let s = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    s.connect(("192.0.2.1", 9)).ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

/// Whether `ip` is on this computer's local network, as a home or office
/// network usually is (the same /24).
fn same_network(mine: Option<IpAddr>, ip: IpAddr) -> bool {
    match (mine, ip) {
        (Some(IpAddr::V4(a)), IpAddr::V4(b)) => a.octets()[..3] == b.octets()[..3],
        _ => false,
    }
}

/// The other Linux computers on this tailnet that are online, when
/// Tailscale runs.
fn tailscale_peers() -> Vec<IpAddr> {
    let Ok(out) = std::process::Command::new("tailscale")
        .args(["status", "--json"])
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return Vec::new();
    };
    v["Peer"]
        .as_object()
        .into_iter()
        .flatten()
        // Omarchy computers only: a phone's radio needn't wake for these
        .filter(|(_, p)| p["Online"].as_bool() == Some(true) && p["OS"] == "linux")
        .filter_map(|(_, p)| {
            p["TailscaleIPs"]
                .as_array()?
                .iter()
                .filter_map(|ip| ip.as_str()?.parse::<IpAddr>().ok())
                .find(IpAddr::is_ipv4)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_account_can_ring() {
        let p = make("secret", CHANGED, "laptop", 42);
        let (kind, nonce, id, seq) = verify("secret", &p).unwrap();
        assert_eq!((kind, id, seq), (CHANGED, device_id("secret", "laptop"), 42));
        assert_eq!(verify("other", &p), None);
        let mut forged = p.clone();
        forged[2] = HELLO;
        assert_eq!(verify("secret", &forged), None);
        // two packets from one computer look unrelated
        let q = make("secret", CHANGED, "laptop", 42);
        assert_ne!(p[19..43], q[19..43]);
        // replayed nonces are rejected
        let mut window = NonceWindow::default();
        assert!(window.accept(nonce));
        assert!(!window.accept(nonce));
    }

    #[test]
    fn heard_counts_only_active_members_not_revoked_peers_or_self() {
        let shared = Shared {
            socket: UdpSocket::bind(("127.0.0.1", 0)).unwrap(),
            secret: Mutex::new("secret".into()),
            published: Mutex::new(Vec::new()),
            tailscale: Mutex::new((None, Vec::new())),
            rung: AtomicBool::new(false),
            heard: Mutex::new(HashMap::new()),
            nonces: Mutex::new(NonceWindow::default()),
            me: "desktop-key".into(),
            latest: AtomicU64::new(5),
            port: 0,
        };

        // Self packet is ignored.
        assert_eq!(shared.receive(&make("secret", HELLO, "desktop-key", 5)), None);
        // Revoked peer holding the unrotated repo password sends a valid greeting.
        assert_eq!(shared.receive(&make("secret", HELLO, "revoked-key", 5)), None);
        // Active member list contains only desktop + laptop -> revoked peer must not count!
        assert_eq!(shared.heard(["desktop-key", "laptop-key"]), 0);

        // Active peer laptop greets -> now counts as 1.
        assert_eq!(shared.receive(&make("secret", HELLO, "laptop-key", 5)), None);
        assert_eq!(shared.heard(["desktop-key", "laptop-key"]), 1);
        assert_eq!(shared.heard(["desktop-key", "laptop-key", "tablet-key"]), 1);

        // Once laptop is revoked from active members, heard() immediately drops to 0.
        assert_eq!(shared.heard(["desktop-key", "tablet-key"]), 0);

        // Expired entries are not counted.
        {
            let mut h = shared.heard.lock().unwrap();
            let id = device_id("secret", "laptop-key");
            _ = h.insert(id, Instant::now() - HEARD_WITHIN - Duration::from_secs(1));
        }
        assert_eq!(shared.heard(["desktop-key", "laptop-key"]), 0);
    }
}
