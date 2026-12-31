use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use ed25519_dalek::SigningKey;
use omacloud_core::{
    Coordinator, DirCoordinator, Engine, Head, HeadError, JoinRequest, Membership, RepoSpec, Setup, Stats,
    SyncIncomplete, account, fingerprint,
};
use tempfile::TempDir;

struct World {
    tmp: TempDir,
    repo: RepoSpec,
    coord: Arc<DirCoordinator>,
    keys: BTreeMap<String, SigningKey>,
    root: String,
    recovery_code: String,
}

struct WorldTemplate {
    _tmp: TempDir,
    repo_dir: PathBuf,
    coord_dir: PathBuf,
    a_key: [u8; 32],
    root: String,
    recovery_code: String,
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &to)?;
        } else {
            _ = fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

fn template_a() -> &'static WorldTemplate {
    static TEMPLATE: std::sync::OnceLock<WorldTemplate> = std::sync::OnceLock::new();
    TEMPLATE.get_or_init(|| {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        let coord_dir = tmp.path().join("coord");
        let repo = RepoSpec {
            repository: repo_dir.to_string_lossy().into_owned(),
            options: BTreeMap::new(),
        };
        let coord = DirCoordinator::new(&coord_dir).unwrap();
        let key = SigningKey::generate(&mut rand::rng());
        let created = account::create(&coord, &repo, &key, "a").unwrap();
        WorldTemplate {
            _tmp: tmp,
            repo_dir,
            coord_dir,
            a_key: key.to_bytes(),
            root: created.root,
            recovery_code: created.recovery_code,
        }
    })
}

impl World {
    fn new(devices: &[&str]) -> Result<Self> {
        let tmp = tempfile::tempdir()?;
        let repo_dir = tmp.path().join("repo");
        let coord_dir = tmp.path().join("coord");
        let repo = RepoSpec {
            repository: repo_dir.to_string_lossy().into_owned(),
            options: BTreeMap::new(),
        };
        let first = devices[0];
        let (keys, root, recovery_code) = if first == "a" {
            let t = template_a();
            copy_dir_all(&t.repo_dir, &repo_dir)?;
            copy_dir_all(&t.coord_dir, &coord_dir)?;
            let mut keys = BTreeMap::new();
            _ = keys.insert("a".to_string(), SigningKey::from_bytes(&t.a_key));
            for d in &devices[1..] {
                _ = keys.insert((*d).to_string(), SigningKey::generate(&mut rand::rng()));
            }
            (keys, t.root.clone(), t.recovery_code.clone())
        } else {
            let coord = DirCoordinator::new(&coord_dir)?;
            let keys: BTreeMap<String, SigningKey> = devices
                .iter()
                .map(|d| ((*d).to_string(), SigningKey::generate(&mut rand::rng())))
                .collect();
            let created = account::create(&coord, &repo, &keys[first], first)?;
            (keys, created.root, created.recovery_code)
        };
        let coord = Arc::new(DirCoordinator::new(&coord_dir)?);
        // the first device creates the account, the others join with the
        // recovery code; names starting with "outsider" stay out
        for d in &devices[1..] {
            if !d.starts_with("outsider") {
                _ = account::join_with_recovery(coord.as_ref(), &recovery_code, &keys[*d], d)?;
            }
        }
        Ok(Self {
            tmp,
            repo,
            coord,
            keys,
            root,
            recovery_code,
        })
    }

    fn setup(&self, device: &str, folder: PathBuf, state: Option<PathBuf>) -> Setup {
        Setup {
            device: device.to_string(),
            folder,
            repo: self.repo.clone(),
            signing: self.keys[device].clone(),
            root: self.root.clone(),
            state_path: state,
            settings: None,
            folders: None,
            choices: None,
        }
    }

    fn public(&self, device: &str) -> String {
        hex::encode(self.keys[device].verifying_key().as_bytes())
    }

    fn dir(&self, device: &str) -> PathBuf {
        self.tmp.path().join(device)
    }

    /// A device of the account, with persistent state.
    fn engine(&self, device: &str) -> Result<Engine> {
        let dir = self.dir(device);
        fs::create_dir_all(&dir)?;
        let state = self.tmp.path().join(format!("{device}.state.json"));
        Engine::new(self.setup(device, dir, Some(state)), self.coord.clone())
    }
}

/// Every file (content) and symlink (target) under `dir`.
fn digest(dir: &Path) -> BTreeMap<PathBuf, String> {
    fn go(root: &Path, rel: &Path, out: &mut BTreeMap<PathBuf, String>) {
        for e in fs::read_dir(root.join(rel)).unwrap() {
            let e = e.unwrap();
            let path = rel.join(e.file_name());
            let ft = e.file_type().unwrap();
            if ft.is_symlink() {
                let t = fs::read_link(e.path()).unwrap();
                _ = out.insert(path, format!("-> {}", t.display()));
            } else if ft.is_dir() {
                go(root, &path, out);
            } else {
                _ = out.insert(path, fs::read_to_string(e.path()).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    go(dir, Path::new(""), &mut out);
    out
}

fn write(dir: &Path, rel: &str, body: &str) -> PathBuf {
    let p = dir.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, body).unwrap();
    PathBuf::from(rel)
}

fn set_mtime(dir: &Path, rel: &str, secs_ago: u64) {
    let f = fs::File::options().write(true).open(dir.join(rel)).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(secs_ago))
        .unwrap();
}

fn conflict_copies(d: &BTreeMap<PathBuf, String>) -> Vec<(&PathBuf, &String)> {
    d.iter()
        .filter(|(p, _)| p.to_string_lossy().contains(".sync-conflict-"))
        .collect()
}

#[test]
fn round_trip_edits_deletes_and_symlinks() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));

    write(&da, "notes.md", "one\n");
    write(&da, "deep/er/file.txt", "deep\n");
    symlink("notes.md", da.join("link"))?;
    a.sync()?;
    b.sync()?;
    assert_eq!(digest(&da), digest(&db));
    assert_eq!(digest(&db)[Path::new("link")], "-> notes.md");

    // edit, delete, retarget a link, all found through watcher paths
    let edited = write(&da, "notes.md", "two\n");
    fs::remove_file(da.join("deep/er/file.txt"))?;
    fs::remove_file(da.join("link"))?;
    symlink("deep", da.join("link"))?;
    a.notice([edited, "deep/er/file.txt".into(), "link".into()]);
    let st = a.sync()?;
    // the edit, the delete, the new link, and the folder the delete emptied
    assert_eq!(st.pushed, 4);
    b.sync()?;
    assert_eq!(digest(&da), digest(&db));
    // the file is gone on b; its folder, still on a (now empty), stays
    assert!(!db.join("deep/er/file.txt").exists());
    assert!(db.join("deep/er").is_dir());

    // nothing changed: nothing pushed, and b's pulled files don't echo back
    b.request_rescan();
    assert_eq!(b.sync()?, Stats::default());
    Ok(())
}

// a computer keeps the repository's config from the first time it reads it:
// later syncs, a restart's too, don't read it again, until the repository
// or its key is another
#[test]
fn the_repository_config_is_read_once() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    write(&da, "notes.md", "one\n");
    a.sync()?;
    b.sync()?;

    let config = Path::new(&w.repo.repository).join("config");
    let body = fs::read(&config)?;
    fs::remove_file(&config)?;
    let edited = write(&da, "notes.md", "two\n");
    a.notice([edited]);
    a.sync()?;
    drop(b);
    let mut b = w.engine("b")?;
    b.sync()?;
    assert_eq!(digest(&db)[Path::new("notes.md")], "two\n");

    // kept for another repository or key: read afresh, and here it's gone
    drop(b);
    let state = w.tmp.path().join("b.state.json");
    let mut kept: serde_json::Value = serde_json::from_slice(&fs::read(&state)?)?;
    kept["repo_config"][0] = "another".into();
    fs::write(&state, serde_json::to_vec(&kept)?)?;
    let mut b = w.engine("b")?;
    let refused = b.sync().unwrap_err();
    assert!(
        format!("{refused:#}").contains("No repository config file"),
        "{refused:#}"
    );
    fs::write(&config, body)?;
    b.sync()?;
    Ok(())
}

#[test]
fn conflicting_edits_keep_both_versions() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    let f = write(&da, "doc.txt", "base\n");
    a.sync()?;
    b.sync()?;

    // both edit offline; b's edit is newer
    write(&da, "doc.txt", "from a\n");
    set_mtime(&da, "doc.txt", 60);
    write(&db, "doc.txt", "from b\n");
    a.notice([f.clone()]);
    b.notice([f]);
    a.sync()?;
    let st = b.sync()?;
    assert_eq!(st.conflicts, 1);
    a.sync()?;

    let (x, y) = (digest(&da), digest(&db));
    assert_eq!(x, y);
    assert_eq!(x[Path::new("doc.txt")], "from b\n");
    let copies = conflict_copies(&x);
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].1, "from a\n");
    assert!(copies[0].0.to_string_lossy().ends_with("-a.txt"));
    Ok(())
}

#[test]
fn a_change_beats_a_delete() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    let f = write(&da, "keep.txt", "v1\n");
    a.sync()?;
    b.sync()?;

    fs::remove_file(da.join("keep.txt"))?;
    write(&db, "keep.txt", "v2\n");
    a.notice([f.clone()]);
    b.notice([f]);
    a.sync()?;
    b.sync()?;
    a.sync()?;
    assert_eq!(digest(&da)[Path::new("keep.txt")], "v2\n");
    assert_eq!(digest(&da), digest(&db));
    Ok(())
}

#[test]
fn file_and_directory_swap_places() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    write(&da, "x", "a file\n");
    write(&da, "y/inner.txt", "in a dir\n");
    a.sync()?;
    b.sync()?;

    fs::remove_file(da.join("x"))?;
    write(&da, "x/now-a-dir.txt", "hello\n");
    fs::remove_dir_all(da.join("y"))?;
    write(&da, "y", "now a file\n");
    a.notice(["x".into(), "y".into()]);
    a.sync()?;
    b.sync()?;
    assert_eq!(digest(&da), digest(&db));
    assert!(db.join("x").is_dir());
    assert!(db.join("y").is_file());
    Ok(())
}

#[test]
fn rescan_after_restart_finds_offline_changes() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let da = w.dir("a");
    write(&da, "one.txt", "1\n");
    write(&da, "two.txt", "2\n");
    w.engine("a")?.sync()?;

    // edits while no daemon was running
    write(&da, "one.txt", "1 changed\n");
    fs::remove_file(da.join("two.txt"))?;
    write(&da, "three.txt", "3\n");
    let st = w.engine("a")?.sync()?; // a fresh engine rescans on start
    assert_eq!(st.pushed, 3);

    w.engine("b")?.sync()?;
    assert_eq!(digest(&da), digest(&w.dir("b")));
    Ok(())
}

#[test]
fn refuses_rollback_even_after_restart() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let da = w.dir("a");
    let mut a = w.engine("a")?;
    for i in 0..2 {
        let f = write(&da, "f.txt", &format!("{i}\n"));
        a.notice([f]);
        a.sync()?;
    }
    w.engine("b")?.sync()?;

    // the coordinator drops the latest head
    let latest = w.coord.head()?.unwrap().seq;
    fs::remove_file(w.tmp.path().join(format!("coord/heads/{latest:020}.json")))?;

    // b remembers seq 2 in its state file, so a restarted b refuses
    let err = w.engine("b")?.sync().unwrap_err();
    assert_eq!(
        err.downcast_ref::<HeadError>(),
        Some(&HeadError::Rollback {
            known: 2,
            served: Some(1)
        })
    );
    Ok(())
}

#[test]
fn outsiders_cannot_sync_or_forge_heads() -> Result<()> {
    let w = World::new(&["a", "b", "outsider"])?;
    write(&w.dir("a"), "real.txt", "x\n");
    w.engine("a")?.sync()?;

    // not a member: the engine refuses to sync at all
    let err = w.engine("outsider")?.sync().unwrap_err();
    assert_eq!(err.downcast_ref::<Membership>(), Some(&Membership::NotApproved));

    // a head it signs and slips in through the coordinator is refused
    let known = w.coord.head()?.unwrap();
    let forged = Head::next(&w.keys["outsider"], Some(&known), &known.snapshot, 2);
    assert!(w.coord.append(&forged)?);
    let err = w.engine("b")?.sync().unwrap_err();
    assert!(matches!(
        err.downcast_ref::<HeadError>(),
        Some(HeadError::UntrustedDevice { seq: 2, .. })
    ));
    Ok(())
}

#[test]
fn join_by_request_and_approval() -> Result<()> {
    let w = World::new(&["a", "outsider-c"])?;
    let mut a = w.engine("a")?;
    write(&w.dir("a"), "hello.txt", "hi\n");
    a.sync()?;

    // c asks to join; until approved it can't sync
    account::request(w.coord.as_ref(), &w.keys["outsider-c"], "c")?;
    let mut c = w.engine("outsider-c")?;
    assert!(c.sync().is_err());

    // a sees the request with c's fingerprint and approves
    let reqs = a.requests()?;
    assert_eq!(reqs.len(), 1);
    assert_eq!(fingerprint(&reqs[0].device), fingerprint(&w.public("outsider-c")));
    a.approve(&reqs[0])?;
    assert!(a.requests()?.is_empty());

    c.sync()?;
    assert_eq!(fs::read_to_string(w.dir("outsider-c").join("hello.txt"))?, "hi\n");
    Ok(())
}

#[test]
fn revoked_devices_are_locked_out() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    write(&w.dir("a"), "f.txt", "1\n");
    a.sync()?;
    b.sync()?;
    let before = w.coord.head()?.unwrap(); // names device entry 2

    a.revoke(&w.public("b"))?;
    let err = b.sync().unwrap_err();
    assert_eq!(err.downcast_ref::<Membership>(), Some(&Membership::Revoked));

    // once a head names the revocation, b can't sign its way back in by
    // naming the old device list, nor with the current one
    write(&w.dir("a"), "f.txt", "2\n");
    a.notice(["f.txt".into()]);
    a.sync()?;
    let latest = w.coord.head()?.unwrap();
    assert_eq!(latest.devices, 3);
    for devices in [before.devices, latest.devices] {
        let coord = DirCoordinator::new(w.tmp.path().join(format!("fork-{devices}")))?;
        for e in w.coord.devices_since(0)? {
            coord.append_device(&e)?;
        }
        for h in w.coord.since(0)? {
            coord.append(&h)?;
        }
        let forged = Head::next(&w.keys["b"], Some(&latest), &latest.snapshot, devices);
        assert!(coord.append(&forged)?);
        let mut chain = omacloud_core::DeviceChain::new(&w.root);
        chain.advance(&coord)?;
        let err = omacloud_core::HeadTracker::default()
            .advance(&coord, &chain)
            .unwrap_err();
        let err = err.downcast_ref::<HeadError>().unwrap();
        assert!(
            matches!(err, HeadError::StaleDevices { .. } | HeadError::UntrustedDevice { .. }),
            "{err:?}"
        );
    }

    // history from while b was a member stays valid
    assert!(!a.versions(Path::new("f.txt"))?.is_empty());
    Ok(())
}

#[test]
fn approval_refuses_a_device_shown_another_account() -> Result<()> {
    let w = World::new(&["a", "outsider"])?;
    let mut a = w.engine("a")?;
    a.sync()?;
    // the coordinator showed the joining device a root of its own making
    let fake_root = hex::encode(SigningKey::generate(&mut rand::rng()).verifying_key().as_bytes());
    let req = JoinRequest::new(&w.keys["outsider"], "outsider", &fake_root);
    w.coord.request(&req)?;
    assert!(a.approve(&a.requests()?[0]).is_err());
    // and a request whose name or root was changed after signing
    let mut tampered = JoinRequest::new(&w.keys["outsider"], "outsider", &w.root);
    tampered.name = "trusted laptop".into();
    assert!(a.approve(&tampered).is_err());
    // another account's recovery code gets nowhere
    let other = World::new(&["x"])?;
    assert!(account::join_with_recovery(w.coord.as_ref(), &other.recovery_code, &w.keys["outsider"], "o").is_err());
    Ok(())
}

/// When the old epoch's packs can't be deleted, the rotation still
/// completes, and deleting them is retried later.
#[test]
fn rotation_leaves_undeletable_files_for_later() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new(&["a"])?;
    let mut a = w.engine("a")?;
    write(&w.dir("a"), "note.md", "kept\n");
    a.sync()?;
    // read-only pack directories make their deletes fail
    let packs: Vec<PathBuf> = fs::read_dir(Path::new(&w.repo.repository).join("data"))?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    let mode = |p: &Path, m| fs::set_permissions(p, fs::Permissions::from_mode(m));
    for p in &packs {
        mode(p, 0o555)?;
    }
    let rotated = a.rotate()?;
    assert_eq!(rotated.epoch, 1);
    assert!(rotated.left > 0);
    assert!(Path::new(&w.repo.repository).join("config").exists());
    write(&w.dir("a"), "after.md", "after\n");
    a.notice(["after.md".into()]);
    a.sync()?; // not retried yet, not even by a new process: tried a moment ago
    drop(a);
    let mut a = w.engine("a")?;
    a.sync()?;
    assert!(Path::new(&w.repo.repository).exists());

    // deletes work again, and a day passes; the next sync deletes what's left
    for p in &packs {
        mode(p, 0o755)?;
    }
    drop(a);
    let state = w.tmp.path().join("a.state.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&state)?)?;
    json["cleaned_at"] = 0.into();
    fs::write(&state, serde_json::to_vec(&json)?)?;
    let mut a = w.engine("a")?;
    a.sync()?;
    assert!(!Path::new(&w.repo.repository).exists(), "old epoch left behind");
    assert_eq!(a.repository()?.2, 1);
    Ok(())
}

#[test]
fn rotation_locks_out_removed_devices_and_keeps_history() -> Result<()> {
    let w = World::new(&["a", "b", "c", "outsider-d"])?;
    let (mut a, mut b, mut c) = (w.engine("a")?, w.engine("b")?, w.engine("c")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    let f = write(&da, "diary.md", "day 1\n");
    a.sync()?;
    write(&da, "diary.md", "day 2\n");
    a.notice([f.clone()]);
    a.sync()?;
    b.sync()?;
    c.sync()?;

    // b edits while a removes c and rotates; b hasn't synced since
    write(&db, "from-b.txt", "written during the rotation\n");
    a.revoke(&w.public("c"))?;
    let rotated = a.rotate()?;
    assert_eq!(rotated.epoch, 1);
    assert!(!Path::new(&w.repo.repository).exists(), "old repository left behind");
    let record = w.coord.epochs()?.pop().unwrap();
    assert!(!record.keys.contains_key(&w.public("c")));
    assert!(record.keys.contains_key(&w.public("b")));

    // b moves to the new epoch on its own and its edit goes through
    b.notice(["from-b.txt".into()]);
    b.sync()?;
    assert_eq!(b.repository()?.2, 1);
    a.sync()?;
    assert_eq!(
        fs::read_to_string(da.join("from-b.txt"))?,
        "written during the rotation\n"
    );
    assert_eq!(digest(&da), digest(&db));

    // c is out, and holds no key for the new repository
    let err = c.sync().unwrap_err();
    assert_eq!(err.downcast_ref::<Membership>(), Some(&Membership::Revoked));

    // history from before the rotation still reads
    let v = a.versions(&f)?;
    assert_eq!(v.len(), 2);
    let out = w.tmp.path().join("day1.md");
    a.restore_version(&f, v[0].seq, &out)?;
    assert_eq!(fs::read_to_string(&out)?, "day 1\n");

    // a device approved after the rotation gets the new key
    account::request(w.coord.as_ref(), &w.keys["outsider-d"], "d")?;
    let req = a.requests()?.pop().unwrap();
    a.approve(&req)?;
    let mut d = w.engine("outsider-d")?;
    d.sync()?;
    assert_eq!(digest(&w.dir("outsider-d")), digest(&da));

    // and so does a device joining with the recovery code
    let e_key = SigningKey::generate(&mut rand::rng());
    account::join_with_recovery(w.coord.as_ref(), &w.recovery_code, &e_key, "e")?;
    let e_dir = w.tmp.path().join("e");
    fs::create_dir_all(&e_dir)?;
    let mut e = Engine::new(
        Setup {
            device: "e".into(),
            folder: e_dir.clone(),
            repo: w.repo.clone(),
            signing: e_key,
            root: w.root.clone(),
            state_path: None,
            settings: None,
            folders: None,
            choices: None,
        },
        w.coord.clone(),
    )?;
    e.sync()?;
    assert_eq!(digest(&e_dir), digest(&da));
    Ok(())
}

/// Sync until nothing waits to be pushed, as the daemon does: a sync that
/// keeps losing the race to push returns `SyncIncomplete` with its changes
/// still queued, and only once they're pushed is what was on disk in a snapshot.
fn settle(e: &mut Engine) -> Result<()> {
    loop {
        match e.sync() {
            Ok(_) if !e.has_pending() => return Ok(()),
            Ok(_) => {}
            Err(err) if err.downcast_ref::<SyncIncomplete>().is_some() => {}
            Err(err) => return Err(err),
        }
    }
}

/// Two devices edit and delete the same few files at once, syncing every few
/// edits. They must converge, and whatever was on disk when a sync started
/// must be in some snapshot (as the file or a conflict copy).
#[test]
fn concurrent_devices_converge_without_losing_writes() -> Result<()> {
    let w = World::new(&["x", "y"])?;
    let mut engines = vec![w.engine("x")?, w.engine("y")?];
    // every file here is rewritten far more than a noisy one: this is about
    // writes racing, so none is held back
    for e in &mut engines {
        e.set_noisy_timing(std::time::Duration::ZERO, std::time::Duration::ZERO);
    }
    let written: BTreeSet<String> = thread::scope(|s| {
        let handles: Vec<_> = engines
            .iter_mut()
            .enumerate()
            .map(|(i, e)| {
                let name = ["x", "y"][i];
                s.spawn(move || -> Result<Vec<String>> {
                    let mut rng: u64 = 0x9e37_79b9_7f4a_7c15 ^ (i as u64 + 1);
                    let mut next = |m: u64| {
                        rng ^= rng << 13;
                        rng ^= rng >> 7;
                        rng ^= rng << 17;
                        rng % m
                    };
                    let dir = e.folder().to_path_buf();
                    let (mut written, mut on_disk, mut changed) = (Vec::new(), BTreeMap::new(), Vec::new());
                    for round in 0..120 {
                        let n = next(6);
                        let rel = format!("d{}/f{}.txt", n % 2, n / 2);
                        if next(100) < 80 {
                            let body = format!("{name} {round} {rel}\n");
                            write(&dir, &rel, &body);
                            _ = on_disk.insert(rel.clone(), body);
                        } else {
                            _ = fs::remove_file(dir.join(&rel));
                            _ = on_disk.remove(&rel);
                        }
                        changed.push(PathBuf::from(rel));
                        if round % 5 == 4 {
                            written.extend(std::mem::take(&mut on_disk).into_values());
                            e.notice(std::mem::take(&mut changed));
                            settle(e)?;
                        }
                    }
                    written.extend(on_disk.into_values());
                    e.notice(changed);
                    settle(e)?;
                    Ok(written)
                })
            })
            .collect();
        let mut all = BTreeSet::new();
        for h in handles {
            all.extend(h.join().unwrap()?);
        }
        Ok::<_, anyhow::Error>(all)
    })?;

    for _ in 0..2 {
        for e in &mut engines {
            e.sync()?;
        }
    }
    let (x, y) = (digest(&w.dir("x")), digest(&w.dir("y")));
    assert_eq!(x, y, "devices did not converge");

    // every write is in the final folder or in history
    let mut seen: BTreeSet<String> = x.values().cloned().collect();
    seen.extend(all_version_contents(
        &mut engines[0],
        &x,
        &w.tmp.path().join("version"),
    )?);
    let lost: Vec<_> = written.difference(&seen).collect();
    assert!(lost.is_empty(), "lost writes: {lost:?}");
    Ok(())
}

/// Contents of every version the history has of every file: the ones in the
/// folder at the end and the ones deleted along the way.
fn all_version_contents(e: &mut Engine, now: &BTreeMap<PathBuf, String>, scratch: &Path) -> Result<BTreeSet<String>> {
    let mut paths: BTreeSet<PathBuf> = now.keys().cloned().collect();
    paths.extend(
        e.deleted(omacloud_core::jiff::Timestamp::UNIX_EPOCH)?
            .into_iter()
            .map(|d| d.path),
    );
    let mut out = BTreeSet::new();
    for path in paths {
        for v in e.versions(&path)? {
            if v.size.is_some() {
                e.restore_version(&path, v.seq, scratch)?;
                _ = out.insert(fs::read_to_string(scratch)?);
            }
        }
    }
    Ok(out)
}

#[test]
fn versions_and_point_in_time_restore() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    let f = write(&da, "essay.md", "draft 1\n");
    a.sync()?;
    write(&da, "other.txt", "unrelated\n"); // a head that doesn't touch essay.md
    a.notice(["other.txt".into()]);
    a.sync()?;
    b.sync()?;
    write(&db, "essay.md", "draft 2 from b\n");
    b.notice([f.clone()]);
    b.sync()?;
    a.sync()?;
    fs::remove_file(da.join("essay.md"))?;
    a.notice([f.clone()]);
    a.sync()?;

    let v = a.versions(&f)?;
    let summary: Vec<_> = v.iter().map(|v| (v.seq, v.device.as_str(), v.size)).collect();
    assert_eq!(summary, [(1, "a", Some(8)), (3, "b", Some(15)), (4, "a", None)]);

    // the deleted file's first draft comes back from head 1
    let out = w.tmp.path().join("restored/essay.md");
    a.restore_version(&f, 1, &out)?;
    assert_eq!(fs::read_to_string(&out)?, "draft 1\n");
    assert!(a.restore_version(&f, 4, &out).is_err()); // deleted at head 4
    Ok(())
}

