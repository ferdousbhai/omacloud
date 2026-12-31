//! The built binary against the output contract: a local repository and a
//! shared coordination directory in a temporary home, no network, and no
//! systemd of the real user. Commands that print a secret run on a
//! pseudo-terminal of the test's own.

use std::fs::File;
use std::io::Read;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    /// `omacloud --config <tmp>/<device>.toml` with everything the user's own
    /// kept out: home, config, data, cache and state directories, systemd.
    /// Each computer has a home of its own, `<tmp>/<DEVICE>`, with a
    /// Documents folder in it, which syncs by default.
    fn cmd(&self, device: &str, args: &[&str]) -> Command {
        let home = self.path(&device.to_uppercase());
        std::fs::create_dir_all(home.join("Documents")).unwrap();
        let mut c = Command::new(env!("CARGO_BIN_EXE_omacloud"));
        c.arg("--config")
            .arg(self.path(&format!("{device}.toml")))
            .args(args)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_RUNTIME_DIR", self.path("run"))
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
            // a machine without a time zone logs a warning over the one line of an error
            .env("TZ", "UTC")
            .env_remove("OMACLOUD_CONFIG")
            .env_remove("OMACLOUD_RECOVERY_CODE")
            .env_remove("OMACLOUD_JOIN_CODE")
            .env_remove("OMACLOUD_SITE")
            .env_remove("OMACLOUD_GDRIVE_OAUTH")
            .env_remove("OMACLOUD_GDRIVE_API")
            .env_remove("OMACLOUD_GDRIVE_CLIENT_ID")
            .env_remove("OMACLOUD_GDRIVE_CLIENT_SECRET")
            .env_remove("OMACLOUD_GDRIVE_REFRESH_TOKEN")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, device: &str, args: &[&str]) -> Output {
        self.cmd(device, args).output().unwrap()
    }

    /// A device's init arguments on the shared repository and directory,
    /// syncing the usual folders of its home.
    fn init_args(&self, device: &str) -> Vec<String> {
        let p = |s: &str| self.path(s).to_string_lossy().into_owned();
        vec![
            "init".into(),
            "--no-settings".into(),
            "--repo".into(),
            p("repo"),
            "--coordinator".into(),
            p("coord"),
            "--device".into(),
            device.into(),
        ]
    }

    /// Run a real `omacloud init` on a terminal for device `a` and return the recovery code.
    fn create_fresh(&self) -> String {
        let args = self.init_args("a");
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (out, code) = on_tty(self.cmd("a", &args));
        assert_eq!(code, 0, "{out}");
        out.lines()
            .find_map(|l| l.strip_prefix("recovery code: "))
            .unwrap_or_else(|| panic!("no recovery code in {out}"))
            .trim()
            .to_string()
    }

    /// An account made by device `a`, cloned from a one-time template `init` so tests
    /// that don't exercise `init` itself skip repeating scrypt key derivation.
    fn create(&self) -> String {
        struct Template {
            dir: tempfile::TempDir,
            recovery: String,
        }
        fn copy_dir(src: &std::path::Path, dst: &std::path::Path) {
            std::fs::create_dir_all(dst).unwrap();
            for e in std::fs::read_dir(src).unwrap() {
                let e = e.unwrap();
                let to = dst.join(e.file_name());
                if e.file_type().unwrap().is_dir() {
                    copy_dir(&e.path(), &to);
                } else {
                    _ = std::fs::copy(e.path(), to).unwrap();
                }
            }
        }
        static TEMPLATE: std::sync::OnceLock<Template> = std::sync::OnceLock::new();
        let tpl = TEMPLATE.get_or_init(|| {
            let h = Home::new();
            let recovery = h.create_fresh();
            Template { dir: h.dir, recovery }
        });
        let from_root = tpl.dir.path().to_string_lossy();
        let to_root = self.dir.path().to_string_lossy();
        let cfg = std::fs::read_to_string(tpl.dir.path().join("a.toml")).unwrap();
        std::fs::write(self.path("a.toml"), cfg.replace(from_root.as_ref(), to_root.as_ref())).unwrap();
        for name in ["a.d", "A", "repo", "coord"] {
            copy_dir(&tpl.dir.path().join(name), &self.path(name));
        }
        tpl.recovery.clone()
    }
}

/// A new pseudo-terminal: its controlling side and its terminal side, both
/// close-on-exec from the start, so only the descriptors a child gets dup2ed
/// onto it (stdin, stdout) hold it open, and reading ends with the child.
fn pty() -> (File, OwnedFd) {
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    // SAFETY: each call gets a descriptor owned from here on, or fails
    unsafe {
        let m = libc::posix_openpt(flags);
        assert!(m >= 0, "{}", std::io::Error::last_os_error());
        let master = File::from_raw_fd(m);
        assert_eq!(libc::grantpt(m), 0);
        assert_eq!(libc::unlockpt(m), 0);
        let mut name = [0 as libc::c_char; 128];
        assert_eq!(libc::ptsname_r(m, name.as_mut_ptr(), name.len()), 0);
        let s = libc::open(name.as_ptr(), flags);
        assert!(s >= 0, "{}", std::io::Error::last_os_error());
        (master, OwnedFd::from_raw_fd(s))
    }
}

/// Runs `cmd` with stdin and stdout on a new pseudo-terminal, as a person's
/// terminal; what it printed there (stderr too, as on a terminal) and the
/// exit code.
fn on_tty(cmd: Command) -> (String, i32) {
    let (out, _, code) = tty(cmd, true, true);
    (out, code)
}

/// `cmd` with stdout on a new pseudo-terminal, and stdin and stderr there
/// too if asked (else stdin as `cmd` has it, and stderr apart).
fn tty(mut cmd: Command, stdin_there: bool, stderr_there: bool) -> (String, String, i32) {
    let (mut master, slave) = pty();
    if stdin_there {
        cmd.stdin(Stdio::from(slave.try_clone().unwrap()));
    }
    if stderr_there {
        cmd.stderr(Stdio::from(slave.try_clone().unwrap()));
    } else {
        cmd.stderr(Stdio::piped());
    }
    cmd.stdout(Stdio::from(slave));
    let mut child = cmd.spawn().unwrap();
    // the parent's copies of the terminal side go, so reading ends with the child
    drop(cmd);
    if stdin_there {
        // An unexpected prompt ends at once (EOF) instead of hanging the test, as in the app.
        std::io::Write::write_all(&mut master, b"\x04").unwrap();
    }
    let mut errors = child.stderr.take();
    let errors = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(e) = errors.as_mut() {
            e.read_to_string(&mut buf).unwrap();
        }
        buf
    });
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    // EIO: the child closed the terminal
    while let Ok(n @ 1..) = master.read(&mut buf) {
        out.extend_from_slice(&buf[..n]);
    }
    let status = child.wait().unwrap();
    (
        String::from_utf8_lossy(&out).replace('\r', ""),
        errors.join().unwrap(),
        status.code().unwrap(),
    )
}

fn code(out: &Output) -> i32 {
    out.status.code().unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// stdout as one JSON document.
fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}{}", stdout(out), stderr(out)))
}

/// A machine-mode failure: exit 1, nothing on stdout, and the error object
/// as the one line on stderr, with `code` and `kind`. Returns the error
/// object.
fn machine_error(out: &Output, want_code: &str, want_kind: &str) -> Value {
    assert_eq!(code(out), 1, "{}{}", stdout(out), stderr(out));
    assert_eq!(stdout(out), "", "stdout holds only a result");
    let err = stderr(out);
    assert_eq!(err.lines().count(), 1, "one line on stderr: {err}");
    let v: Value = serde_json::from_str(&err).unwrap_or_else(|e| panic!("{e}: {err}"));
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], want_code, "{v}");
    assert_eq!(v["error"]["kind"], want_kind, "{v}");
    assert!(v["error"]["message"].as_str().is_some_and(|m| !m.is_empty()));
    assert!(err.starts_with("{\"ok\":false,"), "ok first: {err}");
    v["error"].clone()
}

