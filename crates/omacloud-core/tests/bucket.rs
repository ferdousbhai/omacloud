//! The coordinator in the user's own bucket, on an in-process S3 stand-in
//! (exercising OpenDAL's real S3 service, `If-None-Match: *` create-only PUTs,
//! ListObjectsV2, HEAD, GET and DELETE with no external process).

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use anyhow::Result;
use ed25519_dalek::SigningKey;
use omacloud_core::{
    BucketCoordinator, Coordinator, Engine, Head, KeyChange, RepoSpec, Setup, account, bucket_key::Credentials,
    devices::public_hex,
};

/// Minimal path-style S3 server supporting what `BucketCoordinator` uses:
/// GET, HEAD, PUT (with `If-None-Match: *`), DELETE, and ListObjectsV2.
struct FakeS3 {
    endpoint: String,
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    /// Each request's method and key, in order.
    requests: Arc<Mutex<Vec<(String, String)>>>,
    stop: Arc<AtomicBool>,
    addr: std::net::SocketAddr,
}

impl FakeS3 {
    fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let store = Arc::clone(&objects);
        let log = Arc::clone(&requests);
        let flag = Arc::clone(&stop);
        thread::spawn(move || {
            for stream in listener.incoming() {
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok(stream) = stream {
                    let store = Arc::clone(&store);
                    let log = Arc::clone(&log);
                    let flag = Arc::clone(&flag);
                    thread::spawn(move || handle_conn(stream, store, log, flag));
                }
            }
        });
        Ok(Self {
            endpoint: format!("http://{addr}"),
            objects,
            requests,
            stop,
            addr,
        })
    }

    fn coordinator(&self) -> Result<Arc<BucketCoordinator>> {
        let opts: BTreeMap<String, String> = [
            ("bucket".into(), "test".into()),
            ("region".into(), "us-east-1".into()),
            ("endpoint".into(), self.endpoint.clone()),
            ("access_key_id".into(), "key-one".into()),
            ("secret_access_key".into(), "secret-one".into()),
            ("root".into(), "/coordination".into()),
        ]
        .into();
        Ok(Arc::new(BucketCoordinator::new("s3", &opts)?))
    }

    fn put_raw(&self, key: &str, data: Vec<u8>) {
        self.objects.lock().unwrap().insert(format!("coordination/{key}"), data);
    }

    fn remove_raw(&self, key: &str) {
        self.objects.lock().unwrap().remove(&format!("coordination/{key}"));
    }

    /// Heads read (GET) since the requests were last cleared.
    fn head_reads(&self) -> usize {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|(method, key)| method == "GET" && key.starts_with("coordination/heads/"))
            .count()
    }

    fn get_raw(&self, key: &str) -> Option<Vec<u8>> {
        self.objects
            .lock()
            .unwrap()
            .get(&format!("coordination/{key}"))
            .cloned()
    }
}

impl Drop for FakeS3 {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(hex_str, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn parse_query(q: &str) -> BTreeMap<String, String> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(p), String::new()),
        })
        .collect()
}

fn write_resp(stream: &mut TcpStream, status: &str, headers: &[(&str, &str)], body: &[u8], send_body: bool) -> bool {
    let mut head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    if stream.write_all(head.as_bytes()).is_err() {
        return false;
    }
    if send_body && !body.is_empty() && stream.write_all(body).is_err() {
        return false;
    }
    stream.flush().is_ok()
}