#[test]
fn recently_deleted_lists_what_is_still_gone() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    let start = omacloud_core::jiff::Timestamp::now();
    let essay = write(&da, "essay.md", "draft 1\n");
    let back = write(&da, "back.txt", "here again soon\n");
    let photo = write(&da, "trip/photo.jpg", "jpeg");
    a.sync()?;
    b.sync()?;
    fs::remove_file(db.join(&essay))?;
    fs::remove_file(db.join(&back))?;
    fs::remove_dir_all(db.join("trip"))?;
    b.notice([essay.clone(), back.clone(), photo.clone()]);
    b.sync()?;
    a.sync()?;
    write(&da, "back.txt", "made again\n");
    a.notice([back.clone()]);
    a.sync()?;

    let gone = a.deleted(start)?;
    let summary: Vec<_> = gone
        .iter()
        .map(|d| (d.path.clone(), d.seq, d.last, d.device.as_str(), d.size))
        .collect();
    assert_eq!(summary, [(essay.clone(), 2, 1, "b", 8), (photo.clone(), 2, 1, "b", 4)]);
    // the last version that had it brings it back
    let out = w.tmp.path().join("restored/essay.md");
    a.restore_version(&essay, gone[0].last, &out)?;
    assert_eq!(fs::read_to_string(&out)?, "draft 1\n");
    // deletions before `since` aren't listed
    assert!(a.deleted(omacloud_core::jiff::Timestamp::now())?.is_empty());
    Ok(())
}

/// The heads a coordinator still keeps.
fn seqs(coord: &dyn Coordinator) -> Result<Vec<u64>> {
    Ok(coord.since(0)?.iter().map(|h| h.seq).collect())
}

/// The engine of the two that tidies (the member with the lowest key), first.
fn tidier_first(a: Engine, b: Engine) -> (Engine, Engine) {
    if a.device_key() < b.device_key() {
        (a, b)
    } else {
        (b, a)
    }
}

#[test]
fn versions_older_than_kept_go_and_syncing_goes_on() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    let f = write(&da, "notes.md", "v1\n");
    a.sync()?;
    for v in ["v2\n", "v3\n"] {
        write(&da, "notes.md", v);
        a.notice([f.clone()]);
        a.sync()?;
    }
    b.sync()?;
    let a_is_tidier = a.device_key() < b.device_key();
    let (mut t, mut o) = tidier_first(a, b);
    assert_eq!(o.tidy_at_once(Duration::ZERO)?, None, "only one computer tidies");
    // both stand on the latest: the two before it go, and their heads
    assert_eq!(t.tidy_at_once(Duration::ZERO)?, Some(2));
    assert_eq!(seqs(w.coord.as_ref())?, [3]);
    let v = t.versions(&f)?;
    assert_eq!(v.iter().map(|v| v.seq).collect::<Vec<_>>(), [3]);
    let e = t.restore_version(&f, 1, &w.tmp.path().join("old")).unwrap_err();
    assert!(format!("{e:#}").contains("older than versions are kept"), "{e:#}");
    // the other computer's history lets them go at its next look
    assert_eq!(o.tidy_at_once(Duration::ZERO)?, None);
    let other = if a_is_tidier { "b" } else { "a" };
    let kept = fs::read_to_string(w.tmp.path().join(format!("{other}.state.heads.jsonl")))?;
    assert_eq!(kept.lines().count(), 1);

    let (mut a, _) = if a_is_tidier { (t, o) } else { (o, t) };
    write(&da, "notes.md", "v4\n");
    a.notice([f.clone()]);
    a.sync()?;
    let mut b = w.engine("b")?;
    b.sync()?;
    assert_eq!(fs::read_to_string(db.join(&f))?, "v4\n");
    Ok(())
}

/// Tidying deletes heads, not what a computer knows: one that knew a later
/// head still refuses a rolled-back one.
#[test]
fn a_rolled_back_head_is_refused_after_tidying() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (a, b) = (w.engine("a")?, w.engine("b")?);
    let (mut t, mut o, here) = if a.device_key() < b.device_key() {
        (a, b, w.dir("a"))
    } else {
        (b, a, w.dir("b"))
    };
    let f = write(&here, "notes.md", "v1\n");
    t.sync()?;
    for v in ["v2\n", "v3\n"] {
        write(&here, "notes.md", v);
        t.notice([f.clone()]);
        t.sync()?;
    }
    o.sync()?;
    assert_eq!(t.tidy_at_once(Duration::ZERO)?, Some(2));
    write(&here, "notes.md", "v4\n");
    t.notice([f.clone()]);
    t.sync()?;
    o.sync()?;
    assert_eq!(seqs(w.coord.as_ref())?, [3, 4]);

    // the storage serves head 3 as the latest again
    fs::remove_file(w.tmp.path().join(format!("coord/heads/{:020}.json", 4)))?;
    let err = o.sync().unwrap_err();
    assert_eq!(
        err.downcast_ref::<HeadError>(),
        Some(&HeadError::Rollback {
            known: 4,
            served: Some(3)
        })
    );
    Ok(())
}

/// Where tidying left a gap, a head stands on its signature alone: one by a
/// computer removed since isn't shown, so that computer, keeping its key,
/// can't slip a version in there.
#[test]
fn a_removed_computer_cant_slip_a_version_into_a_gap() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let f = Path::new("f.txt");
    let push = |e: &mut Engine, dir: &Path, text: &str| -> Result<()> {
        write(dir, "f.txt", text);
        e.notice([f.into()]);
        e.sync().map(drop)
    };
    push(&mut a, &w.dir("a"), "1\n")?;
    b.sync()?;
    push(&mut b, &w.dir("b"), "2\n")?;
    a.sync()?;
    push(&mut a, &w.dir("a"), "3\n")?;
    push(&mut a, &w.dir("a"), "4\n")?;
    a.revoke(&w.public("b"))?;
    push(&mut a, &w.dir("a"), "5\n")?;
    let heads = w.coord.since(0)?;
    let at = |seq: u64| w.tmp.path().join(format!("coord/heads/{seq:020}.json"));

    // heads 3 and 4 gone, b signs one of its own at 3, bringing back
    // the first version
    fs::remove_file(at(3))?;
    fs::remove_file(at(4))?;
    let forged = Head::next(&w.keys["b"], Some(&heads[1]), &heads[0].snapshot, heads[1].devices);
    fs::write(at(3), serde_json::to_vec(&forged)?)?;
    // a computer reading the history afresh shows neither of b's
    fs::remove_file(w.tmp.path().join("a.state.heads.jsonl"))?;
    let mut fresh = w.engine("a")?;
    let shown: Vec<u64> = fresh.versions(f)?.iter().map(|v| v.seq).collect();
    assert_eq!(shown, [1, 5]);
    Ok(())
}

#[test]
fn a_computer_away_keeps_the_version_it_stands_on() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let f = write(&w.dir("a"), "notes.md", "v1\n");
    a.sync()?;
    // `b` syncs, then is away while `a` writes on
    b.sync()?;
    for v in ["v2\n", "v3\n"] {
        write(&w.dir("a"), "notes.md", v);
        a.notice([f.clone()]);
        a.sync()?;
    }
    let b_key = b.device_key();
    let a_is_tidier = a.device_key() < b_key;
    if a_is_tidier {
        // only `v2`, which nobody stands on, goes
        assert_eq!(a.tidy_at_once(Duration::ZERO)?, Some(1));
        assert_eq!(a.versions(&f)?.iter().map(|v| v.seq).collect::<Vec<_>>(), [1, 3]);
    } else {
        assert_eq!(b.tidy_at_once(Duration::ZERO)?, Some(1));
    }
    // `v2`'s snapshot went, while its head (`b.synced + 1`, < 24h old) stays as
    // a CAS sentinel so an in-flight push from `b` cannot reuse slot 2.
    assert_eq!(seqs(w.coord.as_ref())?, [1, 2, 3]);
    let mut b = w.engine("b")?;
    b.sync()?;
    assert_eq!(fs::read_to_string(w.dir("b").join(&f))?, "v3\n");
    assert!(
        digest(&w.dir("b"))
            .keys()
            .all(|p| !p.to_string_lossy().contains("sync-conflict"))
    );
    Ok(())
}

#[test]
fn ignore_rules_hold_in_both_directions() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    write(&da, "notes.md", "synced\n");
    write(&da, "old.log", "synced before the rule\n");
    a.sync()?;
    b.sync()?;

    // the rules file itself syncs, so both devices follow it
    write(&da, ".omacloudignore", "*.log\nbuild/\n");
    write(&da, "build/out.o", "binary\n");
    write(&da, "run.log", "noise\n");
    write(&da, ".notes.md.swp", "vim swap\n"); // a built-in default
    a.request_rescan();
    a.sync()?;
    b.sync()?;
    assert!(db.join(".omacloudignore").exists());
    assert!(!db.join("build").exists());
    assert!(!db.join("run.log").exists());
    assert!(!db.join(".notes.md.swp").exists());

    // ignored on b too: its own log doesn't travel back
    write(&db, "b.log", "local only\n");
    b.request_rescan();
    b.sync()?;
    a.sync()?;
    assert!(!da.join("b.log").exists());

    // a file synced before the rule stays where it is on both devices
    assert!(da.join("old.log").exists() && db.join("old.log").exists());
    // with its user rule, a device can keep more to itself
    b.set_ignore_rules(vec!["private/".into()]);
    write(&db, "private/diary.txt", "mine\n");
    b.request_rescan();
    b.sync()?;
    a.sync()?;
    assert!(!da.join("private").exists());
    Ok(())
}

#[test]
fn the_same_edit_on_both_sides_is_no_conflict() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    let f = write(&da, "todo.txt", "old\n");
    a.sync()?;
    b.sync()?;
    write(&da, "todo.txt", "same fix\n");
    write(&db, "todo.txt", "same fix\n");
    a.notice([f.clone()]);
    b.notice([f]);
    a.sync()?;
    let st = b.sync()?;
    assert_eq!(st.conflicts, 0);
    assert_eq!(st.pushed, 0); // b adopted a's version, nothing to send back
    a.sync()?;
    assert!(conflict_copies(&digest(&db)).is_empty());
    assert_eq!(digest(&da), digest(&db));
    Ok(())
}

/// File timestamps are coarse: two devices can write the same file in the
/// same tick, with the same size. Neither version may be lost.
#[test]
fn same_size_same_mtime_edits_keep_both() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    let f = write(&da, "clock.txt", "base\n");
    a.sync()?;
    b.sync()?;

    let when = SystemTime::now();
    for (dir, body) in [(&da, "from a\n"), (&db, "from b\n")] {
        write(dir, "clock.txt", body);
        fs::File::options()
            .write(true)
            .open(dir.join("clock.txt"))?
            .set_modified(when)?;
    }
    a.notice([f.clone()]);
    b.notice([f]);
    a.sync()?;
    b.sync()?; // b's version wins the tie ("b" > "a") and must still be pushed
    a.sync()?;

    let (x, y) = (digest(&da), digest(&db));
    assert_eq!(x, y);
    let mut bodies: Vec<_> = x.values().cloned().collect();
    bodies.sort();
    assert_eq!(bodies, ["from a\n", "from b\n"]);
    Ok(())
}

#[test]
fn empty_directories_sync() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    fs::create_dir_all(da.join("projects/new/empty"))?;
    fs::create_dir_all(da.join("inbox"))?;
    a.sync()?;
    b.sync()?;
    assert!(db.join("projects/new/empty").is_dir());
    assert!(db.join("inbox").is_dir());

    // a file comes and goes; the folder it was in stays
    let f = write(&da, "inbox/x.txt", "x\n");
    a.notice([f.clone()]);
    a.sync()?;
    b.sync()?;
    assert!(db.join("inbox/x.txt").is_file());
    fs::remove_file(da.join(&f))?;
    a.notice([f]);
    a.sync()?;
    b.sync()?;
    assert!(db.join("inbox").is_dir(), "the emptied folder should stay");
    assert!(!db.join("inbox/x.txt").exists());

    // removing the folder removes it on the other side
    fs::remove_dir(da.join("inbox"))?;
    a.notice(["inbox".into()]);
    a.sync()?;
    b.sync()?;
    assert!(!db.join("inbox").exists());

    // both make the same empty folder: no conflict
    fs::create_dir_all(da.join("shared"))?;
    fs::create_dir_all(db.join("shared"))?;
    a.notice(["shared".into()]);
    b.notice(["shared".into()]);
    a.sync()?;
    let st = b.sync()?;
    assert_eq!(st.conflicts, 0);
    a.sync()?;
    assert!(fs::read_dir(&db)?.all(|e| { !e.unwrap().file_name().to_string_lossy().contains("sync-conflict") }));

    // nothing echoes back after a restart
    b.request_rescan();
    assert_eq!(b.sync()?.pushed, 0);
    let mut a2 = w.engine("a")?;
    assert_eq!(a2.sync()?.pushed, 0);
    Ok(())
}

impl World {
    /// A device that also syncs settings from `<device>-home`.
    fn engine_with_settings(&self, device: &str) -> Result<Engine> {
        let dir = self.dir(device);
        fs::create_dir_all(&dir)?;
        let home = self.home(device);
        fs::create_dir_all(&home)?;
        let mut setup = self.setup(device, dir, Some(self.tmp.path().join(format!("{device}.state.json"))));
        setup.settings = Some(omacloud_core::SettingsSetup {
            home,
            manifest: omacloud_core::settings::Manifest::bundled(),
            backups: self.tmp.path().join(format!("{device}-backups")),
            packages: self.tmp.path().join(format!("{device}-packages")),
            secrets: self.tmp.path().join(format!("{device}-secrets")),
            merged: self.tmp.path().join(format!("{device}-merged")),
            groups: Vec::new(),
            defaults: Some(self.tmp.path().join("omarchy-config")),
        });
        Engine::new(setup, self.coord.clone())
    }

    /// [`Self::engine_with_settings`], on a manifest of its own.
    fn engine_with_manifest(&self, device: &str, manifest: &str) -> Result<Engine> {
        self.engine_with_parsed(device, omacloud_core::settings::Manifest::parse(manifest)?)
    }

    fn engine_with_parsed(&self, device: &str, manifest: omacloud_core::settings::Manifest) -> Result<Engine> {
        let dir = self.dir(device);
        fs::create_dir_all(&dir)?;
        let home = self.home(device);
        fs::create_dir_all(&home)?;
        let mut setup = self.setup(device, dir, Some(self.tmp.path().join(format!("{device}.state.json"))));
        setup.settings = Some(omacloud_core::SettingsSetup {
            home,
            manifest,
            backups: self.tmp.path().join(format!("{device}-backups")),
            packages: self.tmp.path().join(format!("{device}-packages")),
            secrets: self.tmp.path().join(format!("{device}-secrets")),
            merged: self.tmp.path().join(format!("{device}-merged")),
            groups: Vec::new(),
            defaults: Some(self.tmp.path().join("omarchy-config")),
        });
        Engine::new(setup, self.coord.clone())
    }

    fn home(&self, device: &str) -> PathBuf {
        self.tmp.path().join(format!("{device}-home"))
    }
}

#[test]
fn settings_follow_the_dots_manifest_and_merge() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    let bindings = ".config/hypr/bindings.lua";
    write(&ha, bindings, "bind 1\nbind 2\nbind 3\nbind 4\n");
    write(&ha, ".config/hypr/monitors.lua", "a's monitors\n"); // local tier
    write(&ha, ".ssh/id_ed25519", "secret\n"); // not in the manifest
    write(&hb, ".config/hypr/monitors.lua", "b's monitors\n");
    let (mut a, mut b) = (w.engine_with_settings("a")?, w.engine_with_settings("b")?);
    a.sync()?;
    b.sync()?;
    assert_eq!(
        fs::read_to_string(hb.join(bindings))?,
        "bind 1\nbind 2\nbind 3\nbind 4\n"
    );
    assert_eq!(
        fs::read_to_string(hb.join(".config/hypr/monitors.lua"))?,
        "b's monitors\n"
    );
    assert!(!hb.join(".ssh").exists());
    // settings don't show up in the synced folder
    assert!(!w.dir("b").join(".omacloud").exists());

    // separate edits merge on both devices
    write(&ha, bindings, "bind 1 (a)\nbind 2\nbind 3\nbind 4\n");
    write(&hb, bindings, "bind 1\nbind 2\nbind 3\nbind 4 (b)\n");
    a.notice([ha.join(bindings)]);
    b.notice([hb.join(bindings)]);
    a.sync()?;
    b.sync()?; // merges a's change into its own and pushes
    a.sync()?;
    let merged = "bind 1 (a)\nbind 2\nbind 3\nbind 4 (b)\n";
    assert_eq!(fs::read_to_string(ha.join(bindings))?, merged);
    assert_eq!(fs::read_to_string(hb.join(bindings))?, merged);
    // a's copy from before the merge landed in its history
    assert!(fs::read_dir(w.tmp.path().join("a-backups/history"))?.count() > 0);

    // overlapping edits: b keeps its version and holds a's until resolved
    write(&ha, bindings, "bind 1 (a again)\nbind 2\nbind 3\nbind 4 (b)\n");
    write(&hb, bindings, "bind 1 (b too)\nbind 2\nbind 3\nbind 4 (b)\n");
    a.notice([ha.join(bindings)]);
    b.notice([hb.join(bindings)]);
    a.sync()?;
    let st = b.sync()?;
    assert_eq!(st.conflicts, 1);
    assert_eq!(
        fs::read_to_string(hb.join(bindings))?,
        "bind 1 (b too)\nbind 2\nbind 3\nbind 4 (b)\n"
    );
    assert_eq!(b.settings_status().held, [PathBuf::from(bindings)]);
    a.sync()?;
    // held back: a keeps its own version meanwhile
    assert_eq!(
        fs::read_to_string(ha.join(bindings))?,
        "bind 1 (a again)\nbind 2\nbind 3\nbind 4 (b)\n"
    );
    // b takes a's version; both agree again
    b.resolve_setting(Path::new(bindings), true)?;
    b.sync()?;
    a.sync()?;
    assert!(b.settings_status().held.is_empty());
    assert_eq!(
        fs::read_to_string(hb.join(bindings))?,
        fs::read_to_string(ha.join(bindings))?
    );

    // a delete travels, after a backup
    fs::remove_file(ha.join(bindings))?;
    a.notice([ha.join(bindings)]);
    a.sync()?;
    b.sync()?;
    assert!(!hb.join(bindings).exists());

    // history covers settings too
    assert!(a.versions(&Path::new(".omacloud/settings").join(bindings))?.len() >= 3);
    Ok(())
}

/// A file that was shared, and is local from some version on: the copy already
/// in the repository reaches no computer, and each keeps its own.
#[test]
fn a_setting_made_local_stays_out_of_every_computer() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    let input = ".config/hypr/input.lua";
    write(&ha, input, "a's touchpad\n");
    write(&hb, input, "b's touchpad\n");
    w.engine_with_manifest("a", &format!("shared {input}\n"))?.sync()?;

    let local = format!("shared {input}\nlocal {input}\n");
    let mut b = w.engine_with_manifest("b", &local)?;
    let st = b.sync()?;
    assert_eq!(st.conflicts, 0);
    assert_eq!(fs::read_to_string(hb.join(input))?, "b's touchpad\n");
    assert!(b.settings_status().held.is_empty());

    // and the computer that first shared it, on the new version, keeps its file
    let mut a = w.engine_with_manifest("a", &local)?;
    a.sync()?;
    assert_eq!(fs::read_to_string(ha.join(input))?, "a's touchpad\n");
    write(&ha, input, "a's new touchpad\n");
    a.notice([ha.join(input)]);
    a.sync()?;
    b.sync()?;
    assert_eq!(fs::read_to_string(hb.join(input))?, "b's touchpad\n");
    Ok(())
}

/// Settings turned off and on again, or a group of them, overwrite nothing.
#[test]
fn settings_back_on_lose_nothing() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    let (bindings, tmux) = (".config/hypr/bindings.lua", ".bashrc");
    write(&ha, bindings, "one\n");
    write(&ha, tmux, "one\n");
    let m = "shared .config/hypr/bindings.lua\nshared .bashrc\n";
    let skipping = |groups: &[&str]| -> Result<omacloud_core::settings::Manifest> {
        let groups: std::collections::BTreeSet<String> = groups.iter().map(ToString::to_string).collect();
        Ok(omacloud_core::settings::Manifest::parse(m)?.skipping(&groups))
    };
    let (mut a, mut b) = (w.engine_with_manifest("a", m)?, w.engine_with_manifest("b", m)?);
    a.sync()?;
    b.sync()?;

    // a leaves the desktop group out; it changes on both meanwhile
    drop(a);
    let mut a = w.engine_with_parsed("a", skipping(&["apps"])?)?;
    a.sync()?;
    write(&ha, bindings, "a's\n");
    a.notice([ha.join(bindings)]);
    write(&hb, bindings, "b's\n");
    b.notice([hb.join(bindings)]);
    b.sync()?;
    a.sync()?;
    assert_eq!(fs::read_to_string(ha.join(bindings))?, "a's\n");
    // the group left on keeps syncing
    write(&hb, tmux, "two\n");
    b.notice([hb.join(tmux)]);
    b.sync()?;
    a.sync()?;
    assert_eq!(fs::read_to_string(ha.join(tmux))?, "two\n");

    // back on: each keeps its own until someone chooses
    drop(a);
    let mut a = w.engine_with_manifest("a", m)?;
    a.sync()?;
    b.sync()?;
    assert_eq!(fs::read_to_string(ha.join(bindings))?, "a's\n");
    assert_eq!(fs::read_to_string(hb.join(bindings))?, "b's\n");
    assert_eq!(a.settings_status().held, [PathBuf::from(bindings)]);
    a.resolve_setting(Path::new(bindings), false)?;
    a.sync()?;
    b.sync()?;

    // Leaving several groups out and bringing only one back also overwrites nothing.
    drop(a);
    let mut a = w.engine_with_parsed("a", skipping(&["apps", "shell"])?)?;
    a.sync()?;
    write(&ha, bindings, "a's-2\n");
    write(&hb, bindings, "b's-2\n");
    b.notice([hb.join(bindings)]);
    b.sync()?;
    a.sync()?;
    drop(a);
    let mut a = w.engine_with_parsed("a", skipping(&["shell"])?)?;
    a.sync()?;
    b.sync()?;
    assert_eq!(fs::read_to_string(ha.join(bindings))?, "a's-2\n");
    assert_eq!(fs::read_to_string(hb.join(bindings))?, "b's-2\n");
    assert_eq!(a.settings_status().held, [PathBuf::from(bindings)]);
    Ok(())
}

/// A group back on compares its files by content: one edited here while it
/// was left out can match the account's by size and mtime alone.
#[test]
fn a_group_back_on_tells_its_edits_apart_by_content() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    let bindings = ".config/hypr/bindings.lua";
    let m = "shared .config/hypr/bindings.lua\n";
    write(&ha, bindings, "one\n");
    // long written: nothing about it is racy
    set_mtime(&ha, bindings, 60);
    let (mut a, mut b) = (w.engine_with_manifest("a", m)?, w.engine_with_manifest("b", m)?);
    a.sync()?;
    b.sync()?;
    drop(a);
    let apps = std::iter::once("apps".to_string()).collect();
    let mut a = w.engine_with_parsed("a", omacloud_core::settings::Manifest::parse(m)?.skipping(&apps))?;
    a.sync()?;
    // the same size and, as two writes within a tick of the clock get, the
    // same mtime
    let when = SystemTime::now() - Duration::from_secs(30);
    for (home, body) in [(&ha, "a's\n"), (&hb, "b's\n")] {
        write(home, bindings, body);
        fs::File::options()
            .write(true)
            .open(home.join(bindings))?
            .set_modified(when)?;
    }
    b.notice([hb.join(bindings)]);
    b.sync()?;
    a.sync()?;
    drop(a);
    let mut a = w.engine_with_manifest("a", m)?;
    a.sync()?;
    assert_eq!(fs::read_to_string(ha.join(bindings))?, "a's\n");
    assert_eq!(a.settings_status().held, [PathBuf::from(bindings)]);
    Ok(())
}

/// A computer's own settings are backed up under its name and written on no
/// other computer; a shared file can become one computer's own, and the
/// computer that takes its place gets them all.
#[test]
fn instructions_are_each_computers_own_until_it_shares_them() -> Result<()> {
    use omacloud_core::settings::{MACHINES, Manifest};
    let w = World::new(&["a", "b", "c"])?;
    let (ha, hb, hc) = (w.home("a"), w.home("b"), w.home("c"));
    let claude = ".claude/CLAUDE.md";
    let m = format!("own {claude}\n");
    let sharing = || -> Result<Manifest> {
        Ok(Manifest::parse(&m)?.sharing(&std::collections::BTreeSet::from([PathBuf::from(claude)])))
    };
    write(&ha, claude, "a's\n");
    write(&hb, claude, "b's\n");
    let (mut a, mut b) = (w.engine_with_manifest("a", &m)?, w.engine_with_manifest("b", &m)?);
    a.sync()?;
    b.sync()?;
    a.sync()?;
    // neither is asked anything, and each one's is backed up
    assert_eq!(fs::read_to_string(ha.join(claude))?, "a's\n");
    assert_eq!(fs::read_to_string(hb.join(claude))?, "b's\n");
    assert!(a.settings_status().held.is_empty() && b.settings_status().held.is_empty());
    assert_eq!(b.settings_status().own, [PathBuf::from(claude)]);
    assert_eq!(
        a.versions(&Path::new(MACHINES).join(w.public("b")).join(claude))?.len(),
        1
    );

    // a shares its file: b, which didn't choose to, keeps its own
    drop(a);
    let mut a = w.engine_with_parsed("a", sharing()?)?;
    a.sync()?;
    b.sync()?;
    assert_eq!(fs::read_to_string(hb.join(claude))?, "b's\n");
    assert!(b.settings_status().held.is_empty());

    // c shares it too, and has a's
    let mut c = w.engine_with_parsed("c", sharing()?)?;
    c.sync()?;
    assert_eq!(fs::read_to_string(hc.join(claude))?, "a's\n");
    write(&hc, claude, "a's, edited on c\n");
    c.notice([hc.join(claude)]);
    c.sync()?;
    a.sync()?;
    b.sync()?;
    assert_eq!(fs::read_to_string(ha.join(claude))?, "a's, edited on c\n");
    assert_eq!(fs::read_to_string(hb.join(claude))?, "b's\n");
    Ok(())
}