#[test]
fn piped_output_is_the_envelope_and_quiet_is_its_data() {
    let h = Home::new();
    let out = h.run("a", &["status"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["set_up"], false);
    assert!(v["summary"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(
        stdout(&out).starts_with("{\n  \"ok\": true,"),
        "ok first: {}",
        stdout(&out)
    );

    h.create();
    let envelope = json(&h.run("a", &["status"]));
    assert_eq!(envelope["data"]["set_up"], true);
    assert_eq!(envelope["data"]["device"], "a");
    assert_eq!(envelope["data"]["this_device"]["role"], "member");
    let quiet = json(&h.run("a", &["status", "--quiet"]));
    assert_eq!(quiet, envelope["data"]);
    // --json on a terminal or off it, the same
    assert_eq!(json(&h.run("a", &["--json", "status"]))["data"], envelope["data"]);
}

#[test]
fn devices_ids_count_and_flag_combinations() {
    let h = Home::new();
    h.create();
    let data = json(&h.run("a", &["devices"]))["data"].clone();
    let devices = data["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["name"], "a");
    assert_eq!(devices[0]["this"], true);
    let fp = devices[0]["fingerprint"].as_str().unwrap();

    let ids = h.run("a", &["devices", "list", "--ids-only"]);
    assert_eq!(stdout(&ids), format!("{fp}\n"));
    let count = h.run("a", &["devices", "--count"]);
    assert_eq!(stdout(&count), "1\n");
    assert_eq!(json(&h.run("a", &["devices", "--quiet"])), data);
    // flags also work before the subcommand
    assert_eq!(stdout(&h.run("a", &["--count", "devices"])), "1\n");

    let text = h.run("a", &["devices", "--styled"]);
    assert_eq!(code(&text), 0);
    assert!(
        stdout(&text).contains(&format!("{fp}  a  (this device)")),
        "{}",
        stdout(&text)
    );
}

#[test]
fn sync_reports_what_it_did() {
    let h = Home::new();
    h.create();
    std::fs::write(h.path("A/Documents/hello.txt"), "hi").unwrap();
    let v = json(&h.run("a", &["sync"]));
    // the file, and what syncs on this computer (`omacloud choose`)
    assert_eq!(v["data"]["pushed"], 2, "{v}");
    assert_eq!(v["data"]["conflicts"], 0);
    let text = h.run("a", &["sync", "--styled"]);
    assert!(
        stdout(&text).starts_with("pushed 0, pulled 0, conflicts 0"),
        "{}",
        stdout(&text)
    );

    let versions = h.run("a", &["versions", &h.path("A/Documents/hello.txt").to_string_lossy()]);
    let v = json(&versions);
    assert_eq!(v["data"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["data"][0]["device"], "a");
    let ids = h.run(
        "a",
        &[
            "versions",
            &h.path("A/Documents/hello.txt").to_string_lossy(),
            "--ids-only",
        ],
    );
    assert_eq!(stdout(&ids), format!("{}\n", v["data"][0]["seq"]));
}

/// The daemon and a `sync` run by hand, pulling at once, kept each other's
/// files as conflict copies: a sync waits for the one before it.
#[test]
fn a_sync_waits_for_another_on_the_same_computer() {
    let h = Home::new();
    h.create();
    let lock = File::create(h.path("a.d/state.lock")).unwrap();
    lock.lock().unwrap();
    let mut second = h
        .cmd("a", &["sync"])
        .env("RUST_LOG", "info")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let err = second.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        use std::io::BufRead;
        let mut all = String::new();
        for line in std::io::BufReader::new(err).lines() {
            let line = line.unwrap();
            if line.contains("waiting for another sync") {
                let _ = tx.send(());
            }
            all.push_str(&line);
            all.push('\n');
        }
        all
    });
    rx.recv_timeout(std::time::Duration::from_secs(10))
        .expect("second sync never waited on state.lock");
    assert!(second.try_wait().unwrap().is_none(), "it didn't wait");
    lock.unlock().unwrap();
    let out = second.wait_with_output().unwrap();
    let log = reader.join().unwrap();
    assert_eq!(code(&out), 0, "{log}");
    assert_eq!(json(&out)["data"]["conflicts"], 0);
}

#[test]
fn a_machine_error_is_one_json_document_and_text_goes_to_stderr() {
    let h = Home::new();
    let e = machine_error(&h.run("a", &["sync"]), "not_set_up", "setup");
    assert!(e["hint"].as_str().unwrap().contains("omacloud init"));
    // the same in every machine mode
    machine_error(&h.run("a", &["devices", "--quiet"]), "not_set_up", "setup");
    machine_error(&h.run("a", &["devices", "--ids-only"]), "not_set_up", "setup");

    let text = h.run("a", &["sync", "--styled"]);
    assert_eq!(code(&text), 1);
    assert_eq!(stdout(&text), "");
    let err = stderr(&text);
    assert!(err.starts_with("error: this computer isn't set up"), "{err}");
    assert!(err.contains("\nhint: Try: omacloud init"), "{err}");
}

#[test]
fn usage_errors_follow_the_contract() {
    let h = Home::new();
    let e = machine_error(&h.run("a", &["no-such-command"]), "usage", "usage");
    assert_eq!(e["hint"], "Try: omacloud --help");
    let e_rm = machine_error(&h.run("a", &["devices", "approve", "--json"]), "usage", "usage");
    assert!(
        e_rm["hint"].as_str().unwrap().contains("omacloud devices approve"),
        "{e_rm}"
    );
    let e_rest = machine_error(&h.run("a", &["restore", "x", "--at", "many"]), "usage", "usage");
    assert!(
        e_rest["hint"].as_str().unwrap().contains("omacloud restore --help"),
        "{e_rest}"
    );
    // a folder of home is a name directly in it, as `choose` takes
    let (repo, coord) = (h.path("repo"), h.path("coord"));
    let mut bad = h.cmd("a", &["init", "--folders", "Documents,.ssh"]);
    _ = bad.arg("--repo").arg(&repo).arg("--coordinator").arg(&coord);
    machine_error(&bad.output().unwrap(), "usage", "usage");
    // none at all (the app's setup with every folder off) is no error
    let mut none = h.cmd("a", &["init", "--folders", ""]);
    _ = none.arg("--repo").arg(&repo).arg("--coordinator").arg(&coord);
    let (out, c) = on_tty(none);
    assert_eq!(c, 0, "{out}");
    // text mode: clap's own words on stderr
    let text = h.run("a", &["no-such-command", "--styled"]);
    assert_eq!(code(&text), 1);
    assert_eq!(stdout(&text), "");
    assert!(stderr(&text).starts_with("error: "), "{}", stderr(&text));
    // --help is no error
    let help = h.run("a", &["--help"]);
    assert_eq!(code(&help), 0);
    assert!(stdout(&help).contains("Exit codes"));
}

#[test]
fn commands_that_print_a_secret_refuse_anywhere_but_a_terminal() {
    let h = Home::new();
    // creating an account shows its recovery code: refused before anything
    // is made, no config, device key, repository or coordination, and
    // nothing in home beside the Documents the harness made
    let args = h.init_args("a");
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    machine_error(&h.run("a", &args), "terminal_required", "usage");
    for left in ["a.toml", "a.d", "repo", "coord"] {
        assert!(!h.path(left).exists(), "{left} made by a refused init");
    }
    let home: Vec<_> = std::fs::read_dir(h.path("A"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(home, ["Documents"], "made in home by a refused init");

    let recovery = h.create_fresh();
    for args in [
        &["export"][..],
        &["web", "code"],
        &["web", "link"],
        &["web", "link", "--keep"],
    ] {
        let out = h
            .cmd("a", args)
            .env("OMACLOUD_RECOVERY_CODE", &recovery)
            .output()
            .unwrap();
        let e = machine_error(&out, "terminal_required", "usage");
        assert!(e["hint"].as_str().unwrap().contains("terminal"), "{args:?}");
        assert!(!stdout(&out).contains(&recovery), "{args:?}");
        // --styled into a pipe is no terminal either
        let mut styled = args.to_vec();
        styled.push("--styled");
        let out = h
            .cmd("a", &styled)
            .env("OMACLOUD_RECOVERY_CODE", &recovery)
            .output()
            .unwrap();
        assert_eq!(code(&out), 1, "{args:?}");
        assert_eq!(stdout(&out), "", "{args:?}");
        assert!(stderr(&out).starts_with("error: this prints "), "{}", stderr(&out));
    }
    // stdout on a terminal but stdin not: no person's terminal either
    let (out, err, exit) = tty(h.cmd("a", &["export"]), false, false);
    assert_eq!(exit, 1, "{out}{err}");
    assert!(!out.contains("password:"), "{out}");
    assert!(err.starts_with("error: this prints "), "{err}");
    // on a terminal, export shows the password
    let (out, exit) = on_tty(h.cmd("a", &["export"]));
    assert_eq!(exit, 0, "{out}");
    assert!(out.contains("\npassword:   "), "{out}");
    let (out, exit) = on_tty(h.cmd("a", &["export", "--json"]));
    assert_eq!(exit, 1, "{out}");
    assert!(!out.contains("password:"), "{out}");
}

#[test]
fn failures_exit_1_and_their_kind_says_what_went_wrong() {
    let h = Home::new();
    let recovery = h.create();
    // usage: already set up
    machine_error(
        &h.run("a", &h.init_args("a").iter().map(String::as_str).collect::<Vec<_>>()),
        "already_set_up",
        "usage",
    );
    // setup: a wrong recovery code
    let args = h.init_args("b");
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let wrong = "aaaa-aaaa-aaaa-aaaa-aaaa-aaaa-aaaa";
    let out = h.cmd("b", &args).env("OMACLOUD_RECOVERY_CODE", wrong).output().unwrap();
    machine_error(&out, "recovery_code_rejected", "setup");
    // the right one joins, and says so as JSON (no secret in it)
    let out = h
        .cmd("b", &args)
        .env("OMACLOUD_RECOVERY_CODE", &recovery)
        .output()
        .unwrap();
    let v = json(&out);
    assert_eq!(code(&out), 0, "{v}");
    assert_eq!(v["data"]["result"], "joined_with_recovery_code");
    assert_eq!(v["data"]["approved"], true);
    assert!(!stdout(&out).contains(&recovery));
    // usage: a destructive command nobody confirmed
    let fp = v["data"]["fingerprint"].as_str().unwrap();
    let e = machine_error(
        &h.run("a", &["devices", "revoke", fp, "--rotate"]),
        "confirmation_required",
        "usage",
    );
    assert!(e["message"].as_str().unwrap().contains("nothing was changed"), "{e}");
    let hint = e["hint"].as_str().unwrap();
    assert!(hint.contains("Try: omacloud devices revoke"), "{e}");
    assert!(hint.contains("--rotate --yes"), "{e}");
    // not_found: no such device, no such file
    let e = machine_error(&h.run("a", &["devices", "approve", "ffff"]), "not_found", "not_found");
    assert!(e["hint"].as_str().unwrap().contains("devices list"));
    machine_error(
        &h.run("a", &["versions", &h.path("A/Documents/nothing.txt").to_string_lossy()]),
        "not_found",
        "not_found",
    );
    machine_error(&h.run("a", &["secrets"]), "settings_off", "setup");
}

#[test]
fn skill_prints_as_data_too() {
    let h = Home::new();
    let v = json(&h.run("a", &["skill"]));
    assert_eq!(v["data"]["name"], "omacloud");
    assert!(v["data"]["body"].as_str().unwrap().starts_with("---\nname: omacloud"));
    let text = h.run("a", &["skill", "--styled"]);
    assert!(stdout(&text).starts_with("---\nname: omacloud"));
}

#[test]
fn default_setup_does_not_auto_install_agent_skill() {
    let h = Home::new();
    let home = h.path("A");
    std::fs::create_dir_all(home.join("Documents")).unwrap();
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    let args = h.init_args("a");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_omacloud"));
    cmd.args(&args)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_RUNTIME_DIR", h.path("run"))
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
        .env_remove("OMACLOUD_CONFIG")
        .env_remove("OMACLOUD_RECOVERY_CODE")
        .env_remove("OMACLOUD_JOIN_CODE")
        .env_remove("OMACLOUD_SITE")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null());
    let (out, code) = on_tty(cmd);
    assert_eq!(code, 0, "{out}");
    assert!(home.join(".config/omacloud/config.toml").is_file());
    assert!(!home.join(".agents/skills/omacloud").exists());
    assert!(!home.join(".claude/skills/omacloud").exists());

    // Explicit opt-in installs and links the skill; remove cleans it up.
    let install = h.run("a", &["skill", "install"]);
    assert_eq!(self::code(&install), 0, "{}{}", stdout(&install), stderr(&install));
    assert!(home.join(".agents/skills/omacloud/SKILL.md").is_file());
    assert!(home.join(".claude/skills/omacloud").symlink_metadata().is_ok());

    let remove = h.run("a", &["skill", "remove"]);
    assert_eq!(self::code(&remove), 0, "{}{}", stdout(&remove), stderr(&remove));
    assert!(!home.join(".agents/skills/omacloud").exists());
    assert!(home.join(".claude/skills/omacloud").symlink_metadata().is_err());
}

#[test]
fn upgrade_does_not_refresh_unconsented_legacy_skill_without_opt_in() {
    let h = Home::new();
    let home = h.path("A");
    let skill_dir = home.join(".agents/skills/omacloud");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    // Pre-0.0.48 default setup wrote `.managed-by-omacloud` without recording explicit consent.
    std::fs::write(
        skill_dir.join(".managed-by-omacloud"),
        "This skill is managed by omacloud. Manual edits will be overwritten on upgrade.\n",
    )
    .unwrap();
    std::fs::write(skill_dir.join(".installed-version"), "0.0.47").unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), "# legacy 0.0.47 skill\n").unwrap();

    // Regular CLI invocation must NOT silently rewrite a copy whose opt-in cannot be established.
    let out = h.run("a", &["skill"]);
    assert_eq!(code(&out), 0, "{}{}", stdout(&out), stderr(&out));
    assert_eq!(
        std::fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(),
        "# legacy 0.0.47 skill\n"
    );
    assert_eq!(
        std::fs::read_to_string(skill_dir.join(".installed-version")).unwrap(),
        "0.0.47"
    );
    assert!(!skill_dir.join(".opted-in-by-omacloud").exists());

    // Explicit opt-in updates the skill and records consent for future upgrade refreshes.
    let install = h.run("a", &["skill", "install"]);
    assert_eq!(code(&install), 0, "{}{}", stdout(&install), stderr(&install));
    assert!(skill_dir.join(".opted-in-by-omacloud").is_file());
    assert!(
        std::fs::read_to_string(skill_dir.join("SKILL.md"))
            .unwrap()
            .starts_with("---\nname: omacloud")
    );

    // Once explicit opt-in is recorded, upgrades refresh stale versions.
    std::fs::write(skill_dir.join(".installed-version"), "0.0.48").unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), "# stale opted-in skill\n").unwrap();
    let out = h.run("a", &["skill"]);
    assert_eq!(code(&out), 0, "{}{}", stdout(&out), stderr(&out));
    assert!(
        std::fs::read_to_string(skill_dir.join("SKILL.md"))
            .unwrap()
            .starts_with("---\nname: omacloud")
    );
    assert_eq!(
        std::fs::read_to_string(skill_dir.join(".installed-version")).unwrap(),
        env!("CARGO_PKG_VERSION")
    );

    // `skill remove` removes the opt-in marker, skill directory, and Claude link cleanly.
    let remove = h.run("a", &["skill", "remove"]);
    assert_eq!(code(&remove), 0, "{}{}", stdout(&remove), stderr(&remove));
    assert!(!skill_dir.exists());
    assert!(home.join(".claude/skills/omacloud").symlink_metadata().is_err());
}

/// `b` joined to `a`'s account with the recovery code; its fingerprint.
fn join_b(h: &Home, recovery: &str) -> String {
    let args = h.init_args("b");
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = h
        .cmd("b", &args)
        .env("OMACLOUD_RECOVERY_CODE", recovery)
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}{}", stdout(&out), stderr(&out));
    json(&out)["data"]["fingerprint"].as_str().unwrap().to_string()
}

#[test]
fn a_computers_name_is_one_line() {
    let h = Home::new();
    for name in ["a\nb", "", "tab\tbed"] {
        let mut args = h.init_args("a");
        *args.last_mut().unwrap() = name.to_string();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let e = machine_error(&h.run("a", &args), "usage", "usage");
        assert!(e["message"].as_str().unwrap().contains("name"), "{e}");
    }
    assert!(!h.path("a.toml").exists());
}