fn handle_conn(
    stream: TcpStream,
    store: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    log: Arc<Mutex<Vec<(String, String)>>>,
    stop: Arc<AtomicBool>,
) {
    let _ = stream.set_nodelay(true);
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    while !stop.load(Ordering::Relaxed) {
        let mut req_line = String::new();
        match reader.read_line(&mut req_line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let mut parts = req_line.split_whitespace();
        let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
            break;
        };
        let mut content_length = 0usize;
        let mut if_none_match = None;
        let mut close = false;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim().to_ascii_lowercase();
                let v = v.trim();
                match k.as_str() {
                    "content-length" => content_length = v.parse().unwrap_or(0),
                    "if-none-match" => if_none_match = Some(v.to_string()),
                    "connection" if v.eq_ignore_ascii_case("close") => close = true,
                    _ => {}
                }
            }
        }
        let mut body = vec![0u8; content_length];
        if content_length > 0 && reader.read_exact(&mut body).is_err() {
            break;
        }
        let (path_raw, query_raw) = target.split_once('?').unwrap_or((target, ""));
        let trimmed = path_raw.trim_start_matches('/');
        let key = trimmed
            .split_once('/')
            .map(|(_, k)| percent_decode(k))
            .unwrap_or_default();
        let logged = if key.is_empty() && !query_raw.is_empty() {
            format!("?{query_raw}")
        } else {
            key.clone()
        };
        log.lock().unwrap().push((method.to_string(), logged));
        let ok = match method {
            "PUT" => {
                let mut map = store.lock().unwrap();
                if if_none_match.as_deref() == Some("*") && map.contains_key(&key) {
                    write_resp(
                        &mut writer,
                        "412 Precondition Failed",
                        &[("Content-Type", "application/xml")],
                        b"<Error><Code>PreconditionFailed</Code></Error>",
                        true,
                    )
                } else {
                    map.insert(key, body);
                    write_resp(&mut writer, "200 OK", &[("ETag", "\"x\"")], b"", true)
                }
            }
            "DELETE" => {
                store.lock().unwrap().remove(&key);
                write_resp(&mut writer, "204 No Content", &[], b"", true)
            }
            "GET" | "HEAD" if key.is_empty() => {
                let q = parse_query(query_raw);
                let prefix = q.get("prefix").map(String::as_str).unwrap_or("");
                let delimiter = q.get("delimiter").map(String::as_str).unwrap_or("");
                let after = q
                    .get("continuation-token")
                    .or_else(|| q.get("start-after"))
                    .map(String::as_str)
                    .unwrap_or("");
                let map = store.lock().unwrap();
                let mut xml = String::from("<ListBucketResult><IsTruncated>false</IsTruncated>");
                let mut seen_prefixes = std::collections::BTreeSet::new();
                for (name, data) in map.iter() {
                    if !name.starts_with(prefix) || name.as_str() <= after {
                        continue;
                    }
                    let rest = &name[prefix.len()..];
                    if !delimiter.is_empty()
                        && let Some(pos) = rest.find(delimiter)
                    {
                        let common = format!("{prefix}{}{delimiter}", &rest[..pos]);
                        if seen_prefixes.insert(common.clone()) {
                            xml.push_str(&format!(
                                "<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>",
                                xml_escape(&common)
                            ));
                        }
                        continue;
                    }
                    xml.push_str(&format!(
                        "<Contents><Key>{}</Key><Size>{}</Size><LastModified>2026-11-04T00:00:00.000Z</LastModified><ETag>x</ETag></Contents>",
                        xml_escape(name),
                        data.len()
                    ));
                }
                xml.push_str("</ListBucketResult>");
                write_resp(
                    &mut writer,
                    "200 OK",
                    &[("Content-Type", "application/xml")],
                    xml.as_bytes(),
                    method != "HEAD",
                )
            }
            "GET" | "HEAD" => {
                let data = store.lock().unwrap().get(&key).cloned();
                match data {
                    Some(bytes) => write_resp(
                        &mut writer,
                        "200 OK",
                        &[("ETag", "\"x\""), ("Last-Modified", "Wed, 04 Nov 2026 00:00:00 GMT")],
                        &bytes,
                        method != "HEAD",
                    ),
                    None => write_resp(
                        &mut writer,
                        "404 Not Found",
                        &[("Content-Type", "application/xml")],
                        b"<Error><Code>NoSuchKey</Code></Error>",
                        method != "HEAD",
                    ),
                }
            }
            _ => write_resp(&mut writer, "405 Method Not Allowed", &[], b"", true),
        };
        if !ok || close {
            break;
        }
    }
}

fn key() -> SigningKey {
    SigningKey::generate(&mut rand::rng())
}

fn repo_in(dir: &Path) -> RepoSpec {
    RepoSpec {
        repository: dir.join("repo").to_string_lossy().into_owned(),
        options: BTreeMap::new(),
    }
}

fn engine(
    coord: Arc<BucketCoordinator>,
    root: &str,
    name: &str,
    k: &SigningKey,
    repo: &RepoSpec,
    folder: &Path,
) -> Result<Engine> {
    fs::create_dir_all(folder)?;
    Engine::new(
        Setup {
            device: name.into(),
            folder: folder.to_path_buf(),
            repo: repo.clone(),
            signing: k.clone(),
            root: root.into(),
            state_path: None,
            settings: None,
            folders: None,
            choices: None,
        },
        coord,
    )
}