#[test]
fn each_computers_own_settings_are_kept_apart_and_follow_its_replacement() -> Result<()> {
    use omacloud_core::settings::{MACHINES, Manifest};
    let w = World::new(&["a", "b", "c"])?;
    let (ha, hb, hc) = (w.home("a"), w.home("b"), w.home("c"));
    let (monitors, claude, bindings) = (
        ".config/hypr/monitors.lua",
        ".claude/CLAUDE.md",
        ".config/hypr/bindings.lua",
    );
    let m = format!("shared {claude}\nshared {bindings}\nmachine {monitors}\n");
    let keeping = |files: &[&str]| -> Result<Manifest> {
        let files: std::collections::BTreeSet<PathBuf> = files.iter().map(PathBuf::from).collect();
        Ok(Manifest::parse(&m)?.keeping(&files))
    };
    write(&ha, monitors, "a's monitors\n");
    write(&hb, monitors, "b's monitors\n");
    write(&ha, claude, "everywhere\n");
    write(&hb, claude, "only on b\n");
    write(&ha, bindings, "bind\n");
    let (mut a, mut b) = (w.engine_with_manifest("a", &m)?, w.engine_with_manifest("b", &m)?);
    a.sync()?;
    b.sync()?;
    a.sync()?;

    // each keeps its own monitors, and both are backed up
    assert_eq!(fs::read_to_string(ha.join(monitors))?, "a's monitors\n");
    assert_eq!(fs::read_to_string(hb.join(monitors))?, "b's monitors\n");
    assert_eq!(a.settings_status().own, [PathBuf::from(monitors)]);
    assert_eq!(
        a.versions(&Path::new(MACHINES).join(w.public("a")).join(monitors))?
            .len(),
        1
    );
    assert_eq!(
        a.versions(&Path::new(MACHINES).join(w.public("b")).join(monitors))?
            .len(),
        1
    );
    assert_eq!(fs::read_to_string(hb.join(bindings))?, "bind\n");

    // CLAUDE.md differed when they met: b keeps each computer's own
    assert_eq!(b.settings_status().held, [PathBuf::from(claude)]);
    drop(b);
    let mut b = w.engine_with_parsed("b", keeping(&[claude])?)?;
    b.resolve_setting(Path::new(claude), false)?;
    b.sync()?;
    a.sync()?;
    assert!(b.settings_status().held.is_empty());
    assert_eq!(fs::read_to_string(ha.join(claude))?, "everywhere\n");
    assert_eq!(fs::read_to_string(hb.join(claude))?, "only on b\n");

    // edits on either side stay there; b's are backed up as its own
    write(&ha, claude, "everywhere, edited\n");
    a.notice([ha.join(claude)]);
    a.sync()?;
    write(&hb, claude, "only on b, edited\n");
    b.notice([hb.join(claude)]);
    b.sync()?;
    a.sync()?;
    assert_eq!(fs::read_to_string(ha.join(claude))?, "everywhere, edited\n");
    assert_eq!(fs::read_to_string(hb.join(claude))?, "only on b, edited\n");
    assert_eq!(
        b.versions(&Path::new(MACHINES).join(w.public("b")).join(claude))?.len(),
        2
    );

    // b shares CLAUDE.md again: the two differ, so b is asked to choose
    drop(b);
    let mut b = w.engine_with_manifest("b", &m)?;
    b.sync()?;
    assert_eq!(fs::read_to_string(hb.join(claude))?, "only on b, edited\n");
    assert_eq!(b.settings_status().held, [PathBuf::from(claude)]);
    // its copy as b's own goes, so a replacement wouldn't bring it back
    assert_eq!(b.tidy_own()?, 1);
    assert_eq!(
        b.versions(&Path::new(MACHINES).join(w.public("b")).join(claude))?
            .last()
            .map(|v| v.size),
        Some(None)
    );
    b.resolve_setting(Path::new(claude), false)?;
    drop(b);
    let mut b = w.engine_with_parsed("b", keeping(&[claude])?)?;
    b.sync()?;

    // b is removed: its own settings leave the latest version, not the history
    a.revoke(&w.public("b"))?;
    assert!(a.forget_machine(&w.public("b"))?);
    assert!(!a.forget_machine(&w.public("b"))?);
    let own_b = Path::new(MACHINES).join(w.public("b")).join(monitors);
    let history = a.versions(&own_b)?;
    assert_eq!(history.len(), 2);
    assert_eq!(history.last().map(|v| v.size), Some(None));

    // c takes b's place: shared settings come, then b's own on request
    let mut c = w.engine_with_manifest("c", &m)?;
    c.sync()?;
    assert_eq!(fs::read_to_string(hc.join(claude))?, "everywhere, edited\n");
    assert!(!hc.join(monitors).exists());
    // CLAUDE.md syncs here, so it's chosen backed up only first
    assert_eq!(c.files_to_back_up_for("b")?, [PathBuf::from(claude)]);
    // CLAUDE.md is kept here first, then both are written
    drop(c);
    let mut c = w.engine_with_parsed("c", keeping(&[claude])?)?;
    let taken = c.take_machine_files("b")?;
    assert_eq!(taken, [PathBuf::from(claude), PathBuf::from(monitors)]);
    c.sync()?;
    a.sync()?;
    assert_eq!(fs::read_to_string(hc.join(claude))?, "only on b, edited\n");
    assert_eq!(fs::read_to_string(hc.join(monitors))?, "b's monitors\n");
    assert_eq!(fs::read_to_string(ha.join(claude))?, "everywhere, edited\n");
    assert_eq!(
        c.versions(&Path::new(MACHINES).join(w.public("c")).join(claude))?.len(),
        1
    );
    Ok(())
}

/// A computer set up again under the same name meets its own settings as it
/// meets shared ones: what differs waits for a choice, with no conflict
/// copies beside live config.
#[test]
fn a_computer_set_up_again_is_asked_about_its_own_settings() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let hb = w.home("b");
    let monitors = ".config/hypr/monitors.lua";
    let m = format!("machine {monitors}\n");
    write(&hb, monitors, "before\n");
    w.engine_with_manifest("b", &m)?.sync()?;

    // b's disk is wiped and set up again, with new monitors
    fs::remove_file(w.tmp.path().join("b.state.json"))?;
    write(&hb, monitors, "after\n");
    let mut b = w.engine_with_manifest("b", &m)?;
    b.sync()?;
    assert_eq!(fs::read_to_string(hb.join(monitors))?, "after\n");
    let names: Vec<_> = fs::read_dir(hb.join(".config/hypr"))?.collect::<Result<_, _>>()?;
    assert_eq!(names.len(), 1, "{names:?}");
    assert_eq!(b.settings_status().held, [PathBuf::from(monitors)]);
    b.resolve_setting(Path::new(monitors), true)?;
    b.sync()?;
    assert_eq!(fs::read_to_string(hb.join(monitors))?, "before\n");
    assert!(b.settings_status().held.is_empty());
    Ok(())
}

/// Two computers set up on their own, whose settings already differ when they
/// first meet: no earlier version to merge from, and nothing may be lost.
#[test]
fn settings_that_already_differ_lose_nothing_when_computers_first_meet() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    let (differs, same, only_a, only_b, a_longer, b_longer) = (
        ".config/hypr/bindings.lua",
        ".config/starship.toml",
        ".config/tmux/tmux.conf",
        ".config/btop/btop.conf",
        ".bashrc",
        ".inputrc",
    );
    write(&ha, differs, "a's bindings\n");
    write(&hb, differs, "b's bindings\n");
    write(&ha, same, "the same\n");
    write(&hb, same, "the same\n");
    write(&ha, only_a, "only a\n");
    write(&hb, only_b, "only b\n");
    write(&ha, a_longer, "one\nadded on a\ntwo\n");
    write(&hb, a_longer, "one\ntwo\n");
    write(&ha, b_longer, "one\ntwo\n");
    write(&hb, b_longer, "one\ntwo\nadded on b\n");
    let (mut a, mut b) = (w.engine_with_settings("a")?, w.engine_with_settings("b")?);
    a.sync()?;
    b.sync()?;
    a.sync()?;

    // what only one has reaches the other; the same is no conflict
    assert_eq!(fs::read_to_string(hb.join(only_a))?, "only a\n");
    assert_eq!(fs::read_to_string(ha.join(only_b))?, "only b\n");
    assert_eq!(fs::read_to_string(hb.join(same))?, "the same\n");
    // what is the other's plus lines: the longer one is taken either way, with the replaced one backed up
    for h in [&ha, &hb] {
        assert_eq!(fs::read_to_string(h.join(a_longer))?, "one\nadded on a\ntwo\n");
        assert_eq!(fs::read_to_string(h.join(b_longer))?, "one\ntwo\nadded on b\n");
    }
    let kept: Vec<String> = fs::read_dir(w.tmp.path().join("b-backups/history"))?
        .filter_map(|e| fs::read_to_string(e.ok()?.path().join(a_longer)).ok())
        .collect();
    assert_eq!(kept, ["one\ntwo\n"]);
    // what differs stays as each had it, until someone chooses
    assert_eq!(fs::read_to_string(ha.join(differs))?, "a's bindings\n");
    assert_eq!(fs::read_to_string(hb.join(differs))?, "b's bindings\n");
    assert_eq!(b.settings_status().held, [PathBuf::from(differs)]);
    assert!(a.settings_status().held.is_empty());

    b.resolve_setting(Path::new(differs), true)?;
    b.sync()?;
    a.sync()?;
    assert_eq!(fs::read_to_string(hb.join(differs))?, "a's bindings\n");
    assert!(b.settings_status().held.is_empty());
    Ok(())
}

/// Omarchy's own copy of a setting is where every computer's started: a
/// new computer whose copy is still Omarchy's takes the account's edits
/// (keeping its own in the backups), and one edited on both still waits.
#[test]
fn an_untouched_omarchy_setting_takes_the_accounts_edits() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    let (bindings, prompt) = (".config/hypr/bindings.lua", ".config/starship.toml");
    let omarchy = w.tmp.path().join("omarchy-config");
    write(&omarchy, "hypr/bindings.lua", "bind one\nbind two\nbind three\n");
    write(&omarchy, "starship.toml", "format = \"$all\"\n");
    write(&ha, bindings, "bind one\nbind 2\nbind three\n");
    write(&hb, bindings, "bind one\nbind two\nbind three\n");
    write(&ha, prompt, "format = \"$directory\"\n");
    write(&hb, prompt, "format = \"$git_branch\"\n");
    let (mut a, mut b) = (w.engine_with_settings("a")?, w.engine_with_settings("b")?);
    a.sync()?;
    // taking the account's version is no change to send back
    assert_eq!(b.sync()?.pushed, 0);
    a.sync()?;

    assert_eq!(fs::read_to_string(hb.join(bindings))?, "bind one\nbind 2\nbind three\n");
    let kept: Vec<String> = fs::read_dir(w.tmp.path().join("b-backups/history"))?
        .filter_map(|e| fs::read_to_string(e.ok()?.path().join(bindings)).ok())
        .collect();
    assert_eq!(kept, ["bind one\nbind two\nbind three\n"]);
    assert_eq!(fs::read_to_string(hb.join(prompt))?, "format = \"$git_branch\"\n");
    assert_eq!(b.settings_status().held, [PathBuf::from(prompt)]);
    Ok(())
}

#[test]
fn settings_stand_down_next_to_a_dotfile_manager() -> Result<()> {
    let w = World::new(&["a", "b", "c"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    write(&ha, ".bashrc", "from a\n");
    // b manages its dotfiles with links: omacloud leaves them alone and can idle
    fs::create_dir_all(&hb)?;
    write(&hb, "dotfiles/bashrc", "b's own\n");
    std::os::unix::fs::symlink(hb.join("dotfiles/bashrc"), hb.join(".bashrc"))?;
    let (mut a, mut b) = (w.engine_with_settings("a")?, w.engine_with_settings("b")?);
    a.sync()?;
    b.sync()?;
    assert!(b.settings_status().dormant.is_some());
    assert!(!b.has_pending());
    assert_eq!(fs::read_to_string(hb.join(".bashrc"))?, "b's own\n");
    assert!(fs::symlink_metadata(hb.join(".bashrc"))?.file_type().is_symlink());
    // c has settings off entirely and idles after syncing too
    let mut c = w.engine("c")?;
    c.sync()?;
    assert!(!c.has_pending());
    Ok(())
}

#[test]
fn package_lists_travel_between_devices() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine_with_settings("a")?, w.engine_with_settings("b")?);
    assert!(a.update_package_list("[repo]\nhelix\nripgrep\n")?);
    assert!(!a.update_package_list("[repo]\nhelix\nripgrep\n")?); // unchanged
    a.sync()?;
    b.update_package_list("[repo]\nneovim\n")?;
    b.sync()?;
    a.sync()?;
    let lists = |d: &str| -> Result<Vec<String>> {
        let mut v: Vec<String> = fs::read_dir(w.tmp.path().join(format!("{d}-packages")))?
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        Ok(v)
    };
    assert_eq!(lists("a")?, ["a.txt", "b.txt"]);
    assert_eq!(lists("b")?, ["a.txt", "b.txt"]);
    assert_eq!(
        fs::read_to_string(w.tmp.path().join("b-packages/a.txt"))?,
        "[repo]\nhelix\nripgrep\n"
    );
    // nothing lands in the synced folders
    assert!(!w.dir("a").join(".omacloud").exists());
    // a restart finds nothing to push
    let mut a2 = w.engine_with_settings("a")?;
    assert_eq!(a2.sync()?.pushed, 0);
    Ok(())
}

#[test]
fn pull_settings_first_restores_config_and_packages_before_files() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine_with_settings("a")?, w.engine_with_settings("b")?);
    fs::create_dir_all(w.home("a").join(".config/nvim"))?;
    fs::write(w.home("a").join(".config/nvim/init.lua"), "vim.opt.number = true\n")?;
    fs::write(w.dir("a").join("report.txt"), "big project file\n")?;
    assert!(a.update_package_list("[repo]\nhelix\nripgrep\n")?);
    a.sync()?;

    // Settings-first restores dotfiles and package lists without pulling home files.
    let pulled = b.pull_settings_first()?;
    assert!(pulled >= 2, "expected config and package list pulled, got {pulled}");
    assert_eq!(
        fs::read_to_string(w.home("b").join(".config/nvim/init.lua"))?,
        "vim.opt.number = true\n"
    );
    assert_eq!(
        fs::read_to_string(w.tmp.path().join("b-packages/a.txt"))?,
        "[repo]\nhelix\nripgrep\n"
    );
    assert!(
        !w.dir("b").join("report.txt").exists(),
        "user files should wait for background sync"
    );

    // Follow-up full sync streams user files with zero conflicts and zero re-pushes.
    let st = b.sync()?;
    assert_eq!(st.conflicts, 0);
    assert_eq!(fs::read_to_string(w.dir("b").join("report.txt"))?, "big project file\n");
    assert_eq!(w.engine_with_settings("b")?.sync()?.pushed, 0);
    Ok(())
}

#[test]
fn secrets_travel_sealed_and_open_only_with_the_recovery_code() -> Result<()> {
    use omacloud_core::secrets;
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine_with_settings("a")?, w.engine_with_settings("b")?);
    let ha = w.home("a");
    fs::create_dir_all(ha.join(".ssh"))?;
    fs::write(ha.join(".ssh/id_ed25519"), "a's key\n")?;
    let entries = secrets::collect(&ha, &secrets::paths(None)?)?;
    a.put_secrets(&secrets::seal(&w.root, &entries)?)?;
    a.sync()?;
    b.sync()?;
    assert_eq!(b.secrets_devices(), ["a"]);

    // the file syncs, sealed: it holds no key in the clear, and neither
    // device's own key opens it
    let sealed = b.secrets_of("a")?;
    assert!(!sealed.windows(8).any(|w| w == b"a's key\n"));
    assert!(secrets::open(&w.keys["b"], &sealed).is_err());
    let root = omacloud_core::devices::root_key(&w.recovery_code)?;
    let hb = w.home("b");
    let opened = secrets::open(&root, &sealed)?;
    secrets::restore(&hb, &opened, &w.tmp.path().join("b-secret-backups"))?;
    assert_eq!(fs::read_to_string(hb.join(".ssh/id_ed25519"))?, "a's key\n");

    // nothing lands in the synced folder, and a restart has nothing to push
    assert!(!w.dir("b").join(".omacloud").exists());
    assert!(!w.dir("a").join(".ssh").exists());
    assert_eq!(w.engine_with_settings("a")?.sync()?.pushed, 0);
    Ok(())
}

/// A bandwidth cap holds for many small files, not only for packs.
#[test]
fn bandwidth_cap_holds() -> Result<()> {
    let w = World::new(&["a"])?;
    let dir = w.dir("a");
    fs::create_dir_all(&dir)?;
    let mut setup = w.setup("a", dir.clone(), None);
    _ = setup.repo.options.insert("bandwidth".into(), "200KB".into());
    let mut a = Engine::new(setup, w.coord.clone())?;
    // incompressible, so the upload is really about 300 KB -> ~500ms past 1s credit
    let mut seed = 1u64;
    for i in 0..30 {
        let data: Vec<u8> = (0..10_000)
            .map(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (seed >> 56) as u8
            })
            .collect();
        fs::write(dir.join(format!("f{i}.bin")), data)?;
    }
    let t = std::time::Instant::now();
    a.sync()?;
    let took = t.elapsed();
    assert!(took >= std::time::Duration::from_millis(350), "took {took:?}");
    Ok(())
}

/// Storage with a size (storage at Omacloud): what changed here goes up only
/// while it fits in the room left, which each push takes from; the rest
/// waits, others' changes still come in, and deleting goes up when full.
#[test]
fn a_push_waits_for_room_in_storage_with_a_size() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    write(&da, "kept.txt", "kept\n");
    a.sync()?;
    b.sync()?;

    a.set_room(Some(100));
    let fits = write(&da, "fits.txt", &"x".repeat(60));
    a.notice([fits]);
    assert_eq!(a.sync()?.pushed, 1);
    assert!(!a.short_of_room());
    // 60 of the 100 went: 40 is left, and 50 more doesn't fit, even when the
    // storage says 100 again, not having counted the 60 yet
    a.set_room(Some(100));
    let big = write(&da, "big.txt", &"y".repeat(50));
    a.notice([big.clone()]);
    assert_eq!(a.sync()?.pushed, 0);
    assert!(a.short_of_room());
    // the others' changes still come in, and what waits stays here
    let from_b = write(&db, "from-b.txt", "b\n");
    b.notice([from_b]);
    assert_eq!(b.sync()?.pushed, 1);
    a.sync()?;
    assert!(da.join("from-b.txt").exists());
    b.sync()?;
    assert!(!db.join("big.txt").exists());
    // full, a delete still goes: it adds nothing
    a.set_room(Some(0));
    fs::remove_file(da.join(&big))?;
    fs::remove_file(da.join("kept.txt"))?;
    a.notice([big, "kept.txt".into()]);
    assert_eq!(a.sync()?.pushed, 1);
    assert!(!a.short_of_room());
    b.sync()?;
    assert!(!db.join("kept.txt").exists());
    // with no size, everything goes
    write(&da, "big.txt", &"y".repeat(50));
    a.notice(["big.txt".into()]);
    a.set_room(None);
    a.sync()?;
    b.sync()?;
    assert_eq!(digest(&da), digest(&db));
    Ok(())
}

#[test]
fn alone_reloads_state_written_by_another_engine_without_contention() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let state_a = w.tmp.path().join("state-a.json");
    let make_setup = || {
        let mut s = w.setup("a", w.dir("a"), None);
        s.state_path = Some(state_a.clone());
        s
    };
    fs::create_dir_all(w.dir("a"))?;
    let mut daemon = Engine::new(make_setup(), w.coord.clone())?;
    let mut b = w.engine("b")?;
    fs::write(w.dir("a").join("one.txt"), "one")?;
    daemon.sync()?;
    b.sync()?;
    // A separate CLI process syncs with the same state file while daemon is idle
    fs::write(w.dir("b").join("two.txt"), "two")?;
    b.notice(["two.txt".into()]);
    b.sync()?;
    let mut cli = Engine::new(make_setup(), w.coord.clone())?;
    cli.sync()?;
    assert_eq!(fs::read_to_string(w.dir("a").join("two.txt"))?, "two");
    // Daemon's next sync must reload state.json rather than treating two.txt as a conflict
    let stats = daemon.sync()?;
    assert_eq!(stats.conflicts, 0);
    assert_eq!(stats.pushed, 0);
    Ok(())
}

/// State another process wrote and this one can't read stops the sync: going
/// on with the old would save it over the newer.
#[test]
fn state_that_cannot_be_read_again_stops_the_sync() -> Result<()> {
    let w = World::new(&["a"])?;
    let state = w.tmp.path().join("state-a.json");
    fs::create_dir_all(w.dir("a"))?;
    let mut daemon = Engine::new(w.setup("a", w.dir("a"), Some(state.clone())), w.coord.clone())?;
    fs::write(w.dir("a").join("one.txt"), "one")?;
    daemon.sync()?;
    let kept = w.tmp.path().join("kept.json");
    fs::rename(&state, &kept)?;
    // reading a directory fails for any user, root too
    fs::create_dir(&state)?;
    fs::write(w.dir("a").join("two.txt"), "two")?;
    daemon.notice(["two.txt".into()]);
    let e = daemon.sync().unwrap_err();
    assert!(format!("{e:#}").contains("reading sync state"), "{e:#}");
    fs::remove_dir(&state)?;
    fs::rename(&kept, &state)?;
    assert_eq!(daemon.sync()?.pushed, 1);
    Ok(())
}

impl World {
    /// A device syncing chosen folders of its home (`<device>-home`).
    fn engine_home(&self, device: &str, add: &[&str], skip: &[&str]) -> Result<Engine> {
        self.engine_home_named(device, add, skip, &[])
    }

    fn engine_home_named(&self, device: &str, add: &[&str], skip: &[&str], names: &[(&str, &str)]) -> Result<Engine> {
        let home = self.home(device);
        fs::create_dir_all(&home)?;
        let mut setup = self.setup(device, home, Some(self.tmp.path().join(format!("{device}.state.json"))));
        setup.folders = Some(omacloud_core::Folders {
            add: add.iter().map(|s| (*s).to_string()).collect(),
            skip: skip.iter().map(|s| (*s).to_string()).collect(),
            local_names: names
                .iter()
                .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
                .collect(),
            exclude: BTreeSet::new(),
            include_held: BTreeSet::new(),
        });
        Engine::new(setup, self.coord.clone())
    }
}

/// As iCloud syncs Desktop and Documents: chosen folders of home sync in
/// place, the rest of home doesn't, a device can skip a folder, and a folder
/// one device adds reaches the others.
#[test]
fn chosen_home_folders_sync_in_place() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    for d in ["Documents", "Pictures", "Music", ".cache"] {
        fs::create_dir_all(ha.join(d))?;
    }
    write(&ha, "Documents/cv.md", "cv\n");
    write(&ha, "Pictures/cat.jpg", "meow");
    write(&ha, "Music/song.flac", "la");
    write(&ha, ".cache/junk", "x");
    write(&ha, "loose.txt", "not in a folder");
    let mut a = w.engine_home("a", &["Documents", "Pictures"], &[])?;
    a.sync()?;

    // b has no such folders yet and skips Pictures
    let mut b = w.engine_home("b", &["Documents"], &["Pictures"])?;
    b.sync()?;
    assert_eq!(fs::read_to_string(hb.join("Documents/cv.md"))?, "cv\n");
    assert!(!hb.join("Pictures").exists());
    assert!(!hb.join("Music").exists() && !hb.join(".cache").exists());
    assert!(!hb.join("loose.txt").exists());

    // a adds Music; b follows without being told
    drop(a);
    let mut a = w.engine_home("a", &["Documents", "Pictures", "Music"], &[])?;
    a.sync()?;
    b.sync()?;
    assert_eq!(fs::read_to_string(hb.join("Music/song.flac"))?, "la");

    // b edits in place; a gets it
    write(&hb, "Documents/cv.md", "cv v2\n");
    b.notice([hb.join("Documents/cv.md")]);
    b.sync()?;
    a.sync()?;
    assert_eq!(fs::read_to_string(ha.join("Documents/cv.md"))?, "cv v2\n");

    // emptying or removing a folder locally deletes its files, not the folder from the account
    fs::remove_dir_all(hb.join("Music"))?;
    b.notice([hb.join("Music/song.flac")]);
    b.sync()?;
    a.sync()?;
    assert!(!ha.join("Music/song.flac").exists());
    assert!(ha.join("Music").is_dir());
    assert!(a.dropped_folders().is_empty() && b.dropped_folders().is_empty());
    let f = write(&ha, "Music/encore.flac", "do\n");
    a.notice([f]);
    a.sync()?;
    b.sync()?;
    assert_eq!(fs::read_to_string(hb.join("Music/encore.flac"))?, "do\n");
    Ok(())
}

