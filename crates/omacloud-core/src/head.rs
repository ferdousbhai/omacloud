//! Signed, hash chained heads, and the coordinator that relays them.
//!
//! The coordinator orders heads and relays them; it does not decide. Each
//! head names a snapshot, is signed by the device that pushed it, links to the
//! previous head by hash, and names the device chain position its signer saw.
//! A device remembers the last head it verified, so a coordinator that rolls
//! back, withholds, forks or forges history is caught; and a head counts only
//! if its signer was a valid device at that position (see [`crate::devices`]).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use rand::rand_core::UnwrapErr;
use rand::rngs::SysRng;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::{
    devices::{
        Anchor, DeviceChain, DeviceEntry, JoinRequest, parse_verifying_key, public_hex, verify_sig, verify_with_key,
    },
    epoch::{EpochRecord, Grant},
};

/// One entry in a folder's history.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Head {
    /// Position in the chain, starting at 1.
    pub seq: u64,
    /// The restic snapshot id this head points at.
    pub snapshot: String,
    /// `hash()` of the previous head; empty for the first.
    pub prev: String,
    /// Device chain length the signer had verified when signing.
    pub devices: u64,
    /// Repository epoch the snapshot lives in (see [`crate::epoch`]).
    #[serde(default)]
    pub epoch: u64,
    /// The signing device's public key, hex.
    pub device: String,
    /// Signature over `signed_bytes()`, hex.
    pub sig: String,
}

impl Head {
    fn signed_bytes(seq: u64, snapshot: &str, prev: &str, devices: u64, epoch: u64, device: &str) -> Vec<u8> {
        format!("omacloud-head-v3\n{seq}\n{snapshot}\n{prev}\n{devices}\n{epoch}\n{device}\n").into_bytes()
    }

    /// Build and sign the head that follows `prev`, in epoch 0.
    #[must_use]
    pub fn next(key: &SigningKey, prev: Option<&Self>, snapshot: &str, devices: u64) -> Self {
        Self::next_in(key, prev, snapshot, devices, 0)
    }

    /// Build and sign the head that follows `prev`, in `epoch`.
    #[must_use]
    pub fn next_in(key: &SigningKey, prev: Option<&Self>, snapshot: &str, devices: u64, epoch: u64) -> Self {
        let seq = prev.map_or(1, |p| p.seq + 1);
        let prev = prev.map(Self::hash).unwrap_or_default();
        let device = public_hex(key);
        let sig = key.sign(&Self::signed_bytes(seq, snapshot, &prev, devices, epoch, &device));
        Self {
            seq,
            snapshot: snapshot.to_string(),
            prev,
            devices,
            epoch,
            device,
            sig: hex::encode(sig.to_bytes()),
        }
    }

    /// Hash of the whole signed entry; the next head's `prev`.
    #[must_use]
    pub fn hash(&self) -> String {
        Self::hash_signed(&self.bytes(), &self.sig)
    }

    fn hash_signed(bytes: &[u8], sig: &str) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        h.update(sig.as_bytes());
        hex::encode(h.finalize())
    }

    fn bytes(&self) -> Vec<u8> {
        Self::signed_bytes(
            self.seq,
            &self.snapshot,
            &self.prev,
            self.devices,
            self.epoch,
            &self.device,
        )
    }
}

/// What a device refuses to accept from a coordinator.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HeadError {
    #[error("rollback: coordinator serves head {served:?}, but head {known} was already seen")]
    Rollback { known: u64, served: Option<u64> },
    #[error("fork at head {seq}: coordinator serves a different history than was seen")]
    Fork { seq: u64 },
    #[error("head {seq} is not signed by the device it names")]
    BadSignature { seq: u64 },
    #[error("head {seq} is signed by {device}, not a valid device at device entry {devices}")]
    UntrustedDevice { seq: u64, device: String, devices: u64 },
    #[error("head {seq} names device entry {devices}, which this device hasn't been shown")]
    UnknownDevices { seq: u64, devices: u64 },
    #[error("head {seq} names an older device list than the head before it")]
    StaleDevices { seq: u64 },
    #[error("head {seq} goes back to an older repository epoch")]
    StaleEpoch { seq: u64 },
    #[error("head {seq} does not follow head {after}")]
    Broken { seq: u64, after: u64 },
}

/// Orders and relays heads, device entries and join requests. Implementations:
/// the account's bucket ([`crate::BucketCoordinator`]) and a directory (tests,
/// development). It is trusted for availability only.
pub trait Coordinator: Send + Sync {
    /// Find where each log ends, all at once, from `ends` (what this
    /// returned last time) on, so the next read of each needn't look again;
    /// returns the ends found. The default finds nothing: each read looks.
    fn look_ahead(&self, _ends: &BTreeMap<String, u64>) -> Result<BTreeMap<String, u64>> {
        Ok(BTreeMap::new())
    }
    /// Forget the ends [`Self::look_ahead`] found that no read took yet:
    /// from here on each read looks again.
    fn look_again(&self) {}

    /// The latest head, if any.
    fn head(&self) -> Result<Option<Head>>;
    /// All heads with `seq > after` still kept, in order.
    fn since(&self, after: u64) -> Result<Vec<Head>>;
    /// Append `head` if it is exactly the next one. `Ok(false)` if another
    /// head already took that position.
    fn append(&self, head: &Head) -> Result<bool>;
    /// Delete heads whose versions tidying let go. The default keeps them.
    fn forget_heads(&self, _seqs: &[u64]) -> Result<()> {
        Ok(())
    }