#[test]
fn an_account_with_no_service() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let t = tmp.path();
    let repo = repo_in(t);
    let s3 = FakeS3::start()?;
    let (ka, kb, kc) = (key(), key(), key());

    let created = account::create(s3.coordinator()?.as_ref(), &repo, &ka, "a")?;
    let root = created.root.clone();
    let mut a = engine(s3.coordinator()?, &root, "a", &ka, &repo, &t.join("A"))?;
    fs::write(t.join("A/hello.txt"), "hi\n")?;
    a.sync()?;

    // b joins with the recovery code, c by approval
    account::join_with_recovery(s3.coordinator()?.as_ref(), &created.recovery_code, &kb, "b")?;
    let mut b = engine(s3.coordinator()?, &root, "b", &kb, &repo, &t.join("B"))?;
    b.sync()?;
    assert_eq!(fs::read_to_string(t.join("B/hello.txt"))?, "hi\n");
    account::request(s3.coordinator()?.as_ref(), &kc, "c")?;
    let req = a.requests()?.pop().expect("c's request");
    a.approve(&req)?;
    let mut c = engine(s3.coordinator()?, &root, "c", &kc, &repo, &t.join("C"))?;
    c.sync()?;
    fs::write(t.join("C/from-c.txt"), "c\n")?;
    c.notice(["from-c.txt".into()]);
    c.sync()?;
    a.sync()?;
    assert_eq!(fs::read_to_string(t.join("A/from-c.txt"))?, "c\n");

    // two devices racing for the same position: the bucket lets one in
    let (x, y) = (s3.coordinator()?, s3.coordinator()?);
    let latest = x.head()?.expect("a head");
    let hx = Head::next_in(&ka, Some(&latest), &latest.snapshot, 3, 0);
    let hy = Head::next_in(&kb, Some(&latest), &latest.snapshot, 3, 0);
    assert!(x.append(&hx)?);
    assert!(!y.append(&hy)?);

    // remove b, then change the bucket key: sealed to a and c, not b
    a.sync()?;
    let before = b.refresh_devices()?.clone();
    a.revoke(&public_hex(&kb))?;
    let new_key = Credentials::S3 {
        access_key_id: "new-id".into(),
        secret_access_key: "new-secret".into(),
    };
    assert_eq!(a.change_bucket_key(&new_key)?, 1);
    assert_eq!(c.key_change_since(0)?, KeyChange::Switch(1, new_key));
    // seen already: nothing to verify or open
    assert_eq!(c.key_change_since(1)?, KeyChange::None);
    c.ack_bucket_key(1)?;
    let (_, acked) = a.bucket_key_status()?.expect("a key change");
    assert!(acked.contains(&public_hex(&ka)) && acked.contains(&public_hex(&kc)));
    assert!(!acked.contains(&public_hex(&kb)));
    let err = b.key_change_since(0).unwrap_err();
    assert!(format!("{err:#}").contains("removed"), "{err:#}");
    // a computer joining after the change came with a key of its own
    let kd = key();
    account::join_with_recovery(s3.coordinator()?.as_ref(), &created.recovery_code, &kd, "d")?;
    let mut d = engine(s3.coordinator()?, &root, "d", &kd, &repo, &t.join("D"))?;
    assert_eq!(d.key_change_since(0)?, KeyChange::CaughtUp(1));

    assert_eq!(a.rotate()?.epoch, 1);
    c.sync()?;
    assert_eq!(c.repository()?.2, 1);
    assert!(b.sync().is_err());

    // b can't sign the next change by naming the devices from before, even by
    // chaining two consecutive backdated records to slip past a one-step check
    let old_key = Credentials::S3 {
        access_key_id: "old-id".into(),
        secret_access_key: "old-secret".into(),
    };
    let rogue2 = omacloud_core::bucket_key::KeyRecord::new(&kb, 2, &before, &old_key)?;
    let rogue3 = omacloud_core::bucket_key::KeyRecord::new(&kb, 3, &before, &old_key)?;
    assert!(s3.coordinator()?.append_key_record(&rogue2)?);
    assert!(s3.coordinator()?.append_key_record(&rogue3)?);
    let err = c.key_change_since(1).unwrap_err();
    assert!(format!("{err:#}").contains("older device list"), "{err:#}");
    Ok(())
}