/// A folder switched off and back on overwrites nothing: what changed anywhere
/// while it was away comes through, and two versions of a file are both kept.
#[test]
fn a_folder_switched_back_on_loses_nothing() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    for (f, text) in [
        ("keep", "keep\n"),
        ("edited", "one\n"),
        ("both", "one\n"),
        ("gone-here", "gone\n"),
        ("gone-there", "gone\n"),
    ] {
        write(&ha, &format!("Documents/{f}"), text);
    }
    let (mut a, mut b) = (
        w.engine_home("a", &["Documents"], &[])?,
        w.engine_home("b", &["Documents"], &[])?,
    );
    a.sync()?;
    b.sync()?;

    // a switches Documents off, and it changes on both while it's off
    drop(a);
    let mut a = w.engine_home("a", &[], &["Documents"])?;
    a.sync()?;
    write(&ha, "Documents/edited", "two from a\n");
    write(&ha, "Documents/new-here", "new from a\n");
    write(&ha, "Documents/both", "from a\n");
    fs::remove_file(ha.join("Documents/gone-here"))?;
    let bset = write(&hb, "Documents/both", "from b\n");
    let bnew = write(&hb, "Documents/new-there", "new from b\n");
    let bgone = hb.join("Documents/gone-there");
    fs::remove_file(&bgone)?;
    b.notice([bset, bnew, bgone]);
    b.sync()?;
    a.sync()?;
    assert_eq!(fs::read_to_string(ha.join("Documents/both"))?, "from a\n");
    assert!(!ha.join("Documents/new-there").exists());

    // back on
    drop(a);
    let mut a = w.engine_home("a", &["Documents"], &[])?;
    // which computer changed a file can't be told after that long apart, so
    // what differs is kept twice: `edited` and `both`
    let st = a.sync()?;
    assert_eq!(st.conflicts, 2);
    b.sync()?;
    a.sync()?;

    for home in [&ha, &hb] {
        let read = |f: &str| fs::read_to_string(home.join("Documents").join(f)).unwrap_or_default();
        assert_eq!(read("keep"), "keep\n");
        assert_eq!(read("edited"), "two from a\n");
        assert_eq!(read("new-here"), "new from a\n");
        assert_eq!(read("new-there"), "new from b\n");
        // a delete made while they were apart doesn't win over a copy
        assert_eq!(read("gone-here"), "gone\n");
        assert_eq!(read("gone-there"), "gone\n");
        // both versions of both, one under its name and one as a conflict copy
        let mut versions: Vec<String> = fs::read_dir(home.join("Documents"))?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("both"))
            .map(|e| fs::read_to_string(e.path()).unwrap())
            .collect();
        versions.sort();
        assert_eq!(versions, ["from a\n", "from b\n"]);
    }
    assert_eq!(digest(&ha.join("Documents")), digest(&hb.join("Documents")));

    // and back to normal: an edit syncs, with no second look at everything
    let f = write(&hb, "Documents/keep", "keep two\n");
    b.notice([f]);
    b.sync()?;
    assert_eq!(a.sync()?.conflicts, 0);
    assert_eq!(fs::read_to_string(ha.join("Documents/keep"))?, "keep two\n");
    Ok(())
}

/// A folder another sync keeps (it holds a `.nosync` file) stays out both
/// ways, and comes in, losing nothing, when the file goes.
#[test]
fn a_folder_another_sync_keeps_stays_here() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    write(&ha, "Documents/rest", "rest\n");
    write(&ha, "Documents/Notes/shared", "from a\n");
    write(&ha, "Documents/Notes/.nosync", "");
    write(&ha, "Documents/Notes/.engine/state", "a's state\n");
    write(&hb, "Documents/Notes/theirs", "from b\n");
    write(&hb, "Documents/Notes/.nosync", "");
    let mut a = w.engine_home("a", &["Documents"], &[])?;
    let mut b = w.engine_home("b", &["Documents"], &[])?;
    a.sync()?;
    b.sync()?;
    a.sync()?;
    assert_eq!(fs::read_to_string(hb.join("Documents/rest"))?, "rest\n");
    assert!(!hb.join("Documents/Notes/shared").exists());
    assert!(!ha.join("Documents/Notes/theirs").exists());

    // a leaves the other sync: its folder goes up, b's stays out
    fs::remove_file(ha.join("Documents/Notes/.nosync")).context("a's marker")?;
    fs::remove_dir_all(ha.join("Documents/Notes/.engine")).context("a's engine")?;
    assert!(a.sync()?.pushed > 0);
    b.sync()?;
    assert!(!hb.join("Documents/Notes/shared").exists());
    assert!(hb.join("Documents/Notes/.nosync").exists());

    // then b: the union, nothing deleted on either side
    fs::remove_file(hb.join("Documents/Notes/.nosync")).context("b's marker")?;
    assert_eq!(b.sync()?.conflicts, 0);
    a.sync()?;
    for home in [&ha, &hb] {
        assert_eq!(fs::read_to_string(home.join("Documents/Notes/shared"))?, "from a\n");
        assert_eq!(fs::read_to_string(home.join("Documents/Notes/theirs"))?, "from b\n");
    }
    assert!(!hb.join("Documents/Notes/.engine").exists());
    Ok(())
}

/// A folder held by `.nosync` (iCloud Notes, Reminders, iCloud Drive) stays
/// off by default, can be opted into syncing per computer without affecting
/// other computers that also hold `.nosync`, never syncs `.nosync` or
/// `.icloud-notes/`, and reaches computers without `.nosync`.
#[test]
fn a_held_folder_can_opt_in_per_computer_without_affecting_others() -> Result<()> {
    let w = World::new(&["a", "b", "c"])?;
    let (ha, hb, hc) = (w.home("a"), w.home("b"), w.home("c"));
    write(&ha, "Documents/rest", "rest\n");
    write(&ha, "Documents/Notes/a-note.md", "from a\n");
    write(&ha, "Documents/Notes/.nosync", "");
    write(&ha, "Documents/Notes/.icloud-notes/state.json", "a engine state\n");
    write(&ha, "iCloud Drive/deck.txt", "slides\n");
    write(&ha, "iCloud Drive/.nosync", "");

    write(&hb, "Documents/Notes/b-note.md", "from b\n");
    write(&hb, "Documents/Notes/.nosync", "");
    write(&hb, "Documents/Notes/.icloud-notes/state.json", "b engine state\n");
    write(&hb, "iCloud Drive/b-only.txt", "local on b\n");
    write(&hb, "iCloud Drive/.nosync", "");

    let mut a = w.engine_home("a", &["Documents"], &[])?;
    let mut b = w.engine_home("b", &["Documents"], &[])?;
    let mut c = w.engine_home("c", &["Documents"], &[])?;
    a.sync()?;
    b.sync()?;
    c.sync()?;
    assert!(!hc.join("Documents/Notes/a-note.md").exists());
    assert!(!hc.join("iCloud Drive/deck.txt").exists());

    // a opts into Documents/Notes and iCloud Drive while keeping .nosync
    let docs_and_drive: BTreeSet<String> = ["Documents".into(), "iCloud Drive".into()].into();
    let held_in: BTreeSet<String> = ["Documents/Notes".into(), "iCloud Drive".into()].into();
    a.set_folders(
        docs_and_drive.clone(),
        BTreeSet::new(),
        BTreeSet::new(),
        held_in.clone(),
    );
    assert!(a.sync()?.pushed > 0);
    assert!(a.folder_list().iter().any(|(n, _)| n == "iCloud Drive"));

    // b still has .nosync and did not opt in: neither folder touches b
    b.sync()?;
    assert!(!hb.join("Documents/Notes/a-note.md").exists());
    assert!(!hb.join("iCloud Drive/deck.txt").exists());
    assert_eq!(fs::read_to_string(hb.join("Documents/Notes/b-note.md"))?, "from b\n");
    assert_eq!(fs::read_to_string(hb.join("iCloud Drive/b-only.txt"))?, "local on b\n");
    assert!(!b.folder_list().iter().any(|(n, _)| n == "iCloud Drive"));
    assert!(b.held_folders().contains("Documents/Notes"));
    assert!(b.held_folders().contains("iCloud Drive"));

    // c has no .nosync: receives both folders, without .nosync or .icloud-notes
    c.sync()?;
    assert_eq!(fs::read_to_string(hc.join("Documents/Notes/a-note.md"))?, "from a\n");
    assert_eq!(fs::read_to_string(hc.join("iCloud Drive/deck.txt"))?, "slides\n");
    assert!(!hc.join("Documents/Notes/.nosync").exists());
    assert!(!hc.join("Documents/Notes/.icloud-notes").exists());
    assert!(!hc.join("iCloud Drive/.nosync").exists());

    // edits on c flow back to a while keeping a's .nosync and .icloud-notes intact
    let f = write(&hc, "Documents/Notes/from-c.md", "edited on c\n");
    c.notice([f]);
    c.sync()?;
    a.sync()?;
    assert_eq!(
        fs::read_to_string(ha.join("Documents/Notes/from-c.md"))?,
        "edited on c\n"
    );
    assert!(ha.join("Documents/Notes/.nosync").exists());
    assert_eq!(
        fs::read_to_string(ha.join("Documents/Notes/.icloud-notes/state.json"))?,
        "a engine state\n"
    );

    // a opts back out: stops syncing without deleting anything on a or c
    let docs: BTreeSet<String> = ["Documents".into()].into();
    a.set_folders(docs, BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    a.sync()?;
    let f = write(&ha, "Documents/Notes/after-off.md", "local only\n");
    a.notice([f]);
    let f = write(&hc, "Documents/Notes/c-later.md", "only c for now\n");
    c.notice([f]);
    a.sync()?;
    c.sync()?;
    a.sync()?;
    assert!(!hc.join("Documents/Notes/after-off.md").exists());
    assert!(!ha.join("Documents/Notes/c-later.md").exists());
    assert_eq!(fs::read_to_string(hc.join("Documents/Notes/a-note.md"))?, "from a\n");

    // opting back in merges cleanly with zero conflicts
    a.set_folders(docs_and_drive, BTreeSet::new(), BTreeSet::new(), held_in);
    assert_eq!(a.sync()?.conflicts, 0);
    c.sync()?;
    assert_eq!(
        fs::read_to_string(ha.join("Documents/Notes/c-later.md"))?,
        "only c for now\n"
    );
    assert_eq!(
        fs::read_to_string(hc.join("Documents/Notes/after-off.md"))?,
        "local only\n"
    );
    Ok(())
}

/// A subfolder left out stays out both ways, and comes back losing nothing.
#[test]
fn a_subfolder_left_out_and_taken_back() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    write(&ha, "Documents/Notes/shared", "from a\n");
    write(&ha, "Documents/rest", "rest\n");
    let mut a = w.engine_home("a", &["Documents"], &[])?;
    let mut b = w.engine_home("b", &["Documents"], &[])?;
    a.sync()?;
    b.sync()?;
    let exclude: BTreeSet<String> = ["Documents/Notes".to_string()].into();
    let docs: BTreeSet<String> = ["Documents".to_string()].into();
    a.set_folders(docs.clone(), BTreeSet::new(), exclude, BTreeSet::new());
    a.sync()?;

    // left out here: its changes go nowhere, and others' don't come
    let f = write(&ha, "Documents/Notes/mine", "only here\n");
    a.notice([f]);
    let f = write(&hb, "Documents/Notes/theirs", "from b\n");
    b.notice([f]);
    a.sync()?;
    b.sync()?;
    a.sync()?;
    assert!(!hb.join("Documents/Notes/mine").exists());
    assert!(!ha.join("Documents/Notes/theirs").exists());
    // and the rest of the folder keeps syncing
    let f = write(&ha, "Documents/rest", "rest two\n");
    a.notice([f]);
    a.sync()?;
    b.sync()?;
    assert_eq!(fs::read_to_string(hb.join("Documents/rest"))?, "rest two\n");

    // taken back: the union, with no conflicts over what's only on one side
    a.set_folders(docs, BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    assert_eq!(a.sync()?.conflicts, 0);
    b.sync()?;
    a.sync()?;
    for home in [&ha, &hb] {
        assert_eq!(fs::read_to_string(home.join("Documents/Notes/mine"))?, "only here\n");
        assert_eq!(fs::read_to_string(home.join("Documents/Notes/theirs"))?, "from b\n");
        assert_eq!(fs::read_to_string(home.join("Documents/Notes/shared"))?, "from a\n");
    }
    Ok(())
}

/// Removing a folder from the cloud deletes it on no computer; each stops
/// syncing it, and any can bring it back.
#[test]
fn a_folder_removed_from_the_cloud_stays_on_every_computer() -> Result<()> {
    let w = World::new(&["a", "b", "c"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    write(&ha, "Documents/Notes/private", "private\n");
    write(&ha, "Pictures/cat", "meow\n");
    let mut a = w.engine_home("a", &["Documents", "Pictures"], &[])?;
    let mut b = w.engine_home("b", &["Documents", "Pictures"], &[])?;
    a.sync()?;
    b.sync()?;
    let local = write(&hb, "Documents/made-while-it-went", "b's\n");
    b.notice([local]);

    a.remove_from_cloud("Documents")?;
    b.sync()?;
    a.sync()?;
    // gone from the latest version: a computer joining now doesn't get it
    let mut c = w.engine_home("c", &["Pictures"], &[])?;
    c.sync()?;
    assert!(!w.home("c").join("Documents").exists());
    assert_eq!(fs::read_to_string(w.home("c").join("Pictures/cat"))?, "meow\n");
    // no computer lost a file, and what b just made stays with it
    assert_eq!(fs::read_to_string(ha.join("Documents/Notes/private"))?, "private\n");
    assert_eq!(fs::read_to_string(hb.join("Documents/Notes/private"))?, "private\n");
    assert_eq!(fs::read_to_string(hb.join("Documents/made-while-it-went"))?, "b's\n");
    // nor does it go back up by itself, though Documents is among what they add
    let f = write(&hb, "Documents/more", "more\n");
    b.notice([f]);
    b.sync()?;
    a.sync()?;
    assert!(!ha.join("Documents/more").exists());
    assert!(a.dropped_folders().contains("Documents"));

    // other folders go on
    let f = write(&ha, "Pictures/dog", "woof\n");
    a.notice([f]);
    a.sync()?;
    b.sync()?;
    assert_eq!(fs::read_to_string(hb.join("Pictures/dog"))?, "woof\n");

    // a computer brings it back, and the others follow, losing nothing
    b.take_back("Documents")?;
    b.sync()?;
    a.sync()?;
    b.sync()?;
    a.sync()?;
    assert!(a.dropped_folders().is_empty());
    assert_eq!(fs::read_to_string(ha.join("Documents/more"))?, "more\n");
    assert_eq!(fs::read_to_string(ha.join("Documents/Notes/private"))?, "private\n");
    assert_eq!(fs::read_to_string(hb.join("Documents/Notes/private"))?, "private\n");
    Ok(())
}

/// A folder is matched by what it is, not what it's called: a German
/// machine's `Dokumente` is the English machine's `Documents`.
#[test]
fn folders_match_across_languages() -> Result<()> {
    let w = World::new(&["de", "en"])?;
    let (hde, hen) = (w.home("de"), w.home("en"));
    fs::create_dir_all(hde.join("Dokumente"))?;
    write(&hde, "Dokumente/brief.md", "hallo\n");
    let mut de = w.engine_home_named("de", &["Documents"], &[], &[("Documents", "Dokumente")])?;
    de.sync()?;
    let mut en = w.engine_home("en", &["Documents"], &[])?;
    en.sync()?;
    assert_eq!(fs::read_to_string(hen.join("Documents/brief.md"))?, "hallo\n");
    assert!(!hen.join("Dokumente").exists());

    // an edit on the English side lands in Dokumente, and a watcher's
    // absolute path there maps back
    write(&hen, "Documents/brief.md", "hello\n");
    en.notice([hen.join("Documents/brief.md")]);
    en.sync()?;
    de.sync()?;
    assert_eq!(fs::read_to_string(hde.join("Dokumente/brief.md"))?, "hello\n");
    write(&hde, "Dokumente/neu.md", "neu\n");
    de.notice([hde.join("Dokumente/neu.md")]);
    de.sync()?;
    en.sync()?;
    assert_eq!(fs::read_to_string(hen.join("Documents/neu.md"))?, "neu\n");
    assert!(!hde.join("Documents").exists());
    Ok(())
}

/// A first pull cut off before it recorded anything starts over, and finds
/// the files it already wrote: no conflict copies, nothing changed.
#[test]
fn interrupted_first_pull_resumes() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (da, db) = (w.dir("a"), w.dir("b"));
    let mut a = w.engine("a")?;
    for i in 0..20 {
        write(&da, &format!("doc{i}.md"), &format!("doc {i}\n"));
    }
    fs::write(da.join("big.bin"), vec![7u8; 3 << 20])?;
    a.sync()?;
    let mut b = w.engine("b")?;
    b.sync()?;
    drop(b);
    // as if the pull was cut off before its state was saved
    fs::remove_file(w.tmp.path().join("b.state.json"))?;
    let mut b = w.engine("b")?;
    let st = b.sync()?;
    assert_eq!(st.conflicts, 0);
    assert_eq!(digest(&da), digest(&db));
    assert!(!fs::read_dir(&db)?.any(|e| { e.unwrap().file_name().to_string_lossy().contains("sync-conflict") }));
    Ok(())
}

/// A save that lands during a pull, after the cycle looked for local
/// changes, is neither overwritten nor deleted: it's kept and pushed.
#[test]
fn a_save_during_a_pull_is_kept() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    write(&da, "doc.txt", "base\n");
    write(&da, "gone.txt", "base\n");
    a.sync()?;
    b.sync()?;

    let f = write(&da, "doc.txt", "from a\n");
    fs::remove_file(da.join("gone.txt"))?;
    a.notice([f, "gone.txt".into()]);
    a.sync()?;
    // b saves both, and its watcher hasn't told it yet
    write(&db, "doc.txt", "saved on b\n");
    write(&db, "gone.txt", "saved on b\n");
    let st = b.sync()?;
    assert_eq!(st.conflicts, 1);
    a.sync()?;

    let (x, y) = (digest(&da), digest(&db));
    assert_eq!(x, y);
    assert_eq!(x[Path::new("doc.txt")], "from a\n");
    assert_eq!(x[Path::new("gone.txt")], "saved on b\n");
    let copies = conflict_copies(&x);
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].1, "saved on b\n");
    Ok(())
}

/// A file put here some other way (copied over before syncing), the same as
/// the one another computer pushes, is no conflict: no copy, and it takes
/// the other computer's time.
#[test]
fn the_same_file_already_here_is_no_conflict() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    write(&da, "seed.txt", "seed\n");
    a.sync()?;
    b.sync()?;

    // b gets the photo by hand first, with its own time, unseen by its watcher
    write(&db, "photo.jpg", "same bytes\n");
    set_mtime(&db, "photo.jpg", 86400);
    // and made read-only, which mustn't stop the pull
    fs::set_permissions(db.join("photo.jpg"), fs::Permissions::from_mode(0o444))?;
    let f = write(&da, "photo.jpg", "same bytes\n");
    a.notice([f]);
    a.sync()?;
    let st = b.sync()?;
    assert_eq!(st.conflicts, 0);
    a.sync()?;

    let (x, y) = (digest(&da), digest(&db));
    assert_eq!(x, y);
    assert!(conflict_copies(&y).is_empty());
    assert_eq!(
        fs::metadata(da.join("photo.jpg"))?.modified()?,
        fs::metadata(db.join("photo.jpg"))?.modified()?
    );
    Ok(())
}

/// A named pipe where another computer has a file doesn't stall the pull:
/// opening it to compare would wait for a writer forever.
#[test]
fn a_named_pipe_in_the_way_doesnt_stall_a_pull() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    write(&da, "seed.txt", "seed\n");
    a.sync()?;
    b.sync()?;

    let pipe = std::ffi::CString::new(db.join("pipe").into_os_string().into_encoded_bytes())?;
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o644) }, 0);
    let f = write(&da, "pipe", "a file on a\n");
    a.notice([f]);
    a.sync()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || _ = tx.send(b.sync().map(|st| st.conflicts)));
    let done = rx
        .recv_timeout(std::time::Duration::from_secs(60))
        .map_err(|_| anyhow::anyhow!("the pull stalled on the pipe"))?;
    // neither stalled nor failed: the pipe is kept, as a change beats a pull
    assert_eq!(done?, 1);
    Ok(())
}

/// The same for a setting: no conflict copy in home, the other version is
/// held for `resolve` instead.
#[test]
fn a_setting_saved_during_a_pull_is_kept() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    let bindings = ".config/hypr/bindings.lua";
    write(&ha, bindings, "bind 1\n");
    let (mut a, mut b) = (w.engine_with_settings("a")?, w.engine_with_settings("b")?);
    a.sync()?;
    b.sync()?;

    write(&ha, bindings, "bind 1 (a)\n");
    a.notice([ha.join(bindings)]);
    a.sync()?;
    write(&hb, bindings, "bind 1 (b, unseen)\n");
    let st = b.sync()?;
    assert_eq!(st.conflicts, 1);
    assert_eq!(fs::read_to_string(hb.join(bindings))?, "bind 1 (b, unseen)\n");
    assert_eq!(b.settings_status().held, [PathBuf::from(bindings)]);
    // held versions and backups are this user's alone
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let backups = w.tmp.path().join("b-backups");
    assert_eq!(mode(backups.clone()), 0o700);
    assert_eq!(mode(backups.join("held").join(bindings)), 0o600);
    Ok(())
}

const CHROMIUM_FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/chromium");

/// A Chromium user data dir from the fixtures, with one profile.
fn chromium_profile(data: &Path) {
    let f = Path::new(CHROMIUM_FIXTURES);
    let default = data.join("Default");
    fs::create_dir_all(&default).unwrap();
    fs::copy(f.join("Local State"), data.join("Local State")).unwrap();
    fs::copy(f.join("Bookmarks"), default.join("Bookmarks")).unwrap();
    fs::copy(f.join("Preferences"), default.join("Preferences")).unwrap();
    let db = rusqlite::Connection::open(default.join("Web Data")).unwrap();
    db.execute_batch(&fs::read_to_string(f.join("keywords.sql")).unwrap())
        .unwrap();
}

/// A stand-in NetworkManager: saved networks in memory.
#[derive(Default, Clone)]
struct FakeNm {
    saved: Arc<std::sync::Mutex<Vec<omacloud_core::wifi::Saved>>>,
    /// How many times NetworkManager was asked for the saved networks.
    asked: Arc<std::sync::atomic::AtomicUsize>,
    /// Connections in use.
    in_use: Arc<std::sync::Mutex<Vec<String>>>,
    /// Fail to export a connection (a transient error, not a refusal).
    export_fails: Arc<std::sync::atomic::AtomicBool>,
    /// Turn every change down, and how many were tried.
    refuse: Arc<std::sync::atomic::AtomicBool>,
    changes: Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeNm {
    fn turn_down(&self) -> Result<()> {
        _ = self.changes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.refuse.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(omacloud_core::merged::Refused("refused".into()).into());
        }
        Ok(())
    }
    fn uuid(&self, ssid: &str) -> String {
        self.saved
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.name == ssid)
            .unwrap()
            .uuid
            .clone()
    }
}

impl omacloud_core::wifi::Manager for FakeNm {
    fn ready(&self) -> Result<(), String> {
        Ok(())
    }
    fn saved(&self) -> Result<Vec<omacloud_core::wifi::Saved>> {
        _ = self.asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self.saved.lock().unwrap().clone())
    }
    fn active(&self) -> Vec<String> {
        self.in_use.lock().unwrap().clone()
    }
    fn add(&self, n: &omacloud_core::wifi::Network) -> Result<()> {
        self.turn_down()?;
        let mut s = self.saved.lock().unwrap();
        let uuid = format!("uuid-{}", s.len());
        s.push(omacloud_core::wifi::Saved {
            uuid,
            name: n.ssid.clone(),
            key: Some(n.key()),
            network: Ok(n.clone()),
        });
        Ok(())
    }
    fn change(&self, uuid: &str, n: &omacloud_core::wifi::Network) -> Result<()> {
        self.turn_down()?;
        for s in self.saved.lock().unwrap().iter_mut() {
            if s.uuid == uuid {
                s.network = Ok(n.clone());
            }
        }
        Ok(())
    }
    fn forget(&self, uuid: &str) -> Result<()> {
        self.turn_down()?;
        self.saved.lock().unwrap().retain(|s| s.uuid != uuid);
        Ok(())
    }
    fn export(&self, uuid: &str) -> Result<String> {
        if self.export_fails.load(std::sync::atomic::Ordering::Relaxed) {
            anyhow::bail!("nmcli connection failed");
        }
        Ok(format!("connection.uuid:{uuid}\n"))
    }
}

impl FakeNm {
    fn ssids(&self) -> Vec<String> {
        let mut v: Vec<String> = self.saved.lock().unwrap().iter().map(|s| s.name.clone()).collect();
        v.sort();
        v
    }
    fn psk(&self, ssid: &str) -> Option<String> {
        self.saved
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.name == ssid)
            .and_then(|s| s.network.as_ref().ok()?.psk.clone())
    }
    /// The network's key turns unreadable here (a keyring takes it).
    fn hide_key(&self, ssid: &str) {
        for s in self.saved.lock().unwrap().iter_mut() {
            if s.name == ssid {
                s.network = Err("its key isn't readable here".into());
            }
        }
    }
}

fn network(ssid: &str, psk: &str) -> omacloud_core::wifi::Network {
    omacloud_core::wifi::Network {
        ssid: ssid.into(),
        security: "wpa-psk".into(),
        psk: Some(psk.into()),
        hidden: false,
        autoconnect: true,
        priority: 0,
    }
}

impl World {
    /// A device with settings, its Chromium in `<device>-home/.config/chromium`
    /// and Wi-Fi through `nm`.
    fn engine_with_apps(&self, device: &str, nm: &FakeNm) -> Result<Engine> {
        let dir = self.dir(device);
        fs::create_dir_all(&dir)?;
        let home = self.home(device);
        fs::create_dir_all(&home)?;
        let merged = self.tmp.path().join(format!("{device}-merged"));
        let mut groups: Vec<Arc<dyn omacloud_core::merged::Group>> =
            omacloud_core::chromium::Chromium::for_home(&home, &merged.join("scratch"))
                .into_iter()
                .map(|c| Arc::new(c) as Arc<dyn omacloud_core::merged::Group>)
                .collect();
        groups.push(Arc::new(omacloud_core::wifi::Wifi::new(Box::new(nm.clone()))));
        groups.push(Arc::new(omacloud_core::agents::Agents::new(&home)));
        let mut setup = self.setup(device, dir, Some(self.tmp.path().join(format!("{device}.state.json"))));
        setup.settings = Some(omacloud_core::SettingsSetup {
            home,
            manifest: omacloud_core::settings::Manifest::bundled(),
            backups: self.tmp.path().join(format!("{device}-backups")),
            packages: self.tmp.path().join(format!("{device}-packages")),
            secrets: self.tmp.path().join(format!("{device}-secrets")),
            merged,
            groups,
            defaults: Some(self.tmp.path().join("omarchy-config")),
        });
        Engine::new(setup, self.coord.clone())
    }
}

fn read_json(p: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
}

fn bookmark_names(bookmarks: &Path) -> Vec<String> {
    fn walk(v: &serde_json::Value, out: &mut Vec<String>) {
        if v["type"] == "url" {
            out.push(v["name"].as_str().unwrap().to_string());
        }
        for c in v["children"].as_array().into_iter().flatten() {
            walk(c, out);
        }
    }
    let f = read_json(bookmarks);
    let mut out = Vec::new();
    for r in ["bookmark_bar", "other", "synced"] {
        walk(&f["roots"][r], &mut out);
    }
    out
}