#[test]
fn an_account_in_a_folder_waits_for_its_drive() {
    let h = Home::new();
    let drive = h.path("drive");
    std::fs::create_dir_all(&drive).unwrap();
    let init = |device: &str| {
        h.cmd(
            device,
            &[
                "init",
                "--no-settings",
                "--provider",
                "folder",
                "--path",
                drive.to_str().unwrap(),
                "--device",
                device,
            ],
        )
    };
    // a folder is named, there, and the only thing given
    let e = machine_error(
        &h.run("a", &["init", "--provider", "folder", "--device", "a"]),
        "usage",
        "usage",
    );
    assert!(e["message"].as_str().unwrap().contains("--path"), "{e}");
    let nowhere = h.path("nowhere");
    let out = h.run(
        "a",
        &["init", "--provider", "folder", "--path", nowhere.to_str().unwrap()],
    );
    _ = machine_error(&out, "unavailable", "unavailable");
    assert!(!nowhere.exists(), "nothing is made where no drive is");
    let out = h.run("a", &["init", "--provider", "r2", "--path", drive.to_str().unwrap()]);
    _ = machine_error(&out, "usage", "usage");

    let (out, code_a) = on_tty(init("a"));
    assert_eq!(code_a, 0, "{out}");
    assert!(drive.join("Omacloud/coordination/account.json").exists());
    assert!(drive.join("Omacloud/repo/config").exists());
    // another computer joins by naming the folder, and is approved
    let out = init("b").output().unwrap();
    assert_eq!(code(&out), 0, "{}{}", stdout(&out), stderr(&out));
    let fp = json(&out)["data"]["fingerprint"].as_str().unwrap().to_string();
    assert_eq!(code(&h.run("a", &["devices", "approve", &fp])), 0);
    std::fs::write(h.path("A/Documents/note.txt"), "hello").unwrap();
    assert_eq!(code(&h.run("a", &["sync"])), 0);
    assert_eq!(code(&h.run("b", &["sync"])), 0);
    assert_eq!(
        std::fs::read_to_string(h.path("B/Documents/note.txt")).unwrap(),
        "hello"
    );

    // the drive unplugged: where it mounts is an empty folder, and stays one
    let away = h.path("drive.away");
    std::fs::rename(&drive, &away).unwrap();
    std::fs::create_dir(&drive).unwrap();
    for command in ["sync", "status"] {
        let e = machine_error(&h.run("b", &[command]), "unavailable", "unavailable");
        assert!(e["hint"].as_str().unwrap().contains("drive"), "{e}");
    }
    assert_eq!(std::fs::read_dir(&drive).unwrap().count(), 0);
    // and back
    std::fs::remove_dir(&drive).unwrap();
    std::fs::rename(&away, &drive).unwrap();
    assert_eq!(code(&h.run("b", &["sync"])), 0);
}