// The key a computer leaves with the site that runs the storage: another member opens it with the storage refusing
// them both, and nobody else does
#[test]
fn a_key_left_with_the_site_opens_on_the_account_computers_alone() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let t = tmp.path();
    let repo = repo_in(t);
    let s3 = FakeS3::start()?;
    let (ka, kb, kc) = (key(), key(), key());
    let created = account::create(s3.coordinator()?.as_ref(), &repo, &ka, "a")?;
    account::join_with_recovery(s3.coordinator()?.as_ref(), &created.recovery_code, &kb, "b")?;
    let mut a = engine(s3.coordinator()?, &created.root, "a", &ka, &repo, &t.join("A"))?;
    let mut b = engine(s3.coordinator()?, &created.root, "b", &kb, &repo, &t.join("B"))?;
    let mut c = engine(s3.coordinator()?, &created.root, "c", &kc, &repo, &t.join("C"))?;
    _ = a.refresh_devices()?;
    _ = b.refresh_devices()?;
    _ = c.refresh_devices()?;
    drop(s3);

    let new_key = Credentials::S3 {
        access_key_id: "new-id".into(),
        secret_access_key: "new-secret".into(),
    };
    // to the site as text, and back
    let left: omacloud_core::bucket_key::KeyRecord =
        serde_json::from_str(&serde_json::to_string(&a.seal_bucket_key(&new_key)?)?)?;
    assert!(!serde_json::to_string(&left)?.contains("new-secret"));
    assert_eq!(b.open_bucket_key(&left)?, new_key);
    assert!(c.open_bucket_key(&left).is_err());
    assert!(c.seal_bucket_key(&new_key).is_err());
    // what the site might hand out instead doesn't verify
    let mut forged = left.clone();
    forged.devices += 1;
    assert!(b.open_bucket_key(&forged).is_err());
    Ok(())
}

#[test]
fn a_write_others_need_moves_the_change_marker() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let t = tmp.path();
    let repo = repo_in(t);
    let s3 = FakeS3::start()?;
    let ka = key();
    let created = account::create(s3.coordinator()?.as_ref(), &repo, &ka, "a")?;
    let mut a = engine(s3.coordinator()?, &created.root, "a", &ka, &repo, &t.join("A"))?;
    a.sync()?;
    let watcher = s3.coordinator()?;
    let before = watcher.marker()?;
    assert!(before.is_some());
    // nothing written: the same marker
    a.sync()?;
    assert_eq!(watcher.marker()?, before);
    // a push, and a join request: each moves it
    fs::write(t.join("A/new.txt"), "new\n")?;
    a.request_rescan();
    assert!(a.sync()?.pushed > 0);
    let after_push = watcher.marker()?;
    assert_ne!(after_push, before);
    account::request(s3.coordinator()?.as_ref(), &key(), "b")?;
    assert_ne!(watcher.marker()?, after_push);
    Ok(())
}

/// The check every new account's bucket gets, on storage that does it right.
#[test]
fn a_bucket_that_refuses_a_second_create_passes_the_check() -> Result<()> {
    let s3 = FakeS3::start()?;
    let c = s3.coordinator()?;
    c.check()?;
    // again: it cleans up after itself
    c.check()?;
    assert_eq!(c.anchor()?, None);
    Ok(())
}

/// A stray object far past the end of a log, as anyone with the bucket key
/// could write, is an error to report, not a crash or an endless read.
#[test]
fn a_stray_entry_far_ahead_is_refused() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let t = tmp.path();
    let repo = repo_in(t);
    let s3 = FakeS3::start()?;
    let ka = key();
    let created = account::create(s3.coordinator()?.as_ref(), &repo, &ka, "a")?;
    let mut a = engine(s3.coordinator()?, &created.root, "a", &ka, &repo, &t.join("A"))?;
    fs::write(t.join("A/hello.txt"), "hi\n")?;
    a.sync()?;
    let head = s3.get_raw("heads/00000000000000000001.json").expect("head 1");
    let entry = s3.get_raw("devices/00000000000000000001.json").expect("device 1");
    for seq in [u64::MAX, 1 << 40] {
        // a computer starting fresh lists the log; tidying leaves gaps in
        // the heads, so there it's the copy that gives the stray away
        let key = format!("heads/{seq:020}.json");
        s3.put_raw(&key, head.clone());
        let c = s3.coordinator()?;
        assert!(c.head().is_err());
        assert!(c.since(0).is_err());
        s3.remove_raw(&key);
        // in the other logs, the gap
        let key = format!("devices/{seq:020}.json");
        s3.put_raw(&key, entry.clone());
        assert!(s3.coordinator()?.device_head().is_err());
        s3.remove_raw(&key);
    }
    // a name not as entries are written is no entry
    s3.put_raw("heads/1099511627776.json", head);
    assert_eq!(s3.coordinator()?.head()?.map(|h| h.seq), Some(1));
    Ok(())
}