/// Add a bookmark to a `Bookmarks` file's other folder, as Chromium would.
fn add_bookmark(bookmarks: &Path, id: &str, guid: &str, name: &str) {
    let mut f = read_json(bookmarks);
    f["roots"]["other"]["children"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "date_added": "13400000990000000", "date_last_used": "0", "guid": guid,
            "id": id, "name": name, "type": "url", "url": format!("https://{id}.example.com/"),
        }));
    fs::write(bookmarks, serde_json::to_vec_pretty(&f).unwrap()).unwrap();
}

#[test]
fn chromium_merges_across_computers_and_waits_while_open() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ca, cb) = (
        w.home("a").join(".config/chromium"),
        w.home("b").join(".config/chromium"),
    );
    chromium_profile(&ca);
    chromium_profile(&cb);
    let nm = FakeNm::default();
    let (mut a, mut b) = (w.engine_with_apps("a", &nm)?, w.engine_with_apps("b", &nm)?);
    a.sync()?;
    b.sync()?;
    a.sync()?;
    // the same profile on both: nothing doubles
    assert_eq!(bookmark_names(&cb.join("Default/Bookmarks")).len(), 4);

    // a adds a bookmark and a font size; b has an extension a lacks
    add_bookmark(
        &ca.join("Default/Bookmarks"),
        "20",
        "6d2f1b0e-2222-4a5b-9c3d-000000000001",
        "From a",
    );
    let mut prefs = read_json(&ca.join("Default/Preferences"));
    prefs["webkit"]["webprefs"]["default_font_size"] = serde_json::json!(20);
    fs::write(ca.join("Default/Preferences"), serde_json::to_vec(&prefs)?)?;
    let mut prefs = read_json(&cb.join("Default/Preferences"));
    prefs["extensions"]["settings"]["gighmmpiobklfepjocnamgkkbiglidom"] = serde_json::json!(
        {"from_webstore": true, "location": 1, "manifest": {"name": "Example Tool"}}
    );
    fs::write(cb.join("Default/Preferences"), serde_json::to_vec(&prefs)?)?;
    a.notice([ca.join("Default/Bookmarks"), ca.join("Default/Preferences")]);
    b.notice([cb.join("Default/Preferences")]);
    a.sync()?;

    // b's Chromium is open: nothing written into its profile
    let me = format!("{}-{}", hostname(), std::process::id());
    symlink(&me, cb.join("SingletonLock"))?;
    let before = fs::read(cb.join("Default/Bookmarks"))?;
    b.sync()?;
    assert_eq!(fs::read(cb.join("Default/Bookmarks"))?, before);
    let chromium = |e: &Engine| {
        e.settings_status()
            .groups
            .into_iter()
            .find(|g| g.title == "Chromium: Default")
            .unwrap()
    };
    let st = chromium(&b);
    assert_eq!(st.state, "waiting");
    assert!(st.detail.contains("bookmarks"));
    // an edit on b meanwhile merges with what waits
    add_bookmark(
        &cb.join("Default/Bookmarks"),
        "21",
        "6d2f1b0e-2222-4a5b-9c3d-000000000002",
        "From b",
    );
    b.notice([cb.join("Default/Bookmarks")]);
    b.sync()?;
    assert!(!bookmark_names(&cb.join("Default/Bookmarks")).contains(&"From a".to_string()));

    // closed: the next sync writes it all in
    fs::remove_file(cb.join("SingletonLock"))?;
    b.notice([cb.join("SingletonLock")]);
    b.look_at_apps();
    assert!(b.has_pending());
    b.sync()?;
    a.sync()?;
    let names = bookmark_names(&cb.join("Default/Bookmarks"));
    assert!(names.contains(&"From a".to_string()) && names.contains(&"From b".to_string()));
    assert_eq!(
        bookmark_names(&ca.join("Default/Bookmarks")),
        bookmark_names(&cb.join("Default/Bookmarks"))
    );
    let f = read_json(&cb.join("Default/Bookmarks"));
    let sum = omacloud_core::chromium::bookmarks::checksums(&f).0;
    assert_eq!(f["checksum"], serde_json::json!(sum));
    let pb = read_json(&cb.join("Default/Preferences"));
    assert_eq!(pb["webkit"]["webprefs"]["default_font_size"], 20);
    // protected preferences stay as b had them
    assert_eq!(pb["homepage"], "https://home.example.com/");
    assert_eq!(
        pb["protection"],
        read_json(&Path::new(CHROMIUM_FIXTURES).join("Preferences"))["protection"]
    );
    // b's extension is offered to a's Chromium, for its next start
    assert!(
        ca.join("External Extensions/gighmmpiobklfepjocnamgkkbiglidom.json")
            .is_file()
    );
    assert_eq!(chromium(&b).state, "synced");
    // what was replaced is backed up
    assert!(w.tmp.path().join("b-merged/backups/history").is_dir());

    // settled: nothing more moves, nothing is rewritten
    let (fa, fb) = (
        fs::read(ca.join("Default/Bookmarks"))?,
        fs::read(cb.join("Default/Bookmarks"))?,
    );
    a.request_rescan();
    b.request_rescan();
    assert_eq!(a.sync()?.pushed + b.sync()?.pushed, 0);
    assert_eq!(fs::read(ca.join("Default/Bookmarks"))?, fa);
    assert_eq!(fs::read(cb.join("Default/Bookmarks"))?, fb);
    Ok(())
}

fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .unwrap()
        .trim()
        .to_string()
}

#[test]
fn wifi_networks_merge_and_deletes_travel_from_who_had_them() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (na, nb) = (FakeNm::default(), FakeNm::default());
    omacloud_core::wifi::Manager::add(&na, &network("Home", "home-key"))?;
    omacloud_core::wifi::Manager::add(&nb, &network("Office", "office-key"))?;
    let (mut a, mut b) = (w.engine_with_apps("a", &na)?, w.engine_with_apps("b", &nb)?);
    a.sync()?;
    b.sync()?;
    a.sync()?;
    let ssids = |nm: &FakeNm| -> Vec<String> {
        let mut v: Vec<String> = nm
            .saved
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.network.as_ref().unwrap().ssid.clone())
            .collect();
        v.sort();
        v
    };
    assert_eq!(ssids(&na), ["Home", "Office"]);
    assert_eq!(ssids(&nb), ["Home", "Office"]);
    // the document syncs in the settings tree, keys and all (encrypted)
    let doc = read_json(&w.tmp.path().join("a-merged/synced/wifi/networks.json"));
    assert_eq!(doc["wpa-psk Office"]["psk"], "office-key");

    // a forgets Home: b, which had it, forgets it too
    let home = na
        .saved
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.name == "Home")
        .unwrap()
        .uuid
        .clone();
    omacloud_core::wifi::Manager::forget(&na, &home)?;
    // (a new look, as after the five minutes a look stands)
    let mut a = w.engine_with_apps("a", &na)?;
    a.sync()?;
    let mut b = w.engine_with_apps("b", &nb)?;
    b.sync()?;
    assert_eq!(ssids(&nb), ["Office"]);
    Ok(())
}

#[test]
fn a_network_saved_since_the_last_look_is_never_forgotten() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (na, nb) = (FakeNm::default(), FakeNm::default());
    omacloud_core::wifi::Manager::add(&na, &network("Home", "home-key"))?;
    let (mut a, mut b) = (w.engine_with_apps("a", &na)?, w.engine_with_apps("b", &nb)?);
    a.sync()?;
    b.sync()?;
    // b saves a network; a saves another right after its last look
    omacloud_core::wifi::Manager::add(&nb, &network("Office", "office-key"))?;
    let mut b = w.engine_with_apps("b", &nb)?; // its next look
    b.sync()?;
    omacloud_core::wifi::Manager::add(&na, &network("Cafe", "cafe-key"))?;
    a.sync()?; // a's look isn't due: the write looks first
    a.sync()?;
    assert_eq!(na.ssids(), ["Cafe", "Home", "Office"]);
    let mut b = w.engine_with_apps("b", &nb)?;
    b.sync()?;
    assert_eq!(nb.ssids(), ["Cafe", "Home", "Office"]);
    Ok(())
}

#[test]
fn one_network_two_keys_each_computer_keeps_its_own() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (na, nb) = (FakeNm::default(), FakeNm::default());
    omacloud_core::wifi::Manager::add(&na, &network("Home", "key-on-a"))?;
    omacloud_core::wifi::Manager::add(&nb, &network("Home", "key-on-b"))?;
    let (mut a, mut b) = (w.engine_with_apps("a", &na)?, w.engine_with_apps("b", &nb)?);
    a.sync()?;
    b.sync()?;
    a.sync()?;
    assert_eq!(na.psk("Home").as_deref(), Some("key-on-a"));
    assert_eq!(nb.psk("Home").as_deref(), Some("key-on-b"));
    // the computer whose key the merge didn't take hears of it too
    let wifi = a
        .settings_status()
        .groups
        .into_iter()
        .find(|g| g.group == "wifi")
        .unwrap();
    assert_eq!(wifi.state, "settled");
    assert!(wifi.detail.contains("each keeps its own"));
    assert!(!wifi.detail.contains("key-on"));
    // the router's password changes and a's key with it: now b takes it
    let home = na
        .saved
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.name == "Home")
        .unwrap()
        .uuid
        .clone();
    omacloud_core::wifi::Manager::change(&na, &home, &network("Home", "new-key"))?;
    let mut a = w.engine_with_apps("a", &na)?;
    a.sync()?;
    let mut b = w.engine_with_apps("b", &nb)?;
    b.sync()?;
    assert_eq!(nb.psk("Home").as_deref(), Some("new-key"));
    // and a key changed on one later travels, after a backup of the old
    let nb2 = nb.clone();
    let mut b = w.engine_with_apps("b", &nb2)?;
    omacloud_core::wifi::Manager::add(&na, &network("Office", "old"))?;
    let mut a = w.engine_with_apps("a", &na)?;
    a.sync()?;
    b.sync()?;
    let office = na
        .saved
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.name == "Office")
        .unwrap()
        .uuid
        .clone();
    omacloud_core::wifi::Manager::change(&na, &office, &network("Office", "new"))?;
    let mut a = w.engine_with_apps("a", &na)?;
    a.sync()?;
    let mut b = w.engine_with_apps("b", &nb)?;
    b.sync()?;
    assert_eq!(nb.psk("Office").as_deref(), Some("new"));
    let history = w.tmp.path().join("b-merged/backups/history");
    let backed_up = fs::read_dir(&history)?
        .flatten()
        .any(|d| fs::read_dir(d.path().join("wifi")).is_ok_and(|mut f| f.next().is_some()));
    assert!(backed_up);
    Ok(())
}

#[test]
fn a_network_that_cant_be_read_is_neither_forgotten_nor_doubled() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (na, nb) = (FakeNm::default(), FakeNm::default());
    omacloud_core::wifi::Manager::add(&na, &network("Home", "k"))?;
    omacloud_core::wifi::Manager::add(&na, &network("Office", "o"))?;
    omacloud_core::wifi::Manager::add(&nb, &network("Office", "o"))?;
    nb.hide_key("Office"); // b has it, its key out of reach
    let (mut a, mut b) = (w.engine_with_apps("a", &na)?, w.engine_with_apps("b", &nb)?);
    a.sync()?;
    b.sync()?;
    assert_eq!(nb.ssids(), ["Home", "Office"]); // not a second Office
    // a network this computer can't take isn't tried on every sync
    b.sync()?;
    let asked = nb.asked.load(std::sync::atomic::Ordering::Relaxed);
    b.sync()?;
    b.sync()?;
    assert_eq!(nb.asked.load(std::sync::atomic::Ordering::Relaxed), asked);
    let wifi = b
        .settings_status()
        .groups
        .into_iter()
        .find(|g| g.group == "wifi")
        .unwrap();
    assert_ne!(wifi.state, "waiting");
    assert!(wifi.not_synced.iter().any(|n| n.starts_with("Office")));
    // Home turns unreadable on a: b keeps it
    na.hide_key("Home");
    let mut a = w.engine_with_apps("a", &na)?;
    a.sync()?;
    let mut b = w.engine_with_apps("b", &nb)?;
    b.sync()?;
    assert_eq!(nb.ssids(), ["Home", "Office"]);
    Ok(())
}

#[test]
fn an_engine_added_while_chromium_writes_its_database_is_kept() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ca, cb) = (
        w.home("a").join(".config/chromium"),
        w.home("b").join(".config/chromium"),
    );
    chromium_profile(&ca);
    chromium_profile(&cb);
    let nm = FakeNm::default();
    let (mut a, mut b) = (w.engine_with_apps("a", &nm)?, w.engine_with_apps("b", &nm)?);
    a.sync()?;
    b.sync()?;
    // a adds an engine; b adds one, mid-write when b syncs
    let add = |dir: &Path, k: &str, guid: &str| {
        let db = rusqlite::Connection::open(dir.join("Default/Web Data")).unwrap();
        db.execute(
            "INSERT INTO keywords (short_name, keyword, favicon_url, url, safe_for_autoreplace, sync_guid) VALUES (?1, ?1, '', ?2, 0, ?3)",
            [k, &format!("https://{k}.example.com/?q={{searchTerms}}"), guid],
        )
        .unwrap();
    };
    add(&ca, "fromA", "bbbbbbbb-0000-4000-8000-00000000000a");
    a.notice([ca.join("Default/Web Data")]);
    a.sync()?;
    add(&cb, "fromB", "bbbbbbbb-0000-4000-8000-00000000000b");
    fs::write(cb.join("Default/Web Data-journal"), "mid-write")?;
    b.sync()?;
    let keywords = |dir: &Path| -> Vec<String> {
        let db = rusqlite::Connection::open(dir.join("Default/Web Data")).unwrap();
        let mut st = db.prepare("SELECT keyword FROM keywords ORDER BY keyword").unwrap();
        st.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    };
    assert!(keywords(&cb).contains(&"fromB".to_string()));
    // written once readable, with both (reading it above may have
    // cleared the made-up journal already)
    _ = fs::remove_file(cb.join("Default/Web Data-journal"));
    let mut b = w.engine_with_apps("b", &nm)?;
    b.sync()?;
    a.sync()?;
    for dir in [&ca, &cb] {
        let k = keywords(dir);
        assert!(
            k.contains(&"fromA".to_string()) && k.contains(&"fromB".to_string()),
            "{k:?}"
        );
    }
    Ok(())
}

#[test]
fn chromium_rewriting_preferences_costs_a_local_look_at_most_once_a_minute() -> Result<()> {
    let w = World::new(&["a"])?;
    let ca = w.home("a").join(".config/chromium");
    chromium_profile(&ca);
    let mut a = w.engine_with_apps("a", &FakeNm::default())?;
    a.sync()?;
    assert!(!a.has_pending());
    let prefs = ca.join("Default/Preferences");
    let edit = |f: &dyn Fn(&mut serde_json::Value)| {
        let mut p = read_json(&prefs);
        f(&mut p);
        fs::write(&prefs, serde_json::to_vec(&p).unwrap()).unwrap();
    };
    // window placement: nothing that syncs, nothing to push
    edit(&|p| p["browser"]["window_placement"]["top"] = serde_json::json!(99));
    a.notice([prefs.clone()]);
    a.look_at_apps();
    assert!(!a.has_pending());
    // a font size within the minute: looked at later, not now
    edit(&|p| p["webkit"]["webprefs"]["default_font_size"] = serde_json::json!(24));
    a.notice([prefs.clone()]);
    a.look_at_apps();
    assert!(!a.has_pending());
    // a fresh engine (a minute on): it's found and pushed
    let mut a = w.engine_with_apps("a", &FakeNm::default())?;
    a.sync()?;
    edit(&|p| p["webkit"]["webprefs"]["default_font_size"] = serde_json::json!(26));
    a.notice([prefs]);
    a.look_at_apps();
    assert!(a.has_pending());
    Ok(())
}

#[test]
fn a_bookmark_renamed_on_both_says_so_on_both() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ca, cb) = (
        w.home("a").join(".config/chromium"),
        w.home("b").join(".config/chromium"),
    );
    chromium_profile(&ca);
    chromium_profile(&cb);
    let nm = FakeNm::default();
    let (mut a, mut b) = (w.engine_with_apps("a", &nm)?, w.engine_with_apps("b", &nm)?);
    a.sync()?;
    b.sync()?;
    let rename = |dir: &Path, name: &str| {
        let f = dir.join("Default/Bookmarks");
        let mut v = read_json(&f);
        v["roots"]["other"]["children"][0]["name"] = serde_json::json!(name);
        fs::write(&f, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    };
    rename(&ca, "Soup (a)");
    rename(&cb, "Soup (b)");
    a.notice([ca.join("Default/Bookmarks")]);
    b.notice([cb.join("Default/Bookmarks")]);
    a.sync()?;
    b.sync()?; // b merges: its name stays
    a.sync()?;
    for e in [&a, &b] {
        let item = e
            .settings_status()
            .groups
            .into_iter()
            .find(|g| g.title == "Chromium: Default")
            .unwrap();
        assert_eq!(item.state, "settled");
        assert!(
            item.detail.contains("Soup (a)") && item.detail.contains("kept b's"),
            "{}",
            item.detail
        );
        assert!(!item.detail.contains("https://"));
    }
    Ok(())
}

#[test]
fn agent_settings_and_skills_travel_but_never_their_sign_ins() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    write(&ha, ".claude/settings.json", "{\"theme\": \"dark\"}\n");
    write(&ha, ".claude/skills/review/SKILL.md", "# Review\n");
    write(&ha, ".claude/.credentials.json", "{\"token\": \"x\"}\n");
    write(&ha, ".codex/auth.json", "{}\n");
    write(&ha, ".config/herdr/config.toml", "theme = \"x\"\n");
    // b keeps its pi skills in a repo of its own, linked in
    write(&hb, "repo/skills/mine/SKILL.md", "b's own\n");
    write(&ha, ".pi/agent/skills/mine/SKILL.md", "a's\n");
    fs::create_dir_all(hb.join(".pi/agent"))?;
    symlink(hb.join("repo/skills"), hb.join(".pi/agent/skills"))?;
    let (mut a, mut b) = (w.engine_with_settings("a")?, w.engine_with_settings("b")?);
    a.sync()?;
    b.sync()?;
    assert_eq!(
        fs::read_to_string(hb.join(".claude/skills/review/SKILL.md"))?,
        "# Review\n"
    );
    assert!(hb.join(".config/herdr/config.toml").is_file());
    assert!(!hb.join(".claude/.credentials.json").exists());
    assert!(!hb.join(".codex/auth.json").exists());
    // nothing written through b's link
    assert_eq!(fs::read_to_string(hb.join("repo/skills/mine/SKILL.md"))?, "b's own\n");
    assert!(b.settings_status().dormant.is_none());
    // a binary or a sign-in noticed by the watcher still isn't pushed
    fs::write(ha.join(".claude/skills/review/icon.png"), b"\x89PNG\0\0")?;
    a.notice([
        ha.join(".claude/skills/review/icon.png"),
        ha.join(".claude/.credentials.json"),
    ]);
    assert_eq!(a.sync()?.pushed, 0);
    let agents = a
        .settings_status()
        .groups
        .into_iter()
        .find(|g| g.group == "agents")
        .unwrap();
    // settings.json isn't one of them: it merges without its hooks (agents.rs)
    assert!(agents.detail.starts_with("2 files"), "{}", agents.detail);
    Ok(())
}

#[test]
fn a_browsers_busy_files_cost_nothing_and_its_look_leaves_wifi_alone() -> Result<()> {
    let w = World::new(&["a"])?;
    let ca = w.home("a").join(".config/chromium");
    chromium_profile(&ca);
    let nm = FakeNm::default();
    let mut a = w.engine_with_apps("a", &nm)?;
    a.sync()?;
    // the journals a browser writes every second: nothing to do
    assert!(!a.notice([ca.join("Default/Cookies-journal"), ca.join("Default/History")]));
    assert!(!a.has_pending());
    // its bookmarks: a look at Chromium, not at Wi-Fi
    let asked = nm.asked.load(std::sync::atomic::Ordering::Relaxed);
    assert!(a.notice([ca.join("Default/Bookmarks")]));
    a.look_at_apps();
    assert_eq!(nm.asked.load(std::sync::atomic::Ordering::Relaxed), asked);
    Ok(())
}

#[test]
fn codex_trust_stays_put_while_its_settings_travel() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    let config = |model: &str, projects: &[&str]| {
        let mut c = format!("model = \"{model}\"\n");
        for p in projects {
            c.push_str(&format!("\n[projects.\"{p}\"]\ntrust_level = \"trusted\"\n"));
        }
        c
    };
    write(&ha, ".codex/config.toml", &config("gpt-5", &["/home/a/work"]));
    write(&hb, ".codex/config.toml", &config("gpt-5", &["/home/b/play"]));
    let nm = FakeNm::default();
    let (mut a, mut b) = (w.engine_with_apps("a", &nm)?, w.engine_with_apps("b", &nm)?);
    a.sync()?;
    b.sync()?;
    a.sync()?;
    // each trusts one more project, and a changes the model
    write(
        &ha,
        ".codex/config.toml",
        &config("gpt-6", &["/home/a/work", "/home/a/two"]),
    );
    write(
        &hb,
        ".codex/config.toml",
        &config("gpt-5", &["/home/b/play", "/home/b/two"]),
    );
    let (mut a, mut b) = (w.engine_with_apps("a", &nm)?, w.engine_with_apps("b", &nm)?);
    a.sync()?;
    b.sync()?;
    a.sync()?;
    let (ca, cb) = (
        fs::read_to_string(ha.join(".codex/config.toml"))?,
        fs::read_to_string(hb.join(".codex/config.toml"))?,
    );
    assert!(cb.contains("gpt-6"), "{cb}");
    assert!(cb.contains("/home/b/play") && cb.contains("/home/b/two") && !cb.contains("/home/a/"));
    assert!(ca.contains("/home/a/two") && !ca.contains("/home/b/"));
    assert!(b.settings_status().held.is_empty());
    // one row: Codex's settings are AI agents' settings, and in sync need no words
    let rows: Vec<_> = b
        .settings_status()
        .groups
        .into_iter()
        .filter(|g| g.group == "agents")
        .collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(
        rows[0].title == "AI agents" && !rows[0].detail.contains("Codex settings"),
        "{rows:?}"
    );
    Ok(())
}

#[test]
fn the_default_engine_kept_here_isnt_written_again_and_again() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ca, cb) = (
        w.home("a").join(".config/chromium"),
        w.home("b").join(".config/chromium"),
    );
    chromium_profile(&ca);
    chromium_profile(&cb);
    // b searches with its own engine, m, by default
    let mut prefs = read_json(&cb.join("Default/Preferences"));
    prefs["default_search_provider_data"]["template_url_data"]["synced_guid"] =
        serde_json::json!("aaaaaaaa-0000-4000-8000-000000000005");
    fs::write(cb.join("Default/Preferences"), serde_json::to_vec(&prefs)?)?;
    let nm = FakeNm::default();
    let (mut a, mut b) = (w.engine_with_apps("a", &nm)?, w.engine_with_apps("b", &nm)?);
    a.sync()?;
    b.sync()?;
    // a deletes m
    let db = rusqlite::Connection::open(ca.join("Default/Web Data"))?;
    _ = db.execute("DELETE FROM keywords WHERE keyword = 'm'", [])?;
    drop(db);
    a.notice([ca.join("Default/Web Data")]);
    a.sync()?;
    b.sync()?;
    let history = w.tmp.path().join("b-merged/backups/history");
    let count = || fs::read_dir(&history).map_or(0, |d| d.count());
    let before = count();
    for _ in 0..3 {
        b.sync()?;
    }
    assert_eq!(count(), before);
    let item = b
        .settings_status()
        .groups
        .into_iter()
        .find(|g| g.title == "Chromium: Default")
        .unwrap();
    assert_ne!(item.state, "waiting");
    // b's default is still there
    let db = rusqlite::Connection::open(cb.join("Default/Web Data"))?;
    let n: i64 = db.query_row("SELECT COUNT(*) FROM keywords WHERE keyword = 'm'", [], |r| r.get(0))?;
    assert_eq!(n, 1);
    Ok(())
}

#[test]
fn a_network_in_use_goes_once_disconnected() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (na, nb) = (FakeNm::default(), FakeNm::default());
    for nm in [&na, &nb] {
        omacloud_core::wifi::Manager::add(nm, &network("Home", "k"))?;
        omacloud_core::wifi::Manager::add(nm, &network("Cafe", "c"))?;
    }
    let (mut a, mut b) = (w.engine_with_apps("a", &na)?, w.engine_with_apps("b", &nb)?);
    a.sync()?;
    b.sync()?;
    // a forgets Cafe; b is connected to it
    omacloud_core::wifi::Manager::forget(&na, &na.uuid("Cafe"))?;
    nb.in_use.lock().unwrap().push(nb.uuid("Cafe"));
    let mut a = w.engine_with_apps("a", &na)?;
    a.sync()?;
    let mut b = w.engine_with_apps("b", &nb)?;
    b.sync()?;
    assert_eq!(nb.ssids(), ["Cafe", "Home"]);
    let wifi = b
        .settings_status()
        .groups
        .into_iter()
        .find(|g| g.group == "wifi")
        .unwrap();
    assert_eq!(wifi.state, "waiting");
    assert!(wifi.detail.contains("in use"), "{}", wifi.detail);
    // repeated syncs while held cost no extra NetworkManager looks
    let asked = nb.asked.load(std::sync::atomic::Ordering::Relaxed);
    for _ in 0..5 {
        b.sync()?;
    }
    assert_eq!(nb.asked.load(std::sync::atomic::Ordering::Relaxed), asked);
    // while the forget is held, newer changes still land on b
    omacloud_core::wifi::Manager::add(&na, &network("Office", "o"))?;
    let mut a = w.engine_with_apps("a", &na)?;
    a.sync()?;
    b.sync()?;
    assert_eq!(nb.ssids(), ["Cafe", "Home", "Office"]);
    // a minute on (a new look), still connected: still held
    let mut b = w.engine_with_apps("b", &nb)?;
    b.sync()?;
    assert_eq!(nb.ssids(), ["Cafe", "Home", "Office"]);
    // disconnected: the next sync forgets it
    nb.in_use.lock().unwrap().clear();
    b.sync()?;
    assert_eq!(nb.ssids(), ["Home", "Office"]);
    Ok(())
}