    /// The latest device entry, if any.
    fn device_head(&self) -> Result<Option<DeviceEntry>>;
    /// All device entries with `seq > after`, in order.
    fn devices_since(&self, after: u64) -> Result<Vec<DeviceEntry>>;
    /// Append a device entry if it is exactly the next one.
    fn append_device(&self, entry: &DeviceEntry) -> Result<bool>;

    /// The account anchor, set once when the account is created.
    fn anchor(&self) -> Result<Option<Anchor>>;
    /// Set the anchor; `Ok(false)` if one exists.
    fn set_anchor(&self, anchor: &Anchor) -> Result<bool>;

    /// Append a rotation's head and its epoch record together, so no device
    /// sees the new epoch without its keys. `Ok(false)` if the head's
    /// position was taken. The default appends one after the other.
    fn append_rotation(&self, head: &Head, record: &EpochRecord) -> Result<bool> {
        if !self.append(head)? {
            return Ok(false);
        }
        anyhow::ensure!(
            self.append_epoch(record)?,
            "an epoch record was published at the same time"
        );
        Ok(true)
    }

    /// All epoch records, from epoch 0.
    fn epochs(&self) -> Result<Vec<EpochRecord>>;
    /// The latest epoch record, if any.
    fn epoch_head(&self) -> Result<Option<EpochRecord>> {
        Ok(self.epochs()?.pop())
    }
    /// All epoch records with `epoch >= from`, in order.
    fn epochs_since(&self, from: u64) -> Result<Vec<EpochRecord>> {
        Ok(self.epochs()?.into_iter().filter(|r| r.epoch >= from).collect())
    }
    /// Append an epoch record if it is exactly the next one.
    fn append_epoch(&self, record: &EpochRecord) -> Result<bool>;
    /// Grants sealed to `device`.
    fn grants(&self, device: &str) -> Result<Vec<Grant>>;
    /// Store a grant.
    fn put_grant(&self, grant: &Grant) -> Result<()>;

    /// Pending join requests.
    fn requests(&self) -> Result<Vec<JoinRequest>>;
    /// Leave a join request.
    fn request(&self, req: &JoinRequest) -> Result<()>;
    /// Drop a join request (after approving or declining it).
    fn remove_request(&self, device: &str) -> Result<()>;

    /// Record that `device` last synced head `seq`, so the version it
    /// stands on is kept when older ones go. The default records nothing.
    fn set_synced(&self, _device: &str, _seq: u64) -> Result<()> {
        Ok(())
    }
    /// The head each device last synced, as recorded.
    fn synced(&self) -> Result<BTreeMap<String, u64>> {
        Ok(BTreeMap::new())
    }

    /// Whether the storage can hold an account: asked before one depends on
    /// it. A coordinator with nothing to find out has no objection.
    fn check(&self) -> Result<()> {
        Ok(())
    }

    /// The latest bucket key change of an account in a bucket (see
    /// [`crate::bucket_key`]). Coordinators without own buckets have none.
    fn latest_key_record(&self) -> Result<Option<crate::bucket_key::KeyRecord>> {
        Ok(None)
    }
    /// Bucket key change `seq`, if there is one.
    fn key_record(&self, _seq: u64) -> Result<Option<crate::bucket_key::KeyRecord>> {
        Ok(None)
    }
    /// Append a bucket key change if it is exactly the next one.
    fn append_key_record(&self, _record: &crate::bucket_key::KeyRecord) -> Result<bool> {
        anyhow::bail!("this account doesn't keep its own bucket key")
    }
    /// Note that `device` switched to key change `seq`.
    fn ack_key(&self, _seq: u64, _device: &str) -> Result<()> {
        Ok(())
    }
    /// The devices that switched to key change `seq`.
    fn key_acks(&self, _seq: u64) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// A token that changes whenever anything others need is written, for
    /// coordinators that keep one: an idle device checks it, one cheap
    /// request, instead of syncing. None: there's no such token, sync to
    /// find out.
    fn marker(&self) -> Result<Option<String>> {
        Ok(None)
    }

    /// The marker as this coordinator last wrote it, told once: a device
    /// that finds the marker still so knows the news is its own, and needn't
    /// sync to hear it. None: it wrote none since last asked.
    fn own_marker(&self) -> Option<String> {
        None
    }
}

/// Everything as files in a directory: `heads/`, `devices/`, `epochs/`,
/// `grants/`, `requests/`, `synced/` and `account.json`. Appends are an atomic compare and swap across
/// processes: the entry is written to a temp file and hard linked into place,
/// which fails if the name exists.
#[derive(Debug, Clone)]
pub struct DirCoordinator {
    dir: PathBuf,
}