/// What a computer joining reads of the heads doesn't grow with them: the
/// latest, signed by a member, is all it checks. The rest it reads once,
/// when its versions are asked for, and the heads a sync fetches it keeps.
#[test]
fn a_computer_joining_reads_the_latest_head_alone() -> Result<()> {
    let mut joining = Vec::new();
    for pushes in [5, 50] {
        let tmp = tempfile::tempdir()?;
        let t = tmp.path();
        let repo = repo_in(t);
        let s3 = FakeS3::start()?;
        let (ka, kb) = (key(), key());
        let created = account::create(s3.coordinator()?.as_ref(), &repo, &ka, "a")?;
        let mut a = engine(s3.coordinator()?, &created.root, "a", &ka, &repo, &t.join("A"))?;
        // a file each, as one pushed over and over is held back
        for n in 1..=pushes {
            fs::write(t.join(format!("A/{n}.txt")), "x")?;
            a.notice([format!("{n}.txt").into()]);
            a.sync()?;
        }
        account::join_with_recovery(s3.coordinator()?.as_ref(), &created.recovery_code, &kb, "b")?;
        let mut b = engine(s3.coordinator()?, &created.root, "b", &kb, &repo, &t.join("B"))?;
        s3.requests.lock().unwrap().clear();
        b.sync()?;
        assert!(t.join(format!("B/{pushes}.txt")).exists());
        joining.push(s3.head_reads());
        let first = Path::new("1.txt");
        assert_eq!(b.versions(first)?.len(), 1);

        fs::write(t.join("A/1.txt"), "one more")?;
        a.notice([first.into()]);
        a.sync()?;
        b.sync()?;
        // every look reads the latest head; nothing else is read again
        s3.requests.lock().unwrap().clear();
        assert_eq!(b.versions(first)?.len(), 2);
        assert_eq!(s3.head_reads(), 1);
    }
    assert_eq!(joining, [1, 1]);
    Ok(())
}

/// Heads tidying deleted are passed over even after a known head when the tip
/// is signed by a current member (including for a warm coordinator that cached
/// an older seq before sleeping), but a gap ending on a removed device is
/// still refused.
#[test]
fn deleted_heads_are_passed_over_when_tip_is_member_and_refused_for_removed() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let t = tmp.path();
    let repo = repo_in(t);
    let s3 = FakeS3::start()?;
    let (ka, kb) = (key(), key());
    let created = account::create(s3.coordinator()?.as_ref(), &repo, &ka, "a")?;
    let mut a = engine(s3.coordinator()?, &created.root, "a", &ka, &repo, &t.join("A"))?;
    let push = |e: &mut Engine, dir: &str, n: u32| -> Result<()> {
        fs::write(t.join(format!("{dir}/n.txt")), n.to_string())?;
        e.notice(["n.txt".into()]);
        e.sync().map(drop)
    };
    let seqs = |heads: Vec<Head>| heads.iter().map(|h| h.seq).collect::<Vec<_>>();
    (1..=3).try_for_each(|n| push(&mut a, "A", n))?;
    // A warm coordinator that already saw head 3 before going to sleep.
    let warm = s3.coordinator()?;
    let known = warm.head()?.expect("head 3");
    (4..=6).try_for_each(|n| push(&mut a, "A", n))?;
    // Another computer tidies heads 2 and 4 (including head 4 right after warm's cached seq 3).
    s3.coordinator()?.forget_heads(&[2, 4])?;
    assert!(s3.get_raw("heads/00000000000000000004.json").is_none());

    // Both fresh and warm coordinators discover head 6 across deleted head 4 and skip gaps.
    assert_eq!(warm.head()?.map(|h| h.seq), Some(6));
    assert_eq!(seqs(warm.since(3)?), [5, 6]);
    assert_eq!(seqs(s3.coordinator()?.since(0)?), [1, 3, 5, 6]);
    assert_eq!(seqs(warm.since(0)?), [1, 3, 5, 6]);

    // A returning device whose tip is signed by active member `a` crosses the tidy gap cleanly.
    let mut chain = omacloud_core::DeviceChain::new(&created.root);
    chain.advance(warm.as_ref())?;
    let mut returning = omacloud_core::HeadTracker {
        known: Some(known.clone()),
    };
    assert_eq!(returning.advance(warm.as_ref(), &chain)?.map(|h| h.seq), Some(6));
    // One joining also takes the latest cleanly.
    let mut fresh = omacloud_core::HeadTracker::default();
    assert_eq!(fresh.advance(warm.as_ref(), &chain)?.map(|h| h.seq), Some(6));

    // Join `b`, let `b` push head 7, revoke `b`, then delete head 6:
    // a returning device at head 5 must refuse jumping a gap whose tip is by removed `b`.
    account::join_with_recovery(s3.coordinator()?.as_ref(), &created.recovery_code, &kb, "b")?;
    let mut b = engine(s3.coordinator()?, &created.root, "b", &kb, &repo, &t.join("B"))?;
    b.sync()?;
    let head5 = s3
        .coordinator()?
        .since(3)?
        .into_iter()
        .find(|h| h.seq == 5)
        .expect("head 5");
    push(&mut b, "B", 7)?;
    a.revoke(&omacloud_core::devices::public_hex(&kb))?;
    s3.coordinator()?.forget_heads(&[6])?;
    chain.advance(s3.coordinator()?.as_ref())?;
    let err = omacloud_core::HeadTracker { known: Some(head5) }
        .advance(s3.coordinator()?.as_ref(), &chain)
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<omacloud_core::HeadError>(),
        Some(&omacloud_core::HeadError::Broken { seq: 7, after: 5 })
    );
    Ok(())
}