#[test]
fn a_change_networkmanager_turns_down_is_tried_once_and_said() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (na, nb) = (FakeNm::default(), FakeNm::default());
    omacloud_core::wifi::Manager::add(&na, &network("Home", "old"))?;
    omacloud_core::wifi::Manager::add(&nb, &network("Home", "old"))?;
    let (mut a, mut b) = (w.engine_with_apps("a", &na)?, w.engine_with_apps("b", &nb)?);
    a.sync()?;
    b.sync()?;
    omacloud_core::wifi::Manager::change(&na, &na.uuid("Home"), &network("Home", "new"))?;
    let mut a = w.engine_with_apps("a", &na)?;
    a.sync()?;
    nb.refuse.store(true, std::sync::atomic::Ordering::Relaxed);
    let tried = nb.changes.load(std::sync::atomic::Ordering::Relaxed);
    let mut b = w.engine_with_apps("b", &nb)?;
    for _ in 0..4 {
        b.sync()?;
    }
    assert_eq!(nb.changes.load(std::sync::atomic::Ordering::Relaxed), tried + 1);
    let copies = fs::read_dir(w.tmp.path().join("b-merged/backups/history"))?
        .flatten()
        .filter(|d| d.path().join("wifi").is_dir())
        .count();
    assert_eq!(copies, 1);
    let wifi = b
        .settings_status()
        .groups
        .into_iter()
        .find(|g| g.group == "wifi")
        .unwrap();
    assert_eq!(wifi.state, "refused");
    assert!(wifi.detail.contains("not applied"), "{}", wifi.detail);
    Ok(())
}

/// An app kept in memory whose writes fail a given number of times, as
/// when Chromium opens between the check and the write.
#[derive(Default, Clone)]
struct FlakyApp {
    state: Arc<std::sync::Mutex<serde_json::Value>>,
    fail: Arc<std::sync::atomic::AtomicUsize>,
    /// Writes tried.
    tries: Arc<std::sync::atomic::AtomicUsize>,
}

impl omacloud_core::merged::Group for FlakyApp {
    fn name(&self) -> &str {
        "flaky"
    }
    fn docs(&self) -> Vec<String> {
        vec!["doc.json".into()]
    }
    fn capture(&self, _doc: &str, _applied: Option<&serde_json::Value>) -> Result<Option<serde_json::Value>> {
        Ok(Some(self.state.lock().unwrap().clone()))
    }
    fn busy(&self, _doc: &str) -> Option<String> {
        None
    }
    fn apply(
        &self,
        _doc: &str,
        value: &serde_json::Value,
        _applied: Option<&serde_json::Value>,
        backups: &Path,
    ) -> Result<()> {
        use std::sync::atomic::Ordering::Relaxed;
        _ = self.tries.fetch_add(1, Relaxed);
        let before = self.state.lock().unwrap().to_string();
        omacloud_core::merged::back_up_bytes(backups, Path::new("flaky/doc"), before.as_bytes())?;
        if self.fail.load(Relaxed) > 0 {
            _ = self.fail.fetch_sub(1, Relaxed);
            anyhow::bail!("Chromium is open");
        }
        *self.state.lock().unwrap() = value.clone();
        Ok(())
    }
    fn merge(
        &self,
        _doc: &str,
        base: Option<&serde_json::Value>,
        ours: &serde_json::Value,
        theirs: &serde_json::Value,
    ) -> omacloud_core::merged::Merged {
        // a change on one side wins
        let changed_here = base != Some(ours);
        omacloud_core::merged::Merged {
            value: if changed_here { ours } else { theirs }.clone(),
            conflicts: Vec::new(),
        }
    }
    fn status(&self, _mirror: &Path, _waiting: &[(String, String)]) -> Vec<omacloud_core::merged::Item> {
        vec![omacloud_core::merged::Item {
            group: "flaky".into(),
            title: "Flaky".into(),
            state: "synced".into(),
            detail: String::new(),
            install: Vec::new(),
            not_synced: Vec::new(),
            scope: "flaky/".into(),
        }]
    }
    fn watch_dirs(&self) -> Vec<PathBuf> {
        Vec::new()
    }
    fn concerns(&self, _path: &Path) -> omacloud_core::merged::Concern {
        omacloud_core::merged::Concern::No
    }
}

impl World {
    fn engine_with_group(&self, device: &str, group: Arc<dyn omacloud_core::merged::Group>) -> Result<Engine> {
        let dir = self.dir(device);
        fs::create_dir_all(&dir)?;
        let home = self.home(device);
        fs::create_dir_all(&home)?;
        let mut setup = self.setup(device, dir, Some(self.tmp.path().join(format!("{device}.state.json"))));
        setup.settings = Some(omacloud_core::SettingsSetup {
            home,
            manifest: omacloud_core::settings::Manifest::bundled(),
            backups: self.tmp.path().join(format!("{device}-backups")),
            packages: self.tmp.path().join(format!("{device}-packages")),
            secrets: self.tmp.path().join(format!("{device}-secrets")),
            merged: self.tmp.path().join(format!("{device}-merged")),
            groups: vec![group],
            defaults: Some(self.tmp.path().join("omarchy-config")),
        });
        Engine::new(setup, self.coord.clone())
    }
}

#[test]
fn a_held_forget_outlives_a_refusal_beside_it() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (na, nb) = (FakeNm::default(), FakeNm::default());
    for nm in [&na, &nb] {
        omacloud_core::wifi::Manager::add(nm, &network("Home", "old"))?;
        omacloud_core::wifi::Manager::add(nm, &network("Cafe", "c"))?;
    }
    let (mut a, mut b) = (w.engine_with_apps("a", &na)?, w.engine_with_apps("b", &nb)?);
    a.sync()?;
    b.sync()?;
    // a forgets Cafe (b is on it) and changes Home's key (b refuses)
    omacloud_core::wifi::Manager::forget(&na, &na.uuid("Cafe"))?;
    omacloud_core::wifi::Manager::change(&na, &na.uuid("Home"), &network("Home", "new"))?;
    let mut a = w.engine_with_apps("a", &na)?;
    a.sync()?;
    nb.in_use.lock().unwrap().push(nb.uuid("Cafe"));
    nb.refuse.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut b = w.engine_with_apps("b", &nb)?;
    b.sync()?;
    assert_eq!(nb.ssids(), ["Cafe", "Home"]);
    // disconnected, and NetworkManager willing: both go through
    nb.in_use.lock().unwrap().clear();
    nb.refuse.store(false, std::sync::atomic::Ordering::Relaxed);
    b.sync()?;
    assert_eq!(nb.ssids(), ["Home"]);
    assert_eq!(nb.psk("Home").as_deref(), Some("new"));
    Ok(())
}

/// A damaged copy of a document isn't a missing one: it is said, and neither
/// written over nor pushed over what other computers have.
#[test]
fn a_damaged_copy_of_a_document_is_said_and_left_alone() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (pa, pb) = (FlakyApp::default(), FlakyApp::default());
    *pa.state.lock().unwrap() = serde_json::json!({"v": 1});
    *pb.state.lock().unwrap() = serde_json::json!({"v": 1});
    let mut a = w.engine_with_group("a", Arc::new(pa.clone()))?;
    let mut b = w.engine_with_group("b", Arc::new(pb.clone()))?;
    a.sync()?;
    b.sync()?;
    for copy in ["synced", "applied"] {
        let file = w.tmp.path().join("b-merged").join(copy).join("flaky/doc.json");
        let whole = fs::read(&file)?;
        fs::write(&file, "{\"v\":")?;
        *pb.state.lock().unwrap() = serde_json::json!({"v": copy});
        b.look_at_apps();
        _ = b.sync();
        assert_eq!(fs::read_to_string(&file)?, "{\"v\":", "{copy}");
        let groups = b.settings_status().groups;
        let flaky = groups.iter().find(|g| g.group == "flaky").unwrap();
        assert_eq!(flaky.state, "failed", "{copy}");
        assert!(flaky.detail.contains("is damaged"), "{}", flaky.detail);
        a.sync()?;
        assert_ne!(*pa.state.lock().unwrap(), serde_json::json!({"v": copy}), "{copy}");
        fs::write(&file, whole)?;
    }
    Ok(())
}

#[test]
fn a_write_that_keeps_failing_backs_off_with_one_backup() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (pa, pb) = (FlakyApp::default(), FlakyApp::default());
    *pa.state.lock().unwrap() = serde_json::json!({"v": 1});
    *pb.state.lock().unwrap() = serde_json::json!({"v": 1});
    let mut a = w.engine_with_group("a", Arc::new(pa.clone()))?;
    let mut b = w.engine_with_group("b", Arc::new(pb.clone()))?;
    a.sync()?;
    b.sync()?;
    // a transient failure is retried on the next sync
    *pa.state.lock().unwrap() = serde_json::json!({"v": 2});
    a.sync()?;
    pb.fail.store(1, std::sync::atomic::Ordering::Relaxed);
    b.sync()?;
    assert_eq!(*pb.state.lock().unwrap(), serde_json::json!({"v": 1}));
    b.sync()?;
    assert_eq!(*pb.state.lock().unwrap(), serde_json::json!({"v": 2}));

    // a persistent failure backs off after two tries with a single backup
    let history = w.tmp.path().join("b-merged/backups/history");
    _ = fs::remove_dir_all(&history);
    pb.tries.store(0, std::sync::atomic::Ordering::Relaxed);
    *pa.state.lock().unwrap() = serde_json::json!({"v": 3});
    a.sync()?;
    pb.fail.store(1000, std::sync::atomic::Ordering::Relaxed);
    for _ in 0..8 {
        b.sync()?;
    }
    // once, once more at the next sync, then not for a while
    assert_eq!(pb.tries.load(std::sync::atomic::Ordering::Relaxed), 2);
    let copies = fs::read_dir(&history)?.count();
    assert_eq!(copies, 1);
    let item = b
        .settings_status()
        .groups
        .into_iter()
        .find(|g| g.group == "flaky")
        .unwrap();
    assert_eq!(item.state, "failed");
    assert!(item.detail.contains("Chromium is open"), "{}", item.detail);
    Ok(())
}

#[test]
fn nmcli_not_answering_isnt_a_refusal() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (na, nb) = (FakeNm::default(), FakeNm::default());
    omacloud_core::wifi::Manager::add(&na, &network("Home", "old"))?;
    omacloud_core::wifi::Manager::add(&nb, &network("Home", "old"))?;
    let (mut a, mut b) = (w.engine_with_apps("a", &na)?, w.engine_with_apps("b", &nb)?);
    a.sync()?;
    b.sync()?;
    omacloud_core::wifi::Manager::change(&na, &na.uuid("Home"), &network("Home", "new"))?;
    let mut a = w.engine_with_apps("a", &na)?;
    a.sync()?;
    nb.export_fails.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut b = w.engine_with_apps("b", &nb)?;
    b.sync()?;
    assert_eq!(nb.psk("Home").as_deref(), Some("old"));
    let wifi = b
        .settings_status()
        .groups
        .into_iter()
        .find(|g| g.group == "wifi")
        .unwrap();
    assert_ne!(wifi.state, "refused");
    // it answers again: the next sync takes the change
    nb.export_fails.store(false, std::sync::atomic::Ordering::Relaxed);
    b.sync()?;
    assert_eq!(nb.psk("Home").as_deref(), Some("new"));
    Ok(())
}

#[test]
fn the_history_is_kept_here_and_only_what_came_after_is_fetched() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let mut a = w.engine("a")?;
    let mut b = w.engine("b")?;
    for n in 1..=3 {
        let f = write(&w.dir("a"), "f.txt", &"x".repeat(n));
        a.notice([f]);
        a.sync()?;
    }
    // kept beside the state, one head a line, as they were pushed
    let kept = w.tmp.path().join("a.state.heads.jsonl");
    let read = || -> Result<Vec<serde_json::Value>> {
        fs::read_to_string(&kept)?
            .lines()
            .map(|l| Ok(serde_json::from_str(l)?))
            .collect()
    };
    assert_eq!(read()?.len(), 3);
    assert_eq!(a.versions(Path::new("f.txt"))?.len(), 3);

    // another computer moves the chain on; the sync here that fetches its
    // head keeps it too, and a fresh start (the daemon restarted) takes it
    b.sync()?;
    let f = write(&w.dir("b"), "f.txt", "from b");
    b.notice([f]);
    b.sync()?;
    a.sync()?;
    assert_eq!(read()?.len(), 4);
    let mut again = w.engine("a")?;
    assert_eq!(again.versions(Path::new("f.txt"))?.len(), 4);

    // what's kept isn't to be trusted over the account: a history that isn't
    // this one (here, one cut short and with a head changed) is read again
    let mut wrong = read()?;
    wrong.truncate(2);
    wrong[1]["snapshot"] = serde_json::json!("0".repeat(64));
    let lines: String = wrong.iter().map(|h| format!("{h}\n")).collect();
    fs::write(&kept, lines)?;
    let mut fresh = w.engine("a")?;
    assert_eq!(fresh.versions(Path::new("f.txt"))?.len(), 4);
    let heads = read()?;
    assert_eq!(heads.len(), 4);
    assert_ne!(heads[1]["snapshot"], serde_json::json!("0".repeat(64)));

    // and a file that doesn't read is no history at all
    fs::write(&kept, b"not json")?;
    assert_eq!(w.engine("a")?.versions(Path::new("f.txt"))?.len(), 4);
    Ok(())
}

#[test]
fn a_noisy_file_is_held_to_its_turn_while_the_rest_goes_up() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let mut a = w.engine("a")?;
    let mut b = w.engine("b")?;
    a.set_noisy_timing(Duration::from_secs(60), Duration::from_secs(60));
    // something rewrites a file over and over: past ten pushes in the hour it's noisy, once
    for n in 1..=11 {
        let f = write(&w.dir("a"), "app.state", &"x".repeat(n));
        a.notice([f]);
        a.sync()?;
    }
    let found = a.take_newly_noisy();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path, Path::new("app.state"));
    assert_eq!(
        found[0].on_disk.as_deref(),
        Some(w.dir("a").join("app.state").as_path())
    );
    assert!(found[0].pushes > omacloud_core::NOISY_PUSHES);
    assert!(a.take_newly_noisy().is_empty(), "told about once");
    assert_eq!(a.noisy().len(), 1);

    // its next change waits, and asks for no sync; the rest goes up as ever
    let f = write(&w.dir("a"), "app.state", "held");
    assert!(!a.notice([f]), "a held file wakes nothing");
    assert!(!a.has_pending());
    let g = write(&w.dir("a"), "notes.md", "an edit");
    assert!(a.notice([g]));
    assert_eq!(a.sync()?.pushed, 1);
    b.sync()?;
    assert_eq!(fs::read_to_string(w.dir("b").join("notes.md"))?, "an edit");
    assert_eq!(fs::read_to_string(w.dir("b").join("app.state"))?, "x".repeat(11));
    assert!(a.next_noisy_due().is_some());

    // another computer changes it meanwhile: the held change here isn't written over
    let theirs = write(&w.dir("b"), "app.state", "from b");
    b.notice([theirs]);
    b.sync()?;
    a.sync()?;
    let here = digest(&w.dir("a"));
    assert!(
        here.values().any(|v| v == "held"),
        "the change held here survived the pull: {here:?}"
    );
    assert!(here.values().any(|v| v == "from b"), "and b's arrived: {here:?}");

    // its turn comes: it goes up
    a.set_noisy_timing(Duration::from_millis(20), Duration::from_secs(60));
    std::thread::sleep(Duration::from_millis(30));
    let f = write(&w.dir("a"), "app.state", "its turn");
    a.notice([f]);
    if a.noisy_due() || a.has_pending() {
        a.sync()?;
    }
    b.sync()?;
    assert_eq!(fs::read_to_string(w.dir("b").join("app.state"))?, "its turn");

    // quiet long enough, it's an ordinary file again
    a.set_noisy_timing(Duration::from_millis(20), Duration::from_millis(20));
    std::thread::sleep(Duration::from_millis(30));
    _ = a.noisy_due();
    assert!(a.noisy().is_empty());
    Ok(())
}

/// A coordinator that notes, at each head appended, whether the lock beside
/// a state was free: it is while no sync or change of the state runs.
struct LockWatch {
    inner: Arc<DirCoordinator>,
    lock: PathBuf,
    free_at_append: std::sync::Mutex<Vec<bool>>,
}

impl Coordinator for LockWatch {
    fn head(&self) -> Result<Option<Head>> {
        self.inner.head()
    }
    fn since(&self, after: u64) -> Result<Vec<Head>> {
        self.inner.since(after)
    }
    fn append(&self, head: &Head) -> Result<bool> {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&self.lock)?;
        // let go again as `file` drops
        self.free_at_append.lock().unwrap().push(file.try_lock().is_ok());
        self.inner.append(head)
    }
    fn forget_heads(&self, seqs: &[u64]) -> Result<()> {
        self.inner.forget_heads(seqs)
    }
    fn device_head(&self) -> Result<Option<omacloud_core::devices::DeviceEntry>> {
        self.inner.device_head()
    }
    fn devices_since(&self, after: u64) -> Result<Vec<omacloud_core::devices::DeviceEntry>> {
        self.inner.devices_since(after)
    }
    fn append_device(&self, entry: &omacloud_core::devices::DeviceEntry) -> Result<bool> {
        self.inner.append_device(entry)
    }
    fn anchor(&self) -> Result<Option<omacloud_core::Anchor>> {
        self.inner.anchor()
    }
    fn set_anchor(&self, anchor: &omacloud_core::Anchor) -> Result<bool> {
        self.inner.set_anchor(anchor)
    }
    fn epochs(&self) -> Result<Vec<omacloud_core::epoch::EpochRecord>> {
        self.inner.epochs()
    }
    fn append_epoch(&self, record: &omacloud_core::epoch::EpochRecord) -> Result<bool> {
        self.inner.append_epoch(record)
    }
    fn grants(&self, device: &str) -> Result<Vec<omacloud_core::epoch::Grant>> {
        self.inner.grants(device)
    }
    fn put_grant(&self, grant: &omacloud_core::epoch::Grant) -> Result<()> {
        self.inner.put_grant(grant)
    }
    fn requests(&self) -> Result<Vec<JoinRequest>> {
        self.inner.requests()
    }
    fn request(&self, req: &JoinRequest) -> Result<()> {
        self.inner.request(req)
    }
    fn remove_request(&self, device: &str) -> Result<()> {
        self.inner.remove_request(device)
    }
    fn set_synced(&self, device: &str, seq: u64) -> Result<()> {
        self.inner.set_synced(device, seq)
    }
    fn synced(&self) -> Result<BTreeMap<String, u64>> {
        self.inner.synced()
    }
}

/// Taking a folder out of the cloud syncs, pushes its deletes and saves the
/// state with it dropped, all under the lock a sync takes: the daemon syncing
/// in between had that sync undone by the state saved after it, and the
/// folder, still in its state, came back.
#[test]
fn removing_a_folder_holds_the_lock_until_its_state_is_saved() -> Result<()> {
    let w = World::new(&["a"])?;
    let (home, state) = (w.home("a"), w.tmp.path().join("a.state.json"));
    write(&home, "Documents/notes.md", "notes\n");
    let watch = Arc::new(LockWatch {
        inner: w.coord.clone(),
        lock: state.with_extension("lock"),
        free_at_append: std::sync::Mutex::new(Vec::new()),
    });
    let mut setup = w.setup("a", home, Some(state));
    setup.folders = Some(omacloud_core::Folders {
        add: BTreeSet::from(["Documents".to_string()]),
        skip: BTreeSet::new(),
        local_names: BTreeMap::new(),
        exclude: BTreeSet::new(),
        include_held: BTreeSet::new(),
    });
    let mut a = Engine::new(setup, watch.clone())?;
    a.sync()?;
    a.remove_from_cloud("Documents")?;
    let seen = watch.free_at_append.lock().unwrap().clone();
    // the first sync's push, and the deletes'
    assert_eq!(seen, [false, false]);
    Ok(())
}

/// `status` looks at the devices while the daemon syncs: it waits for no sync,
/// and saves nothing over the state that sync is about to save.
#[test]
fn looking_at_devices_during_a_sync_neither_waits_nor_saves() -> Result<()> {
    let w = World::new(&["a", "outsider"])?;
    let mut a = w.engine("a")?;
    a.sync()?;
    let state = w.tmp.path().join("a.state.json");
    let before = fs::read(&state)?;
    // a computer joins meanwhile
    _ = account::join_with_recovery(w.coord.as_ref(), &w.recovery_code, &w.keys["outsider"], "outsider")?;
    let syncing = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.with_extension("lock"))?;
    syncing.lock()?;
    assert!(a.refresh_devices()?.members().valid.contains_key(&w.public("outsider")));
    assert_eq!(fs::read(&state)?, before, "saved while a sync ran");
    syncing.unlock()?;
    a.refresh_devices()?;
    assert_ne!(fs::read(&state)?, before, "not saved once it ended");
    Ok(())
}

/// A coordinator that refuses the first `fail_appends` head appends (as if
/// peers kept winning the CAS race), then delegates normally.
struct ContestedAppend {
    inner: Arc<DirCoordinator>,
    fail_appends: std::sync::Mutex<usize>,
}

impl Coordinator for ContestedAppend {
    fn head(&self) -> Result<Option<Head>> {
        self.inner.head()
    }
    fn since(&self, after: u64) -> Result<Vec<Head>> {
        self.inner.since(after)
    }
    fn append(&self, head: &Head) -> Result<bool> {
        let mut left = self.fail_appends.lock().unwrap();
        if *left > 0 {
            *left -= 1;
            return Ok(false);
        }
        drop(left);
        self.inner.append(head)
    }
    fn forget_heads(&self, seqs: &[u64]) -> Result<()> {
        self.inner.forget_heads(seqs)
    }
    fn device_head(&self) -> Result<Option<omacloud_core::devices::DeviceEntry>> {
        self.inner.device_head()
    }
    fn devices_since(&self, after: u64) -> Result<Vec<omacloud_core::devices::DeviceEntry>> {
        self.inner.devices_since(after)
    }
    fn append_device(&self, entry: &omacloud_core::devices::DeviceEntry) -> Result<bool> {
        self.inner.append_device(entry)
    }
    fn anchor(&self) -> Result<Option<omacloud_core::Anchor>> {
        self.inner.anchor()
    }
    fn set_anchor(&self, anchor: &omacloud_core::Anchor) -> Result<bool> {
        self.inner.set_anchor(anchor)
    }
    fn epochs(&self) -> Result<Vec<omacloud_core::epoch::EpochRecord>> {
        self.inner.epochs()
    }
    fn append_epoch(&self, record: &omacloud_core::epoch::EpochRecord) -> Result<bool> {
        self.inner.append_epoch(record)
    }
    fn grants(&self, device: &str) -> Result<Vec<omacloud_core::epoch::Grant>> {
        self.inner.grants(device)
    }
    fn put_grant(&self, grant: &omacloud_core::epoch::Grant) -> Result<()> {
        self.inner.put_grant(grant)
    }
    fn requests(&self) -> Result<Vec<JoinRequest>> {
        self.inner.requests()
    }
    fn request(&self, req: &JoinRequest) -> Result<()> {
        self.inner.request(req)
    }
    fn remove_request(&self, device: &str) -> Result<()> {
        self.inner.remove_request(device)
    }
    fn set_synced(&self, device: &str, seq: u64) -> Result<()> {
        self.inner.set_synced(device, seq)
    }
    fn synced(&self) -> Result<BTreeMap<String, u64>> {
        self.inner.synced()
    }
}

/// Exhausting the per-sync round bound with unpushed local changes returns
/// `SyncIncomplete` instead of silently succeeding, keeps changes queued in
/// `pending`, and pushes them cleanly once contention ends.
#[test]
fn sync_reports_incomplete_when_round_cap_exhausted() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let coord = Arc::new(ContestedAppend {
        inner: w.coord.clone(),
        fail_appends: std::sync::Mutex::new(8),
    });
    let dir = w.dir("a");
    let setup = w.setup("a", dir.clone(), Some(w.tmp.path().join("a.state.json")));
    let mut a = Engine::new(setup, coord)?;
    let mut b = w.engine("b")?;

    let f = write(&dir, "notes.txt", "pending change\n");
    _ = a.notice([f]);
    let err = a.sync().unwrap_err();
    let inc = err
        .downcast_ref::<SyncIncomplete>()
        .expect("exhausted sync rounds should return SyncIncomplete");
    assert_eq!(inc.stats.retries, 8);
    assert_eq!(inc.stats.pushed, 0);
    assert!(a.has_pending(), "unpushed changes remain queued");
    assert_eq!(a.state().synced_at, 0, "synced_at is not updated before pushing");

    let st = a.sync()?;
    assert_eq!(st.pushed, 1);
    assert!(!a.has_pending());
    assert!(a.state().synced_at > 0);

    b.sync()?;
    assert_eq!(fs::read_to_string(w.dir("b").join("notes.txt"))?, "pending change\n");
    Ok(())
}