#[test]
fn watch_exits_2_once_this_computer_is_removed() {
    let h = Home::new();
    let recovery = h.create();
    let fp = join_b(&h, &recovery);
    // nobody confirmed it: nothing revoked
    let e = machine_error(
        &h.run("a", &["devices", "revoke", &fp]),
        "confirmation_required",
        "usage",
    );
    assert!(e["message"].as_str().unwrap().contains("nothing was changed"), "{e}");
    assert!(
        e["hint"]
            .as_str()
            .unwrap()
            .contains(&format!("Try: omacloud devices revoke {fp} --yes")),
        "{e}"
    );
    let out = h.run("a", &["devices", "revoke", &fp, "--yes"]);
    assert_eq!(code(&out), 0, "{}{}", stdout(&out), stderr(&out));

    // a computer on low battery pauses sync and would never find out
    let config = h.path("b.toml");
    let toml = std::fs::read_to_string(&config).unwrap();
    assert!(toml.contains("pause_on_battery_below = 20"), "{toml}");
    std::fs::write(
        &config,
        toml.replace("pause_on_battery_below = 20", "pause_on_battery_below = 0"),
    )
    .unwrap();

    // the systemd unit's RestartPreventExitStatus=2 depends on this exit
    let mut watch = h
        .cmd("b", &["watch", "--poll", "1"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let status = loop {
        if let Some(status) = watch.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            watch.kill().unwrap();
            panic!("watch kept running after its computer was removed");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let mut log = String::new();
    watch.stderr.take().unwrap().read_to_string(&mut log).unwrap();
    assert_eq!(status.code(), Some(2), "{log}");
    assert!(log.contains("refusing to sync"), "{log}");
}

/// Git history that isn't copied is said in `status`, and no longer once it is.
#[test]
fn status_says_which_git_history_is_not_synced() {
    let h = Home::new();
    h.create();
    let repo = h.path("A/Documents");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=T", "-c", "user.email=t@localhost"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "--quiet"]);
    std::fs::write(repo.join("big.txt"), "x".repeat(1_200_000)).unwrap();
    git(&["add", "big.txt"]);
    git(&["commit", "--quiet", "--no-verify", "-m", "Big"]);
    assert_eq!(code(&h.run("a", &["sync"])), 0);
    let problems = || json(&h.run("a", &["status"]))["data"]["git_problems"].clone();
    let said = problems();
    assert!(said[0]["problem"].as_str().unwrap().contains("big.txt"), "{said}");
    assert!(stdout(&h.run("a", &["status", "--styled"])).contains("history not synced"));

    std::fs::write(repo.join("big.txt"), "small\n").unwrap();
    git(&["add", "big.txt"]);
    git(&["commit", "--quiet", "--no-verify", "--amend", "-m", "Small"]);
    assert_eq!(code(&h.run("a", &["sync"])), 0);
    assert_eq!(problems(), serde_json::json!([]));
}

/// Ignore rules that can't be read are not "ignore nothing": the daemon stops
/// before what they leave out goes up.
#[test]
fn watch_stops_when_the_ignore_rules_cannot_be_read() {
    let h = Home::new();
    h.create();
    std::fs::write(h.path("a.ignore"), "secret.txt\n").unwrap();
    let mut watch = h
        .cmd("a", &["watch", "--poll", "1"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    std::fs::write(h.path("A/Documents/secret.txt"), "mine\n").unwrap();
    while !h.path("a.d/status-cache.json").is_file() {
        assert!(std::time::Instant::now() < deadline, "the daemon never synced");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // not UTF-8
    std::fs::write(h.path("a.ignore"), b"secret.txt\n\xff\n").unwrap();
    let status = loop {
        if let Some(status) = watch.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            watch.kill().unwrap();
            panic!("watch kept running without its ignore rules");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let mut log = String::new();
    watch.stderr.take().unwrap().read_to_string(&mut log).unwrap();
    // not 2 or 75: systemd starts it again, and it syncs once they can be read
    assert_eq!(status.code(), Some(1), "{log}");
    assert!(log.contains("reading ignore rules"), "{log}");
    std::fs::write(h.path("a.ignore"), "secret.txt\n").unwrap();
    machine_error(
        &h.run("a", &["versions", &h.path("A/Documents/secret.txt").to_string_lossy()]),
        "not_found",
        "not_found",
    );
}

/// Ctrl-C, or systemd stopping the unit, ends the daemon at once and
/// cleanly: the thread waiting for it is woken by the signal, not a timer.
#[test]
fn watch_stops_at_once_on_sigterm() {
    use std::io::BufRead;
    let h = Home::new();
    h.create();
    let mut watch = h
        .cmd("a", &["watch", "--poll", "60"])
        .env("RUST_LOG", "info")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // it blocks the signals before it says anything
    let mut err = std::io::BufReader::new(watch.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("watching ") {
        line.clear();
        assert!(err.read_line(&mut line).unwrap() > 0, "watch ended before it started");
    }
    let rest = std::thread::spawn(move || std::io::copy(&mut err, &mut std::io::sink()));
    let sent = std::time::Instant::now();
    // SAFETY: a signal to the child started here
    unsafe { libc::kill(i32::try_from(watch.id()).unwrap(), libc::SIGTERM) };
    let status = loop {
        if let Some(status) = watch.try_wait().unwrap() {
            break status;
        }
        if sent.elapsed() > std::time::Duration::from_secs(10) {
            watch.kill().unwrap();
            panic!("watch kept running after SIGTERM");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(0));
    _ = rest.join();
}

#[test]
fn a_deleted_file_is_listed_and_put_back() {
    let h = Home::new();
    h.create();
    let file = h.path("A/Documents/gone.txt");
    std::fs::write(&file, "keep me").unwrap();
    assert_eq!(code(&h.run("a", &["sync"])), 0);
    std::fs::remove_file(&file).unwrap();
    assert_eq!(code(&h.run("a", &["sync"])), 0);

    let v = json(&h.run("a", &["versions", "--deleted"]));
    assert_eq!(v["data"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["data"][0]["relative"], "Documents/gone.txt");
    assert_eq!(v["data"][0]["path"], file.to_string_lossy().as_ref());
    assert_eq!(
        stdout(&h.run("a", &["versions", "--deleted", "--ids-only"])),
        "Documents/gone.txt\n"
    );
    let path = file.to_string_lossy().into_owned();
    let at = v["data"][0]["version"].to_string();
    let back = json(&h.run("a", &["restore", &path, "--at", &at, "--to", &path]));
    assert_eq!(back["ok"], true, "{back}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep me");
    assert_eq!(code(&h.run("a", &["sync"])), 0);
    assert_eq!(json(&h.run("a", &["versions", "--deleted", "--count"])), 0);
}

/// With home's folders and settings synced, a folder another computer
/// added, or one skipped here (named in another language), is still a
/// folder, not settings.
#[test]
fn versions_find_a_folder_another_computer_added() {
    let h = Home::new();
    let (repo, coord) = (h.path("repo"), h.path("coord"));
    // Pictures named in another language on both computers
    for home in ["A", "B"] {
        std::fs::create_dir_all(h.path(&format!("{home}/.config"))).unwrap();
        std::fs::write(
            h.path(&format!("{home}/.config/user-dirs.dirs")),
            "XDG_PICTURES_DIR=\"$HOME/Bilder\"\n",
        )
        .unwrap();
    }
    let init = |device: &str, folders: &str| {
        let mut c = h.cmd(device, &["init", "--folders", folders, "--device", device]);
        _ = c.arg("--repo").arg(&repo).arg("--coordinator").arg(&coord);
        c
    };
    let (out, c) = on_tty(init("a", "Documents,Pictures"));
    assert_eq!(c, 0, "{out}");
    let recovery = out
        .lines()
        .find_map(|l| l.strip_prefix("recovery code: "))
        .unwrap()
        .trim()
        .to_string();
    let song = h.path("A/Notes/song.txt");
    std::fs::create_dir_all(song.parent().unwrap()).unwrap();
    std::fs::write(&song, "la").unwrap();
    // and one that b skips
    let cat = h.path("A/Bilder/cat.txt");
    std::fs::create_dir_all(cat.parent().unwrap()).unwrap();
    std::fs::write(&cat, "meow").unwrap();
    // any other folder of home is offered, and added by its path too
    let list = json(&h.run("a", &["choose", "--folders"]));
    let more = |list: &Value| -> Vec<String> {
        list["data"]["more"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(more(&list), ["Notes"], "{list}");
    let notes = format!("{}/", h.path("A/Notes").display());
    json(&h.run("a", &["choose", &notes, "sync"]));
    let list = json(&h.run("a", &["choose", "--folders"]));
    assert!(more(&list).is_empty(), "{list}");
    assert!(
        list["data"]["synced"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == "Notes"),
        "{list}"
    );
    assert_eq!(code(&h.run("a", &["sync"])), 0);

    let out = init("b", "Documents")
        .env("OMACLOUD_RECOVERY_CODE", &recovery)
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}{}", stdout(&out), stderr(&out));
    assert_eq!(code(&h.run("b", &["sync"])), 0);
    // by where they are, or would be, on b
    for f in ["B/Notes/song.txt", "B/Bilder/cat.txt"] {
        let v = json(&h.run("b", &["versions", &h.path(f).to_string_lossy()]));
        assert_eq!(v["ok"], true, "{v}");
    }
    // skipped, with where it lives here
    let st = json(&h.run("b", &["status"]));
    let skipped = st["data"]["folders"]["skipped"].as_array().unwrap();
    let pictures = skipped
        .iter()
        .find(|f| f["name"] == "Pictures")
        .expect("Pictures skipped");
    assert_eq!(pictures["path"], h.path("B/Bilder").to_string_lossy().as_ref());
    // added by its name here, it's the account's Pictures
    json(&h.run("b", &["choose", "Bilder", "sync"]));
    let ids = stdout(&h.run("b", &["choose", "--folders", "--ids-only"]));
    assert!(ids.lines().any(|l| l == "Pictures"), "{ids}");
    assert!(!ids.lines().any(|l| l == "Bilder"), "{ids}");

    // a subfolder, by the account's name for its folder, with sizes to choose by
    std::fs::create_dir_all(h.path("B/Bilder/trip")).unwrap();
    json(&h.run("b", &["choose", "Bilder/trip", "off"]));
    let list = json(&h.run("b", &["choose", "--folders"]));
    assert_eq!(list["data"]["excluded"][0]["path"], "Pictures/trip", "{list}");
    // taken back even where it isn't on disk to look at
    std::fs::remove_dir(h.path("B/Bilder/trip")).unwrap();
    json(&h.run("b", &["choose", "Pictures/trip", "sync"]));
    let list = json(&h.run("b", &["choose", "--folders"]));
    assert_eq!(list["data"]["excluded"], serde_json::json!([]), "{list}");
    let list = json(&h.run("b", &["choose", "--folders"]));
    assert!(list["data"]["synced"][0]["size"].is_u64(), "{list}");
    // a look pushes nothing, not even a file waiting to go: that's for the next sync
    let folder = list["data"]["synced"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| PathBuf::from(f["path"].as_str().unwrap()))
        .find(|p| p.is_dir())
        .unwrap();
    std::fs::write(folder.join("new.txt"), "waiting\n").unwrap();
    let history = || std::fs::read_dir(h.path("repo/snapshots")).unwrap().count();
    let before = history();
    json(&h.run("b", &["choose", "--folders"]));
    assert_eq!(history(), before);
    std::fs::remove_file(folder.join("new.txt")).unwrap();

    // removing asks first, which a script can't answer
    assert_ne!(code(&h.run("b", &["choose", "Pictures", "remove"])), 0);
    let list = json(&h.run("b", &["choose", "Pictures", "remove", "--yes"]));
    assert_eq!(
        list["data"]["removed_from_cloud"],
        serde_json::json!(["Pictures"]),
        "{list}"
    );
    assert!(cat.exists() && h.path("B/Bilder/cat.txt").exists());

    // groups of settings
    json(&h.run("b", &["choose", "agents", "off"]));
    let s = json(&h.run("b", &["status", "--scope", "settings"]));
    assert_eq!(s["data"]["settings"]["skipped"], serde_json::json!(["agents"]), "{s}");
    json(&h.run("b", &["choose", "agents", "sync"]));
    let s = json(&h.run("b", &["status", "--scope", "settings"]));
    assert_eq!(s["data"]["settings"]["skipped"], serde_json::json!([]), "{s}");

    // choosing, one thing at a time
    let claude = h.path("B/.claude/keybindings.json");
    std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
    std::fs::write(&claude, "only here\n").unwrap();
    let claude = claude.to_string_lossy();
    let s = json(&h.run("b", &["choose", &claude, "backup"]));
    assert_eq!(s["data"]["choice"], "backup", "{s}");
    let s = json(&h.run("b", &["status", "--scope", "settings"]));
    assert_eq!(
        s["data"]["settings"]["own"],
        serde_json::json!([".claude/keybindings.json"]),
        "{s}"
    );
    let monitors = h.path("B/.config/hypr/monitors.lua");
    let monitors = monitors.to_string_lossy();
    // about the computer: backed up or off, never synced
    machine_error(&h.run("b", &["choose", &monitors, "sync"]), "usage", "usage");
    // an agent's instructions for every project are backed up only until chosen
    let instructions = h.path("B/.claude/CLAUDE.md");
    std::fs::write(&instructions, "on this computer, use its own tools\n").unwrap();
    let instructions = instructions.to_string_lossy();
    let s = json(&h.run("b", &["status", "--scope", "settings"]));
    assert!(
        s["data"]["settings"]["own"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(".claude/CLAUDE.md")),
        "{s}"
    );
    assert_eq!(
        json(&h.run("b", &["choose", &instructions, "sync"]))["data"]["choice"],
        "sync"
    );
    let s = json(&h.run("b", &["status", "--scope", "settings"]));
    assert_eq!(
        s["data"]["settings"]["own"],
        serde_json::json!([".claude/keybindings.json"]),
        "{s}"
    );
    assert_eq!(
        json(&h.run("b", &["choose", &instructions, "backup"]))["data"]["choice"],
        "backup"
    );
    assert_eq!(
        json(&h.run("b", &["choose", &monitors, "off"]))["data"]["choice"],
        "off"
    );
    machine_error(&h.run("b", &["choose", "/etc/hosts", "off"]), "usage", "usage");
    machine_error(&h.run("b", &["choose", "agents", "backup"]), "usage", "usage");
    machine_error(&h.run("b", &["choose", "Documents", "backup"]), "usage", "usage");
    machine_error(&h.run("b", &["choose", &claude]), "usage", "usage");
    // a link would be neither synced nor backed up from here
    let real = h.path("B/dots-bashrc");
    std::fs::write(&real, "x\n").unwrap();
    let bashrc = h.path("B/.bashrc");
    std::os::unix::fs::symlink(&real, &bashrc).unwrap();
    machine_error(
        &h.run("b", &["choose", &bashrc.to_string_lossy(), "backup"]),
        "usage",
        "usage",
    );
    std::fs::remove_file(&bashrc).unwrap();
    // a file in a folder, by this computer's ignore rules
    let note = h.path("B/Documents/draft.md");
    std::fs::create_dir_all(note.parent().unwrap()).unwrap();
    std::fs::write(&note, "x\n").unwrap();
    json(&h.run("b", &["choose", &note.to_string_lossy(), "off"]));
    let rules = std::fs::read_to_string(h.path("b.ignore")).unwrap_or_default();
    assert!(rules.lines().any(|l| l == "/Documents/draft.md"), "{rules}");
    json(&h.run("b", &["choose", &note.to_string_lossy(), "sync"]));
    let rules = std::fs::read_to_string(h.path("b.ignore")).unwrap_or_default();
    assert!(!rules.contains("draft.md"), "{rules}");

    // a folder of one's own, by name alone, by absolute path after `--` (as the
    // new-folder notification calls `choose`), and a usual one never synced
    std::fs::create_dir_all(h.path("B/Work")).unwrap();
    let s = json(&h.run("b", &["choose", "Work", "sync"]));
    assert_eq!(s["data"]["what"], "Work", "{s}");
    let dashed = h.path("B/-Notes");
    std::fs::create_dir_all(&dashed).unwrap();
    let s = json(&h.run("b", &["choose", "--json", "--", &dashed.to_string_lossy(), "sync"]));
    assert_eq!(s["data"]["what"], "-Notes", "{s}");
    let s = json(&h.run("b", &["choose", "Music", "sync"]));
    assert_eq!(s["data"]["what"], "Music", "{s}");

    // every computer's choices, side by side
    json(&h.run("a", &["sync"]));
    json(&h.run("b", &["sync"]));
    // what b chose since its last sync reaches a with the next ones
    json(&h.run("a", &["sync"]));
    let all = json(&h.run("a", &["choose"]));
    let items = all["data"]["items"].as_array().unwrap();
    let find = |name: &str| {
        items
            .iter()
            .find(|i| i["name"] == name)
            .unwrap_or_else(|| panic!("{name}: {all}"))
    };
    assert_eq!(find("~/.claude/keybindings.json")["choices"]["b"], "backup", "{all}");
    assert_eq!(find("~/.config/hypr/monitors.lua")["choices"]["b"], "off", "{all}");
    assert_eq!(find("agents")["choices"]["a"], "sync", "{all}");
    assert_eq!(find("Work")["choices"]["b"], "sync", "{all}");
    assert_eq!(find("Music")["choices"]["b"], "sync", "{all}");
    // a command run beside the daemon keeps the address its doorbell answers at, which only the daemon knows
    // its own record is the one named by the key whose fingerprint `status` gives
    let me = json(&h.run("b", &["status"]))["data"]["this_device"]["fingerprint"].clone();
    let mine = std::fs::read_dir(h.path("b.d/choices"))
        .unwrap()
        .map(|f| f.unwrap().path())
        .find(|p| {
            p.file_stem()
                .is_some_and(|k| omacloud_core::fingerprint(&k.to_string_lossy()) == me)
        })
        .expect("b's own choices");
    let mut recorded: serde_json::Value = serde_json::from_slice(&std::fs::read(&mine).unwrap()).unwrap();
    recorded["doorbell"] = "192.168.1.79:41999".into();
    std::fs::write(&mine, recorded.to_string()).unwrap();
    json(&h.run("b", &["choose"]));
    let recorded: serde_json::Value = serde_json::from_slice(&std::fs::read(&mine).unwrap()).unwrap();
    assert_eq!(recorded["doorbell"], "192.168.1.79:41999", "{recorded}");
    // back to synced
    assert_eq!(
        json(&h.run("b", &["choose", &claude, "sync"]))["data"]["choice"],
        "sync"
    );
    // the instructions stay this computer's own, unasked
    let s = json(&h.run("b", &["status", "--scope", "settings"]));
    assert_eq!(
        s["data"]["settings"]["own"],
        serde_json::json!([".claude/CLAUDE.md"]),
        "{s}"
    );
}

#[test]
fn a_computer_set_up_on_storage_thats_gone_is_told_and_set_up_again() {
    let h = Home::new();
    let config = h.path("a.toml");
    // Earlier Dropbox app config: told and refuses to run
    std::fs::write(
        &config,
        format!(
            "device = \"a\"\nfolder = \"{}\"\ncoordinator = \"bucket\"\nroot = \"{}\"\n\
             [repo]\nrepository = \"opendal:dropbox\"\n[repo.options]\nroot = \"/omacloud\"\n\
             [folders]\nadd = [\"Documents\"]\n",
            h.path("A").display(),
            "ab".repeat(32)
        ),
    )
    .unwrap();
    let v = json(&h.run("a", &["status"]));
    assert_eq!(v["data"]["set_up"], false, "{v}");
    assert_eq!(v["data"]["storage_gone"], "the earlier Dropbox app");
    let e = machine_error(&h.run("a", &["sync"]), "storage_gone", "setup");
    assert!(e["hint"].as_str().unwrap().contains("omacloud init"), "{e}");
    assert_eq!(code(&h.run("a", &["watch"])), 2);

    // one folder synced whole, as the first versions did: every command says to
    // set up again, `status` that it isn't set up (so the app offers setup), and
    // the daemon stops for good
    std::fs::write(
        &config,
        format!(
            "device = \"a\"\nfolder = \"{}\"\ncoordinator = \"{}\"\nroot = \"{}\"\n\
             [repo]\nrepository = \"{}\"\n",
            h.path("A").display(),
            h.path("coord").display(),
            "ab".repeat(32),
            h.path("repo").display(),
        ),
    )
    .unwrap();
    for command in ["sync", "choose"] {
        let e = machine_error(&h.run("a", &[command]), "whole_folder", "usage");
        assert!(e["hint"].as_str().unwrap().contains("omacloud init"), "{e}");
    }
    let said = json(&h.run("a", &["status"]))["data"].clone();
    assert_eq!(said, serde_json::json!({ "set_up": false, "whole_folder": true }));
    assert_eq!(code(&h.run("a", &["watch"])), 2);

    let data = h.path("a.d");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("keep.me"), "mine").unwrap();
    std::fs::write(h.path("A/Documents/mine.txt"), "mine").unwrap();
    // init keeps the old setup aside and sets up again; the files stay
    h.create_fresh();
    assert!(data.join("keep.me").exists() && h.path("A/Documents/mine.txt").exists());
    assert!(h.path("a.toml.before-bucket").exists());
    assert_eq!(json(&h.run("a", &["status"]))["data"]["repo"]["kind"], "path");
}

#[test]
fn init_says_where_the_files_should_live() {
    let h = Home::new();
    let e = machine_error(&h.run("a", &["init"]), "usage", "usage");
    assert!(e["hint"].as_str().unwrap().contains("--provider"), "{e}");
    // a provider's shorthand needs what it's made from: all of what's missing, said at once
    let e = machine_error(
        &h.run("a", &["init", "--provider", "r2", "--bucket", "b"]),
        "usage",
        "usage",
    );
    assert_eq!(
        e["message"], "this provider also needs --account <id> --access-key-id <id>",
        "{e}"
    );
    assert!(!h.path("a.toml").exists());
}

#[test]
fn a_damaged_join_code_or_an_old_invite_is_refused() {
    let h = Home::new();
    // an invite was a join code with no account in it; it starts none now
    let invite = r#"{"repo":{"repository":"opendal:s3","options":{"bucket":"b"}}}"#;
    for code in [
        "omacloud-join-00".to_string(),
        format!("omacloud-join-{}", hex::encode(invite)),
    ] {
        let e = machine_error(
            &h.cmd("a", &["init"]).env("OMACLOUD_JOIN_CODE", &code).output().unwrap(),
            "join_code_rejected",
            "setup",
        );
        assert!(e["hint"].as_str().unwrap().contains("join-code"), "{e}");
    }
    assert!(!h.path("a.toml").exists());
}

#[test]
fn restore_over_an_existing_file_needs_yes() {
    let h = Home::new();
    h.create();
    let file = h.path("A/Documents/hello.txt");
    std::fs::write(&file, "one").unwrap();
    assert_eq!(code(&h.run("a", &["sync"])), 0);
    let file_arg = file.to_string_lossy().into_owned();
    let seq = json(&h.run("a", &["versions", &file_arg]))["data"][0]["seq"].to_string();
    let to = h.path("restored.txt");
    let to_arg = to.to_string_lossy().into_owned();
    std::fs::write(&to, "mine").unwrap();
    let args = [
        "restore",
        file_arg.as_str(),
        "--at",
        seq.as_str(),
        "--to",
        to_arg.as_str(),
    ];
    let e = machine_error(&h.run("a", &args), "exists", "usage");
    assert!(e["hint"].as_str().unwrap().contains("--yes"), "{e}");
    assert_eq!(std::fs::read_to_string(&to).unwrap(), "mine");
    let mut yes = args.to_vec();
    yes.push("--yes");
    let v = json(&h.run("a", &yes));
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(std::fs::read_to_string(&to).unwrap(), "one");
}

/// `omacloud open` becomes the window's program (here a script that says
/// what it was given), on the page asked for, with this CLI and the config
/// handed on; the launcher entry and the bar run it.
#[test]
fn open_starts_the_window_with_this_cli_and_config() {
    use std::os::unix::fs::PermissionsExt;
    let h = Home::new();
    let app = h.path("omacloud-app");
    let said = h.path("said");
    std::fs::write(
        &app,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" \"$OMACLOUD_BIN\" \"$OMACLOUD_CONFIG\" > '{}'\n",
            said.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = h
        .cmd("a", &["open", "devices"])
        .env("OMACLOUD_APP", &app)
        .env_remove("OMACLOUD_BIN")
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let said = std::fs::read_to_string(&said).unwrap();
    let lines: Vec<&str> = said.lines().collect();
    assert_eq!(lines[0], "devices");
    assert_eq!(
        std::path::Path::new(lines[1]),
        std::path::Path::new(env!("CARGO_BIN_EXE_omacloud"))
    );
    assert_eq!(std::path::Path::new(lines[2]), h.path("a.toml"));

    // a page the window doesn't have is a usage error, and no window opens
    let out = h
        .cmd("a", &["open", "nowhere"])
        .env("OMACLOUD_APP", &app)
        .output()
        .unwrap();
    machine_error(&out, "usage", "usage");

    // no window installed: said, not crashed
    let out = h
        .cmd("a", &["open"])
        .env("OMACLOUD_APP", h.path("missing"))
        .output()
        .unwrap();
    assert_eq!(code(&out), 1);
}

/// The command line never links GTK, so `--help`, `--version` and every
/// command run where there is no display; the window is a program of its own.
#[test]
fn the_cli_links_no_gtk_and_needs_no_display() {
    let dynamic = Command::new("readelf")
        .args(["-dW", env!("CARGO_BIN_EXE_omacloud")])
        .output()
        .unwrap();
    assert!(dynamic.status.success(), "{}", stderr(&dynamic));
    let needed = stdout(&dynamic);
    for library in ["libgtk-4.so", "libgdk", "libwayland-client.so"] {
        assert!(!needed.contains(library), "{library} linked:\n{needed}");
    }
    for args in [&["--help"][..], &["--version"], &["open", "--help"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_omacloud"))
            .args(args)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .output()
            .unwrap();
        assert_eq!(code(&out), 0, "{args:?}: {}", stderr(&out));
        assert!(!stdout(&out).is_empty());
    }
}

#[test]
fn gdrive_refuses_bucket_flags_under_either_name() {
    let h = Home::new();
    for provider in ["gdrive", "google-drive"] {
        let e = machine_error(
            &h.cmd("a", &["init", "--provider", provider, "--bucket", "b"])
                .env("OMACLOUD_GDRIVE_CLIENT_ID", "cid")
                .output()
                .unwrap(),
            "usage",
            "usage",
        );
        assert!(
            e["message"]
                .as_str()
                .unwrap()
                .starts_with("Google Drive takes no bucket"),
            "{e}"
        );
    }
}

#[test]
fn held_folders_stay_off_by_default_and_can_opt_in_per_computer() {
    let h = Home::new();
    let home = h.path("A");
    std::fs::create_dir_all(home.join("Documents/Notes/.icloud-notes")).unwrap();
    std::fs::write(home.join("Documents/Notes/.nosync"), "").unwrap();
    std::fs::write(home.join("Documents/Notes/.icloud-notes/state.json"), "local\n").unwrap();
    std::fs::write(home.join("Documents/Notes/hello.md"), "# Hello\n").unwrap();
    std::fs::create_dir_all(home.join("iCloud Drive")).unwrap();
    std::fs::write(home.join("iCloud Drive/.nosync"), "").unwrap();
    std::fs::write(home.join("iCloud Drive/deck.txt"), "slides\n").unwrap();

    let init = h.cmd(
        "a",
        &[
            "init",
            "--no-settings",
            "--repo",
            h.path("repo").to_str().unwrap(),
            "--coordinator",
            h.path("coord").to_str().unwrap(),
            "--device",
            "a",
            "--folders",
            "Documents",
        ],
    );
    let (out, exit) = on_tty(init);
    assert_eq!(exit, 0, "{out}");

    let run_in = |args: &[&str]| h.run("a", args);

    // both held folders are listed under `held` and off by default
    let list = json(&run_in(&["choose", "--folders"]));
    let held = list["data"]["held"].as_array().unwrap();
    assert_eq!(held.len(), 2, "{list}");
    assert_eq!(held[0]["name"], "Documents/Notes");
    assert_eq!(held[0]["syncing"], false);
    assert_eq!(held[0]["parent_synced"], true);
    assert_eq!(held[1]["name"], "iCloud Drive");
    assert_eq!(held[1]["syncing"], false);
    assert_eq!(held[1]["parent_synced"], true);

    // opt into Documents/Notes and iCloud Drive
    assert_eq!(code(&run_in(&["choose", "Documents/Notes", "sync"])), 0);
    assert_eq!(code(&run_in(&["choose", "iCloud Drive", "sync"])), 0);
    let st = json(&run_in(&["status"]));
    let st_held = st["data"]["folders"]["held"].as_array().unwrap();
    assert_eq!(st_held[0]["syncing"], true, "{st}");
    assert_eq!(st_held[1]["syncing"], true, "{st}");
    assert!(
        st["data"]["folders"]["synced"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == "iCloud Drive"),
        "{st}"
    );
    // `.nosync` and `.icloud-notes/` remain on disk untouched
    assert!(home.join("Documents/Notes/.nosync").is_file());
    assert!(home.join("Documents/Notes/.icloud-notes/state.json").is_file());
    assert!(home.join("iCloud Drive/.nosync").is_file());

    // turning them back off returns them to held-off without populating skip/exclude
    assert_eq!(code(&run_in(&["choose", "Documents/Notes", "off"])), 0);
    assert_eq!(code(&run_in(&["choose", "iCloud Drive", "off"])), 0);
    let list2 = json(&run_in(&["choose", "--folders"]));
    assert_eq!(list2["data"]["held"][0]["syncing"], false, "{list2}");
    assert_eq!(list2["data"]["held"][1]["syncing"], false, "{list2}");
    assert!(
        !list2["data"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == "iCloud Drive"),
        "{list2}"
    );
    assert_eq!(list2["data"]["excluded"], serde_json::json!([]), "{list2}");

    // opting into a held subfolder whose parent isn't synced fails with a clear hint
    assert_eq!(code(&run_in(&["choose", "Documents", "off"])), 0);
    let e = machine_error(&run_in(&["choose", "Documents/Notes", "sync"]), "usage", "usage");
    assert!(e["message"].as_str().unwrap().contains("Documents"), "{e}");
    assert!(e["hint"].as_str().unwrap().contains("choose Documents sync"), "{e}");
}

#[test]
fn mcp_secret_commands_require_terminal_and_pair_only_init_works_piped() {
    let h = Home::new();

    // `mcp approve`, `mcp code`, `mcp init` (with static code), `mcp pair`, and `mcp token` all refuse piped stdout.
    for args in [
        &["mcp", "approve", "K7M4-P9X2"][..],
        &["mcp", "code"][..],
        &["mcp", "init"][..],
        &["mcp", "pair"][..],
        &["mcp", "token"][..],
    ] {
        let e = machine_error(&h.run("a", args), "terminal_required", "usage");
        assert!(!e["message"].as_str().unwrap().is_empty(), "{args:?}: {e}");
    }

    // `mcp approve` on a TTY validates the 8-character code before contacting the server.
    let (bad_out, bad_exit) = on_tty(h.cmd("a", &["mcp", "approve", "BAD"]));
    assert_ne!(bad_exit, 0, "{bad_out}");
    assert!(bad_out.contains("8-character code"), "{bad_out}");

    // `mcp status` before init reports initialized: false cleanly.
    let st0 = json(&h.run("a", &["mcp", "status"]));
    assert_eq!(st0["data"]["initialized"], false, "{st0}");

    // `mcp init --pair-only` prints no secret, so it succeeds piped and initializes config.
    let init = json(&h.run(
        "a",
        &[
            "mcp",
            "init",
            "--pair-only",
            "--bind",
            "127.0.0.1:0",
            "--public-url",
            "https://example.ts.net:8443",
        ],
    ));
    assert_eq!(init["data"]["initialized"], true, "{init}");
    assert_eq!(init["data"]["pair_only"], true, "{init}");
    assert_eq!(init["data"]["public_url"], "https://example.ts.net:8443", "{init}");

    let st1 = json(&h.run("a", &["mcp", "status"]));
    assert_eq!(st1["data"]["initialized"], true, "{st1}");
    assert_eq!(st1["data"]["mcp_url"], "https://example.ts.net:8443/mcp", "{st1}");
    assert_eq!(st1["data"]["clients"], serde_json::json!([]), "{st1}");

    // `mcp pair` works on a TTY and prints a one-time code.
    let (pair_out, pair_exit) = on_tty(h.cmd("a", &["mcp", "pair"]));
    assert_eq!(pair_exit, 0, "{pair_out}");
    assert!(pair_out.contains("One-time pairing code"), "{pair_out}");

    // `mcp revoke` requires either an id or `--all`.
    let _ = machine_error(&h.run("a", &["mcp", "revoke"]), "usage", "usage");
    let rev = json(&h.run("a", &["mcp", "revoke", "--all"]));
    assert_eq!(rev["data"]["revoked"], 0, "{rev}");

    // Cross-process flock on `mcp/state.lock` (mode 0600) serializes CLI mutations.
    {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::PermissionsExt as _;

        let lock_path = h.path("a.d/mcp/state.lock");
        assert_eq!(
            std::fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        assert_eq!(unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) }, 0);

        let mut child = h
            .cmd("a", &["mcp", "revoke", "--all"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(120));
        assert!(
            child.try_wait().unwrap().is_none(),
            "CLI `mcp revoke` must wait while another process holds mcp/state.lock"
        );
        drop(lock_file);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

#[test]
fn status_scopes_and_daemon_cached_status() {
    use std::os::unix::fs::PermissionsExt;

    let h = Home::new();
    h.create();
    std::fs::write(h.path("A/Documents/hello.txt"), "hi\n").unwrap();
    let conflict = h.path("A/Documents/hello.sync-conflict-20261218-010203-other.txt");
    std::fs::write(&conflict, "other\n").unwrap();
    assert_eq!(code(&h.run("a", &["sync"])), 0);

    // Every --scope returns its section with `scope` tagged and omits unrelated sections.
    let ov = json(&h.run("a", &["status", "--scope", "overview"]))["data"].clone();
    assert_eq!(ov["scope"], "overview");
    assert!(ov.get("folders").is_some());
    assert_eq!(ov["file_conflicts"].as_array().unwrap().len(), 1);
    assert!(ov.get("settings").is_none());
    assert!(ov.get("secrets_preview").is_none());

    let dev = json(&h.run("a", &["status", "--scope", "devices"]))["data"].clone();
    assert_eq!(dev["scope"], "devices");
    assert!(dev.get("devices").is_some());
    assert!(dev.get("requests").is_some());
    assert!(dev.get("folders").is_none());

    let set = json(&h.run("a", &["status", "--scope", "settings"]))["data"].clone();
    assert_eq!(set["scope"], "settings");
    assert!(set.get("settings").is_some());
    assert!(set.get("devices").is_none());

    let sec = json(&h.run("a", &["status", "--scope", "secrets"]))["data"].clone();
    assert_eq!(sec["scope"], "secrets");
    assert!(sec.get("secrets").is_some());
    assert!(sec.get("secrets_preview").is_some());
    assert!(sec.get("folders").is_none());

    // Start watch daemon and verify it publishes 0600 status-cache.json, used by `status`.
    let child = h
        .cmd("a", &["watch", "--poll", "1"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            _ = self.0.kill();
            _ = self.0.wait();
        }
    }
    let cache_path = h.path("a.d/status-cache.json");
    let mut guard = KillOnDrop(child);
    let start = std::time::Instant::now();
    while !cache_path.is_file() && start.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(cache_path.is_file(), "daemon should publish status-cache.json");
    assert_eq!(
        std::fs::metadata(&cache_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let full = json(&h.run("a", &["status"]))["data"].clone();
    assert_eq!(full["daemon"], true);
    assert_eq!(full["file_conflicts"].as_array().unwrap().len(), 1);
    assert!(full.get("settings").is_some());
    assert!(full.get("devices").is_some());

    // Resolving a conflict requires --yes off-TTY, and invalidates the cache immediately once confirmed.
    let e_conf = machine_error(
        &h.run(
            "a",
            &["conflicts", "resolve", conflict.to_str().unwrap(), "--keep", "mine"],
        ),
        "confirmation_required",
        "usage",
    );
    assert!(
        e_conf["message"].as_str().unwrap().contains("nothing was changed"),
        "{e_conf}"
    );
    assert!(e_conf["hint"].as_str().unwrap().contains("--yes"), "{e_conf}");
    assert_eq!(
        code(&h.run(
            "a",
            &[
                "conflicts",
                "resolve",
                conflict.to_str().unwrap(),
                "--keep",
                "mine",
                "--yes",
            ]
        )),
        0
    );
    let after = json(&h.run("a", &["status"]))["data"].clone();
    assert_eq!(after["file_conflicts"].as_array().unwrap().len(), 0);

    // Cleanly stop daemon via SIGTERM so StatusCacheGuard removes status-cache.json.
    // SAFETY: valid PID of child we spawned and own.
    unsafe {
        libc::kill(guard.0.id() as libc::pid_t, libc::SIGTERM);
    }
    let status_exit = guard.0.wait().unwrap();
    assert!(status_exit.success() || status_exit.code().is_none());
    assert!(
        !cache_path.exists(),
        "status-cache.json should be removed on clean exit"
    );
}

#[test]
fn prefs_keep_days_persists_and_surfaces_in_status() {
    let h = Home::new();
    h.create();

    let status = json(&h.run("a", &["status"]))["data"].clone();
    assert_eq!(status["limits"]["keep_days"], 30);

    let prefs = json(&h.run("a", &["sync", "prefs", "--keep-days", "7"]))["data"].clone();
    assert_eq!(prefs["keep_days"], 7);
    let toml = std::fs::read_to_string(h.path("a.toml")).unwrap();
    assert!(toml.contains("keep_days = 7"), "{toml}");

    let status = json(&h.run("a", &["status"]))["data"].clone();
    assert_eq!(status["limits"]["keep_days"], 7);

    // Resetting back to default (30) removes the explicit override cleanly.
    let prefs = json(&h.run("a", &["sync", "prefs", "--keep-days", "30"]))["data"].clone();
    assert_eq!(prefs["keep_days"], 30);
    let toml = std::fs::read_to_string(h.path("a.toml")).unwrap();
    assert!(!toml.contains("keep_days"), "{toml}");
}

#[test]
fn self_healing_usage_hints_and_ansi_free_non_tty_errors() {
    let h = Home::new();

    // Common guessed subcommands map directly to runnable `Try: omacloud ...` hints.
    for (args, expected_hint) in [
        (&["list"][..], "Try: omacloud choose --folders"),
        (&["history"][..], "Try: omacloud versions <path>"),
        (&["trash"][..], "Try: omacloud versions --deleted"),
        (&["deleted"][..], "Try: omacloud versions --deleted"),
        (&["doctor"][..], "Try: omacloud status"),
        (&["devices", "remove", "abcd"][..], "Try: omacloud devices revoke"),
        (&["folders"][..], "Try: omacloud choose --folders"),
        (&["settings"][..], "Try: omacloud status --scope settings"),
        (&["join-code"][..], "Try: omacloud devices join-code"),
        (&["sign-out"][..], "Try: omacloud devices sign-out --yes"),
        (&["compact"][..], "Try: omacloud sync compact --keep-days 0 --yes"),
        (&["packages"][..], "Try: omacloud restore --packages"),
        (&["restore-machine"][..], "Try: omacloud restore --machine"),
        (&["subscription"][..], "Try: omacloud plan 100gb"),
        (&["prefs"][..], "config.toml"),
        (&["pause"][..], "Try: omacloud sync pause"),
        (&["resume"][..], "Try: omacloud sync resume"),
        (&["web-link"][..], "Try: omacloud web link"),
        (&["web-code"][..], "Try: omacloud web code"),
        (&["subscribe"][..], "Try: omacloud plan 100gb"),
        (&["statu"][..], "Try: omacloud status"),
        (
            &["versions", "--deleted", "--day", "5"][..],
            "Try: omacloud versions --days",
        ),
        (&["open", "nowhere"][..], "Try: omacloud open --help"),
    ] {
        let e = machine_error(&h.run("a", args), "usage", "usage");
        let hint = e["hint"].as_str().unwrap_or_default();
        assert!(hint.contains(expected_hint), "{args:?}: got {e}");
    }

    // Styled non-TTY usage errors also print ANSI-free `error:` + `hint: Try: ...` lines.
    let styled = h.run("a", &["list", "--styled"]);
    assert_eq!(code(&styled), 1);
    assert_eq!(stdout(&styled), "");
    let err = stderr(&styled);
    assert!(!err.contains('\x1b'), "unexpected ANSI escape in {err:?}");
    assert!(err.starts_with("error: "), "{err}");
    assert!(err.contains("\nhint: Try: omacloud choose --folders"), "{err}");

    // `--help` piped is ANSI-free as well.
    let help = h.run("a", &["--help"]);
    assert_eq!(code(&help), 0);
    assert!(!stdout(&help).contains('\x1b'));
}

#[test]
fn destructive_commands_refuse_without_yes_saying_nothing_changed() {
    let h = Home::new();
    h.create();

    // `sync compact` refuses without --yes and names the exact retry command.
    let e = machine_error(
        &h.run("a", &["sync", "compact", "--keep-days", "7"]),
        "confirmation_required",
        "usage",
    );
    assert!(e["message"].as_str().unwrap().contains("nothing was changed"), "{e}");
    assert!(
        e["hint"]
            .as_str()
            .unwrap()
            .contains("Try: omacloud sync compact --keep-days 7 --yes"),
        "{e}"
    );

    // `devices sign-out` refuses without --yes and leaves config untouched.
    let e = machine_error(&h.run("a", &["devices", "sign-out"]), "confirmation_required", "usage");
    assert!(e["message"].as_str().unwrap().contains("nothing was changed"), "{e}");
    assert!(
        e["hint"]
            .as_str()
            .unwrap()
            .contains("Try: omacloud devices sign-out --yes"),
        "{e}"
    );
    assert!(h.path("a.toml").is_file(), "config must stay untouched");

    // `choose <folder> remove` refuses without --yes.
    let e = machine_error(
        &h.run("a", &["choose", "Documents", "remove"]),
        "confirmation_required",
        "usage",
    );
    assert!(e["message"].as_str().unwrap().contains("nothing was changed"), "{e}");
    assert!(
        e["hint"]
            .as_str()
            .unwrap()
            .contains("Try: omacloud choose Documents remove --yes"),
        "{e}"
    );

    // `restore --machine` refuses without --yes BEFORE enabling settings or mutating config.
    let e = machine_error(
        &h.run("a", &["restore", "--machine", "--from", "oldpc", "--replacing"]),
        "confirmation_required",
        "usage",
    );
    assert!(e["message"].as_str().unwrap().contains("nothing was changed"), "{e}");
    assert!(
        e["hint"]
            .as_str()
            .unwrap()
            .contains("Try: omacloud restore --machine --from oldpc --replacing --yes"),
        "{e}"
    );
    let st = json(&h.run("a", &["status", "--scope", "settings"]));
    assert_eq!(
        st["data"]["settings"]["on"], false,
        "settings must stay off after refused restore --machine"
    );

    // `restore` overwrite refuses without --yes, says nothing was changed, and gives both /tmp copy and --yes hints.
    let file = h.path("A/Documents/keep.txt");
    std::fs::write(&file, "v1").unwrap();
    assert_eq!(code(&h.run("a", &["sync"])), 0);
    let file_arg = file.to_string_lossy().into_owned();
    let seq = json(&h.run("a", &["versions", &file_arg]))["data"][0]["seq"].to_string();
    let e = machine_error(
        &h.run("a", &["restore", &file_arg, "--at", &seq, "--to", &file_arg]),
        "exists",
        "usage",
    );
    assert!(e["message"].as_str().unwrap().contains("nothing was changed"), "{e}");
    let hint = e["hint"].as_str().unwrap();
    assert!(hint.contains("/tmp/keep.txt.v"), "{e}");
    assert!(hint.contains("--yes"), "{e}");
}

#[test]
fn bounded_limits_truncation_footers_and_explicit_empty_states() {
    let h = Home::new();
    h.create();

    // Explicit empty states: never silent empty stdout in --styled, and `[]` in --quiet.
    let empty_deleted_styled = h.run("a", &["versions", "--deleted", "--styled"]);
    assert_eq!(code(&empty_deleted_styled), 0);
    assert!(
        stdout(&empty_deleted_styled).contains("No deleted files in the last 30 days (0)."),
        "{}",
        stdout(&empty_deleted_styled)
    );
    assert!(!stdout(&empty_deleted_styled).contains('\x1b'));
    assert_eq!(
        json(&h.run("a", &["versions", "--deleted", "--quiet"])),
        serde_json::json!([])
    );

    let empty_conflicts_styled = h.run("a", &["conflicts", "list", "--styled"]);
    assert_eq!(code(&empty_conflicts_styled), 0);
    assert!(
        stdout(&empty_conflicts_styled).contains("No file conflicts (0)."),
        "{}",
        stdout(&empty_conflicts_styled)
    );
    assert_eq!(json(&h.run("a", &["conflicts", "--quiet"])), serde_json::json!([]));

    // Create 4 versions of a file and verify `--limit 2` returns the 2 most recent in oldest-first order + `showing 2 of 4`.
    let file = h.path("A/Documents/history.txt");
    let file_arg = file.to_string_lossy().into_owned();
    for i in 1..=4 {
        std::fs::write(&file, format!("content-{i}\n")).unwrap();
        assert_eq!(code(&h.run("a", &["sync"])), 0);
    }
    let all_v = json(&h.run("a", &["versions", &file_arg, "--limit", "0"]));
    let all_arr = all_v["data"].as_array().unwrap();
    assert_eq!(all_arr.len(), 4, "{all_v}");

    let lim_v = json(&h.run("a", &["versions", &file_arg, "--limit", "2"]));
    let lim_arr = lim_v["data"].as_array().unwrap();
    assert_eq!(lim_arr.len(), 2, "{lim_v}");
    assert_eq!(lim_arr[0]["seq"], all_arr[2]["seq"]);
    assert_eq!(lim_arr[1]["seq"], all_arr[3]["seq"]);
    assert!(lim_v["summary"].as_str().unwrap().contains("showing 2 of 4"), "{lim_v}");
    let lim_styled = h.run("a", &["versions", &file_arg, "--limit", "2", "--styled"]);
    assert!(
        stdout(&lim_styled).contains("showing 2 of 4"),
        "{}",
        stdout(&lim_styled)
    );

    // Create and delete 3 files, then verify `--limit 2` bounds `deleted` with `showing 2 of 3`.
    for i in 1..=3 {
        std::fs::write(h.path(&format!("A/Documents/d{i}.txt")), format!("d{i}")).unwrap();
    }
    assert_eq!(code(&h.run("a", &["sync"])), 0);
    for i in 1..=3 {
        std::fs::remove_file(h.path(&format!("A/Documents/d{i}.txt"))).unwrap();
    }
    assert_eq!(code(&h.run("a", &["sync"])), 0);

    let del_lim = json(&h.run("a", &["versions", "--deleted", "--limit", "2"]));
    assert_eq!(del_lim["data"].as_array().unwrap().len(), 2, "{del_lim}");
    assert!(
        del_lim["summary"].as_str().unwrap().contains("showing 2 of 3"),
        "{del_lim}"
    );
    assert_eq!(
        json(&h.run("a", &["versions", "--deleted", "--limit", "2", "--count"])),
        3
    );
    assert_eq!(
        json(&h.run("a", &["versions", "--deleted", "--limit", "0"]))["data"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    // Create 3 local conflict copies and verify `--limit 2` bounds `conflicts list` and `--styled` lists them.
    for i in 1..=3 {
        std::fs::write(
            h.path(&format!("A/Documents/c{i}.sync-conflict-20261218-010203-other.txt")),
            "theirs",
        )
        .unwrap();
    }
    let conf_lim = json(&h.run("a", &["conflicts", "list", "--limit", "2"]));
    assert_eq!(conf_lim["data"].as_array().unwrap().len(), 2, "{conf_lim}");
    assert!(
        conf_lim["summary"].as_str().unwrap().contains("showing 2 of 3"),
        "{conf_lim}"
    );
    let conf_styled = h.run("a", &["conflicts", "list", "--limit", "2", "--styled"]);
    assert!(
        stdout(&conf_styled).contains("showing 2 of 3 file conflicts"),
        "{}",
        stdout(&conf_styled)
    );
    assert!(
        stdout(&conf_styled).contains("omacloud conflicts resolve"),
        "{}",
        stdout(&conf_styled)
    );

    // `choose --limit 2` bounds items and reports truncation metadata.
    let ch_lim = json(&h.run("a", &["choose", "--limit", "2"]));
    assert_eq!(ch_lim["data"]["items"].as_array().unwrap().len(), 2, "{ch_lim}");
    assert_eq!(ch_lim["data"]["truncated"], true, "{ch_lim}");
    assert!(
        ch_lim["summary"].as_str().unwrap().contains("showing 2 of "),
        "{ch_lim}"
    );

    // `choose --folders --limit 2` bounds both `synced` and `more` and mentions both in summary.
    for i in 1..=4 {
        std::fs::create_dir_all(h.path(&format!("A/Extra{i}"))).unwrap();
    }
    let fl_lim = json(&h.run("a", &["choose", "--folders", "--limit", "2"]));
    assert_eq!(fl_lim["data"]["synced"].as_array().unwrap().len(), 2, "{fl_lim}");
    assert_eq!(fl_lim["data"]["more"].as_array().unwrap().len(), 2, "{fl_lim}");
    assert_eq!(fl_lim["data"]["truncated"], true, "{fl_lim}");
    let fl_sum = fl_lim["summary"].as_str().unwrap();
    assert!(fl_sum.contains("2 of 3 synced"), "{fl_lim}");
    assert!(fl_sum.contains("2 of 4 other home folders"), "{fl_lim}");

    // `devices list --limit 1` bounds devices when multiple exist.
    let h2 = Home::new();
    let rec2 = h2.create();
    let _fp_b = join_b(&h2, &rec2);
    let dev_lim = json(&h2.run("a", &["devices", "list", "--limit", "1"]));
    assert_eq!(dev_lim["data"]["devices"].as_array().unwrap().len(), 1, "{dev_lim}");
    assert_eq!(dev_lim["data"]["truncated"], true, "{dev_lim}");
    assert!(
        dev_lim["summary"].as_str().unwrap().contains("showing 1 of 2"),
        "{dev_lim}"
    );
    assert_eq!(json(&h2.run("a", &["devices", "list", "--limit", "1", "--count"])), 2);

    // Explicit empty state for `secrets list` (when settings enabled) and `folders list` (0 synced folders).
    assert_eq!(code(&h.run("a", &["choose", "settings", "sync"])), 0);
    let sec_empty_styled = h.run("a", &["secrets", "list", "--styled"]);
    assert_eq!(code(&sec_empty_styled), 0, "{}", stderr(&sec_empty_styled));
    assert!(
        stdout(&sec_empty_styled).contains("No secrets bundles (0)."),
        "{}",
        stdout(&sec_empty_styled)
    );
    assert_eq!(
        json(&h.run("a", &["secrets", "list", "--quiet"])),
        serde_json::json!([])
    );

    let h3 = Home::new();
    let init_empty = h3.cmd(
        "a",
        &[
            "init",
            "--no-settings",
            "--folders",
            "",
            "--repo",
            h3.path("repo").to_str().unwrap(),
            "--coordinator",
            h3.path("coord").to_str().unwrap(),
            "--device",
            "a",
        ],
    );
    let (out3, code3) = on_tty(init_empty);
    assert_eq!(code3, 0, "{out3}");
    let fl_empty = h3.run("a", &["choose", "--folders", "--styled"]);
    assert_eq!(code(&fl_empty), 0, "{}", stderr(&fl_empty));
    assert!(
        stdout(&fl_empty).contains("No folders syncing here (0)."),
        "{}",
        stdout(&fl_empty)
    );
}

#[test]
fn settings_resolve_requires_yes_off_tty_and_succeeds_with_yes() {
    let h = Home::new();
    let (repo, coord) = (h.path("repo"), h.path("coord"));
    let init = |device: &str| {
        let mut c = h.cmd(device, &["init", "--folders", "Documents", "--device", device]);
        _ = c.arg("--repo").arg(&repo).arg("--coordinator").arg(&coord);
        c
    };
    let (out, c) = on_tty(init("a"));
    assert_eq!(c, 0, "{out}");
    let recovery = out
        .lines()
        .find_map(|l| l.strip_prefix("recovery code: "))
        .unwrap()
        .trim()
        .to_string();

    // Create a shared setting on a, sync to b, then edit divergently on both to produce a held conflict.
    let a_cfg = h.path("A/.config/hypr/bindings.lua");
    let b_cfg = h.path("B/.config/hypr/bindings.lua");
    std::fs::create_dir_all(a_cfg.parent().unwrap()).unwrap();
    std::fs::write(&a_cfg, "bind = a\n").unwrap();
    assert_eq!(code(&h.run("a", &["sync"])), 0);

    let join = init("b").env("OMACLOUD_RECOVERY_CODE", &recovery).output().unwrap();
    assert_eq!(code(&join), 0, "{}{}", stdout(&join), stderr(&join));
    assert_eq!(code(&h.run("b", &["sync"])), 0);
    assert!(b_cfg.is_file(), "bindings.lua should sync to b");

    std::fs::write(&a_cfg, "bind = from-a\n").unwrap();
    assert_eq!(code(&h.run("a", &["sync"])), 0);
    std::fs::write(&b_cfg, "bind = from-b\n").unwrap();
    assert_eq!(code(&h.run("b", &["sync"])), 0);

    let st = json(&h.run("b", &["status", "--scope", "settings"]));
    assert!(
        st["data"]["settings"]["held"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == ".config/hypr/bindings.lua"),
        "expected held conflict: {st}"
    );

    // Without --yes, `conflicts resolve` refuses on a held setting, says nothing was changed, and leaves it intact.
    let e = machine_error(
        &h.run(
            "b",
            &["conflicts", "resolve", b_cfg.to_str().unwrap(), "--keep", "local"],
        ),
        "confirmation_required",
        "usage",
    );
    assert!(e["message"].as_str().unwrap().contains("nothing was changed"), "{e}");
    assert!(
        e["hint"]
            .as_str()
            .unwrap()
            .contains("Try: omacloud conflicts resolve ~/.config/hypr/bindings.lua --keep local --yes"),
        "{e}"
    );
    assert_eq!(std::fs::read_to_string(&b_cfg).unwrap(), "bind = from-b\n");

    // With --yes (and even with a literal unexpanded `~/` path), it resolves cleanly.
    let ok = json(&h.run(
        "b",
        &[
            "conflicts",
            "resolve",
            "~/.config/hypr/bindings.lua",
            "--keep",
            "local",
            "--yes",
        ],
    ));
    assert_eq!(ok["ok"], true, "{ok}");
    assert_eq!(ok["data"]["kept"], "local");
}

#[test]
fn status_reports_real_peer_counts_for_synced_folders() {
    let h = Home::new();
    let rec = h.create();
    // Ensure both a and b have Pictures as well as Documents.
    std::fs::create_dir_all(h.path("A/Pictures")).unwrap();
    std::fs::create_dir_all(h.path("B/Pictures")).unwrap();
    assert_eq!(code(&h.run("a", &["sync"])), 0);

    let _fp_b = join_b(&h, &rec);
    // b skips Pictures while keeping Documents synced.
    assert_eq!(code(&h.run("b", &["choose", "Pictures", "off"])), 0);
    assert_eq!(code(&h.run("b", &["sync"])), 0);
    assert_eq!(code(&h.run("a", &["sync"])), 0);

    let st = json(&h.run("a", &["status"]));
    let synced = st["data"]["folders"]["synced"].as_array().unwrap();
    let peers_of = |name: &str| {
        synced
            .iter()
            .find(|f| f["name"] == name)
            .and_then(|f| f["peers"].as_u64())
    };
    assert_eq!(peers_of("Documents"), Some(1), "status folders: {synced:?}");
    assert_eq!(peers_of("Pictures"), Some(0), "status folders: {synced:?}");
}

#[test]
fn interactive_restore_machine_installs_packages_after_confirmation() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    let h = Home::new();
    let (repo, coord) = (h.path("repo"), h.path("coord"));
    let fake_bin = h.path("fake-bin");
    std::fs::create_dir_all(&fake_bin).unwrap();
    let sudo_log = h.path("sudo.log");

    let write_exe = |name: &str, body: &str| {
        let p = fake_bin.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    // Device a's fake pacman reports `ripgrep` installed; device b's reports none installed.
    write_exe(
        "pacman",
        "#!/bin/sh\n\
         if [ \"$1\" = \"-Qqen\" ]; then\n\
           if [ \"$FAKE_PACMAN_EMPTY\" = \"1\" ]; then exit 0; fi\n\
           printf 'ripgrep\\n'\n\
           exit 0\n\
         fi\n\
         if [ \"$1\" = \"-Qqem\" ] || [ \"$1\" = \"-Qq\" ]; then\n\
           if [ \"$FAKE_PACMAN_EMPTY\" = \"1\" ]; then exit 0; fi\n\
           exit 0\n\
         fi\n\
         exit 0\n",
    );
    write_exe(
        "sudo",
        &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n", sudo_log.display()),
    );
    write_exe("systemctl", "#!/bin/sh\nexit 0\n");
    write_exe("nmcli", "#!/bin/sh\nexit 0\n");

    let path_env = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap_or_default());

    // Device a creates account with settings enabled and records its package list.
    let mut init_a = h.cmd("a", &["init", "--folders", "Documents", "--device", "a"]);
    _ = init_a
        .arg("--repo")
        .arg(&repo)
        .arg("--coordinator")
        .arg(&coord)
        .env("PATH", &path_env)
        .env("OMACLOUD_NO_NOTIFY", "1");
    let (out_a, c_a) = on_tty(init_a);
    assert_eq!(c_a, 0, "{out_a}");
    let recovery = out_a
        .lines()
        .find_map(|l| l.strip_prefix("recovery code: "))
        .unwrap()
        .trim()
        .to_string();
    let sync_a = h
        .cmd("a", &["sync"])
        .env("PATH", &path_env)
        .env("OMACLOUD_NO_NOTIFY", "1")
        .output()
        .unwrap();
    assert_eq!(code(&sync_a), 0, "{}", stderr(&sync_a));

    // Device b joins with recovery code and runs interactive `restore-machine --from a` (no --yes).
    let join_b = h
        .cmd(
            "b",
            &["init", "--no-settings", "--folders", "Documents", "--device", "b"],
        )
        .arg("--repo")
        .arg(&repo)
        .arg("--coordinator")
        .arg(&coord)
        .env("OMACLOUD_RECOVERY_CODE", &recovery)
        .env("PATH", &path_env)
        .env("OMACLOUD_NO_NOTIFY", "1")
        .output()
        .unwrap();
    assert_eq!(code(&join_b), 0, "{}", stderr(&join_b));

    let (mut master, slave) = pty();
    let mut cmd = h.cmd("b", &["restore", "--machine", "--from", "a"]);
    cmd.env("PATH", &path_env)
        .env("FAKE_PACMAN_EMPTY", "1")
        .env("OMACLOUD_NO_NOTIFY", "1")
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave));
    let mut child = cmd.spawn().unwrap();
    drop(cmd);
    // Answer the interactive [y/N] confirmation prompt.
    master.write_all(b"y\n").unwrap();
    master.flush().unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n @ 1..) = master.read(&mut buf) {
        out.extend_from_slice(&buf[..n]);
    }
    let status = child.wait().unwrap();
    let text = String::from_utf8_lossy(&out).replace('\r', "");
    assert_eq!(status.code(), Some(0), "{text}");
    assert!(
        sudo_log.is_file(),
        "interactive restore-machine must invoke sudo pacman after [y/N] confirmation; output:\n{text}"
    );
    let logged = std::fs::read_to_string(&sudo_log).unwrap();
    assert!(
        logged.contains("pacman -S --needed") && logged.contains("ripgrep"),
        "expected pacman install of ripgrep, got: {logged}"
    );
}

#[test]
fn mcp_revoke_rejects_empty_missing_and_ambiguous_ids() {
    let h = Home::new();
    _ = h.create();
    assert_eq!(code(&h.run("a", &["mcp", "init", "--pair-only"])), 0);

    // Seed three tokens into mcp/state.json (two sharing prefix `aa`).
    let mcp_dir = h.path("a.d/mcp");
    let state_json = serde_json::json!({
        "clients": [],
        "codes": [],
        "pair_codes": [],
        "tokens": [
            {
                "id": "aa110000",
                "client_id": "personal",
                "client_name": "One",
                "access_hash": "h1",
                "access_expires_at": 4_000_000_000u64,
                "refresh_expires_at": 4_000_000_000u64,
                "created_at": 1_700_000_000u64,
                "last_used_at": 1_700_000_000u64,
                "read_only": false
            },
            {
                "id": "aa220000",
                "client_id": "personal",
                "client_name": "Two",
                "access_hash": "h2",
                "access_expires_at": 4_000_000_000u64,
                "refresh_expires_at": 4_000_000_000u64,
                "created_at": 1_700_000_000u64,
                "last_used_at": 1_700_000_000u64,
                "read_only": false
            },
            {
                "id": "bb330000",
                "client_id": "personal",
                "client_name": "Three",
                "access_hash": "h3",
                "access_expires_at": 4_000_000_000u64,
                "refresh_expires_at": 4_000_000_000u64,
                "created_at": 1_700_000_000u64,
                "last_used_at": 1_700_000_000u64,
                "read_only": false
            }
        ]
    });
    std::fs::write(mcp_dir.join("state.json"), state_json.to_string()).unwrap();

    // Empty / whitespace id fails with `usage` and revokes nothing.
    _ = machine_error(&h.run("a", &["mcp", "revoke", ""]), "usage", "usage");
    _ = machine_error(&h.run("a", &["mcp", "revoke", "   "]), "usage", "usage");
    // Ambiguous prefix fails with `ambiguous` (`usage`) and revokes nothing.
    _ = machine_error(&h.run("a", &["mcp", "revoke", "aa"]), "ambiguous", "usage");
    // Missing id fails with `not_found`.
    _ = machine_error(&h.run("a", &["mcp", "revoke", "ffff"]), "not_found", "not_found");
    assert_eq!(
        json(&h.run("a", &["mcp", "status"]))["data"]["clients"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    // Unique prefix revokes exactly one token.
    let ok = json(&h.run("a", &["mcp", "revoke", "aa11"]));
    assert_eq!(ok["ok"], true, "{ok}");
    assert_eq!(ok["data"]["revoked"], 1);
    assert_eq!(
        json(&h.run("a", &["mcp", "status"]))["data"]["clients"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn subscription_plan_propagates_status_errors_and_checks_yearly_interval() {
    use std::io::Write as _;
    use std::net::TcpListener;

    let h = Home::new();
    _ = h.create();

    let spawn_mock = |status_line: &'static str, body: &'static str, requests: usize| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for _ in 0..requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                _ = stream.write_all(resp.as_bytes());
            }
        });
        (format!("http://{addr}"), handle)
    };

    // 1. Server 500 on GET /api/subscription must fail instead of falling back to a new checkout URL.
    let (site_err, t_err) = spawn_mock("500 Internal Server Error", r#"{"error":{"message":"site down"}}"#, 1);
    let fail_out = h
        .cmd("a", &["plan", "100gb"])
        .env("OMACLOUD_SITE", &site_err)
        .output()
        .unwrap();
    t_err.join().unwrap();
    _ = machine_error(&fail_out, "unavailable", "unavailable");

    // 2. Active 100gb yearly subscription + `--yearly` reports already-on-plan without confirmation.
    let (site_yr, t_yr) = spawn_mock(
        "200 OK",
        r#"{"active":true,"status":"active","plan":"100gb","interval":"year","storage":100000000000}"#,
        1,
    );
    let yr_out = h
        .cmd("a", &["plan", "100gb", "--yearly"])
        .env("OMACLOUD_SITE", &site_yr)
        .output()
        .unwrap();
    t_yr.join().unwrap();
    assert_eq!(code(&yr_out), 0, "{}", stderr(&yr_out));
    let yr_json = json(&yr_out);
    assert_eq!(yr_json["data"]["changed"], false, "{yr_json}");
    assert_eq!(yr_json["data"]["plan"], "100gb", "{yr_json}");
    assert_eq!(yr_json["data"]["interval"], "year", "{yr_json}");

    // 3. Active 100gb monthly subscription + `--yearly` is NOT already-on-plan (requires confirmation).
    let (site_mo, t_mo) = spawn_mock(
        "200 OK",
        r#"{"active":true,"status":"active","plan":"100gb","interval":"month","storage":100000000000}"#,
        1,
    );
    let mo_out = h
        .cmd("a", &["plan", "100gb", "--yearly"])
        .env("OMACLOUD_SITE", &site_mo)
        .output()
        .unwrap();
    t_mo.join().unwrap();
    _ = machine_error(&mo_out, "confirmation_required", "usage");

    // 4. Consolidated `omacloud plan` verb supports status, positional `100gb`, and `--set 100gb`.
    let st_plan = json(&h.run("a", &["plan"]));
    // `subscription.key` + `subscribing` were created above; verify `omacloud plan --set 100gb --yearly` works.
    let (site_set, t_set) = spawn_mock(
        "200 OK",
        r#"{"active":true,"status":"active","plan":"100gb","interval":"year","storage":100000000000}"#,
        1,
    );
    let set_out = h
        .cmd("a", &["plan", "--set", "100gb", "--yearly"])
        .env("OMACLOUD_SITE", &site_set)
        .output()
        .unwrap();
    t_set.join().unwrap();
    assert_eq!(code(&set_out), 0, "{st_plan}: {}", stderr(&set_out));
    assert_eq!(json(&set_out)["data"]["changed"], false);
}

#[test]
fn visible_help_surface_is_consolidated_and_new_verbs_work() {
    let h = Home::new();
    let help = stdout(&h.run("a", &["--help"]));
    let commands_block = help
        .split("\nCommands:\n")
        .nth(1)
        .and_then(|s| s.split("\n\nOptions:\n").next())
        .expect("Commands section in --help");
    let listed: Vec<&str> = commands_block
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert_eq!(
        listed,
        vec![
            "init",
            "status",
            "sync",
            "conflicts",
            "choose",
            "devices",
            "versions",
            "restore",
            "secrets",
            "bucket",
            "web",
            "plan",
            "mcp",
            "export",
            "help",
        ],
        "unexpected visible commands in --help:\n{commands_block}"
    );

    h.create();
    // `devices join-code` guards TTY identically to hidden `join-code`.
    _ = machine_error(&h.run("a", &["devices", "join-code"]), "terminal_required", "usage");

    // `versions --deleted` mirrors `deleted`.
    let file = h.path("A/Documents/temp.txt");
    std::fs::write(&file, "bye\n").unwrap();
    assert_eq!(code(&h.run("a", &["sync"])), 0);
    std::fs::remove_file(&file).unwrap();
    assert_eq!(code(&h.run("a", &["sync"])), 0);
    let del = json(&h.run("a", &["versions", "--deleted"]));
    assert_eq!(del["data"].as_array().unwrap().len(), 1, "{del}");

    // `sync compact` compacts storage after `--yes` confirmation.
    let e_comp = machine_error(&h.run("a", &["sync", "compact"]), "confirmation_required", "usage");
    assert!(
        e_comp["hint"]
            .as_str()
            .unwrap()
            .contains("Try: omacloud sync compact --keep-days 0 --yes"),
        "{e_comp}"
    );
    assert_eq!(code(&h.run("a", &["sync", "compact", "--yes"])), 0);

    // `choose <folder> remove` asks confirmation then removes folder from cloud.
    let e_rem = machine_error(
        &h.run("a", &["choose", "Documents", "remove"]),
        "confirmation_required",
        "usage",
    );
    assert!(
        e_rem["hint"]
            .as_str()
            .unwrap()
            .contains("Try: omacloud choose Documents remove --yes"),
        "{e_rem}"
    );
    let rem_ok = json(&h.run("a", &["choose", "Documents", "remove", "--yes"]));
    assert_eq!(rem_ok["data"]["removed_from_cloud"], serde_json::json!(["Documents"]));

    // `restore --machine` requires `--from` and `--yes`.
    let e_mach = machine_error(
        &h.run("a", &["restore", "--machine", "--from", "oldpc"]),
        "confirmation_required",
        "usage",
    );
    assert!(
        e_mach["hint"]
            .as_str()
            .unwrap()
            .contains("Try: omacloud restore --machine --from oldpc --yes"),
        "{e_mach}"
    );

    // `devices sign-out` asks confirmation then removes config cleanly.
    let e_so = machine_error(&h.run("a", &["devices", "sign-out"]), "confirmation_required", "usage");
    assert!(
        e_so["hint"]
            .as_str()
            .unwrap()
            .contains("Try: omacloud devices sign-out --yes"),
        "{e_so}"
    );
    assert_eq!(code(&h.run("a", &["devices", "sign-out", "--yes"])), 0);
    assert!(!h.path("a.toml").exists());
}