impl DirCoordinator {
    /// Use (and create) `dir`.
    ///
    /// # Errors
    ///
    /// If the directories can't be created.
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        for sub in ["heads", "devices", "epochs", "grants", "requests", "synced"] {
            fs::create_dir_all(dir.join(sub)).with_context(|| format!("creating {}", dir.join(sub).display()))?;
        }
        Ok(Self { dir })
    }

    fn seqs(&self, kind: &str) -> Result<BTreeSet<u64>> {
        let mut out = BTreeSet::new();
        for e in fs::read_dir(self.dir.join(kind))? {
            let name = e?.file_name();
            let name = name.to_string_lossy();
            if let Some(seq) = name.strip_suffix(".json").and_then(|s| s.parse().ok()) {
                _ = out.insert(seq);
            }
        }
        Ok(out)
    }

    fn path(&self, kind: &str, seq: u64) -> PathBuf {
        self.dir.join(kind).join(seq_filename(seq))
    }

    fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
        let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn last<T: DeserializeOwned>(&self, kind: &str) -> Result<Option<T>> {
        self.seqs(kind)?
            .last()
            .map(|&s| Self::read(&self.path(kind, s)))
            .transpose()
    }

    fn after<T: DeserializeOwned>(&self, kind: &str, after: u64) -> Result<Vec<T>> {
        self.seqs(kind)?
            .range(after + 1..)
            .map(|&s| Self::read(&self.path(kind, s)))
            .collect()
    }

    /// Write `value` at `path` only if nothing is there yet.
    fn create<T: Serialize>(&self, path: &Path, value: &T) -> Result<bool> {
        use std::io::Write;
        let bytes = serde_json::to_vec_pretty(value)?;
        let tmp = self
            .dir
            .join(format!(".tmp-{}-{:016x}", std::process::id(), rand::random::<u64>()));
        let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        if let Err(e) = f.write_all(&bytes) {
            drop(f);
            _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        drop(f);
        let res = fs::hard_link(&tmp, path);
        _ = fs::remove_file(&tmp);
        match res {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn append_seq<T: Serialize>(&self, kind: &str, seq: u64, value: &T) -> Result<bool> {
        let current = self.seqs(kind)?.last().copied().unwrap_or(0);
        if seq != current + 1 {
            return Ok(false);
        }
        self.create(&self.path(kind, seq), value)
    }
}

impl Coordinator for DirCoordinator {
    fn head(&self) -> Result<Option<Head>> {
        self.last("heads")
    }
    fn since(&self, after: u64) -> Result<Vec<Head>> {
        self.after("heads", after)
    }
    fn append(&self, head: &Head) -> Result<bool> {
        if !self.append_seq("heads", head.seq, head)? {
            return Ok(false);
        }
        // Guard against a race where another peer pushed past head.seq and
        // compacted head.seq between our seqs() check and create().
        if self.seqs("heads")?.last().is_some_and(|&last| last > head.seq) {
            let linked = head
                .seq
                .checked_add(1)
                .and_then(|next_seq| Self::read::<Head>(&self.path("heads", next_seq)).ok())
                .is_some_and(|next| next.prev == head.hash());
            if !linked {
                _ = fs::remove_file(self.path("heads", head.seq));
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn forget_heads(&self, seqs: &[u64]) -> Result<()> {
        for &seq in seqs {
            match fs::remove_file(self.path("heads", seq)) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }
    fn device_head(&self) -> Result<Option<DeviceEntry>> {
        self.last("devices")
    }
    fn devices_since(&self, after: u64) -> Result<Vec<DeviceEntry>> {
        self.after("devices", after)
    }
    fn append_device(&self, entry: &DeviceEntry) -> Result<bool> {
        self.append_seq("devices", entry.seq, entry)
    }
    fn anchor(&self) -> Result<Option<Anchor>> {
        let path = self.dir.join("account.json");
        match fs::metadata(&path) {
            Ok(_) => Ok(Some(Self::read(&path)?)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    fn set_anchor(&self, anchor: &Anchor) -> Result<bool> {
        self.create(&self.dir.join("account.json"), anchor)
    }
    fn epochs(&self) -> Result<Vec<EpochRecord>> {
        self.after("epochs", 0)
    }
    fn epoch_head(&self) -> Result<Option<EpochRecord>> {
        self.last("epochs")
    }
    fn epochs_since(&self, from: u64) -> Result<Vec<EpochRecord>> {
        self.after("epochs", from)
    }
    fn append_epoch(&self, record: &EpochRecord) -> Result<bool> {
        // stored at epoch + 1, as the files count from 1
        self.append_seq("epochs", record.epoch + 1, record)
    }
    fn grants(&self, device: &str) -> Result<Vec<Grant>> {
        let mut out = Vec::new();
        for e in fs::read_dir(self.dir.join("grants"))? {
            let path = e?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if name.starts_with(&format!("{device}-")) && name.ends_with(".json") {
                out.push(Self::read(&path)?);
            }
        }
        Ok(out)
    }
    fn put_grant(&self, grant: &Grant) -> Result<()> {
        let path = self
            .dir
            .join("grants")
            .join(format!("{}-{}.json", grant.device, grant.epoch));
        fs::write(path, serde_json::to_vec_pretty(grant)?)?;
        Ok(())
    }
    fn requests(&self) -> Result<Vec<JoinRequest>> {
        let mut out = Vec::new();
        for e in fs::read_dir(self.dir.join("requests"))? {
            let path = e?.path();
            if path.extension().is_some_and(|x| x == "json") {
                out.push(Self::read(&path)?);
            }
        }
        Ok(out)
    }
    fn request(&self, req: &JoinRequest) -> Result<()> {
        let path = self.dir.join("requests").join(format!("{}.json", req.device));
        fs::write(path, serde_json::to_vec_pretty(req)?)?;
        Ok(())
    }
    fn set_synced(&self, device: &str, seq: u64) -> Result<()> {
        fs::write(self.dir.join("synced").join(device), seq.to_string())?;
        Ok(())
    }
    fn synced(&self) -> Result<BTreeMap<String, u64>> {
        let mut out = BTreeMap::new();
        let Ok(dir) = fs::read_dir(self.dir.join("synced")) else {
            return Ok(out);
        };
        for e in dir {
            let e = e?;
            if let Ok(seq) = fs::read_to_string(e.path())?.trim().parse() {
                _ = out.insert(e.file_name().to_string_lossy().into_owned(), seq);
            }
        }
        Ok(out)
    }
    fn remove_request(&self, device: &str) -> Result<()> {
        match fs::remove_file(self.dir.join("requests").join(format!("{device}.json"))) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}

/// Verifies what a coordinator serves against what this device has seen.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HeadTracker {
    /// The last head this device verified.
    pub known: Option<Head>,
}

impl HeadTracker {
    /// Fetch and verify the coordinator's latest head, and remember it.
    /// `devices` must be advanced first.
    ///
    /// # Errors
    ///
    /// A [`HeadError`] if the coordinator misbehaves, or an I/O error.
    pub fn advance(&mut self, coord: &dyn Coordinator, devices: &DeviceChain) -> Result<Option<Head>> {
        self.catch_up(coord, devices)?;
        Ok(self.known.clone())
    }

    /// [`Self::advance`], returning the heads it fetched after the one known
    /// before, in order: every head still kept when none was, and none when
    /// the latest alone was enough.
    ///
    /// # Errors
    ///
    /// As [`Self::advance`].
    pub fn catch_up(&mut self, coord: &dyn Coordinator, devices: &DeviceChain) -> Result<Vec<Head>> {
        self.catch_up_at(coord, devices, None)
    }

    /// Like [`Self::catch_up`], enforcing the signed epoch floor `(epoch, head)`
    /// whenever `min_head > 0`: the coordinator must serve a head with
    /// `seq >= min_head` and `epoch >= min_epoch`, or an error is returned
    /// without advancing `self.known`.
    ///
    /// # Errors
    ///
    /// As [`Self::advance`].
    pub fn catch_up_at(
        &mut self,
        coord: &dyn Coordinator,
        devices: &DeviceChain,
        floor: Option<(u64, u64)>,
    ) -> Result<Vec<Head>> {
        let check_floor = |head: Option<&Head>| -> Result<()> {
            let Some((min_epoch, min_head)) = floor.filter(|&(_, h)| h > 0) else {
                return Ok(());
            };
            match head {
                None => Err(HeadError::Rollback {
                    known: min_head,
                    served: None,
                }
                .into()),
                Some(h) if h.seq < min_head => Err(HeadError::Rollback {
                    known: min_head,
                    served: Some(h.seq),
                }
                .into()),
                Some(h) if h.epoch < min_epoch => Err(HeadError::StaleEpoch { seq: h.seq }.into()),
                Some(_) => Ok(()),
            }
        };
        let known_seq = self.known.as_ref().map_or(0, |k| k.seq);
        let served = coord.head()?;
        check_floor(served.as_ref())?;
        match (&self.known, &served) {
            (Some(k), None) => {
                return Err(HeadError::Rollback {
                    known: k.seq,
                    served: None,
                }
                .into());
            }
            (Some(k), Some(h)) if h.seq < k.seq => {
                return Err(HeadError::Rollback {
                    known: k.seq,
                    served: Some(h.seq),
                }
                .into());
            }
            (Some(k), Some(h)) if h.seq == k.seq => {
                if h != k {
                    return Err(HeadError::Fork { seq: h.seq }.into());
                }
                return Ok(Vec::new());
            }
            (None, None) => return Ok(Vec::new()),
            // joining, with the latest signed by a member now: what came
            // before it would tell nothing more (docs/design.md, Coordination)
            (None, Some(h)) if devices.is_valid_at(&h.device, devices.len()) => {
                check_kept(None, h, devices)?;
                self.known = served;
                return Ok(Vec::new());
            }
            _ => {}
        }
        let fetched = coord.since(known_seq)?;
        let last = fetched.last().or(self.known.as_ref());
        // `since` may run ahead of `head` (a push landed in between), never behind
        if last.map_or(0, |l| l.seq) < served.as_ref().map_or(0, |s| s.seq) {
            return Err(HeadError::Fork {
                seq: served.map_or(0, |s| s.seq),
            }
            .into());
        }
        check_floor(last)?;
        // When a current member signed the tip, allow gaps left by tidying
        // while still verifying every contiguous hash link, signature, and
        // monotonic device/epoch progression (docs/design.md, Coordination).
        // If a removed device signed the tip, keep requiring a contiguous
        // chain after a known head.
        let tip_is_member = last.is_some_and(|l| devices.is_valid_at(&l.device, devices.len()));
        let contiguous = self.known.is_some() && !tip_is_member;
        check_chain(self.known.as_ref(), &fetched, devices, contiguous)?;
        self.known = last.cloned();
        Ok(fetched)
    }

    /// Verify a head this device appended, then remember it.
    ///
    /// # Errors
    ///
    /// If `head` doesn't follow the known head.
    pub fn accept_own(&mut self, head: &Head, devices: &DeviceChain) -> Result<()> {
        check(self.known.as_ref(), head, devices)?;
        self.known = Some(head.clone());
        Ok(())
    }
}

/// Verify that `head` follows `prev`, is signed by the device it names, and
/// that device was valid at the device chain position the head names.
///
/// # Errors
///
/// The [`HeadError`] that describes what's wrong.
pub fn check(prev: Option<&Head>, head: &Head, devices: &DeviceChain) -> Result<(), HeadError> {
    let after = prev.map_or(0, |p| p.seq);
    if head.seq != after + 1 {
        return Err(HeadError::Broken { seq: head.seq, after });
    }
    check_kept(prev, head, devices)
}

/// [`check`], where heads between `prev` and `head` may be gone (tidying
/// deletes heads whose versions it let go): `head` links to `prev` by hash
/// only when it directly follows it.
///
/// # Errors
///
/// The [`HeadError`] that describes what's wrong.
pub fn check_kept(prev: Option<&Head>, head: &Head, devices: &DeviceChain) -> Result<(), HeadError> {
    let seq = head.seq;
    let after = prev.map_or(0, |p| p.seq);
    let linked = seq == after + 1;
    if seq <= after || (linked && head.prev != prev.map(Head::hash).unwrap_or_default()) {
        return Err(HeadError::Broken { seq, after });
    }
    if !verify_sig(&head.device, &head.sig, &head.bytes()) {
        return Err(HeadError::BadSignature { seq });
    }
    if head.devices > devices.len() {
        return Err(HeadError::UnknownDevices {
            seq,
            devices: head.devices,
        });
    }
    // the device list a head names never goes back, so once any device has
    // pushed after a revocation, the revoked key can't sign its way back in
    if prev.is_some_and(|p| head.devices < p.devices) {
        return Err(HeadError::StaleDevices { seq });
    }
    // likewise for repository epochs: once rotated, no head may point back
    // into a repository a removed device can still read
    if prev.is_some_and(|p| head.epoch < p.epoch) {
        return Err(HeadError::StaleEpoch { seq });
    }
    if !devices.is_valid_at(&head.device, head.devices) {
        return Err(HeadError::UntrustedDevice {
            seq,
            device: head.device.clone(),
            devices: head.devices,
        });
    }
    Ok(())
}

/// Verify a whole sequence of heads after `start`, reusing decoded device keys
/// and verifying signatures in parallel for longer histories. Produces the same
/// error as calling [`check`] (when `contiguous`) or [`check_kept`] on each
/// head in order.
///
/// # Errors
///
/// The first [`HeadError`] in sequence order.
pub fn check_chain(
    start: Option<&Head>,
    heads: &[Head],
    devices: &DeviceChain,
    contiguous: bool,
) -> Result<(), HeadError> {
    if heads.is_empty() {
        return Ok(());
    }
    if heads.len() == 1 {
        return if contiguous {
            check(start, &heads[0], devices)
        } else {
            check_kept(start, &heads[0], devices)
        };
    }

    // Decode each distinct signer's Ed25519 key once.
    let mut keys: HashMap<&str, Option<VerifyingKey>> = HashMap::new();
    for h in heads {
        _ = keys
            .entry(h.device.as_str())
            .or_insert_with(|| parse_verifying_key(&h.device));
    }

    let verify_one = |h: &Head, need_hash: bool| -> (bool, Option<String>) {
        let bytes = h.bytes();
        let sig_ok = keys
            .get(h.device.as_str())
            .and_then(Option::as_ref)
            .is_some_and(|k| verify_with_key(k, &h.sig, &bytes));
        let hash = need_hash.then(|| Head::hash_signed(&bytes, &h.sig));
        (sig_ok, hash)
    };

    let threads = if heads.len() >= 16 {
        std::thread::available_parallelism()
            .map(|n| n.get().min(8))
            .unwrap_or(1)
    } else {
        1
    };

    let results: Vec<(bool, Option<String>)> = if threads <= 1 {
        heads
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let need_hash = heads.get(i + 1).is_some_and(|next| next.seq == h.seq + 1);
                verify_one(h, need_hash)
            })
            .collect()
    } else {
        let chunk = heads.len().div_ceil(threads);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..heads.len())
                .step_by(chunk)
                .map(|from| {
                    let to = (from + chunk).min(heads.len());
                    scope.spawn(move || {
                        (from..to)
                            .map(|i| {
                                let h = &heads[i];
                                let need_hash = heads.get(i + 1).is_some_and(|next| next.seq == h.seq + 1);
                                verify_one(h, need_hash)
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            let mut all = Vec::with_capacity(heads.len());
            for w in workers {
                all.extend(w.join().expect("head verifier"));
            }
            all
        })
    };

    let start_hash = start.filter(|p| heads[0].seq == p.seq + 1).map(Head::hash);

    let mut prev: Option<&Head> = start;
    for (i, head) in heads.iter().enumerate() {
        let seq = head.seq;
        let after = prev.map_or(0, |p| p.seq);
        if contiguous && seq != after + 1 {
            return Err(HeadError::Broken { seq, after });
        }
        let linked = seq == after + 1;
        let expected_prev = if i == 0 {
            start_hash.as_deref().unwrap_or("")
        } else {
            results[i - 1].1.as_deref().unwrap_or("")
        };
        if seq <= after || (linked && head.prev != expected_prev) {
            return Err(HeadError::Broken { seq, after });
        }
        if !results[i].0 {
            return Err(HeadError::BadSignature { seq });
        }
        if head.devices > devices.len() {
            return Err(HeadError::UnknownDevices {
                seq,
                devices: head.devices,
            });
        }
        if prev.is_some_and(|p| head.devices < p.devices) {
            return Err(HeadError::StaleDevices { seq });
        }
        if prev.is_some_and(|p| head.epoch < p.epoch) {
            return Err(HeadError::StaleEpoch { seq });
        }
        if !devices.is_valid_at(&head.device, head.devices) {
            return Err(HeadError::UntrustedDevice {
                seq,
                device: head.device.clone(),
                devices: head.devices,
            });
        }
        prev = Some(head);
    }
    Ok(())
}

/// Read a device signing key from `path`, creating it (mode 0600) if absent.
///
/// # Errors
///
/// If the file can't be read or written, or holds a malformed key.
pub fn load_or_create_key(path: &Path) -> Result<SigningKey> {
    match fs::read_to_string(path) {
        Ok(s) => {
            let bytes: [u8; 32] = hex::decode(s.trim())?
                .try_into()
                .map_err(|_| anyhow::anyhow!("{}: not a 32 byte key", path.display()))?;
            Ok(SigningKey::from_bytes(&bytes))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let key = SigningKey::generate(&mut UnwrapErr(SysRng));
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            write_private(path, hex::encode(key.to_bytes()).as_bytes())?;
            Ok(key)
        }
        Err(e) => Err(e.into()),
    }
}

/// Standard 20-digit zero-padded JSON filename for a sequence number.
pub(crate) fn seq_filename(seq: u64) -> String {
    format!("{seq:020}.json")
}

/// Atomically write `data` to `path` via a unique private temp file beside it,
/// cleaning up the temp file on error. If `mode` is `Some`, permissions are set
/// before renaming (always created `0o600` first so secrets are never exposed).
pub(crate) fn write_atomic(path: &Path, data: &[u8], mode: Option<u32>, sync_parent: bool) -> Result<()> {
    use std::{
        io::Write,
        os::unix::fs::{OpenOptionsExt, PermissionsExt},
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(
        "{}{name}-{}-{:016x}",
        crate::ignore::TEMP_PREFIX,
        std::process::id(),
        rand::random::<u64>()
    ));
    let write_res = (|| -> Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        if let Some(m) = mode
            && (m & 0o7777) != 0o600
        {
            fs::set_permissions(&tmp, fs::Permissions::from_mode(m & 0o7777))?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if sync_parent
        && let Some(dir) = path.parent()
        && let Ok(d) = fs::File::open(dir)
    {
        _ = d.sync_all();
    }
    Ok(())
}

/// Write a file readable only by its owner.
///
/// # Errors
///
/// If the file can't be written.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    write_atomic(path, data, Some(0o600), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::{Action, genesis};

    fn key() -> SigningKey {
        SigningKey::generate(&mut rand::rng())
    }

    /// A root and two devices, a and b.
    fn chain(a: &SigningKey, b: &SigningKey) -> DeviceChain {
        let root = key();
        let mut c = DeviceChain::new(&public_hex(&root));
        c.push(genesis(&root, a, "a")).unwrap();
        c.push(DeviceEntry::next(
            a,
            c.last(),
            Action::Add {
                device: public_hex(b),
                name: "b".into(),
            },
        ))
        .unwrap();
        c
    }

    /// A coordinator that serves whatever heads it's told to, counting the
    /// heads `since` returned.
    #[derive(Default)]
    struct Evil(std::sync::Mutex<Vec<Head>>, std::sync::atomic::AtomicUsize);

    impl Coordinator for Evil {
        fn head(&self) -> Result<Option<Head>> {
            Ok(self.0.lock().unwrap().last().cloned())
        }
        fn since(&self, after: u64) -> Result<Vec<Head>> {
            let heads: Vec<Head> = self
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|h| h.seq > after)
                .cloned()
                .collect();
            _ = self.1.fetch_add(heads.len(), std::sync::atomic::Ordering::Relaxed);
            Ok(heads)
        }
        fn append(&self, head: &Head) -> Result<bool> {
            self.0.lock().unwrap().push(head.clone());
            Ok(true)
        }
        fn device_head(&self) -> Result<Option<DeviceEntry>> {
            Ok(None)
        }
        fn devices_since(&self, _: u64) -> Result<Vec<DeviceEntry>> {
            Ok(vec![])
        }
        fn append_device(&self, _: &DeviceEntry) -> Result<bool> {
            Ok(false)
        }
        fn anchor(&self) -> Result<Option<Anchor>> {
            Ok(None)
        }
        fn set_anchor(&self, _: &Anchor) -> Result<bool> {
            Ok(false)
        }
        fn epochs(&self) -> Result<Vec<EpochRecord>> {
            Ok(vec![])
        }
        fn append_epoch(&self, _: &EpochRecord) -> Result<bool> {
            Ok(false)
        }
        fn grants(&self, _: &str) -> Result<Vec<Grant>> {
            Ok(vec![])
        }
        fn put_grant(&self, _: &Grant) -> Result<()> {
            Ok(())
        }
        fn requests(&self) -> Result<Vec<JoinRequest>> {
            Ok(vec![])
        }
        fn request(&self, _: &JoinRequest) -> Result<()> {
            Ok(())
        }
        fn remove_request(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    fn err(r: Result<Option<Head>>) -> HeadError {
        r.unwrap_err().downcast().unwrap()
    }

    #[test]
    fn dir_coordinator_is_compare_and_swap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = DirCoordinator::new(dir.path())?;
        let (a, b) = (key(), key());
        let devices = chain(&a, &b);
        let h1 = Head::next(&a, None, "s1", 2);
        assert!(c.append(&h1)?);
        // two devices race for seq 2: exactly one wins
        let (x, y) = (Head::next(&a, Some(&h1), "s2a", 2), Head::next(&b, Some(&h1), "s2b", 2));
        assert!(c.append(&x)?);
        assert!(!c.append(&y)?);
        assert_eq!(c.head()?, Some(x));
        let mut t = HeadTracker::default();
        assert_eq!(t.advance(&c, &devices)?.map(|h| h.seq), Some(2));
        Ok(())
    }

    #[test]
    fn detects_rollback_fork_forgery_and_strangers() {
        let (a, b, stranger) = (key(), key(), key());
        let devices = chain(&a, &b);
        let h1 = Head::next(&a, None, "s1", 2);
        let h2 = Head::next(&a, Some(&h1), "s2", 2);
        let evil = Evil::default();
        evil.0.lock().unwrap().extend([h1.clone(), h2.clone()]);
        let mut t = HeadTracker::default();
        assert_eq!(t.advance(&evil, &devices).unwrap(), Some(h2.clone()));

        // rollback: the coordinator drops the latest head
        _ = evil.0.lock().unwrap().pop();
        assert_eq!(
            err(t.advance(&evil, &devices)),
            HeadError::Rollback {
                known: 2,
                served: Some(1)
            }
        );

        // fork: same position, different history
        evil.0.lock().unwrap().push(Head::next(&a, Some(&h1), "other", 2));
        assert_eq!(err(t.advance(&evil, &devices)), HeadError::Fork { seq: 2 });

        let fresh = |heads: Vec<Head>| {
            *evil.0.lock().unwrap() = heads;
            HeadTracker::default().advance(&evil, &devices)
        };
        // forged: snapshot changed after signing
        let mut forged = h2.clone();
        forged.snapshot = "evil".into();
        assert_eq!(err(fresh(vec![h1.clone(), forged])), HeadError::BadSignature { seq: 2 });
        // validly signed, but not by a device of the account
        assert!(matches!(
            err(fresh(vec![h1.clone(), Head::next(&stranger, Some(&h1), "s2", 2)])),
            HeadError::UntrustedDevice { seq: 2, .. }
        ));
        // naming device entries the coordinator never showed
        assert_eq!(
            err(fresh(vec![h1.clone(), Head::next(&a, Some(&h1), "s2", 3)])),
            HeadError::UnknownDevices { seq: 2, devices: 3 }
        );
        // b signing as of device entry 1, before it was added
        assert!(matches!(
            err(fresh(vec![Head::next(&b, None, "s1", 1)])),
            HeadError::UntrustedDevice { seq: 1, devices: 1, .. }
        ));

        // what a device that knew h1 refuses after it
        let knowing_h1 = |heads: Vec<Head>| {
            *evil.0.lock().unwrap() = heads;
            HeadTracker {
                known: Some(h1.clone()),
            }
            .advance(&evil, &devices)
        };
        // going back to an older device list
        assert_eq!(
            err(knowing_h1(vec![h1.clone(), Head::next(&a, Some(&h1), "s2", 1)])),
            HeadError::StaleDevices { seq: 2 }
        );
        // a head that skips its parent (contiguous seq, wrong prev hash)
        let other = Head::next(&a, None, "other", 2);
        assert_eq!(
            err(knowing_h1(vec![h1.clone(), Head::next(&a, Some(&other), "s2", 2)])),
            HeadError::Broken { seq: 2, after: 1 }
        );
        // a tidy gap whose tip is signed by a current member is accepted
        let h3 = Head::next(&a, Some(&h2), "s3", 2);
        assert_eq!(knowing_h1(vec![h1.clone(), h3.clone()]).unwrap(), Some(h3));

        // a gap whose tip is signed by a removed device is still refused
        let mut revoked_devices = devices.clone();
        revoked_devices
            .push(DeviceEntry::next(
                &a,
                revoked_devices.last(),
                Action::Revoke { device: public_hex(&b) },
            ))
            .unwrap();
        let h3_by_b = Head::next(&b, Some(&h2), "s3-b", 2);
        *evil.0.lock().unwrap() = vec![h1.clone(), h3_by_b];
        assert_eq!(
            err(HeadTracker {
                known: Some(h1.clone()),
            }
            .advance(&evil, &revoked_devices)),
            HeadError::Broken { seq: 3, after: 1 }
        );
    }

    #[test]
    fn joining_checks_the_latest_alone_unless_a_removed_device_signed_it() {
        let (a, b) = (key(), key());
        let mut devices = chain(&a, &b);
        let h1 = Head::next(&b, None, "s1", 2);
        let h2 = Head::next(&a, Some(&h1), "s2", 2);
        let h3 = Head::next(&b, Some(&h2), "s3", 2);
        let evil = Evil::default();
        evil.0.lock().unwrap().extend([h1.clone(), h2, h3.clone()]);
        // a member signed the latest: it alone is read
        let mut t = HeadTracker::default();
        assert!(t.catch_up(&evil, &devices).unwrap().is_empty());
        assert_eq!(t.known, Some(h3.clone()));
        assert_eq!(evil.1.load(std::sync::atomic::Ordering::Relaxed), 0);

        // once b is removed, the latest it signed is read with the heads
        // before it, as tidying kept them: each checked, and linked where
        // one follows another
        devices
            .push(DeviceEntry::next(
                &a,
                devices.last(),
                Action::Revoke { device: public_hex(&b) },
            ))
            .unwrap();
        _ = evil.0.lock().unwrap().remove(1);
        let mut t = HeadTracker::default();
        assert_eq!(t.catch_up(&evil, &devices).unwrap(), [h1.clone(), h3.clone()]);
        assert_eq!(t.known, Some(h3.clone()));
        let other = Head::next(&a, None, "other", 2);
        assert_eq!(
            check_kept(Some(&h1), &Head::next(&a, Some(&other), "s2", 2), &devices),
            Err(HeadError::Broken { seq: 2, after: 1 })
        );
        assert_eq!(
            check_kept(Some(&h3), &h1, &devices),
            Err(HeadError::Broken { seq: 1, after: 3 })
        );

        // so b, keeping its key, can't append a head naming the device list
        // from before its removal once a member pushed after it
        let h4 = Head::next(&a, Some(&h3), "s4", 3);
        let h5 = Head::next(&b, Some(&h4), "s5", 2);
        evil.0.lock().unwrap().extend([h4, h5]);
        assert_eq!(
            err(HeadTracker::default().advance(&evil, &devices)),
            HeadError::StaleDevices { seq: 5 }
        );
    }

    #[test]
    fn check_chain_matches_sequential_checks_across_parallel_batches() {
        let (a, b) = (key(), key());
        let devices = chain(&a, &b);
        let mut heads = Vec::new();
        for i in 0..24 {
            let signer = if i % 2 == 0 { &a } else { &b };
            heads.push(Head::next(signer, heads.last(), &format!("s{i}"), devices.len()));
        }
        assert_eq!(check_chain(None, &heads, &devices, true), Ok(()));
        // Gapped chain (as after tidying) passes with contiguous = false, fails with contiguous = true.
        let mut gapped = heads.clone();
        _ = gapped.remove(10);
        assert_eq!(check_chain(None, &gapped, &devices, false), Ok(()));
        assert_eq!(
            check_chain(None, &gapped, &devices, true),
            Err(HeadError::Broken { seq: 12, after: 10 })
        );
        // Earliest error wins even when a later head is also bad.
        let mut bad = heads.clone();
        bad[5].sig = "00".repeat(64);
        bad[18].prev = "ff".repeat(32);
        assert_eq!(
            check_chain(None, &bad, &devices, false),
            Err(HeadError::BadSignature { seq: 6 })
        );
        // Checking a suffix after a known start verifies link against start.
        assert_eq!(check_chain(Some(&heads[3]), &heads[4..], &devices, true), Ok(()));
        let mut broken_start = heads[4..].to_vec();
        broken_start[0].prev = "00".repeat(32);
        assert_eq!(
            check_chain(Some(&heads[3]), &broken_start, &devices, true),
            Err(HeadError::Broken { seq: 5, after: 4 })
        );
    }

    #[test]
    fn catch_up_at_enforces_epoch_head_floor_without_mutating_known() {
        let (a, b) = (key(), key());
        let devices = chain(&a, &b);
        let h1 = Head::next_in(&a, None, "s1", 2, 0);
        let h2 = Head::next_in(&a, Some(&h1), "s2", 2, 0);
        let h3_e0 = Head::next_in(&a, Some(&h2), "s3-old", 2, 0);
        let h3_e1 = Head::next_in(&a, Some(&h2), "s3-new", 2, 1);
        let evil = Evil::default();

        // Empty history violates epoch 1 floor at head 3.
        let mut t = HeadTracker::default();
        assert_eq!(
            t.catch_up_at(&evil, &devices, Some((1, 3)))
                .unwrap_err()
                .downcast::<HeadError>()
                .unwrap(),
            HeadError::Rollback { known: 3, served: None }
        );
        assert_eq!(t.known, None);

        // Stale epoch-0 head below floor seq 3 is refused as Rollback.
        *evil.0.lock().unwrap() = vec![h1.clone(), h2.clone()];
        assert_eq!(
            t.catch_up_at(&evil, &devices, Some((1, 3)))
                .unwrap_err()
                .downcast::<HeadError>()
                .unwrap(),
            HeadError::Rollback {
                known: 3,
                served: Some(2)
            }
        );
        assert_eq!(t.known, None);

        // Head at seq 3 still claiming epoch 0 is refused as StaleEpoch.
        *evil.0.lock().unwrap() = vec![h1.clone(), h2.clone(), h3_e0];
        assert_eq!(
            t.catch_up_at(&evil, &devices, Some((1, 3)))
                .unwrap_err()
                .downcast::<HeadError>()
                .unwrap(),
            HeadError::StaleEpoch { seq: 3 }
        );
        assert_eq!(t.known, None);

        // Head at seq 3 in epoch 1 satisfies the floor and advances known.
        *evil.0.lock().unwrap() = vec![h1, h2, h3_e1.clone()];
        assert!(t.catch_up_at(&evil, &devices, Some((1, 3))).unwrap().is_empty());
        assert_eq!(t.known, Some(h3_e1));
    }
}