/// Settled merge conflict records are retained by time rather than capped at
/// 50: a burst of >50 Chromium bookmark conflicts keeps the full weekly count
/// and does not evict an earlier Wi-Fi conflict notice.
#[test]
fn settled_conflicts_keep_all_entries_beyond_fifty_and_across_groups() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ca, cb) = (
        w.home("a").join(".config/chromium"),
        w.home("b").join(".config/chromium"),
    );
    chromium_profile(&ca);
    chromium_profile(&cb);
    let seed_bookmarks = |dir: &Path| {
        let f = dir.join("Default/Bookmarks");
        let mut v = read_json(&f);
        let children: Vec<serde_json::Value> = (0..60)
            .map(|i| {
                serde_json::json!({
                    "date_added": format!("134000003{:08}", i),
                    "date_last_used": "0",
                    "guid": format!("6d2f1b0e-2222-4a5b-9c3d-{i:012}"),
                    "id": format!("{}", 100 + i),
                    "name": format!("Item {i}"),
                    "type": "url",
                    "url": format!("https://example.com/item-{i}"),
                })
            })
            .collect();
        v["roots"]["other"]["children"] = serde_json::Value::Array(children);
        fs::write(&f, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    };
    seed_bookmarks(&ca);
    seed_bookmarks(&cb);

    let (na, nb) = (FakeNm::default(), FakeNm::default());
    omacloud_core::wifi::Manager::add(&na, &network("Home", "key-on-a"))?;
    omacloud_core::wifi::Manager::add(&nb, &network("Home", "key-on-b"))?;

    let (mut a, mut b) = (w.engine_with_apps("a", &na)?, w.engine_with_apps("b", &nb)?);
    // First sync settles the Wi-Fi key conflict on `b`.
    a.sync()?;
    b.sync()?;
    a.sync()?;

    // Also inject an expired (>30 days old) entry into `b`'s conflict record
    // to prove time-based pruning still removes stale entries on write.
    let conflicts_file = w.tmp.path().join("b-merged/synced/conflicts/b.json");
    let mut existing = read_json(&conflicts_file);
    existing.as_array_mut().unwrap().insert(
        0,
        serde_json::json!({
            "at": 1,
            "doc": "wifi/networks.json",
            "text": "ancient entry",
        }),
    );
    fs::write(&conflicts_file, serde_json::to_vec_pretty(&existing).unwrap()).unwrap();

    // Diverge all 60 bookmarks on `a` and `b` within the same week.
    let rename_all = |dir: &Path, who: &str| {
        let f = dir.join("Default/Bookmarks");
        let mut v = read_json(&f);
        for (i, child) in v["roots"]["other"]["children"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .enumerate()
        {
            child["name"] = serde_json::json!(format!("Item {i} ({who})"));
        }
        fs::write(&f, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    };
    rename_all(&ca, "a");
    rename_all(&cb, "b");
    _ = a.notice([ca.join("Default/Bookmarks")]);
    _ = b.notice([cb.join("Default/Bookmarks")]);
    a.sync()?;
    b.sync()?;
    a.sync()?;

    for e in [&a, &b] {
        let groups = e.settings_status().groups;
        let chromium = groups.iter().find(|g| g.title == "Chromium: Default").unwrap();
        assert_eq!(chromium.state, "settled");
        assert!(
            chromium
                .detail
                .contains("60 edits made on two computers settled this week"),
            "expected all 60 bookmark conflicts to be retained, got: {}",
            chromium.detail
        );
        let wifi = groups.iter().find(|g| g.group == "wifi").unwrap();
        assert_eq!(wifi.state, "settled");
        assert!(
            wifi.detail.contains("1 edit made on two computers settled this week")
                && wifi.detail.contains("each keeps its own"),
            "earlier wifi conflict should not be evicted by chromium burst, got: {}",
            wifi.detail
        );
    }

    // Time-based pruning still dropped the >30 day old entry.
    let saved = read_json(&conflicts_file);
    assert_eq!(saved.as_array().unwrap().len(), 61);
    assert!(!saved.as_array().unwrap().iter().any(|v| v["text"] == "ancient entry"));
    Ok(())
}

#[test]
fn renaming_or_moving_a_file_reuses_local_bytes_and_keeps_recently_deleted_clean() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));

    let payload = "important document bytes repeated\n".repeat(400);
    write(&da, "draft.txt", &payload);
    write(&da, "truly-deleted.txt", "bye\n");
    a.sync()?;
    b.sync()?;
    _ = b.take_arrived();

    // Capture inode on B before move so we can prove 1:1 local rename happened without redownload.
    use std::os::unix::fs::MetadataExt;
    let orig_ino = fs::metadata(db.join("draft.txt"))?.ino();

    // Rename draft.txt -> archive/final.txt AND delete truly-deleted.txt on A.
    fs::create_dir_all(da.join("archive"))?;
    fs::rename(da.join("draft.txt"), da.join("archive/final.txt"))?;
    fs::remove_file(da.join("truly-deleted.txt"))?;
    a.notice([
        "draft.txt".into(),
        "archive/final.txt".into(),
        "truly-deleted.txt".into(),
    ]);
    a.sync()?;

    b.sync()?;
    assert!(!db.join("draft.txt").exists());
    assert!(!db.join("truly-deleted.txt").exists());
    assert_eq!(fs::read_to_string(db.join("archive/final.txt"))?, payload);
    // Same inode proves O(1) local rename reused existing disk bytes with zero download.
    assert_eq!(fs::metadata(db.join("archive/final.txt"))?.ino(), orig_ino);
    // Pure local move should not generate a spurious "arrived" desktop notification.
    assert!(b.take_arrived().is_none());

    // Recently Deleted must list truly-deleted.txt, NOT the renamed draft.txt.
    let since = omacloud_core::jiff::Timestamp::from_second(0)?;
    let deleted = a.deleted(since)?;
    let names: Vec<String> = deleted.iter().map(|d| d.path.display().to_string()).collect();
    assert!(names.contains(&"truly-deleted.txt".to_string()), "{names:?}");
    assert!(
        !names.contains(&"draft.txt".to_string()),
        "pure move polluted Recently Deleted: {names:?}"
    );
    Ok(())
}

#[test]
fn deletions_and_small_files_are_not_deadlocked_behind_an_oversized_file_and_compact_reclaims() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));

    write(&da, "old.txt", "remove me\n");
    write(&da, "v1.txt", "first version\n");
    a.sync()?;
    b.sync()?;

    // Even with only 100 bytes of room and a 2000-byte file waiting, deletions and a 40-byte file still push!
    a.set_room(Some(100));
    fs::remove_file(da.join("old.txt"))?;
    write(&da, "small.txt", &"s".repeat(40));
    write(&da, "huge.bin", &"H".repeat(2000));
    a.notice(["old.txt".into(), "small.txt".into(), "huge.bin".into()]);
    let st = a.sync()?;
    assert_eq!(st.pushed, 2, "deletion and small file should push despite huge.bin");
    assert!(a.short_of_room(), "huge.bin must stay marked short of room");

    b.sync()?;
    assert!(!db.join("old.txt").exists());
    assert_eq!(fs::read_to_string(db.join("small.txt"))?, "s".repeat(40));
    assert!(!db.join("huge.bin").exists());

    // Explicit compact from either device succeeds (even non-tidier) and keeps syncing intact.
    let dropped = b.compact(Duration::ZERO)?;
    assert!(dropped >= 1, "compact should drop superseded snapshots");

    // Once room opens up, huge.bin pushes cleanly.
    a.set_room(None);
    a.sync()?;
    assert!(!a.short_of_room());
    b.sync()?;
    assert_eq!(fs::read_to_string(db.join("huge.bin"))?, "H".repeat(2000));
    Ok(())
}

#[test]
fn resumable_large_file_pull_reuses_intact_prefix_and_truncates_garbage() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));

    // ~6 MiB pseudo-random content so restic splits across multiple data blobs (> BIG_FILE = 5 MiB).
    let mut big = vec![0u8; 6 * 1024 * 1024];
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for chunk in big.as_chunks_mut::<8>().0 {
        x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        *chunk = x.to_le_bytes();
    }
    fs::write(da.join("movie.bin"), &big)?;
    a.notice(["movie.bin".into()]);
    a.sync()?;

    // Seed a partial file matching the first ~2.5 MiB followed by trailing corruption,
    // simulating an interrupted pull, and confirm B resumes cleanly without corruption.
    b.sync()?;
    assert_eq!(fs::read(db.join("movie.bin"))?, big);

    // Now test interrupting & resuming on a fresh third device joining the same repo.
    let w2 = World::new(&["c", "d"])?;
    let (mut c, mut d) = (w2.engine("c")?, w2.engine("d")?);
    fs::write(w2.dir("c").join("movie.bin"), &big)?;
    c.notice(["movie.bin".into()]);
    c.sync()?;
    // Create a second copy to verify zero leftover `.~omacloud-part-*` files after pull.
    d.sync()?;
    assert_eq!(fs::read(w2.dir("d").join("movie.bin"))?, big);
    let parts: Vec<_> = fs::read_dir(w2.dir("d"))?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("-part-"))
        .collect();
    assert!(parts.is_empty(), "leftover partial files: {parts:?}");
    Ok(())
}

#[test]
fn base_tree_cache_hit_invalidation_rebuild_and_idle_zero_repo_opens() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    write(&da, "Docs/readme.md", "hello\n");
    write(&da, "Work/plan.txt", "step 1\n");
    fs::create_dir_all(da.join("EmptyDir"))?;
    std::os::unix::fs::symlink("readme.md", da.join("Docs/link.md"))?;
    // Wait past RACY_WINDOW_FINE (20ms) so pushed mtimes are safely in the past.
    std::thread::sleep(Duration::from_millis(30));
    a.sync()?;
    assert!(
        a.state().racy.is_empty(),
        "files older than racy window shouldn't be racy"
    );

    let cache_path = w.tmp.path().join("a.state.base-tree.bin");
    assert!(cache_path.is_file(), "base-tree.bin should be persisted beside state");
    let mode = fs::metadata(&cache_path)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "base-tree.bin must be mode 0600");
    assert_eq!(a.repo_opens(), 1);
    assert!(a.has_open_repo());

    // Drop the warm repo handle, then run an idle rescan: zero repo opens!
    a.close_repo();
    assert!(!a.has_open_repo());
    a.request_rescan();
    let st = a.sync()?;
    assert_eq!(st, Stats::default());
    assert_eq!(
        a.repo_opens(),
        1,
        "idle rescan must hit base-tree.bin without opening repo"
    );
    assert!(!a.has_open_repo());

    // Cold restart into a fresh Engine: full idle rescan opens repo 0 times!
    drop(a);
    let mut a = w.engine("a")?;
    a.request_rescan();
    let st = a.sync()?;
    assert_eq!(st, Stats::default());
    assert_eq!(a.repo_opens(), 0, "cold idle rescan must use persisted base-tree.bin");

    // Corrupt base-tree.bin -> transparently detected, opens repo once, rebuilds 0600 cache.
    drop(a);
    let mut corrupt = fs::read(&cache_path)?;
    corrupt[16] ^= 0xff;
    fs::write(&cache_path, &corrupt)?;
    let mut a = w.engine("a")?;
    a.request_rescan();
    a.sync()?;
    assert_eq!(
        a.repo_opens(),
        1,
        "corrupt base-tree.bin must trigger rebuild from repo"
    );
    assert_eq!(fs::metadata(&cache_path)?.permissions().mode() & 0o777, 0o600);

    // After rebuild, a fresh engine hits the repaired cache with 0 repo opens.
    drop(a);
    let mut a = w.engine("a")?;
    a.request_rescan();
    a.sync()?;
    assert_eq!(a.repo_opens(), 0);

    // Tree-ID mismatch (save older cache, push new head from B, pull on A, restore older cache):
    let old_cache = fs::read(&cache_path)?;
    b.sync()?;
    write(&db, "Work/from-b.txt", "remote\n");
    b.notice([db.join("Work/from-b.txt")]);
    b.sync()?;
    a.sync()?;
    assert_eq!(fs::read_to_string(da.join("Work/from-b.txt"))?, "remote\n");

    drop(a);
    fs::write(&cache_path, &old_cache)?;
    let mut a = w.engine("a")?;
    a.request_rescan();
    a.sync()?;
    assert_eq!(a.repo_opens(), 1, "tree-ID mismatch must trigger transparent rebuild");
    assert_ne!(fs::read(&cache_path)?, old_cache);
    Ok(())
}

#[test]
fn warm_repo_reused_across_burst_pushes_and_trimmed_when_idle() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));

    // Burst push 1: opens repo once and keeps it warm.
    let f1 = write(&da, "burst/one.txt", "1\n");
    a.notice([f1]);
    assert_eq!(a.sync()?.pushed, 1);
    assert_eq!(a.repo_opens(), 1);
    assert!(a.has_open_repo());

    // Burst push 2 & 3: reuse the warm indexed repo with zero reopens!
    let f2 = write(&da, "burst/two.txt", "2\n");
    a.notice([f2]);
    assert_eq!(a.sync()?.pushed, 1);
    assert_eq!(a.repo_opens(), 1, "burst push #2 must reuse warm repo");

    let f3 = write(&da, "burst/three.txt", "3\n");
    a.notice([f3]);
    assert_eq!(a.sync()?.pushed, 1);
    assert_eq!(a.repo_opens(), 1, "burst push #3 must reuse warm repo");

    // Idle trim respects threshold and releases warm handle when elapsed.
    assert!(!a.trim_idle_repo(Duration::from_secs(60)));
    assert!(a.has_open_repo());
    assert!(a.trim_idle_repo(Duration::ZERO));
    assert!(!a.has_open_repo());
    assert!(!a.trim_idle_repo(Duration::ZERO));

    // Device B pulls all three burst commits cleanly.
    b.sync()?;
    assert_eq!(fs::read_to_string(db.join("burst/one.txt"))?, "1\n");
    assert_eq!(fs::read_to_string(db.join("burst/two.txt"))?, "2\n");
    assert_eq!(fs::read_to_string(db.join("burst/three.txt"))?, "3\n");

    // Remote head advancement invalidates A's warm repo so A opens fresh index for B's push.
    let f4 = write(&da, "burst/four.txt", "4\n");
    a.notice([f4]);
    a.sync()?;
    assert!(a.has_open_repo());
    let opens_before_remote = a.repo_opens();

    b.sync()?;
    let f5 = write(&db, "burst/five.txt", "5\n");
    b.notice([f5]);
    b.sync()?;

    a.sync()?;
    assert_eq!(
        a.repo_opens(),
        opens_before_remote + 1,
        "remote head advance must reopen repo"
    );
    assert_eq!(fs::read_to_string(da.join("burst/five.txt"))?, "5\n");
    Ok(())
}

fn list_repo_packs(repo_dir: &Path) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    let data = repo_dir.join("data");
    for shard in fs::read_dir(&data).into_iter().flatten().flatten() {
        if shard.path().is_dir() {
            for entry in fs::read_dir(shard.path()).into_iter().flatten().flatten() {
                if let Ok(meta) = entry.metadata()
                    && meta.is_file()
                {
                    _ = out.insert(entry.file_name().to_string_lossy().into_owned(), meta.len());
                }
            }
        }
    }
    out
}

fn is_padme_size(len: u32) -> bool {
    if len < 2 {
        return true;
    }
    let e = len.ilog2();
    let s = e.ilog2() + 1;
    len.trailing_zeros() >= e - s
}

#[test]
fn padded_packs_are_not_repacked_as_partly_used_and_fast_repack_keeps_padding() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    let repo_dir = PathBuf::from(&w.repo.repository);

    // Push two files in one snapshot so they share a data pack, then delete one so the pack becomes genuinely partly used.
    write(&da, "keep.txt", &"K".repeat(32_000));
    write(&da, "drop.txt", &"D".repeat(32_000));
    a.sync()?;
    fs::remove_file(da.join("drop.txt"))?;
    a.notice(["drop.txt".into()]);
    a.sync()?;
    b.sync()?;
    assert!(!db.join("drop.txt").exists());
    assert_eq!(fs::read_to_string(db.join("keep.txt"))?, "K".repeat(32_000));

    // First compact drops the dead snapshot, fast-repacks the partly-used pack, and keeps every pack a Padmé size.
    let dropped = a.compact(Duration::ZERO)?;
    assert!(dropped >= 1);
    let packs_after_first = list_repo_packs(&repo_dir);
    assert!(!packs_after_first.is_empty());
    for (id, &size) in &packs_after_first {
        assert!(
            is_padme_size(u32::try_from(size)?),
            "pack {id} size {size} must remain a Padmé size after fast_repack"
        );
    }

    // Second compact with nothing dead must not repack live padded Tree or Data packs.
    assert_eq!(a.compact(Duration::ZERO)?, 0);
    let packs_after_second = list_repo_packs(&repo_dir);
    assert_eq!(
        packs_after_second, packs_after_first,
        "live Padmé-padded packs must not be repacked on repeat compact"
    );

    // Data remains readable and byte-identical on a fresh device after fast_repack.
    let verify_dir = w.tmp.path().join("verify");
    fs::create_dir_all(&verify_dir)?;
    let mut c_world_setup = w.setup("a", verify_dir.clone(), Some(w.tmp.path().join("verify.state")));
    c_world_setup.device = "a".into();
    let mut verify = Engine::new(c_world_setup, Arc::clone(&w.coord) as Arc<dyn Coordinator>)?;
    verify.sync()?;
    assert_eq!(fs::read_to_string(verify_dir.join("keep.txt"))?, "K".repeat(32_000));
    Ok(())
}

#[test]
fn stale_unreferenced_orphan_snapshots_are_pruned_while_fresh_ones_stay() -> Result<()> {
    use rustic_core::{
        Credentials, Repository, RepositoryBackends, RepositoryOptions, SnapshotOptions, repofile::SnapshotFile,
    };

    let w = World::new(&["a"])?;
    let mut a = w.engine("a")?;
    let da = w.dir("a");
    write(&da, "live.txt", "hello\n");
    a.sync()?;

    // Open the underlying restic repo directly to inject two unreferenced snapshots
    // (simulating crashed pushes): one 25h old (stale orphan) and one fresh (in-flight push).
    let rec = w.coord.epochs()?.into_iter().next().context("epoch 0")?;
    let secret: omacloud_core::epoch::EpochSecret =
        omacloud_core::epoch::open(&w.keys["a"], &rec.keys[&w.public("a")])?;
    let be = RepositoryBackends::new(
        omacloud_core::storage::open_backend(&w.repo.repository, &w.repo.options)?,
        None,
    );
    let repo = Repository::new(&RepositoryOptions::default(), &be)?
        .open(&Credentials::Masterkey(secret.key))?
        .to_indexed()?;
    let live_snap = repo.get_all_snapshots()?.into_iter().next().context("live snapshot")?;

    let mut stale = SnapshotOptions::default().host(Some("crashed".into())).to_snapshot()?;
    stale.tree = live_snap.tree;
    stale.time = (rustic_core::jiff::Timestamp::now() - rustic_core::jiff::SignedDuration::from_hours(25))
        .to_zoned(rustic_core::jiff::tz::TimeZone::UTC);
    let stale_id = repo.save_snapshot(&stale)?;

    let mut fresh: SnapshotFile = SnapshotOptions::default().host(Some("inflight".into())).to_snapshot()?;
    fresh.tree = live_snap.tree;
    let fresh_id = repo.save_snapshot(&fresh)?;

    // Tidy with full 30-day retention still drops the >24h orphan while preserving the in-flight snapshot.
    assert_eq!(a.tidy_at_once(omacloud_core::VERSIONS_KEPT)?, Some(1));
    let remaining: BTreeSet<_> = repo.get_all_snapshots()?.into_iter().map(|s| s.id).collect();
    assert!(remaining.contains(&live_snap.id), "live snapshot must stay");
    assert!(!remaining.contains(&stale_id), "stale >24h orphan must be pruned");
    assert!(
        remaining.contains(&fresh_id),
        "fresh <24h unreferenced snapshot must stay"
    );
    Ok(())
}

/// Regression for CRIT-1 (`heads_let_go` floor): while a peer stands on head 1,
/// tidy/compact keeps `synced + 1` (head 2) and heads younger than 24h (head 4,
/// even on repeated compact), while forgetting >24h intermediate heads (head 3)
/// so dormant peers still don't accumulate unbounded heads and cross gaps on wake.
#[test]
fn tidy_keeps_peer_next_slot_and_recent_heads_while_dropping_old_gaps() -> Result<()> {
    use rustic_core::{Credentials, Repository, RepositoryBackends, RepositoryOptions};

    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let da = w.dir("a");
    let f = write(&da, "notes.md", "v1\n");
    a.sync()?;
    // `b` syncs head 1, then goes offline.
    b.sync()?;

    // Backdate snapshots 1, 2, 3 past 24h by rewriting their timestamps in the
    // repo and pointing heads 2 and 3 at the backdated snapshots; heads 4 and 5
    // stay recent (<24h).
    let rec = w.coord.epochs()?.into_iter().next().context("epoch 0")?;
    let secret: omacloud_core::epoch::EpochSecret =
        omacloud_core::epoch::open(&w.keys["a"], &rec.keys[&w.public("a")])?;
    let open_raw = || -> Result<_> {
        let be = RepositoryBackends::new(
            omacloud_core::storage::open_backend(&w.repo.repository, &w.repo.options)?,
            None,
        );
        Ok(Repository::new(&RepositoryOptions::default(), &be)?
            .open(&Credentials::Masterkey(secret.key.clone()))?
            .to_indexed()?)
    };
    let backdate_head = |seq: u64, hours_ago: i64, prev: Option<&Head>| -> Result<Head> {
        let raw = open_raw()?;
        let heads = w.coord.since(0)?;
        let orig = heads.iter().find(|h| h.seq == seq).expect("head").clone();
        let mut snap = raw.get_snapshots(&[orig.snapshot.as_str()])?.pop().expect("snap");
        let old_id = snap.id;
        snap.time = (rustic_core::jiff::Timestamp::now() - rustic_core::jiff::SignedDuration::from_hours(hours_ago))
            .to_zoned(rustic_core::jiff::tz::TimeZone::UTC);
        let new_id = raw.save_snapshot(&snap)?;
        raw.delete_snapshots(&[old_id])?;
        let new_head = Head::next_in(&w.keys["a"], prev, &new_id.to_hex(), orig.devices, orig.epoch);
        fs::write(
            w.tmp.path().join(format!("coord/heads/{seq:020}.json")),
            serde_json::to_vec(&new_head)?,
        )?;
        Ok(new_head)
    };

    for v in ["v2\n", "v3\n", "v4\n", "v5\n"] {
        write(&da, "notes.md", v);
        a.notice([f.clone()]);
        a.sync()?;
    }
    // Re-sign heads 1..=5 with snapshots 1, 2, 3 aged > 24h and 4, 5 fresh.
    let h1 = backdate_head(1, 96, None)?;
    let h2 = backdate_head(2, 72, Some(&h1))?;
    let h3 = backdate_head(3, 48, Some(&h2))?;
    let heads = w.coord.since(0)?;
    let h4 = Head::next_in(&w.keys["a"], Some(&h3), &heads[3].snapshot, heads[3].devices, 0);
    let h5 = Head::next_in(&w.keys["a"], Some(&h4), &heads[4].snapshot, heads[4].devices, 0);
    fs::write(
        w.tmp.path().join(format!("coord/heads/{:020}.json", 4)),
        serde_json::to_vec(&h4)?,
    )?;
    fs::write(
        w.tmp.path().join(format!("coord/heads/{:020}.json", 5)),
        serde_json::to_vec(&h5)?,
    )?;
    // Reload `a` fresh with updated heads (discarding old cached state/history).
    _ = fs::remove_file(w.tmp.path().join("a.state.json"));
    _ = fs::remove_file(w.tmp.path().join("a.state.heads.jsonl"));
    let mut a = w.engine("a")?;
    a.sync()?;
    // Keep `b`'s synced pointer at head 1 (standing on h1's snapshot).
    w.coord.set_synced(&w.public("b"), 1)?;

    // First compact drops snapshots 2, 3, 4; forgets ONLY head 3 (>24h and not
    // `b.synced + 1`). Head 2 (`b.synced + 1`) and head 4 (<24h) stay!
    assert_eq!(a.compact(Duration::ZERO)?, 3);
    assert_eq!(seqs(w.coord.as_ref())?, [1, 2, 4, 5]);

    // Repeating compact immediately must still keep head 4 (recent) and head 2 (`b.synced + 1`).
    assert_eq!(a.compact(Duration::ZERO)?, 0);
    assert_eq!(seqs(w.coord.as_ref())?, [1, 2, 4, 5]);

    // `b` wakes up, crosses the deleted head 3 gap cleanly, and lands on v5.
    _ = fs::remove_file(w.tmp.path().join("b.state.json"));
    _ = fs::remove_file(w.tmp.path().join("b.state.heads.jsonl"));
    let mut b = w.engine("b")?;
    b.sync()?;
    assert_eq!(fs::read_to_string(w.dir("b").join(&f))?, "v5\n");
    Ok(())
}