/// A fresh BucketCoordinator uses `synced/` + S3 `start-after` to jump right
/// to the tail of `heads/` instead of paginating from seq 1, and falls back
/// cleanly if `synced/` points past existing heads.
#[test]
fn fresh_head_lookup_starts_after_synced_and_falls_back_if_stale() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let t = tmp.path();
    let repo = repo_in(t);
    let s3 = FakeS3::start()?;
    let ka = key();
    let created = account::create(s3.coordinator()?.as_ref(), &repo, &ka, "a")?;
    let mut a = engine(s3.coordinator()?, &created.root, "a", &ka, &repo, &t.join("A"))?;
    for n in 1..=5 {
        fs::write(t.join(format!("A/{n}.txt")), "x")?;
        a.notice([format!("{n}.txt").into()]);
        a.sync()?;
    }

    // Fresh coordinator asking for head() starts after synced seq 5.
    s3.requests.lock().unwrap().clear();
    let fresh = s3.coordinator()?;
    assert_eq!(fresh.head()?.map(|h| h.seq), Some(5));
    let head_lists = || -> Vec<BTreeMap<String, String>> {
        s3.requests
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(m, k)| {
                let q = (m == "GET").then(|| k.strip_prefix('?'))??;
                let parsed = parse_query(q);
                (parsed.get("prefix").map(String::as_str) == Some("coordination/heads/")).then_some(parsed)
            })
            .collect()
    };
    let lists = head_lists();
    assert_eq!(lists.len(), 1, "expected single start-after heads list: {lists:?}");
    assert_eq!(
        lists[0].get("start-after").map(String::as_str),
        Some("coordination/heads/00000000000000000005.json")
    );

    // Warm coordinator checks head() using the cheap `changed` hint + Class B HEAD
    // (zero Class A ListObjectsV2 calls when steady-state!).
    s3.requests.lock().unwrap().clear();
    assert_eq!(fresh.head()?.map(|h| h.seq), Some(5));
    assert!(
        head_lists().is_empty(),
        "expected zero ListObjectsV2 on warm steady-state head(), got: {:?}",
        head_lists()
    );

    // Asking for since(3) on a fresh coordinator starts after seq 3 (never seq 1).
    s3.requests.lock().unwrap().clear();
    let seqs: Vec<u64> = s3.coordinator()?.since(3)?.into_iter().map(|h| h.seq).collect();
    assert_eq!(seqs, [4, 5]);
    let lists = head_lists();
    assert!(
        lists.iter().any(|q| {
            q.get("start-after").map(String::as_str) == Some("coordination/heads/00000000000000000003.json")
        }),
        "expected start-after=3 in {lists:?}"
    );

    // A stale or forged changed hint or synced pointer past the real tip falls back to full list.
    s3.put_raw("changed", b"deadbeef h=99999".to_vec());
    s3.put_raw("synced/ghost.json", b"99999".to_vec());
    assert_eq!(s3.coordinator()?.head()?.map(|h| h.seq), Some(5));
    s3.remove_raw("changed");
    assert_eq!(s3.coordinator()?.head()?.map(|h| h.seq), Some(5));
    Ok(())
}