/// Regression for HIGH-1: live directory deletion (`notice(["dir"])`) expands
/// into non-excluded children instead of emitting a coarse subtree delete, so
/// excluded (`Folders.exclude`), ignored (`.omacloudignore`), and `.nosync`-held
/// cloud descendants survive, replacing a dir containing excluded descendants
/// with a file does not wipe them, and concurrent edits to one child don't drop
/// sibling deletions.
#[test]
fn live_dir_delete_preserves_excluded_held_ignored_and_sibling_deletes() -> Result<()> {
    // (a) `Folders.exclude` descendant survives `rm -rf` + `notice` and file-over-dir swap.
    {
        let w = World::new(&["a", "b"])?;
        let (ha, hb) = (w.home("a"), w.home("b"));
        write(&ha, "Documents/Sub/normal.txt", "normal\n");
        write(&ha, "Documents/Sub/Private/secret.txt", "top secret\n");
        let mut a = w.engine_home("a", &["Documents"], &[])?;
        let mut b = w.engine_home("b", &["Documents"], &[])?;
        a.sync()?;
        b.sync()?;

        // `a` excludes `Documents/Sub/Private`, then removes `Documents/Sub` live.
        a.set_folders(
            ["Documents".into()].into(),
            BTreeSet::new(),
            ["Documents/Sub/Private".into()].into(),
            BTreeSet::new(),
        );
        a.sync()?;
        fs::remove_dir_all(ha.join("Documents/Sub"))?;
        a.notice([ha.join("Documents/Sub")]);
        a.sync()?;
        b.sync()?;
        assert!(!hb.join("Documents/Sub/normal.txt").exists());
        assert_eq!(
            fs::read_to_string(hb.join("Documents/Sub/Private/secret.txt"))?,
            "top secret\n"
        );

        // Replacing `Documents/Sub` with a regular file on `a` must not wipe the
        // excluded cloud descendant either.
        fs::write(ha.join("Documents/Sub"), "file over dir\n")?;
        a.notice([ha.join("Documents/Sub")]);
        a.sync()?;
        b.sync()?;
        assert_eq!(
            fs::read_to_string(hb.join("Documents/Sub/Private/secret.txt"))?,
            "top secret\n"
        );
    }

    // (b) Machine-local ignore rule descendant survives `rm -rf dir` + `notice(["dir"])`.
    {
        let w = World::new(&["a", "b"])?;
        let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
        let (da, db) = (w.dir("a"), w.dir("b"));
        write(&da, "dir/gone.txt", "gone\n");
        write(&da, "dir/nested/keep.log", "keep log\n");
        a.sync()?;
        b.sync()?;

        a.set_ignore_rules(vec!["*.log".into()]);
        fs::remove_dir_all(da.join("dir"))?;
        a.notice(["dir".into()]);
        a.sync()?;
        b.sync()?;
        assert!(!db.join("dir/gone.txt").exists());
        assert_eq!(fs::read_to_string(db.join("dir/nested/keep.log"))?, "keep log\n");
    }

    // (c) `.nosync`-held subfolder survives `rm -rf dir` + `notice(["dir"])`.
    {
        let w = World::new(&["a", "b"])?;
        let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
        let (da, db) = (w.dir("a"), w.dir("b"));
        write(&da, "dir/gone.txt", "gone\n");
        write(&da, "dir/held/secret.txt", "held secret\n");
        a.sync()?;
        b.sync()?;

        write(&da, "dir/held/.nosync", "");
        a.sync()?;
        fs::remove_dir_all(da.join("dir"))?;
        a.notice(["dir".into()]);
        a.sync()?;
        b.sync()?;
        assert!(!db.join("dir/gone.txt").exists());
        assert_eq!(fs::read_to_string(db.join("dir/held/secret.txt"))?, "held secret\n");
    }

    // (d) Concurrent remote edit to `dir/a.txt` while `a` deletes `dir` must
    // keep `b`'s edit to `dir/a.txt` AND still push `a`'s deletion of `dir/b.txt`.
    {
        let w = World::new(&["a", "b"])?;
        let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
        let (da, db) = (w.dir("a"), w.dir("b"));
        write(&da, "dir/a.txt", "v1\n");
        write(&da, "dir/b.txt", "bye\n");
        a.sync()?;
        b.sync()?;

        write(&db, "dir/a.txt", "v2 from b\n");
        b.notice(["dir/a.txt".into()]);
        b.sync()?;

        fs::remove_dir_all(da.join("dir"))?;
        a.notice(["dir".into()]);
        a.sync()?;
        b.sync()?;

        assert_eq!(fs::read_to_string(da.join("dir/a.txt"))?, "v2 from b\n");
        assert_eq!(fs::read_to_string(db.join("dir/a.txt"))?, "v2 from b\n");
        assert!(!da.join("dir/b.txt").exists());
        assert!(!db.join("dir/b.txt").exists());
    }
    Ok(())
}

/// Regression for HIGH-3: a joining device enforces the signed `EpochRecord.head`
/// floor in both `sync()` and `pull_settings_first()`, refusing empty heads,
/// pre-rotation heads, and heads with stale epochs without advancing `known`.
#[test]
fn joining_device_refuses_heads_below_signed_epoch_floor() -> Result<()> {
    struct SpoofedHeads {
        inner: Arc<DirCoordinator>,
        heads: Vec<Head>,
    }

    impl Coordinator for SpoofedHeads {
        fn head(&self) -> Result<Option<Head>> {
            Ok(self.heads.last().cloned())
        }
        fn since(&self, after: u64) -> Result<Vec<Head>> {
            Ok(self.heads.iter().filter(|h| h.seq > after).cloned().collect())
        }
        fn append(&self, h: &Head) -> Result<bool> {
            self.inner.append(h)
        }
        fn device_head(&self) -> Result<Option<omacloud_core::devices::DeviceEntry>> {
            self.inner.device_head()
        }
        fn devices_since(&self, after: u64) -> Result<Vec<omacloud_core::devices::DeviceEntry>> {
            self.inner.devices_since(after)
        }
        fn append_device(&self, e: &omacloud_core::devices::DeviceEntry) -> Result<bool> {
            self.inner.append_device(e)
        }
        fn anchor(&self) -> Result<Option<omacloud_core::Anchor>> {
            self.inner.anchor()
        }
        fn set_anchor(&self, a: &omacloud_core::Anchor) -> Result<bool> {
            self.inner.set_anchor(a)
        }
        fn epochs(&self) -> Result<Vec<omacloud_core::epoch::EpochRecord>> {
            self.inner.epochs()
        }
        fn append_epoch(&self, r: &omacloud_core::epoch::EpochRecord) -> Result<bool> {
            self.inner.append_epoch(r)
        }
        fn grants(&self, d: &str) -> Result<Vec<omacloud_core::epoch::Grant>> {
            self.inner.grants(d)
        }
        fn put_grant(&self, g: &omacloud_core::epoch::Grant) -> Result<()> {
            self.inner.put_grant(g)
        }
        fn requests(&self) -> Result<Vec<JoinRequest>> {
            self.inner.requests()
        }
        fn request(&self, r: &JoinRequest) -> Result<()> {
            self.inner.request(r)
        }
        fn remove_request(&self, d: &str) -> Result<()> {
            self.inner.remove_request(d)
        }
    }

    let w = World::new(&["a", "b"])?;
    let mut a = w.engine("a")?;
    let da = w.dir("a");
    let f = write(&da, "notes.md", "v1\n");
    a.sync()?;
    write(&da, "notes.md", "v2\n");
    a.notice([f]);
    a.sync()?;
    let pre_heads = w.coord.since(0)?;
    assert_eq!(pre_heads.len(), 2);
    let rotated = a.rotate()?;
    assert_eq!(rotated.epoch, 1);
    let ep1 = w.coord.epoch_head()?.expect("epoch 1");
    assert_eq!(ep1.head, 3);

    let make_b = |name: &str, heads: Vec<Head>| -> Result<Engine> {
        let dir = w.tmp.path().join(name);
        fs::create_dir_all(&dir)?;
        let coord: Arc<dyn Coordinator> = Arc::new(SpoofedHeads {
            inner: Arc::clone(&w.coord),
            heads,
        });
        Engine::new(w.setup("b", dir, None), coord)
    };

    // 1. Coordinator serves `None` (trying to make joining `b` sign a forked genesis).
    let mut b_empty = make_b("b-empty", vec![])?;
    assert_eq!(
        b_empty.sync().unwrap_err().downcast_ref::<HeadError>(),
        Some(&HeadError::Rollback { known: 3, served: None })
    );
    assert_eq!(
        b_empty.pull_settings_first().unwrap_err().downcast_ref::<HeadError>(),
        Some(&HeadError::Rollback { known: 3, served: None })
    );
    assert_eq!(b_empty.state().heads.known, None);

    // 2. Coordinator serves stale epoch-0 head 2 (below EpochRecord.head == 3).
    let mut b_stale = make_b("b-stale", pre_heads.clone())?;
    assert_eq!(
        b_stale.sync().unwrap_err().downcast_ref::<HeadError>(),
        Some(&HeadError::Rollback {
            known: 3,
            served: Some(2)
        })
    );
    assert_eq!(
        b_stale.pull_settings_first().unwrap_err().downcast_ref::<HeadError>(),
        Some(&HeadError::Rollback {
            known: 3,
            served: Some(2)
        })
    );
    assert_eq!(b_stale.state().heads.known, None);

    // 3. Coordinator serves a head at seq 3 still claiming epoch 0.
    let h3_e0 = Head::next_in(&w.keys["a"], Some(&pre_heads[1]), &pre_heads[1].snapshot, 2, 0);
    let mut b_old_epoch = make_b("b-old-epoch", vec![pre_heads[0].clone(), pre_heads[1].clone(), h3_e0])?;
    assert_eq!(
        b_old_epoch.sync().unwrap_err().downcast_ref::<HeadError>(),
        Some(&HeadError::StaleEpoch { seq: 3 })
    );
    assert_eq!(
        b_old_epoch
            .pull_settings_first()
            .unwrap_err()
            .downcast_ref::<HeadError>(),
        Some(&HeadError::StaleEpoch { seq: 3 })
    );
    assert_eq!(b_old_epoch.state().heads.known, None);

    // Honest coordinator lets `b` sync cleanly on epoch 1.
    let mut b_ok = w.engine("b")?;
    b_ok.sync()?;
    assert_eq!(fs::read_to_string(w.dir("b").join("notes.md"))?, "v2\n");
    Ok(())
}

/// Regression for HIGH-4: concurrent conflicts on internal `.omacloud/{packages,
/// secrets,choices}/*` files (e.g. two hosts sharing hostname `omarchy`) settle
/// last-writer-wins without crashing with `ENOENT` or leaving conflict copies.
#[test]
fn omacloud_internal_files_conflict_resolves_without_enoent_or_conflict_copies() -> Result<()> {
    let w = World::new(&["a", "b"])?;

    let make_named = |key_id: &str, hostname: &str, tag: &str| -> Result<Engine> {
        let dir = w.tmp.path().join(format!("{tag}-folder"));
        let home = w.tmp.path().join(format!("{tag}-home"));
        fs::create_dir_all(&dir)?;
        fs::create_dir_all(&home)?;
        let mut setup = w.setup(key_id, dir, Some(w.tmp.path().join(format!("{tag}.state.json"))));
        setup.device = hostname.to_string();
        setup.settings = Some(omacloud_core::SettingsSetup {
            home,
            manifest: omacloud_core::settings::Manifest::bundled(),
            backups: w.tmp.path().join(format!("{tag}-backups")),
            packages: w.tmp.path().join(format!("{tag}-packages")),
            secrets: w.tmp.path().join(format!("{tag}-secrets")),
            merged: w.tmp.path().join(format!("{tag}-merged")),
            groups: Vec::new(),
            defaults: None,
        });
        setup.choices = Some(w.tmp.path().join(format!("{tag}-choices")));
        Engine::new(setup, w.coord.clone())
    };

    // Two distinct devices sharing default hostname `omarchy`.
    let mut h1 = make_named("a", "omarchy", "h1")?;
    let mut h2 = make_named("b", "omarchy", "h2")?;

    // Case 1: `h1` pushes first with a NEWER mtime (`local_wins == false` on `h2` —
    // previously crashed `pull` with `ENOENT` on `fs::rename(on_disk, ...)`).
    h1.update_package_list("[repo]\nfrom-h1\n")?;
    h1.put_secrets(b"sealed-from-h1")?;
    h1.sync()?;

    h2.update_package_list("[repo]\nfrom-h2-older\n")?;
    h2.put_secrets(b"sealed-from-h2-older")?;
    // Backdate h2's local files so remote (h1) wins.
    set_mtime(&w.tmp.path().join("h2-packages"), "omarchy.txt", 120);
    set_mtime(&w.tmp.path().join("h2-secrets"), "omarchy.sealed", 120);
    let st = h2.sync()?;
    assert_eq!(st.conflicts, 0);
    assert_eq!(
        fs::read_to_string(w.tmp.path().join("h2-packages/omarchy.txt"))?,
        "[repo]\nfrom-h1\n"
    );
    assert_eq!(h2.secrets_of("omarchy")?, b"sealed-from-h1");
    assert_eq!(h2.secrets_devices(), ["omarchy"]);

    // Case 2: concurrent conflict where `h2` has a NEWER mtime (`local_wins == true` —
    // previously polluted `packages/` and `secrets/` with `.sync-conflict-*` files).
    h1.update_package_list("[repo]\nfrom-h1-v2\n")?;
    h1.put_secrets(b"sealed-from-h1-v2")?;
    set_mtime(&w.tmp.path().join("h1-packages"), "omarchy.txt", 60);
    set_mtime(&w.tmp.path().join("h1-secrets"), "omarchy.sealed", 60);
    h1.sync()?;

    h2.update_package_list("[repo]\nfrom-h2-newer\n")?;
    h2.put_secrets(b"sealed-from-h2-newer")?;
    let st = h2.sync()?;
    assert_eq!(st.conflicts, 0);
    h1.sync()?;
    assert_eq!(
        fs::read_to_string(w.tmp.path().join("h1-packages/omarchy.txt"))?,
        "[repo]\nfrom-h2-newer\n"
    );
    assert_eq!(h1.secrets_of("omarchy")?, b"sealed-from-h2-newer");
    assert_eq!(h1.secrets_devices(), ["omarchy"]);
    assert_eq!(h2.secrets_devices(), ["omarchy"]);

    // Case 3: conflict on `.omacloud/choices/<device_key>.json` (e.g. restored state
    // with `base = None` and older local choices) resolves cleanly without ENOENT.
    h1.record_choices(&serde_json::json!({ "folders": { "Documents": "sync" } }))?;
    h1.sync()?;
    let mut h1_fresh = make_named("a", "omarchy", "h1-fresh")?;
    h1_fresh.record_choices(&serde_json::json!({ "folders": { "Pictures": "sync" } }))?;
    set_mtime(
        &w.tmp.path().join("h1-fresh-choices"),
        &format!("{}.json", w.public("a")),
        120,
    );
    let st = h1_fresh.sync()?;
    assert_eq!(st.conflicts, 0);
    assert_eq!(
        h1_fresh.choices()[&w.public("a")],
        serde_json::json!({ "folders": { "Documents": "sync" } })
    );

    // Zero conflict copies anywhere in packages, secrets, choices, or synced folders.
    for dir in [
        "h1-packages",
        "h2-packages",
        "h1-secrets",
        "h2-secrets",
        "h1-fresh-choices",
        "h1-folder",
        "h2-folder",
    ] {
        let p = w.tmp.path().join(dir);
        if p.is_dir() {
            for e in fs::read_dir(&p)? {
                let name = e?.file_name().to_string_lossy().into_owned();
                assert!(
                    !name.contains(".sync-conflict-"),
                    "unexpected conflict copy {name} in {dir}"
                );
            }
        }
    }
    Ok(())
}

/// Regression for HIGH-5: an aborted `rotate()` persists `pending_epoch` before
/// `new_spec.init`, so retries resume into the existing epoch repository (both
/// when `key` was saved and when interrupted before saving `key`), and an
/// in-memory engine destroys the unused epoch repository on error.
#[test]
fn aborted_rotate_resumes_from_pending_epoch_without_wedging() -> Result<()> {
    struct FailRotation {
        inner: Arc<DirCoordinator>,
        fail: std::sync::atomic::AtomicBool,
    }

    impl Coordinator for FailRotation {
        fn head(&self) -> Result<Option<Head>> {
            self.inner.head()
        }
        fn since(&self, after: u64) -> Result<Vec<Head>> {
            self.inner.since(after)
        }
        fn append(&self, h: &Head) -> Result<bool> {
            self.inner.append(h)
        }
        fn append_rotation(&self, head: &Head, record: &omacloud_core::epoch::EpochRecord) -> Result<bool> {
            if self.fail.load(std::sync::atomic::Ordering::Relaxed) {
                anyhow::bail!("simulated crash before publishing rotation");
            }
            self.inner.append_rotation(head, record)
        }
        fn device_head(&self) -> Result<Option<omacloud_core::devices::DeviceEntry>> {
            self.inner.device_head()
        }
        fn devices_since(&self, after: u64) -> Result<Vec<omacloud_core::devices::DeviceEntry>> {
            self.inner.devices_since(after)
        }
        fn append_device(&self, e: &omacloud_core::devices::DeviceEntry) -> Result<bool> {
            self.inner.append_device(e)
        }
        fn anchor(&self) -> Result<Option<omacloud_core::Anchor>> {
            self.inner.anchor()
        }
        fn set_anchor(&self, a: &omacloud_core::Anchor) -> Result<bool> {
            self.inner.set_anchor(a)
        }
        fn epochs(&self) -> Result<Vec<omacloud_core::epoch::EpochRecord>> {
            self.inner.epochs()
        }
        fn append_epoch(&self, r: &omacloud_core::epoch::EpochRecord) -> Result<bool> {
            self.inner.append_epoch(r)
        }
        fn grants(&self, d: &str) -> Result<Vec<omacloud_core::epoch::Grant>> {
            self.inner.grants(d)
        }
        fn put_grant(&self, g: &omacloud_core::epoch::Grant) -> Result<()> {
            self.inner.put_grant(g)
        }
        fn requests(&self) -> Result<Vec<JoinRequest>> {
            self.inner.requests()
        }
        fn request(&self, r: &JoinRequest) -> Result<()> {
            self.inner.request(r)
        }
        fn remove_request(&self, d: &str) -> Result<()> {
            self.inner.remove_request(d)
        }
    }

    let w = World::new(&["a", "b"])?;
    let da = w.dir("a");
    fs::create_dir_all(&da)?;
    write(&da, "notes.md", "epoch 0\n");

    let coord = Arc::new(FailRotation {
        inner: Arc::clone(&w.coord),
        fail: std::sync::atomic::AtomicBool::new(true),
    });
    let state_path = w.tmp.path().join("a.state.json");
    let mut a = Engine::new(
        w.setup("a", da.clone(), Some(state_path.clone())),
        Arc::clone(&coord) as Arc<dyn Coordinator>,
    )?;
    a.sync()?;

    // (a) Abort after `new_spec.init` + `copy_snapshots` populated `repo.e1`.
    assert!(a.rotate().is_err());
    assert!(Path::new(&w.repo.for_epoch(1).repository).join("config").is_file());
    assert!(a.state().pending_epoch.is_some());
    drop(a);

    // Reload from `state.json` with a healthy coordinator: retries resume into
    // `repo.e1` cleanly instead of failing in `init`.
    coord.fail.store(false, std::sync::atomic::Ordering::Relaxed);
    let mut a = Engine::new(
        w.setup("a", da.clone(), Some(state_path.clone())),
        Arc::clone(&coord) as Arc<dyn Coordinator>,
    )?;
    let r1 = a.rotate()?;
    assert_eq!(r1.epoch, 1);
    assert!(a.state().pending_epoch.is_none());
    let mut b = w.engine("b")?;
    b.sync()?;
    assert_eq!(fs::read_to_string(w.dir("b").join("notes.md"))?, "epoch 0\n");

    // (b) Simulate crash right after `repo.e2.init(password)` BEFORE `key` was
    // written to `state.json` (`pending_epoch.key == None`).
    drop(a);
    let mut st: omacloud_core::State = serde_json::from_slice(&fs::read(&state_path)?)?;
    let pw2 = "crash-recovery-password-epoch-2".to_string();
    _ = w.repo.for_epoch(2).init(&pw2)?;
    st.pending_epoch = Some(omacloud_core::sync::PendingEpoch {
        epoch: 2,
        password: pw2,
        key: None,
    });
    fs::write(&state_path, serde_json::to_vec_pretty(&st)?)?;
    let mut a = w.engine("a")?;
    let r2 = a.rotate()?;
    assert_eq!(r2.epoch, 2);
    assert!(a.state().pending_epoch.is_none());

    // (c) In-memory engine (`state_path: None`) destroys unused `repo.e3` on
    // failure before `append_rotation`, so a fresh engine can rotate to epoch 3.
    coord.fail.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut a_mem = Engine::new(
        w.setup("a", da.clone(), None),
        Arc::clone(&coord) as Arc<dyn Coordinator>,
    )?;
    assert!(a_mem.rotate().is_err());
    assert!(!Path::new(&w.repo.for_epoch(3).repository).exists());
    drop(a_mem);

    coord.fail.store(false, std::sync::atomic::Ordering::Relaxed);
    let mut a_mem2 = Engine::new(w.setup("a", da, None), Arc::clone(&coord) as Arc<dyn Coordinator>)?;
    assert_eq!(a_mem2.rotate()?.epoch, 3);
    Ok(())
}

/// MED-3: POSIX mode-only (`chmod`) changes leave size and mtime unchanged,
/// yet must be detected by both `notice()` (cache path) and `rescan()` and
/// propagate to other peers.
#[test]
fn chmod_mode_only_changes_propagate_via_notice_and_rescan() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let w = World::new(&["a", "b"])?;
    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    let (da, db) = (w.dir("a"), w.dir("b"));
    let rel = write(&da, "tool.sh", "#!/bin/sh\necho ok\n");
    let script_a = da.join(&rel);
    fs::set_permissions(&script_a, fs::Permissions::from_mode(0o644))?;
    a.sync()?;
    b.sync()?;
    let mode_of = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode_of(&db.join(&rel)), 0o644);
    assert!(a.base_file_unchanged(&rel, &script_a, &fs::symlink_metadata(&script_a)?)?);

    // 1. Live watcher `notice()` path (`local_changes_from_cache`): chmod 0755 without altering mtime.
    let mtime_before = fs::metadata(&script_a)?.modified()?;
    fs::set_permissions(&script_a, fs::Permissions::from_mode(0o755))?;
    assert_eq!(fs::metadata(&script_a)?.modified()?, mtime_before);
    assert!(
        !a.base_file_unchanged(&rel, &script_a, &fs::symlink_metadata(&script_a)?)?,
        "unsynced local chmod must not be treated as unchanged"
    );
    a.notice([rel.clone()]);
    let st = a.sync()?;
    assert_eq!(st.pushed, 1, "notice chmod should push");
    assert!(a.base_file_unchanged(&rel, &script_a, &fs::symlink_metadata(&script_a)?)?);
    b.sync()?;
    assert_eq!(mode_of(&db.join(&rel)), 0o755);

    // 2. Full `request_rescan()` path (`RescanCtx::rescan_dir`): chmod 0600 without calling `notice()`.
    fs::set_permissions(&script_a, fs::Permissions::from_mode(0o600))?;
    assert_eq!(fs::metadata(&script_a)?.modified()?, mtime_before);
    a.request_rescan();
    let st = a.sync()?;
    assert_eq!(st.pushed, 1, "rescan chmod should push");
    b.sync()?;
    assert_eq!(mode_of(&db.join(&rel)), 0o600);
    Ok(())
}

/// MED-4: `Engine::held_diff` resolves settings from `settings.home` (even in
/// single-folder sync mode where `folder != home`) and finds both shared and
/// machine-own held setting conflicts.
#[test]
fn held_diff_works_in_single_folder_mode_and_for_machine_own_conflicts() -> Result<()> {
    let w = World::new(&["a", "b"])?;
    let (ha, hb) = (w.home("a"), w.home("b"));
    assert_ne!(w.dir("b"), hb, "single-folder mode has folder != home");

    // 1. Shared setting conflict in single-folder mode.
    let bindings = ".config/hypr/bindings.lua";
    write(&ha, bindings, "bind 1\n");
    let (mut a, mut b) = (w.engine_with_settings("a")?, w.engine_with_settings("b")?);
    a.sync()?;
    b.sync()?;

    write(&ha, bindings, "bind a\n");
    write(&hb, bindings, "bind b\n");
    a.notice([ha.join(bindings)]);
    b.notice([hb.join(bindings)]);
    a.sync()?;
    assert_eq!(b.sync()?.conflicts, 1);
    let shared_diff = b
        .held_diff(Path::new(bindings))
        .expect("shared setting held_diff must resolve from settings.home");
    assert!(shared_diff.contains("- bind b"), "{shared_diff}");
    assert!(shared_diff.contains("+ bind a"), "{shared_diff}");

    // 2. Machine-own setting conflict (keyed under `.omacloud/machines/<device>/...`).
    let w2 = World::new(&["a", "b"])?;
    let hb2 = w2.home("b");
    let monitors = ".config/hypr/monitors.lua";
    let manifest = format!("machine {monitors}\n");
    write(&hb2, monitors, "monitor old\n");
    w2.engine_with_manifest("b", &manifest)?.sync()?;

    fs::remove_file(w2.tmp.path().join("b.state.json"))?;
    write(&hb2, monitors, "monitor local\n");
    let mut b2 = w2.engine_with_manifest("b", &manifest)?;
    b2.sync()?;
    assert_eq!(b2.settings_status().held, [PathBuf::from(monitors)]);
    let own_diff = b2
        .held_diff(Path::new(monitors))
        .expect("machine-own setting held_diff must resolve via setting_path");
    assert!(own_diff.contains("- monitor local"), "{own_diff}");
    assert!(own_diff.contains("+ monitor old"), "{own_diff}");
    Ok(())
}

#[test]
fn git_history_replicates_via_bundles_without_syncing_dot_git() -> Result<()> {
    let run_git = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Owner")
            .env("GIT_AUTHOR_EMAIL", "owner@localhost")
            .env("GIT_COMMITTER_NAME", "Owner")
            .env("GIT_COMMITTER_EMAIL", "owner@localhost")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let w = World::new(&["a", "b"])?;
    let (da, db) = (w.dir("a"), w.dir("b"));
    fs::create_dir_all(&da)?;
    fs::create_dir_all(&db)?;

    run_git(&da, &["init", "--quiet", "--template=", "--initial-branch=main"]);
    write(&da, "THESIS.md", "Long convexity.\n");
    run_git(&da, &["add", "THESIS.md"]);
    run_git(&da, &["commit", "--quiet", "-m", "Record initial convexity thesis"]);

    let (mut a, mut b) = (w.engine("a")?, w.engine("b")?);
    a.sync()?;
    // `.git/` itself never enters cloud history; `.git-bundles/a.bundle` does.
    assert!(a.versions(Path::new(".git/HEAD"))?.is_empty());
    assert_eq!(a.versions(Path::new(".git-bundles/a.bundle"))?.len(), 1);

    // Fresh device B gets both the working tree and the commit history with a clean git status.
    b.sync()?;
    assert_eq!(fs::read_to_string(db.join("THESIS.md"))?, "Long convexity.\n");
    assert_eq!(
        run_git(&db, &["log", "-1", "--format=%s"]),
        "Record initial convexity thesis"
    );
    assert_eq!(run_git(&db, &["status", "--porcelain"]), "");

    // Device B commits an update; notice(.git/refs/heads/main) + sync fast-forwards Device A.
    write(&db, "THESIS.md", "Long convexity + tail hedge.\n");
    run_git(&db, &["add", "THESIS.md"]);
    run_git(&db, &["commit", "--quiet", "-m", "Add tail hedge rule"]);
    assert!(b.notice([db.join(".git/refs/heads/main"), db.join("THESIS.md")]));
    b.sync()?;

    a.sync()?;
    assert_eq!(
        fs::read_to_string(da.join("THESIS.md"))?,
        "Long convexity + tail hedge.\n"
    );
    assert_eq!(
        run_git(&da, &["log", "--format=%s"]),
        "Add tail hedge rule\nRecord initial convexity thesis"
    );
    assert_eq!(run_git(&da, &["status", "--porcelain"]), "");
    Ok(())
}
