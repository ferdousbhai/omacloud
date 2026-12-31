//! The Omacloud window: account, devices, settings sync, and the keys and
//! recovery code. It works through the `omacloud` CLI (`status` to read, the
//! usual subcommands to act, all with `--json`: it reads the envelope's
//! `data`, or its `error`), so it holds no keys or state of its own and never
//! races the daemon over them. The commands that print a secret (`init`,
//! `join-code`) print it only to a terminal: the app runs those on a
//! pseudo-terminal of its own.
//!
//! `omacloud open [overview|devices|settings|secrets]` starts it on
//! that page: the CLI execs this program, installed as
//! /usr/lib/omacloud/omacloud-app. `OMACLOUD_BIN` picks the CLI (default:
//! `omacloud` on PATH; `omacloud open` hands on itself) and `OMACLOUD_CONFIG`
//! a config other than the default.
//!
//! Every word the window shows is in Omarchy's language and follows a switch
//! live. The CLI speaks English: its failures are shown in the language by
//! their `code` where the set is fixed ([`Failure::known`]), and as the CLI
//! wrote them otherwise.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    process::{Command, Stdio},
    rc::{Rc, Weak},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use omui::gtk::{self, gio, glib, prelude::*};
use omui::i18n::{self, bind_tooltip};
use omui::{Appearance, Dialog, EmptyState, ExpanderRow, Group, Nav, Row, icons::name, tr, trn};
use serde_json::Value;

/// The GApplication id, for D-Bus: one that was already this, so a running
/// window is found and brought forward by every version.
const APP_ID: &str = "com.ferdousbhai.Omacloud";
/// Omarchy's one name: the command, the package, the `.desktop` file, the
/// icon and the Wayland app id of every window (omui sets it).
const NAME: &str = "omacloud";

const APP_CSS: &str = "\
.attention-dot { min-width: 6px; min-height: 6px; border-radius: 999px; background-color: @om_accent; }\n\
.sync-progress trough { min-height: 4px; border-radius: 2px; background-color: alpha(@om_text, 0.14); }\n\
.sync-progress progress { min-height: 4px; border-radius: 2px; background-color: @om_accent; }\n\
.storage-warn progress { background-color: @om_warning; }\n\
.storage-full progress { background-color: @om_danger; }\n";

fn main() -> glib::ExitCode {
    i18n::register_all(&[("en", include_str!("i18n/en.json"))]);
    let mut args = std::env::args();
    let argv0 = args.next().unwrap_or_default();
    // One window: launching again brings it forward instead of opening another. The page asked for goes to GTK as
    // `omacloud:<page>`, which it hands to the window already open (a notification's `omacloud open devices`),
    // where an argument of our own would stay with the launch that read it.
    let app = omui::application_opening(
        APP_ID,
        NAME,
        "Omacloud",
        APP_CSS,
        |app| build(app, None),
        |app, asked| {
            let page = asked
                .first()
                .and_then(|f| f.uri().strip_prefix(PAGE_URI).map(str::to_owned));
            match app.active_window() {
                Some(window) => {
                    _ = WidgetExt::activate_action(&window, "win.open", Some(&page.unwrap_or_default().to_variant()));
                    window.present();
                }
                None => build(app, page.as_deref()),
            }
        },
    );
    let page = args.next().map(|page| format!("{PAGE_URI}{page}"));
    app.run_with_args(&[Some(argv0), page].into_iter().flatten().collect::<Vec<_>>())
}

/// What a page asked for at launch is handed over as: `omacloud:devices`.
const PAGE_URI: &str = "omacloud:";

/// A command that failed. What the CLI said is kept in its English, and put
/// in the user's language only as it is shown ([`Failure::shown`]), so text
/// that stays on screen is shown anew after a switch.
#[derive(Clone, Debug)]
struct Failure {
    /// The CLI's error code; one of the app's own (`app-…`) for a failure of
    /// running it at all; empty for a text-mode run or another program.
    code: String,
    /// The error's kind (`setup`, `unavailable`, …), from the CLI.
    kind: String,
    /// Whether `omacloud` said it, whose codes [`Failure::known`] knows.
    omacloud: bool,
    /// What went wrong, as the program said it, or the app's detail.
    message: String,
    /// The program's advice on fixing it.
    hint: String,
}

impl Failure {
    /// What another program, or a text-mode run, said, as it said it.
    fn said(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            code: String::new(),
            kind: String::new(),
            omacloud: false,
            message: message.into(),
            hint: hint.into(),
        }
    }

    /// A failure of the app's own: `code` names it, `detail` is filled in.
    fn local(code: &str, detail: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            ..Self::said(detail, "")
        }
    }

    /// The failures whose meaning is fixed, said in the user's language
    /// whatever detail the CLI gave; None for the rest.
    fn known(&self) -> Option<String> {
        let text = match self.code.as_str() {
            "app-run" => return Some(tr!("Couldn't run {}", self.message)),
            "app-terminal" => return Some(tr!("Couldn't give the command a terminal: {}", self.message)),
            "app-crashed" => tr("The command stopped before it was done."),
            "app-silent" => return Some(tr!("{} failed without saying why.", self.message)),
            _ if !self.omacloud => return None,
            "not_set_up" => tr("This computer isn't set up with Omacloud yet."),
            "storage_gone" => tr(
                "This computer was set up on storage Omacloud no longer uses. Set it up again: your files here stay \
                 as they are.",
            ),
            "dropbox_not_allowed" => {
                tr("Omacloud wasn't allowed in Dropbox. Try again, and click Allow in the browser.")
            }
            "dropbox_code_rejected" => tr("Dropbox didn't let Omacloud in. Allow it again in the browser."),
            "gdrive_not_allowed" => {
                tr("Omacloud wasn't allowed in Google Drive. Try again, and click Allow in the browser.")
            }
            "gdrive_code_rejected" => tr("Google Drive didn't let Omacloud in. Allow it again in the browser."),
            "gdrive_not_configured" => tr("This build of Omacloud has no Google Drive sign-in set up yet."),
            "not_approved" => tr(
                "This computer isn't approved yet. On a computer that syncs, approve it under Devices by its \
                 fingerprint.",
            ),
            "removed" => tr("This computer was removed from the account. Its files here stay as they are."),
            "recovery_code_rejected" => tr("That recovery code doesn't open this account. Check it and try again."),
            "join_code_rejected" => {
                tr("That join code doesn't work. Copy the whole code again from Show Join Code on your other computer.")
            }
            "no_account" => tr(
                "There is no Omacloud account in this storage. Check that it's the Google Drive, Dropbox or bucket \
                 the code is for.",
            ),
            "no_hard_links" => tr(
                "That folder can't keep an account: its drive has no hard links. Use a drive formatted as ext4 or \
                 btrfs, or a NAS's NFS share.",
            ),
            "folder_not_writable" => tr("That folder can't be written to. Check the drive and who may write there."),
            "key_refused" => tr(
                "Your storage refused the key. Check the key's ID and secret, and that it may read and write the \
                 bucket; on Dropbox or Google Drive, allow Omacloud again.",
            ),
            "settings_off" => tr("This travels with settings sync, which is off here. Turn it on under Omarchy."),
            "already_set_up" => tr("This computer is already set up."),
            _ => return None,
        };
        Some(text)
    }

    /// What the program said: its message, and its fix when it gave one.
    fn english(&self) -> String {
        let mut hint = self.hint.chars();
        match hint.next() {
            Some(first) => {
                let sep = if self.message.ends_with(['.', '!', '?']) {
                    " "
                } else {
                    ". "
                };
                format!("{}{sep}{}{}", self.message, first.to_uppercase(), hint.as_str())
            }
            None => self.message.clone(),
        }
    }

    /// What to show, in the language of the moment where the failure is one
    /// [`Failure::known`] knows, and as the program said it otherwise.
    fn shown(&self) -> String {
        self.known().unwrap_or_else(|| self.english())
    }
}

/// `argv` as a command: `omacloud ...` means the CLI with this app's config.
fn command(argv: &[String], env: &[(String, String)], json: bool) -> Command {
    let (program, args) = argv.split_first().expect("a program to run");
    let mut cmd = if program == "omacloud" {
        let mut c = Command::new(std::env::var("OMACLOUD_BIN").unwrap_or_else(|_| program.clone()));
        if let Ok(config) = std::env::var("OMACLOUD_CONFIG") {
            c.arg("--config").arg(config);
        }
        if json {
            c.arg("--json");
        }
        c
    } else {
        Command::new(program)
    };
    cmd.args(args);
    if json && program != "omacloud" {
        cmd.arg("--json");
    }
    cmd.env("RUST_LOG", "warn")
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null());
    cmd
}

/// A failure from what a text-mode run left on stderr: its `error: ` line
/// (or the last line that says something) and the `hint: ` after it. A
/// program that said nothing is named.
fn text_failure(stderr: &[u8], program: &str) -> Failure {
    let err = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
    let error = lines.iter().rposition(|l| l.starts_with("error: "));
    let Some(message) = error
        .map(|i| &lines[i]["error: ".len()..])
        .or_else(|| lines.last().copied())
    else {
        return Failure::local("app-silent", program);
    };
    let hint = error
        .and_then(|i| lines[i + 1..].iter().find_map(|l| l.strip_prefix("hint: ")))
        .unwrap_or_default();
    Failure::said(message, hint)
}

/// Run another program to completion: its stdout, or the last line of
/// stderr on failure.
fn run(argv: &[String]) -> Result<String, Failure> {
    let out = command(argv, &[], false)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| Failure::local("app-run", format!("{}: {e}", argv[0])))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    Err(text_failure(&out.stderr, &argv[0]))
}

/// Run `omacloud ...` (or another program with the same contract) with
/// `--json`: the result's `data`, or its error.
fn cli(argv: &[String], env: &[(String, String)]) -> Result<Value, Failure> {
    let out = command(argv, env, true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| Failure::local("app-run", format!("{}: {e}", argv[0])))?;
    let mut result = envelope(&out.stdout, &out.stderr, &argv[0]);
    if let Err(e) = &mut result {
        e.omacloud = argv[0] == "omacloud";
    }
    result
}

/// What a `--json` run printed: the result's `data`, or its error. A result
/// is on stdout, and stands even when the command then fell short of
/// something (the app has always taken the result then). A failure is the
/// error object, the last line on stderr after any warning logged before
/// it; an older omacloud printed it on stdout instead, and is still read.
fn envelope(stdout: &[u8], stderr: &[u8], program: &str) -> Result<Value, Failure> {
    let parse = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).ok();
    let error = String::from_utf8_lossy(stderr);
    let last = error.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or_default();
    let found = parse(stdout).or_else(|| parse(last.as_bytes()));
    match found {
        Some(v) if v["ok"] == Value::Bool(true) => Ok(v["data"].clone()),
        Some(v) if v["ok"] == Value::Bool(false) => Err(Failure {
            code: text(&v["error"]["code"]),
            kind: text(&v["error"]["kind"]),
            ..Failure::said(text(&v["error"]["message"]), text(&v["error"]["hint"]))
        }),
        // no envelope: it crashed, or is an omacloud from before the contract
        _ => Err(text_failure(stderr, program)),
    }
}

/// A JSON error object on the last non-empty line of `stderr`, if present.
fn stderr_error(stderr: &[u8], omacloud: bool) -> Option<Failure> {
    let error = String::from_utf8_lossy(stderr);
    let last = error.lines().rev().find(|l| !l.trim().is_empty())?;
    let v: Value = serde_json::from_str(last).ok()?;
    (v["ok"] == Value::Bool(false)).then(|| Failure {
        code: text(&v["error"]["code"]),
        kind: text(&v["error"]["kind"]),
        omacloud,
        ..Failure::said(text(&v["error"]["message"]), text(&v["error"]["hint"]))
    })
}

/// Result of a `--json` CLI command: its parsed `data` on stdout, plus any
/// `fell_short` failure printed on stderr beside an `ok: true` result (exit 1).
#[derive(Debug)]
struct JsonOutput {
    data: Value,
    fell_short: Option<Failure>,
}

/// Failure of a `--json` CLI command, together with the raw stderr text so
/// callers can inspect diagnostics printed before the JSON error envelope.
#[derive(Debug)]
struct JsonFailure {
    failure: Failure,
    stderr: String,
}

fn parse_json_output(
    stdout: &[u8],
    stderr: &[u8],
    success: bool,
    program: &str,
    is_omacloud: bool,
) -> Result<JsonOutput, Box<JsonFailure>> {
    let stderr_text = String::from_utf8_lossy(stderr).into_owned();
    match envelope(stdout, stderr, program) {
        Ok(data) => {
            let fell_short = stderr_error(stderr, is_omacloud)
                .or_else(|| (!success && !stderr_text.trim().is_empty()).then(|| text_failure(stderr, program)));
            Ok(JsonOutput { data, fell_short })
        }
        Err(mut failure) => {
            failure.omacloud = is_omacloud;
            Err(Box::new(JsonFailure {
                failure,
                stderr: stderr_text,
            }))
        }
    }
}

/// Run `omacloud ...` with `--json` on pipes (no PTY, detached from any
/// controlling terminal), stopping its child if `stoppable` is cancelled.
fn cli_json(
    argv: &[String],
    env: &[(String, String)],
    stoppable: Option<Arc<Stoppable>>,
) -> Result<JsonOutput, Box<JsonFailure>> {
    let is_omacloud = argv[0] == "omacloud";
    let spawn_err = |e: std::io::Error| {
        Box::new(JsonFailure {
            failure: Failure::local("app-run", format!("{}: {e}", argv[0])),
            stderr: String::new(),
        })
    };
    let mut cmd = command(argv, env, true);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    // Detach from any controlling terminal so `sudo` fails fast instead of
    // blocking on `/dev/tty` when the app was started from a terminal.
    // SAFETY: `setsid` is async-signal-safe and runs only in the forked child.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    if stoppable.as_ref().is_some_and(|s| s.is_cancelled()) {
        return Err(Box::new(JsonFailure {
            failure: Failure::local("app-crashed", ""),
            stderr: String::new(),
        }));
    }
    let mut child = cmd.spawn().map_err(spawn_err)?;
    if let Some(s) = &stoppable {
        s.attach(child.id());
    }
    let mut stderr = child.stderr.take();
    let errors = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut e) = stderr.take() {
            _ = e.read_to_end(&mut buf);
        }
        buf
    });
    let mut stdout = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        _ = out.read_to_end(&mut stdout);
    }
    if let Some(s) = &stoppable {
        s.disarm_before_wait();
    }
    let status = child.wait();
    let stderr = errors.join().unwrap_or_default();
    let status = status.map_err(spawn_err)?;
    parse_json_output(&stdout, &stderr, status.success(), &argv[0], is_omacloud)
}

/// A new pseudo-terminal: its controlling side and its terminal side.
/// Neither descriptor survives an exec (`O_CLOEXEC` from the start, so no
/// process another thread starts meanwhile gets one either): only the
/// child's stdin and stdout, dup2ed onto it, are the terminal. Otherwise
/// the child, and a process it leaves running, would keep the terminal side
/// open (and the reading here would wait for that process to end), and the
/// controlling side, which reads what the child prints.
fn pty() -> std::io::Result<(File, OwnedFd)> {
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    let fail = |r: libc::c_int| {
        if r < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(r)
        }
    };
    // SAFETY: each call gets a descriptor it owns from here on, or fails
    unsafe {
        let master = File::from_raw_fd(fail(libc::posix_openpt(flags))?);
        let fd = master.as_raw_fd();
        fail(libc::grantpt(fd))?;
        fail(libc::unlockpt(fd))?;
        let mut name = [0 as libc::c_char; 128];
        let r = libc::ptsname_r(fd, name.as_mut_ptr(), name.len());
        if r != 0 {
            return Err(std::io::Error::from_raw_os_error(r));
        }
        let slave = OwnedFd::from_raw_fd(fail(libc::open(name.as_ptr(), flags))?);
        Ok((master, slave))
    }
}

/// Run `omacloud ...` with its stdin and stdout on a pseudo-terminal of
/// this app's own: the commands that print a secret print it only to a
/// person's terminal (both of them one), and this window is the owner's.
/// What it printed there, or its error. `stoppable`, when given, learns the
/// command's pid and the first web address it prints.
fn cli_tty(argv: &[String], env: &[(String, String)], stoppable: Option<Arc<Stoppable>>) -> Result<String, Failure> {
    if stoppable.as_ref().is_some_and(|s| s.is_cancelled()) {
        return Err(Failure::local("app-crashed", ""));
    }
    let no_terminal = |e: std::io::Error| Failure::local("app-terminal", e.to_string());
    let (mut master, slave) = pty().map_err(no_terminal)?;
    let mut cmd = command(argv, env, false);
    let stdin = slave.try_clone().map_err(no_terminal)?;
    cmd.env("OMACLOUD_ERROR_FORMAT", "json")
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(slave))
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| Failure::local("app-run", format!("{}: {e}", argv[0])))?;
    if let Some(s) = &stoppable {
        s.attach(child.id());
    }
    // the terminal side closes with the child: reading then ends
    drop(cmd);
    // nobody answers on this terminal: an end of input (^D) waits there,
    // so a question the CLI would ask ends at once instead of hanging
    _ = master.write_all(b"\x04");
    let mut stderr = child.stderr.take();
    let stoppable_err = stoppable.clone();
    let errors = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Some(Ok(n @ 1..)) = stderr.as_mut().map(|e| e.read(&mut chunk)) {
            buf.extend_from_slice(&chunk[..n]);
            if let Some(s) = &stoppable_err {
                s.saw(&buf);
            }
        }
        buf
    });
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    // EIO once the child closed the terminal; retry on EINTR
    loop {
        match master.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if let Some(s) = &stoppable {
        s.disarm_before_wait();
    }
    let status = child.wait();
    let status = status.map_err(|e| Failure::local("app-run", format!("{}: {e}", argv[0])))?;
    let errors = errors.join().unwrap_or_default();
    if status.success() {
        return Ok(String::from_utf8_lossy(&out).replace('\r', ""));
    }
    let mut failure = match envelope(b"", &errors, &argv[0]) {
        Err(f) => f,
        Ok(_) => text_failure(&errors, &argv[0]),
    };
    failure.omacloud = argv[0] == "omacloud";
    Err(failure)
}

/// Run `job` in the background, then hand its result to `then` on the main
/// loop: [`omui::background`], which holds the application until `then` has
/// run. Closing the last window would otherwise end the application under a
/// command that is still running, and what `then` does with its answer
/// (starting the daemon once setup is done, writing the files a restore
/// listed) would never happen; the app stays, with no window, until its work
/// is done.
fn in_background<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, Failure> + Send + 'static,
    then: impl FnOnce(Result<T, Failure>) + 'static,
) {
    omui::background(job, move |result| {
        then(result.unwrap_or_else(|_| Err(Failure::local("app-crashed", ""))));
    });
}

fn owned(argv: &[&str]) -> Vec<String> {
    argv.iter().map(|s| (*s).to_string()).collect()
}

/// [`run`] in the background.
fn run_then(argv: &[&str], then: impl FnOnce(Result<String, Failure>) + 'static) {
    let argv = owned(argv);
    in_background(move || run(&argv), then);
}

/// [`cli`] in the background.
fn cli_then(argv: &[&str], env: Vec<(String, String)>, then: impl FnOnce(Result<Value, Failure>) + 'static) {
    let argv = owned(argv);
    in_background(move || cli(&argv, &env), then);
}

/// [`cli_tty`] in the background.
fn tty_then(argv: &[&str], env: Vec<(String, String)>, then: impl FnOnce(Result<String, Failure>) + 'static) {
    stoppable_then(argv, env, None, then);
}

/// [`cli_json`] in the background.
fn cli_json_then(
    argv: &[&str],
    env: Vec<(String, String)>,
    stoppable: Option<Arc<Stoppable>>,
    then: impl FnOnce(Result<JsonOutput, Box<JsonFailure>>) + 'static,
) {
    let argv = owned(argv);
    omui::background(
        move || cli_json(&argv, &env, stoppable),
        move |result| {
            then(result.unwrap_or_else(|_| {
                Err(Box::new(JsonFailure {
                    failure: Failure::local("app-crashed", ""),
                    stderr: String::new(),
                }))
            }));
        },
    );
}

/// [`tty_then`] for a command the window may stop.
fn stoppable_then(
    argv: &[&str],
    env: Vec<(String, String)>,
    stoppable: Option<Arc<Stoppable>>,
    then: impl FnOnce(Result<String, Failure>) + 'static,
) {
    let argv = owned(argv);
    in_background(move || cli_tty(&argv, &env, stoppable), then);
}

/// A command the window can stop: its pid once it started, and the first web
/// address it printed, where a payment or a sign-in waits, to open again.
/// Holding `state` across `kill(2)` and disarming `pid` to `0` before `wait()`
/// guarantees we never signal a recycled PID or miss an early Cancel.
#[derive(Default)]
struct StoppableState {
    pid: u32,
    cancelled: bool,
}

#[derive(Default)]
struct Stoppable {
    state: Mutex<StoppableState>,
    link: Mutex<Option<String>>,
}

impl Stoppable {
    fn is_cancelled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancelled
    }

    #[cfg(test)]
    fn pid(&self) -> u32 {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).pid
    }

    fn attach(&self, pid: u32) {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.pid = pid;
        if st.cancelled {
            // Cancel arrived before `spawn()` stored the pid.
            // SAFETY: a signal to the unreaped command this window just started, by its pid
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        }
    }

    fn disarm_before_wait(&self) {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let pid = std::mem::take(&mut st.pid);
        if pid != 0 && st.cancelled {
            // SAFETY: `child.wait()` has not reaped `pid` yet, so it cannot be recycled.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        }
    }

    fn saw(&self, printed: &[u8]) {
        let mut link = self.link.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if link.is_none() {
            let text = String::from_utf8_lossy(printed);
            *link = text
                .find("https://")
                .map(|at| text[at..].split_whitespace().next().unwrap_or_default().to_owned());
        }
    }

    fn link(&self) -> Option<String> {
        self.link
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn stop(&self) {
        let mut st = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.cancelled = true;
        if st.pid != 0 {
            // SAFETY: `st.pid` is cleared before `child.wait()`, so this targets our unreaped child.
            unsafe { libc::kill(st.pid as libc::pid_t, libc::SIGTERM) };
        }
    }
}

/// How long a folder size measured by `du` stays fresh before re-measuring.
const SIZE_TTL: Duration = Duration::from_secs(60);
/// Maximum concurrent `du -sb` workers, isolated from GLib's shared `gio::spawn_blocking` pool.
const DU_WORKERS: usize = 2;
/// Minimum interval between background quiet `omacloud status` refreshes.
const QUIET_REFRESH_COOLDOWN: Duration = Duration::from_secs(5);

fn probe_dir_size(path: &str) -> Option<u64> {
    std::path::Path::new(path)
        .is_dir()
        .then(|| {
            Command::new("du")
                .args(["-sb", "--", path])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .split_whitespace()
                        .next()?
                        .parse::<u64>()
                        .ok()
                })
        })
        .flatten()
}

struct SizeQueueState {
    pending: VecDeque<(String, omui::Sender<Option<u64>>)>,
    workers: usize,
    closed: bool,
}

type SizeProbe = Arc<dyn Fn(&str) -> Option<u64> + Send + Sync>;

/// Dedicated low-concurrency worker pool for `du -sb` folder size probes so disk
/// scans never saturate GLib's shared `gio::spawn_blocking` pool used by CLI calls.
struct SizePool {
    shared: Arc<(Mutex<SizeQueueState>, Condvar)>,
    max_workers: usize,
    probe: SizeProbe,
}

impl SizePool {
    fn new(max_workers: usize) -> Self {
        Self::with_probe(max_workers, probe_dir_size)
    }

    fn with_probe(max_workers: usize, probe: impl Fn(&str) -> Option<u64> + Send + Sync + 'static) -> Self {
        Self {
            shared: Arc::new((
                Mutex::new(SizeQueueState {
                    pending: VecDeque::new(),
                    workers: 0,
                    closed: false,
                }),
                Condvar::new(),
            )),
            max_workers: max_workers.max(1),
            probe: Arc::new(probe),
        }
    }

    fn probe(&self, path: String) -> omui::Receiver<Option<u64>> {
        let (tx, rx) = omui::channel();
        let spawn_worker = {
            let mut st = self.shared.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.closed {
                return rx;
            }
            st.pending.push_back((path, tx));
            if st.workers < self.max_workers {
                st.workers += 1;
                true
            } else {
                false
            }
        };
        if spawn_worker {
            let shared = self.shared.clone();
            let probe = self.probe.clone();
            let spawned = std::thread::Builder::new().name("omacloud-du".into()).spawn(move || {
                loop {
                    let job = {
                        let mut st = shared.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        loop {
                            if st.closed {
                                st.workers = st.workers.saturating_sub(1);
                                return;
                            }
                            if let Some(job) = st.pending.pop_front() {
                                break job;
                            }
                            st = shared.1.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                    };
                    let (path, tx) = job;
                    if !tx.is_closed() {
                        let _ = tx.send((probe)(&path));
                    }
                }
            });
            if spawned.is_err() {
                let mut st = self.shared.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                st.workers = st.workers.saturating_sub(1);
            }
        }
        self.shared.1.notify_one();
        rx
    }
}

impl Drop for SizePool {
    fn drop(&mut self) {
        let mut st = self.shared.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.closed = true;
        st.pending.clear();
        self.shared.1.notify_all();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshPlan {
    Now,
    After(Duration),
    Defer,
}

/// Coordinates quiet `omacloud status` refreshes against `bar.json` transitions so
/// fast syncs and in-flight status queries never drop a transition or regress Overview.
struct RefreshGate {
    cooldown: Duration,
    in_flight: bool,
    pending: bool,
    timer_armed: bool,
    last_at: Option<Instant>,
    bar_gen: u64,
    in_flight_bar_gen: u64,
}

impl Default for RefreshGate {
    fn default() -> Self {
        Self::new(QUIET_REFRESH_COOLDOWN)
    }
}

impl RefreshGate {
    fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            in_flight: false,
            pending: false,
            timer_armed: false,
            last_at: None,
            bar_gen: 0,
            in_flight_bar_gen: 0,
        }
    }

    fn on_start_status(&mut self, now: Instant) {
        self.in_flight = true;
        self.pending = false;
        self.last_at = Some(now);
        self.in_flight_bar_gen = self.bar_gen;
    }

    fn on_quiet_request(&mut self, now: Instant) -> RefreshPlan {
        if self.in_flight {
            return RefreshPlan::Defer;
        }
        let cooled = self
            .last_at
            .is_none_or(|t| now.saturating_duration_since(t) >= self.cooldown);
        if cooled {
            self.pending = false;
            RefreshPlan::Now
        } else {
            RefreshPlan::Defer
        }
    }

    fn on_bar_state_changed(&mut self, now: Instant) -> RefreshPlan {
        self.bar_gen = self.bar_gen.wrapping_add(1);
        self.pending = true;
        self.plan_pending(now)
    }

    fn on_timer_fired(&mut self, now: Instant) -> RefreshPlan {
        self.timer_armed = false;
        self.plan_pending(now)
    }

    fn on_status_done(&mut self, now: Instant) -> (bool, RefreshPlan) {
        self.in_flight = false;
        let stale_bar = self.bar_gen != self.in_flight_bar_gen;
        if !self.pending {
            return (stale_bar, RefreshPlan::Defer);
        }
        if stale_bar {
            // A `bar.json` state transition happened while this status query was in flight:
            // re-query right away instead of waiting out the cooldown on stale state.
            self.pending = false;
            return (true, RefreshPlan::Now);
        }
        (false, self.plan_pending(now))
    }

    fn plan_pending(&mut self, now: Instant) -> RefreshPlan {
        if !self.pending || self.in_flight {
            return RefreshPlan::Defer;
        }
        let wait = self
            .last_at
            .and_then(|t| self.cooldown.checked_sub(now.saturating_duration_since(t)))
            .filter(|d| !d.is_zero());
        match wait {
            Some(remaining) => {
                if self.timer_armed {
                    RefreshPlan::Defer
                } else {
                    self.timer_armed = true;
                    RefreshPlan::After(remaining)
                }
            }
            None => {
                self.pending = false;
                RefreshPlan::Now
            }
        }
    }
}

/// Apply an updated `bar.json` snapshot to the cached `status` payload.
/// Returns `(patched, need_full)` — whether `cur` changed and whether a full
/// `omacloud status` refresh is needed.
fn apply_bar_update(cur: &mut Value, new_bar: Value) -> (bool, bool) {
    let (bar_changed, state_changed) = {
        let old = &cur["daemon_says"];
        let state_changed = old["state"] != new_bar["state"]
            || old["text"] != new_bar["text"]
            || old["sticky"] != new_bar["sticky"]
            || old["requests"] != new_bar["requests"]
            || old["conflicts"] != new_bar["conflicts"]
            || old["noisy"] != new_bar["noisy"]
            || old["synced_at"] != new_bar["synced_at"];
        (old != &new_bar, state_changed)
    };
    let mut patched = false;
    let is_stopped = new_bar["state"] == "stopped" || new_bar["sticky"] == Value::Bool(true);
    if is_stopped && cur["daemon"] != Value::Bool(false) {
        cur["daemon"] = Value::Bool(false);
        patched = true;
    }
    if bar_changed {
        cur["daemon_says"] = new_bar;
        patched = true;
    }
    (patched, state_changed)
}

#[derive(Default)]
struct InFlight {
    sync: Cell<bool>,
    web_link: Cell<bool>,
    join_code: Cell<bool>,
    icloud: Cell<bool>,
    restore: Cell<bool>,
}

/// The last status slice rendered into each tab, so refreshes only rebuild
/// pages whose content actually changed.
#[derive(Default)]
struct RenderedPages {
    overview: Option<Value>,
    devices: Option<Value>,
    settings: Option<Value>,
    secrets: Option<Value>,
}

impl RenderedPages {
    fn clear(&mut self) {
        self.overview = None;
        self.devices = None;
        self.settings = None;
        self.secrets = None;
    }
}

struct Ui {
    window: gtk::ApplicationWindow,
    stack: gtk::Stack,
    /// Its tabs and sync button, which mean nothing until setup is done.
    header: gtk::HeaderBar,
    tabs_bar: gtk::Box,
    sync_button: gtk::Button,
    shell: Rc<omui::Shell>,
    overview: gtk::Box,
    devices: gtk::Box,
    settings: gtk::Box,
    secrets: gtk::Box,
    /// Live sync progress widgets on Overview, updated in place without rebuilding the page.
    progress: RefCell<Option<ProgressWidgets>>,
    /// Keeps the `bar.json` watcher alive for the lifetime of the window.
    bar_monitor: RefCell<Option<gio::FileMonitor>>,
    /// Whether `recall` was found on `$PATH` when the window opened.
    has_recall: bool,
    /// Whether the overview page holds setup, which may be partway through.
    setting_up: Cell<bool>,
    /// Show the post-setup Connect AI prompt once after a new account finishes setup.
    post_setup_ai: Cell<bool>,
    /// Setup's pages while they are shown, for drawing them again in another language.
    setup_nav: RefCell<Option<omui::WeakNav>>,
    /// The last `omacloud status`: the pages are drawn from it, after each
    /// change and again after a switch of language.
    status: RefCell<Option<Result<Value, Failure>>>,
    /// Per-page rendered keys for incremental redraws.
    rendered: RefCell<RenderedPages>,
    /// Generation counter for `refresh()`, so older out-of-order responses are ignored.
    refresh_gen: Cell<u64>,
    /// Coordinates quiet refreshes and `bar.json` transitions without dropping updates.
    refresh_gate: RefCell<RefreshGate>,
    /// In-flight guards for async actions that shouldn't double-open dialogs or pile up.
    busy: InFlight,
    /// Dedicated low-concurrency worker pool for `du -sb` folder size probes.
    size_pool: SizePool,
    /// Each folder's size (or failed probe `None`) as `du` last measured it, with timestamp,
    /// so redraws show cached sizes at once and failed probes stay cached for `SIZE_TTL`.
    sizes: RefCell<HashMap<String, (Option<u64>, Instant)>>,
    /// Rows waiting on a background `du` measurement, keyed by path.
    sizing: RefCell<HashMap<String, Vec<SizeWaiter>>>,
}

type SizeWaiter = (Row, u64, Option<Rc<dyn Fn()>>);

struct ProgressWidgets {
    title: gtk::Label,
    bar: gtk::ProgressBar,
    meta: gtk::Label,
}

/// Makes `child` all that a page of the window holds.
fn put(page: &gtk::Box, child: &impl IsA<gtk::Widget>) {
    omui::clear(page);
    child.set_hexpand(true);
    page.append(child);
}

/// Replaces a scrolled page while preserving its vertical scroll offset.
fn put_keeping_scroll(page: &gtk::Box, child: &gtk::ScrolledWindow) {
    let scroll = page
        .first_child()
        .and_downcast::<gtk::ScrolledWindow>()
        .map(|s| s.vadjustment().value())
        .unwrap_or(0.0);
    put(page, child);
    if scroll > 0.0 {
        let weak = child.downgrade();
        glib::idle_add_local_once(move || {
            if let Some(scrolled) = weak.upgrade() {
                scrolled.vadjustment().set_value(scroll);
            }
        });
    }
}

/// `daemon_says` slice for `overview_key`: excludes `"at"` (30s heartbeat) and `"progress"`
/// (updated in place at 4 Hz), keeping `"has_progress"` so showing/hiding the row rebuilds once.
fn daemon_says_key(said: &Value) -> Value {
    let Some(obj) = said.as_object() else {
        return said.clone();
    };
    let mut kept = serde_json::Map::with_capacity(obj.len());
    for (k, v) in obj {
        if k != "at" && k != "progress" {
            kept.insert(k.clone(), v.clone());
        }
    }
    kept.insert(
        "has_progress".into(),
        Value::Bool(obj.get("progress").is_some_and(Value::is_object)),
    );
    Value::Object(kept)
}

fn overview_key(s: &Value, post_setup_ai: bool) -> Value {
    let synced_at = s["synced_at"].as_u64();
    serde_json::json!({
        "folders": &s["folders"],
        "file_conflicts": &s["file_conflicts"],
        "daemon": &s["daemon"],
        "paused": &s["paused"],
        "synced_at": synced_at,
        "synced_when": synced_at.map(synced_when),
        "fresh": synced_at.is_some_and(|t| secs_since(t) < 3600),
        "repo": &s["repo"],
        "role": &s["this_device"]["role"],
        "fingerprint": &s["this_device"]["fingerprint"],
        "daemon_says": daemon_says_key(&s["daemon_says"]),
        "offline": &s["offline"],
        "noisy": &s["noisy"],
        "storage": &s["storage"],
        "account_fingerprint": &s["account_fingerprint"],
        "account": &s["account"],
        "synced_head": &s["synced_head"],
        "epoch": &s["epoch"],
        "settings_on": &s["settings"]["on"],
        "post_setup_ai": post_setup_ai,
    })
}

/// Keeps `value` alive until `owner` is destroyed, returning a weak handle for child
/// widget signal closures so they cannot form reference cycles back to their owning group.
fn own_with<T: 'static>(owner: &impl IsA<gtk::Widget>, value: Rc<T>) -> Weak<T> {
    let weak = Rc::downgrade(&value);
    let held = RefCell::new(Some(value));
    owner.as_ref().connect_destroy(move |_| {
        held.borrow_mut().take();
    });
    weak
}

fn devices_key(s: &Value) -> Value {
    serde_json::json!({
        "requests": &s["requests"],
        "this_device": &s["this_device"],
        "repo_kind": &s["repo"]["kind"],
        "hosted": s["storage"].is_object(),
        "devices": &s["devices"],
        "removed": &s["removed"],
    })
}

fn settings_key(s: &Value) -> Value {
    s["settings"].clone()
}

fn secrets_key(s: &Value) -> Value {
    serde_json::json!({
        "settings_on": &s["settings"]["on"],
        "secrets": &s["secrets"],
        "secrets_preview": &s["secrets_preview"],
    })
}

impl Ui {
    fn toast(&self, text: &str) {
        self.shell.toast(text);
    }

    fn is_open(&self) -> bool {
        self.window.application().is_some()
    }

    /// Run an action, say how it went, and show the new state.
    fn act(self: &Rc<Self>, argv: &[&str], done: &str) {
        let (ui, done) = (self.clone(), done.to_string());
        let then = move |r: Result<(), Failure>| {
            if r.is_err() {
                // Force page rebuild so any switch visually snaps back to server state.
                ui.rendered.borrow_mut().clear();
            }
            ui.toast(&r.map_or_else(|e| e.shown(), |()| done));
            ui.refresh();
        };
        if argv.first() == Some(&"omacloud") {
            cli_then(argv, Vec::new(), move |r| then(r.map(drop)));
        } else {
            run_then(argv, move |r| then(r.map(drop)));
        }
    }

    fn show_tabs(&self, show: bool) {
        self.header.set_visible(show);
    }

    /// Asks for the status again, and draws the pages from it.
    fn refresh(self: &Rc<Self>) {
        self.ask_status(false);
    }

    /// What changed while nobody was looking: asked for when the window comes to the front and each minute while
    /// it's there, but not twice in a few seconds, and drawn only when it changed, so an open drop-down stays open.
    fn refresh_quietly(self: &Rc<Self>) {
        let plan = self.refresh_gate.borrow_mut().on_quiet_request(Instant::now());
        self.apply_refresh_plan(plan);
    }

    fn apply_refresh_plan(self: &Rc<Self>, plan: RefreshPlan) {
        if !self.is_open() {
            return;
        }
        match plan {
            RefreshPlan::Now => self.ask_status(true),
            RefreshPlan::After(delay) => {
                let weak = Rc::downgrade(self);
                glib::timeout_add_local_once(delay, move || {
                    if let Some(ui) = weak.upgrade() {
                        let next = ui.refresh_gate.borrow_mut().on_timer_fired(Instant::now());
                        ui.apply_refresh_plan(next);
                    }
                });
            }
            RefreshPlan::Defer => {}
        }
    }

    fn ask_status(self: &Rc<Self>, quietly: bool) {
        // A command that outlived the window (`in_background`) has no page
        // to draw again, and asking for the status would only keep the app
        // from ending. A closed window has left its application.
        if !self.is_open() {
            return;
        }
        self.refresh_gate.borrow_mut().on_start_status(Instant::now());
        let seq = self.refresh_gen.get().wrapping_add(1);
        self.refresh_gen.set(seq);
        let ui = self.clone();
        cli_then(&["omacloud", "status"], Vec::new(), move |status| {
            if ui.refresh_gen.get() != seq {
                return;
            }
            let (stale_bar, follow_up) = ui.refresh_gate.borrow_mut().on_status_done(Instant::now());
            if !ui.is_open() {
                return;
            }
            let mut status = status;
            // If `bar.json` transitioned while `status` was in flight, avoid regressing
            // Overview back to stale pre-transition state while the follow-up status runs.
            if stale_bar && let (Some(Ok(cur)), Ok(next)) = (ui.status.borrow().as_ref(), &mut status) {
                if quietly {
                    ui.apply_refresh_plan(follow_up);
                    return;
                }
                next["daemon_says"] = cur["daemon_says"].clone();
                next["daemon"] = cur["daemon"].clone();
            }
            let same = matches!((&*ui.status.borrow(), &status), (Some(Ok(was)), Ok(now)) if was == now);
            if !(quietly && same) {
                if let Ok(s) = &status
                    && s["set_up"] == Value::Bool(false)
                {
                    if let Some(kind) = s["storage_gone"].as_str() {
                        ui.toast(&tr!(
                            "This computer was set up on {}, which Omacloud no longer uses. Set it up again: your files \
                             here stay as they are.",
                            kind
                        ));
                    } else if s["whole_folder"] == Value::Bool(true) {
                        ui.toast(&tr(
                            "This computer synced one folder whole, which Omacloud no longer does. Set it up again to \
                             choose folders of your home: your files here stay as they are.",
                        ));
                    }
                }
                ui.status.replace(Some(status));
                ui.render(false);
            }
            ui.apply_refresh_plan(follow_up);
        });
    }

    /// React immediately when the daemon updates `bar.json`: refresh live progress
    /// in place and schedule a full quiet status refresh when state or counts change.
    fn on_bar_updated(self: &Rc<Self>) {
        let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") else {
            return;
        };
        let path = std::path::PathBuf::from(runtime).join("omacloud/bar.json");
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let Ok(new_bar) = serde_json::from_slice::<Value>(&bytes) else {
            return;
        };
        let (patched, need_full) = if let Some(Ok(cur)) = self.status.borrow_mut().as_mut() {
            apply_bar_update(cur, new_bar)
        } else {
            (false, true)
        };
        if patched {
            self.render(false);
        }
        if need_full {
            let plan = self.refresh_gate.borrow_mut().on_bar_state_changed(Instant::now());
            self.apply_refresh_plan(plan);
        }
    }

    fn update_progress(&self, s: &Value) {
        if let Some(widgets) = self.progress.borrow().as_ref()
            && s["daemon"].as_bool().unwrap_or(false)
            && s["daemon_says"]["state"] == "syncing"
            && s["daemon_says"]["progress"].is_object()
        {
            apply_progress(widgets, &s["daemon_says"]["progress"]);
        }
    }

    /// Update subtle accent indicator dots on tabs that have pending actions.
    fn update_tab_dots(&self, devices_attention: bool, settings_attention: bool) {
        for (i, show) in [(1usize, devices_attention), (2usize, settings_attention)] {
            if let Some(tab) = children(self.tabs_bar.upcast_ref()).nth(i)
                && let Some(content) = tab.first_child()
            {
                let existing = children(&content).find(|w| w.has_css_class("attention-dot"));
                match (existing, show) {
                    (Some(dot), _) => dot.set_visible(show),
                    (None, true) => {
                        if let Some(box_w) = content.downcast_ref::<gtk::Box>()
                            && let Some(first) = box_w.first_child()
                        {
                            let dot = gtk::Box::builder()
                                .css_classes(["attention-dot"])
                                .valign(gtk::Align::Center)
                                .build();
                            // Insert between `image` (first_child) and `label` (last_child) so
                            // `omui::tabs` keeps finding both for narrow collapse and live i18n.
                            dot.insert_after(box_w, Some(&first));
                        }
                    }
                    (None, false) => {}
                }
            }
        }
    }

    /// Draws the pages from the last status. `again` is a switch of
    /// language: the same pages are drawn in it, with what was typed and
    /// where the keyboard was kept, since nothing else changed.
    fn render(self: &Rc<Self>, again: bool) {
        let Some(status) = self.status.borrow().clone() else {
            return;
        };
        match status {
            // no config yet: this computer needs setting up
            Ok(s) if s["set_up"] == Value::Bool(false) => {
                self.rendered.borrow_mut().clear();
                self.progress.replace(None);
                self.show_tabs(false);
                if again && self.setting_up.get() {
                    self.setup_again();
                } else if !self.setting_up.replace(true) {
                    // not while someone is partway through it
                    put(&self.overview, &setup(self, None));
                }
                self.stack.set_visible_child_name("overview");
            }
            Ok(s) => {
                self.show_tabs(true);
                let is_member = s["this_device"]["role"] == "member";
                self.update_tab_dots(
                    is_member && !array(&s["requests"]).is_empty(),
                    !array(&s["settings"]["held"]).is_empty(),
                );
                // setup's pages are another thing: the keyboard has no place to keep there
                let was_setting_up = self.setting_up.replace(false);
                self.setup_nav.replace(None);
                let ov_key = overview_key(&s, self.post_setup_ai.get());
                let dev_key = devices_key(&s);
                let set_key = settings_key(&s);
                let sec_key = secrets_key(&s);
                let force = again || was_setting_up;
                let (do_ov, do_dev, do_set, do_sec) = {
                    let prev = self.rendered.borrow();
                    (
                        force || prev.overview.as_ref() != Some(&ov_key),
                        force || prev.devices.as_ref() != Some(&dev_key),
                        force || prev.settings.as_ref() != Some(&set_key),
                        force || prev.secrets.as_ref() != Some(&sec_key),
                    )
                };
                if !(do_ov || do_dev || do_set || do_sec) {
                    self.update_progress(&s);
                    return;
                }
                let visible = self.stack.visible_child_name();
                let visible_rebuilding = match visible.as_deref() {
                    Some("overview") => do_ov,
                    Some("devices") => do_dev,
                    Some("settings") => do_set,
                    Some("secrets") => do_sec,
                    _ => true,
                };
                let root = self.stack.upcast_ref::<gtk::Widget>();
                let (focus, places) = if was_setting_up || !visible_rebuilding {
                    (None, None)
                } else if again {
                    (None, focus_places(root))
                } else {
                    (focus_path(root), None)
                };
                if do_ov {
                    put_keeping_scroll(&self.overview, &overview(self, &s, again));
                } else {
                    self.update_progress(&s);
                }
                if do_dev {
                    put_keeping_scroll(&self.devices, &devices(self, &s));
                }
                if do_set {
                    put_keeping_scroll(&self.settings, &settings(self, &s));
                }
                if do_sec {
                    put_keeping_scroll(&self.secrets, &secrets(self, &s));
                }
                {
                    let mut prev = self.rendered.borrow_mut();
                    prev.overview = Some(ov_key);
                    prev.devices = Some(dev_key);
                    prev.settings = Some(set_key);
                    prev.secrets = Some(sec_key);
                }
                if let Some(path) = focus {
                    focus_at(root, &path);
                }
                if let Some(places) = places {
                    focus_places_at(root, &places);
                }
            }
            Err(e) => {
                self.rendered.borrow_mut().clear();
                self.progress.replace(None);
                self.show_tabs(true);
                self.setting_up.set(false);
                self.setup_nav.replace(None);
                let why = match e.kind.as_str() {
                    "unavailable" if e.omacloud => tr!("Can't reach your storage: {}", e.shown()),
                    _ => e.shown(),
                };
                for page in [&self.overview, &self.devices, &self.settings, &self.secrets] {
                    put(
                        page,
                        &EmptyState::new(Some(name::CLOUD), &tr("Nothing to show yet"), Some(&why)).widget,
                    );
                }
            }
        }
    }

    /// Setup drawn again in the language of the moment, on the page it was
    /// on, with what had been typed and chosen there and the keyboard where
    /// it was: the pages are built by the same code from the same status,
    /// so each control stands where it stood.
    fn setup_again(self: &Rc<Self>) {
        let nav = self.setup_nav.borrow().as_ref().and_then(omui::WeakNav::upgrade);
        let Some(nav) = nav else {
            put(&self.overview, &setup(self, None));
            return;
        };
        let tag = nav.visible_tag();
        let shown = nav.widget.visible_child();
        let values = shown.as_ref().map(form_values).unwrap_or_default();
        let places = focus_places(self.overview.upcast_ref());
        put(&self.overview, &setup(self, tag.as_deref()));
        let nav = self.setup_nav.borrow().as_ref().and_then(omui::WeakNav::upgrade);
        if let Some(shown) = nav.and_then(|nav| nav.widget.visible_child()) {
            set_form_values(&shown, &values);
        }
        if let Some(places) = places {
            focus_places_at(self.overview.upcast_ref(), &places);
        }
    }

    /// A question with Cancel and `responses`: `then` runs with the id of the
    /// response chosen. Escape, and any other way of putting it away, is
    /// Cancel, which loses nothing. The heading, the body and each response's
    /// label are asked for again after a switch of language, so an open
    /// question follows it.
    fn confirm(
        self: &Rc<Self>,
        heading: impl Fn() -> String + 'static,
        body: impl Fn() -> String + 'static,
        responses: &[Response],
        then: impl Fn(&str) + 'static,
    ) {
        let dialog = Dialog::new(Some(""), Some(""));
        dialog.add_response("cancel", "");
        dialog.set_response_translated("cancel", "Cancel");
        let mut ids = Vec::new();
        let mut labels = Vec::new();
        for (id, label, look) in responses {
            dialog.add_response(id, "");
            dialog.set_response_appearance(id, *look);
            ids.push((*id).to_string());
            labels.push(((*id).to_string(), *label));
        }
        dialog.bind(move |dialog| {
            dialog.set_heading(&heading());
            dialog.set_body(&body());
            for (id, label) in &labels {
                dialog.set_response_label(id, &label());
            }
        });
        dialog.set_close_response("cancel");
        dialog.set_default_response("cancel");
        dialog.connect_response(move |_, id| {
            // a response this didn't add is the dialog put away
            if ids.iter().any(|known| known == id) {
                then(id);
            }
        });
        dialog.present(&self.window);
    }
}

/// A response of [`Ui::confirm`]: its id, its label in the language of the
/// moment, and how it looks.
type Response = (&'static str, fn() -> String, Appearance);

/// The keyboard's shortcuts: an action, its keys as GTK writes them, and the
/// key as README.md's table lists it (a test holds the two together). All
/// are Ctrl with a key, never a key alone, since setup and the dialogs are
/// typed into. A dialog holds them back while it is open (omui's `Dialog`).
/// Ctrl+Q and Ctrl+W are omui's [`omui::quit_keys`]; `?` and F1 open the
/// list of them all ([`shortcut_sections`]).
const SHORTCUTS: [(&str, &[&str], &str); 11] = [
    ("win.page('overview')", &["<Control>1"], "Ctrl+1"),
    ("win.page('devices')", &["<Control>2"], "Ctrl+2"),
    ("win.page('settings')", &["<Control>3"], "Ctrl+3"),
    ("win.page('secrets')", &["<Control>4"], "Ctrl+4"),
    ("win.sync", &["<Control>r"], "Ctrl+R"),
    // a page's own: each presses the button of that name on the page in view
    ("win.press('Show…')", &["<Control>d"], "Ctrl+D"),
    ("win.press('Open on a Phone…')", &["<Control>p"], "Ctrl+P"),
    ("win.press('Show Join Code')", &["<Control>j"], "Ctrl+J"),
    ("win.press('Save…')", &["<Control>s"], "Ctrl+S"),
    ("win.press('Start')", &["<Control>b"], "Ctrl+B"),
    ("win.continue", &["<Control>Return", "<Control>KP_Enter"], "Ctrl+Enter"),
];

/// The keys omui gives the window, as README.md lists them.
#[cfg(test)]
const OMUI_KEYS: [&str; 4] = ["Ctrl+Q", "Ctrl+W", "?", "F1"];

/// What the overlay on `?` lists: every key in [`SHORTCUTS`] and
/// [`OMUI_KEYS`], in the language of the moment.
fn shortcut_sections() -> Vec<omui::ShortcutSection> {
    vec![
        omui::ShortcutSection::new(
            &tr("Pages"),
            &[
                ("Ctrl+1", &tr("Overview")),
                ("Ctrl+2", &tr("Devices")),
                ("Ctrl+3", &tr("Omarchy settings")),
                ("Ctrl+4", &tr("Keys")),
            ],
        ),
        omui::ShortcutSection::new(
            &tr("On the page in view"),
            &[
                ("Ctrl+R", &tr("Sync now")),
                ("Ctrl+D", &tr("Show Recently Deleted")),
                ("Ctrl+P", &tr("Open your files on a phone")),
                ("Ctrl+J", &tr("Show the join code")),
                ("Ctrl+S", &tr("Save this device's secrets")),
                ("Ctrl+B", &tr("Start background sync")),
            ],
        ),
        omui::ShortcutSection::new(&tr("Setup"), &[("Ctrl+Enter", &tr("Go on to the next step"))]),
        omui::ShortcutSection::new(
            &tr("General"),
            &[
                ("? / F1", &tr("Show the keyboard shortcuts")),
                ("Ctrl+W", &tr("Close the window")),
                ("Ctrl+Q", &tr("Quit")),
            ],
        ),
    ]
}

/// The first button under `under` that is on screen, can be pressed and
/// that `wanted` picks. A page of the stack that isn't the one in view is
/// not on screen, nor is a row of a list that is folded away.
fn button_in_view(under: &gtk::Widget, wanted: &dyn Fn(&gtk::Button) -> bool) -> Option<gtk::Button> {
    children(under).find_map(|child| match child.downcast_ref::<gtk::Button>() {
        Some(button) if button.is_mapped() && button.is_sensitive() && wanted(button) => Some(button.clone()),
        _ => button_in_view(&child, wanted),
    })
}

/// Presses `button` as a click would, and leaves the keyboard on it, so
/// that a dialog it opens gives the keyboard back there when it closes.
fn press(button: &gtk::Button) {
    button.grab_focus();
    button.emit_clicked();
}

/// The actions [`SHORTCUTS`] names, and their keys; the quit keys and the
/// overlay that lists them all.
fn shortcuts(app: &gtk::Application, ui: &Rc<Ui>) {
    // Ctrl+Q closes every window and Ctrl+W this one, as their close buttons
    // would, never `Application::quit`, which ends the main loop under a
    // command still running: with its windows closed the app ends by itself,
    // once what `in_background` holds it for is done.
    omui::quit_keys(&ui.window);
    omui::ShortcutOverlay::new(shortcut_sections).install(&ui.window, false);

    /// A window action that runs `act` with the window's [`Ui`] and its
    /// string parameter, if any.
    fn add(ui: &Rc<Ui>, name: &str, parameter: Option<&glib::VariantTy>, act: impl Fn(&Rc<Ui>, &str) + 'static) {
        let action = gio::SimpleAction::new(name, parameter);
        // weak: the window owns the action
        let weak = Rc::downgrade(ui);
        action.connect_activate(move |_, parameter| {
            if let Some(ui) = weak.upgrade() {
                act(&ui, parameter.and_then(glib::Variant::str).unwrap_or_default());
            }
        });
        ui.window.add_action(&action);
    }
    // The tabs and Sync now are hidden through setup, and so are their keys.
    add(ui, "sync", None, |ui, _| {
        if ui.header.is_visible() && !ui.busy.sync.replace(true) {
            let spinner = omui::spinner();
            spinner.set_size_request(16, 16);
            ui.sync_button.set_child(Some(&spinner));
            let ui = ui.clone();
            let done = tr("Synced");
            cli_then(&["omacloud", "sync"], Vec::new(), move |r| {
                ui.busy.sync.set(false);
                ui.sync_button.set_icon_name(name::REFRESH);
                ui.toast(&r.map_or_else(|e| e.shown(), |_| done));
                ui.refresh();
            });
        }
    });
    add(ui, "page", Some(glib::VariantTy::STRING), |ui, page| {
        if ui.header.is_visible() {
            ui.stack.set_visible_child_name(page);
            // the keyboard goes along, to the first control of the page
            if let Some(page) = ui.stack.visible_child() {
                page.child_focus(gtk::DirectionType::TabForward);
            }
        }
    });
    // launched again on a page, as a notification does: that page, as it stands now
    add(ui, "open", Some(glib::VariantTy::STRING), |ui, page| {
        if !page.is_empty() {
            _ = WidgetExt::activate_action(&ui.window, "win.page", Some(&page.to_variant()));
        }
        ui.refresh();
    });
    add(ui, "press", Some(glib::VariantTy::STRING), |ui, label| {
        // the button's label is in the language of the moment
        let label = i18n::translate(label);
        let page = ui.stack.visible_child();
        if let Some(button) = page.and_then(|page| button_in_view(&page, &|b| title(b.upcast_ref()) == label)) {
            press(&button);
        }
    });
    // Setup's pages each have one way on, the button that stands out.
    add(ui, "continue", None, |ui, _| {
        let on = |b: &gtk::Button| b.has_css_class("suggested-action");
        if ui.setting_up.get()
            && let Some(button) = button_in_view(ui.overview.upcast_ref(), &on)
        {
            press(&button);
        }
    });
    for (action, keys, _) in SHORTCUTS {
        app.set_accels_for_action(action, keys);
    }
}

/// A page's title in its tab, in the language of the moment.
fn page_title(tag: &str) -> String {
    match tag {
        "overview" => tr("Overview"),
        "devices" => tr("Devices"),
        // Omarchy is a name: the page of its settings
        "settings" => tr("Omarchy"),
        _ => tr("Keys"),
    }
}

/// The main menu's items, in the language of the moment.
fn fill_menu(menu: &gio::Menu, has_icloud: bool) {
    menu.remove_all();
    if has_icloud {
        menu.append(Some(&tr("Move from iCloud…")), Some("win.move-from-icloud"));
    }
    menu.append(Some(&tr("Preferences…")), Some("win.preferences"));
    menu.append(Some(&tr("Free Cloud Space…")), Some("win.compact"));
    menu.append(Some(&tr("Catch Up From a Computer…")), Some("win.restore-machine"));
    menu.append(Some(&tr("Update Storage Key…")), Some("win.update-key"));
    menu.append(Some(&tr("Sign Out…")), Some("win.sign-out"));
}

fn build(app: &gtk::Application, page: Option<&str>) {
    let stack = gtk::Stack::new();
    // the tabs follow the pages as they are added, and their titles
    let tabs_bar = omui::tabs(&stack);
    let header = omui::header(Some(tabs_bar.upcast_ref()));
    const PAGES: [(&str, &str); 4] = [
        ("overview", name::CLOUD),
        ("devices", name::COMPUTER),
        ("settings", name::SETTINGS),
        ("secrets", name::KEY),
    ];
    let holders: Vec<gtk::Box> = PAGES
        .iter()
        .map(|&(tag, icon)| {
            let holder = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            let spinner = omui::spinner();
            spinner.set_halign(gtk::Align::Center);
            spinner.set_valign(gtk::Align::Center);
            spinner.set_size_request(32, 32);
            spinner.set_vexpand(true);
            put(&holder, &spinner);
            stack
                .add_titled(&holder, Some(tag), &page_title(tag))
                .set_icon_name(icon);
            holder
        })
        .collect();
    {
        let stack = stack.downgrade();
        i18n::on_change(&header, move || {
            if let Some(stack) = stack.upgrade() {
                for (tag, _) in PAGES {
                    if let Some(child) = stack.child_by_name(tag) {
                        stack.page(&child).set_title(&page_title(tag));
                    }
                }
            }
        });
    }

    let sync = omui::icon_button(name::REFRESH, "");
    bind_tooltip(&sync, "Sync now");
    header.pack_end(&sync);
    // leaving iCloud is optional and rare: only shown when `icloud` is installed
    let path_env = std::env::var_os("PATH");
    let has_icloud = on_path("icloud", path_env.as_deref());
    let has_recall = on_path("recall", path_env.as_deref());
    {
        let menu = gio::Menu::new();
        fill_menu(&menu, has_icloud);
        let button = omui::icon_menu_button(name::MENU, "", &menu);
        bind_tooltip(&button, "Main menu");
        i18n::on_change(&button, move || fill_menu(&menu, has_icloud));
        header.pack_end(&button);
    }

    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("Omacloud")
        .default_width(1000)
        .default_height(640)
        .width_request(360)
        .height_request(400)
        .build();
    window.set_titlebar(Some(&header));
    let [overview, devices, settings, secrets]: [gtk::Box; 4] = holders.try_into().expect("a holder for each page");
    let ui = Rc::new(Ui {
        window: window.clone(),
        stack: stack.clone(),
        header,
        tabs_bar,
        sync_button: sync.clone(),
        shell: omui::Shell::new(&window, &stack),
        overview,
        devices,
        settings,
        secrets,
        progress: RefCell::new(None),
        bar_monitor: RefCell::new(None),
        has_recall,
        setting_up: Cell::new(false),
        post_setup_ai: Cell::new(false),
        setup_nav: RefCell::new(None),
        status: RefCell::new(None),
        rendered: RefCell::default(),
        refresh_gen: Cell::new(0),
        refresh_gate: RefCell::default(),
        busy: InFlight::default(),
        size_pool: SizePool::new(DU_WORKERS),
        sizes: RefCell::default(),
        sizing: RefCell::default(),
    });
    shortcuts(app, &ui);
    // the same action as Ctrl+R
    sync.set_action_name(Some("win.sync"));
    let add_menu_action = |name: &str, f: fn(&Rc<Ui>)| {
        let action = gio::SimpleAction::new(name, None);
        let weak = Rc::downgrade(&ui);
        action.connect_activate(move |_, _| {
            if let Some(ui) = weak.upgrade() {
                f(&ui);
            }
        });
        window.add_action(&action);
    };
    if has_icloud {
        add_menu_action("move-from-icloud", move_from_icloud);
    }
    add_menu_action("preferences", show_preferences);
    add_menu_action("compact", confirm_compact);
    add_menu_action("restore-machine", show_restore_machine);
    add_menu_action("update-key", show_update_key);
    add_menu_action("sign-out", confirm_sign_out);
    {
        // Everything the pages say is drawn again in the new language, from
        // the status they were drawn from: weak, as the window outlives this.
        let weak = Rc::downgrade(&ui);
        i18n::on_change(&window, move || {
            if let Some(ui) = weak.upgrade() {
                ui.render(true);
            }
        });
    }
    if let Some(page) = page {
        stack.set_visible_child_name(page);
    }
    // what changed while the window was away, a computer asking to join or a sync that stopped
    let weak = Rc::downgrade(&ui);
    window.connect_is_active_notify(move |w| {
        if let (true, Some(ui)) = (w.is_active(), weak.upgrade()) {
            ui.refresh_quietly();
        }
    });
    let weak = Rc::downgrade(&ui);
    glib::timeout_add_seconds_local(60, move || match weak.upgrade() {
        Some(ui) if ui.is_open() => {
            if ui.window.is_active() {
                ui.refresh_quietly();
            }
            glib::ControlFlow::Continue
        }
        _ => glib::ControlFlow::Break,
    });
    if let Some(monitor) = watch_bar_file(&ui) {
        ui.bar_monitor.replace(Some(monitor));
    }
    ui.refresh();
    window.present();
}

/// Watch `$XDG_RUNTIME_DIR/omacloud/bar.json` for instant live progress and
/// state transitions (skipped when `OMACLOUD_CONFIG` isolates a custom/QA account).
fn watch_bar_file(ui: &Rc<Ui>) -> Option<gio::FileMonitor> {
    if std::env::var_os("OMACLOUD_CONFIG").is_some() {
        return None;
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = std::path::PathBuf::from(runtime).join("omacloud/bar.json");
    let file = gio::File::for_path(path);
    let monitor = file
        .monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
        .ok()?;
    let weak = Rc::downgrade(ui);
    monitor.connect_changed(move |_, _, _, event| {
        if !matches!(
            event,
            gio::FileMonitorEvent::Changed
                | gio::FileMonitorEvent::ChangesDoneHint
                | gio::FileMonitorEvent::Created
                | gio::FileMonitorEvent::MovedIn
        ) {
            return;
        }
        if let Some(ui) = weak.upgrade()
            && ui.is_open()
            && !ui.setting_up.get()
        {
            ui.on_bar_updated();
        }
    });
    Some(monitor)
}

/// One widget on the way from the pages down to the one with the keyboard: what it is, and where it stood.
struct Step {
    kind: glib::Type,
    /// A group's or a row's title, a button's label; empty for anything else.
    title: String,
    /// Its place among its siblings of that kind and title,
    nth: usize,
    /// and among them all.
    place: usize,
}

impl Step {
    fn of(widget: &gtk::Widget) -> Self {
        let kind = widget.type_();
        let label = title(widget);
        let mut nth = 0usize;
        let mut place = 0usize;
        let mut cur = widget.prev_sibling();
        while let Some(other) = cur {
            place += 1;
            if other.type_() == kind && title(&other) == label {
                nth += 1;
            }
            cur = other.prev_sibling();
        }
        Self {
            kind,
            title: label,
            nth,
            place,
        }
    }

    fn is(&self, widget: &gtk::Widget) -> bool {
        widget.type_() == self.kind && title(widget) == self.title
    }
}

fn children(of: &gtk::Widget) -> impl Iterator<Item = gtk::Widget> + use<> {
    std::iter::successors(of.first_child(), gtk::Widget::next_sibling)
}

/// What names `widget` on a page however the page is laid out: a button's label, and the title of one of omui's rows
/// or groups, read from the label omui gives the class `row-title` or `group-title`. Empty for any other widget.
fn title(widget: &gtk::Widget) -> String {
    fn label(under: &gtk::Widget, class: &str) -> Option<String> {
        children(under).find_map(|child| match child.downcast_ref::<gtk::Label>() {
            Some(label) if label.has_css_class(class) => Some(label.label().into()),
            _ => label(&child, class),
        })
    }
    if let Some(button) = widget.downcast_ref::<gtk::Button>() {
        button.label().unwrap_or_default().into()
    } else if widget.is::<gtk::ListBoxRow>() {
        label(widget, "row-title").unwrap_or_default()
    } else if widget.has_css_class("group") {
        label(widget, "group-title").unwrap_or_default()
    } else {
        String::new()
    }
}

/// Where the keyboard is under `root`: each widget from `root` down to the focused one. `None` when the keyboard is
/// elsewhere (the title bar, a dialog).
fn focus_path(root: &gtk::Widget) -> Option<Vec<Step>> {
    let mut at = root.root()?.focus()?;
    let mut path = Vec::new();
    while at != *root {
        path.push(Step::of(&at));
        at = at.parent()?;
    }
    path.reverse();
    Some(path)
}

/// Gives the keyboard to the widget at `path` ([`focus_path`]) under `root`. The pages are built again from each
/// new status, and the keyboard would otherwise be left on a row near the control someone used, or nowhere. Each
/// step is found by what it is, not by where it stood: a group that came or went above it moves every place after.
/// When the status changed the control itself, the keyboard goes to its row; when the row left with its group for
/// another (a computer approved), to the row there; and when the row is gone, to the row now nearest its place, or
/// the first stop for Tab around it. Never to a control that only stands where the old one did: Enter there would
/// do another thing.
fn focus_at(root: &gtk::Widget, path: &[Step]) {
    fn find(under: &gtk::Widget, step: &Step) -> Option<gtk::Widget> {
        children(under).find_map(|child| {
            if step.is(&child) {
                Some(child)
            } else {
                find(&child, step)
            }
        })
    }
    let row = gtk::ListBoxRow::static_type();
    let mut at = root.clone();
    let mut left = path;
    while let Some((step, rest)) = left.split_first() {
        let Some(same) = children(&at).filter(|child| step.is(child)).nth(step.nth) else {
            break;
        };
        (at, left) = (same, rest);
    }
    if let Some(gone) = left.first() {
        if let Some(around) = at.ancestor(row) {
            at = around;
        } else if let Some(i) = left.iter().position(|step| step.kind == row && !step.title.is_empty())
            && let Some(moved) = find(&at, &left[i])
        {
            return focus_at(&moved, &left[i + 1..]);
        } else if let Some(nearest) = children(&at).nth(gone.place).or_else(|| at.last_child()) {
            at = nearest;
        }
    }
    tab_into(root, at);
}

/// Gives the keyboard to `at` as Tab arrives: at a control itself, and in a list at a row, never at the list, where
/// nothing shows it.
fn tab_into(root: &gtk::Widget, mut at: gtk::Widget) {
    let row = gtk::ListBoxRow::static_type();
    while !at.child_focus(gtk::DirectionType::TabForward) && at != *root {
        // from inside a row to the row, not to the text in it that Tab stops at first
        let Some(around) = at.ancestor(row).filter(|row| *row != at).or_else(|| at.parent()) else {
            break;
        };
        at = around;
    }
}

/// Where the keyboard is under `root`, by place alone: the index of each widget among its siblings, from `root`
/// down. For drawing the same pages again in another language, where every title changed and nothing else did.
fn focus_places(root: &gtk::Widget) -> Option<Vec<usize>> {
    let mut at = root.root()?.focus()?;
    let mut places = Vec::new();
    while at != *root {
        places.push(std::iter::successors(at.prev_sibling(), gtk::Widget::prev_sibling).count());
        at = at.parent()?;
    }
    places.reverse();
    Some(places)
}

/// Gives the keyboard back at `places` ([`focus_places`]) under `root`, or as near it as the new pages go.
fn focus_places_at(root: &gtk::Widget, places: &[usize]) {
    let mut at = root.clone();
    for place in places {
        let Some(child) = children(&at).nth(*place) else {
            break;
        };
        at = child;
    }
    // in a field, the cursor comes back as it was left, not with the whole text selected
    let back = match at.downcast_ref::<gtk::Text>() {
        Some(text) => text.grab_focus_without_selecting(),
        None => at.is_focusable() && at.grab_focus(),
    };
    if !back {
        tab_into(root, at);
    }
}

/// One thing typed or chosen on a page of setup, in the order the page holds them.
#[derive(Clone, Debug, PartialEq)]
enum FormValue {
    Text(String),
    On(bool),
    Choice(u32),
    Expanded(bool),
}

/// The text of an entry or a password entry; None for any other widget.
fn entry_text(widget: &gtk::Widget) -> Option<String> {
    if let Some(entry) = widget.downcast_ref::<gtk::Entry>() {
        Some(entry.text().into())
    } else {
        widget
            .downcast_ref::<gtk::PasswordEntry>()
            .map(|entry| entry.text().into())
    }
}

/// What was typed and chosen under `under`, in the order its controls stand.
fn form_values(under: &gtk::Widget) -> Vec<FormValue> {
    let mut values = Vec::new();
    for child in children(under) {
        if let Some(text) = entry_text(&child) {
            values.push(FormValue::Text(text));
            continue;
        }
        if let Some(switch) = child.downcast_ref::<gtk::Switch>() {
            values.push(FormValue::On(switch.is_active()));
        } else if let Some(pick) = child.downcast_ref::<gtk::DropDown>() {
            values.push(FormValue::Choice(pick.selected()));
        } else if child.has_css_class("expander-row") {
            values.push(FormValue::Expanded(child.has_css_class("expanded")));
        }
        values.extend(form_values(&child));
    }
    values
}

/// Puts `values` ([`form_values`]) back under `under`, a page built by the same code: control by control, in order,
/// stopping where the two part.
fn set_form_values(under: &gtk::Widget, values: &[FormValue]) {
    fn walk(under: &gtk::Widget, values: &mut std::slice::Iter<FormValue>) -> bool {
        for child in children(under) {
            let is_entry = entry_text(&child).is_some();
            let is_control = is_entry
                || child.is::<gtk::Switch>()
                || child.is::<gtk::DropDown>()
                || child.has_css_class("expander-row");
            if is_control {
                let Some(value) = values.next() else {
                    return false;
                };
                match value {
                    FormValue::Text(text) if is_entry => {
                        if let Some(entry) = child.downcast_ref::<gtk::Entry>() {
                            entry.set_text(text);
                        } else if let Some(entry) = child.downcast_ref::<gtk::PasswordEntry>() {
                            entry.set_text(text);
                        }
                        continue;
                    }
                    FormValue::On(on) if child.is::<gtk::Switch>() => {
                        if let Some(switch) = child.downcast_ref::<gtk::Switch>() {
                            switch.set_active(*on);
                        }
                    }
                    FormValue::Choice(i) if child.is::<gtk::DropDown>() => {
                        if let Some(pick) = child.downcast_ref::<gtk::DropDown>() {
                            pick.set_selected(*i);
                        }
                    }
                    FormValue::Expanded(open) if child.has_css_class("expander-row") => {
                        // opened as a click on its header opens it: the row holds a list of one, the header
                        let header = children(&child)
                            .find_map(|content| children(&content).next())
                            .and_then(|list| list.first_child())
                            .and_downcast::<gtk::ListBoxRow>();
                        if *open
                            && !child.has_css_class("expanded")
                            && let Some(header) = header
                        {
                            header.emit_activate();
                        }
                    }
                    _ => return false,
                }
            }
            if !walk(&child, values) {
                return false;
            }
        }
        true
    }
    walk(under, &mut values.iter());
}

fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn array(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn row(title: &str, subtitle: &str) -> Row {
    let row = Row::new(title, subtitle);
    row.set_subtitle_selectable(true);
    row
}

/// A page of groups, as wide as a column of settings reads well.
fn page() -> (gtk::ScrolledWindow, gtk::Box) {
    omui::page(600)
}

fn button(label: &str, class: Option<&str>) -> gtk::Button {
    let b = gtk::Button::builder().label(label).valign(gtk::Align::Center).build();
    if let Some(c) = class {
        b.add_css_class(c);
    }
    b
}

/// Makes `child` the dialog's own widget, for one that only shows something:
/// with nothing in it to type in or choose, the dialog would give the keyboard
/// to the scroller it puts around the widget, and outline that, in place of a
/// response.
fn show_only(dialog: &Dialog, child: &impl IsA<gtk::Widget>) {
    dialog.set_extra_child(Some(child.as_ref()));
    if let Some(scroller) = child.ancestor(gtk::ScrolledWindow::static_type()) {
        // not `focusable`: a scrolled window that only isn't focusable still
        // claims the keyboard, and then no key reaches the dialog
        scroller.set_can_focus(false);
    }
}

/// A dialog that stays up through a long command, so the wait doesn't look like
/// nothing happening. Closed by the caller when it's done. `text` says what
/// it waits for, and is asked for again after a switch of language.
fn waiting(ui: &Rc<Ui>, text: impl Fn() -> String + 'static) -> Dialog {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
    let spinner = omui::spinner();
    spinner.set_size_request(32, 32);
    spinner.set_halign(gtk::Align::Center);
    body.append(&spinner);
    let label = gtk::Label::builder()
        .wrap(true)
        .justify(gtk::Justification::Center)
        .max_width_chars(40)
        .build();
    i18n::bind(&label, move |label| label.set_label(&text()));
    body.append(&label);
    let dialog = Dialog::new(Some(""), None);
    dialog.set_heading_translated("One Moment");
    show_only(&dialog, &body);
    dialog.set_can_close(false);
    dialog.present(&ui.window);
    dialog
}

fn waiting_cancellable(
    ui: &Rc<Ui>,
    wait: impl Fn() -> String + 'static,
    stoppable: &Arc<Stoppable>,
    browser_link: bool,
) -> (Dialog, Rc<Cell<bool>>) {
    let busy = waiting(ui, wait);
    // Cancel stops the running command; when `browser_link` is set (OAuth or
    // Stripe checkout), Open Again re-opens the URL once the CLI prints it.
    let cancelled = Rc::new(Cell::new(false));
    busy.add_response("cancel", "");
    busy.set_response_translated("cancel", "Cancel");
    busy.set_response_closes("cancel", false);
    let (asked, stop) = (stoppable.clone(), cancelled.clone());
    busy.connect_response(move |dialog, response| match response {
        "cancel" => {
            stop.set(true);
            dialog.set_response_enabled("cancel", false);
            asked.stop();
        }
        "open" => {
            if let Some(link) = asked.link() {
                run_then(&["xdg-open", &link], |_| {});
            }
        }
        _ => {}
    });
    if browser_link {
        let (asked, weak) = (stoppable.clone(), busy.downgrade());
        glib::timeout_add_local(Duration::from_millis(500), move || match weak.upgrade() {
            Some(_) if asked.link().is_none() => glib::ControlFlow::Continue,
            Some(dialog) => {
                dialog.add_response("open", "");
                dialog.set_response_translated("open", "Open Again");
                dialog.set_response_closes("open", false);
                glib::ControlFlow::Break
            }
            None => glib::ControlFlow::Break,
        });
    }
    (busy, cancelled)
}

/// Run a long CLI command on a PTY behind a `One Moment` dialog that supports
/// Cancel and — once the CLI prints a browser link — Open Again.
fn run_stoppable_waiting(
    ui: &Rc<Ui>,
    argv: &[&str],
    env: Vec<(String, String)>,
    wait: impl Fn() -> String + 'static,
    on_done: impl FnOnce(Result<String, Failure>) + 'static,
) {
    let stoppable = Arc::new(Stoppable::default());
    let (busy, cancelled) = waiting_cancellable(ui, wait, &stoppable, true);
    stoppable_then(argv, env, Some(stoppable), move |r| {
        busy.force_close();
        if cancelled.get() {
            return;
        }
        on_done(r);
    });
}

/// Run a long `--json` CLI command on pipes (no PTY) behind a cancellable
/// `One Moment` dialog.
fn run_stoppable_json_waiting(
    ui: &Rc<Ui>,
    argv: &[&str],
    env: Vec<(String, String)>,
    wait: impl Fn() -> String + 'static,
    on_done: impl FnOnce(Result<JsonOutput, Box<JsonFailure>>) + 'static,
) {
    let stoppable = Arc::new(Stoppable::default());
    let (busy, cancelled) = waiting_cancellable(ui, wait, &stoppable, false);
    let ui_cancel = ui.clone();
    cli_json_then(argv, env, Some(stoppable), move |r| {
        busy.force_close();
        if cancelled.get() {
            ui_cancel.refresh();
            return;
        }
        on_done(r);
    });
}

/// Run `omacloud init` with `args` (and secrets in `env`, never on the
/// command line), then show what came of it.
fn run_init(ui: &Rc<Ui>, args: Vec<String>, env: Vec<(String, String)>, wait: impl Fn() -> String + 'static) {
    let mut argv = vec!["omacloud".to_string(), "init".to_string()];
    argv.extend(args);
    let argv_ref: Vec<&str> = argv.iter().map(String::as_str).collect();
    let ui2 = ui.clone();
    // creating an account prints its recovery code: only to a terminal
    run_stoppable_waiting(ui, &argv_ref, env, wait, move |r| match r {
        Err(e) => ui2.toast(&e.shown()),
        Ok(out) => {
            // set up: keep it syncing from now on, not from the next login
            run_then(&["systemctl", "--user", "start", "omacloud"], |_| {});
            if !ui2.is_open() {
                return;
            }
            let code = out
                .lines()
                .find_map(|l| l.strip_prefix("recovery code: "))
                .map(str::to_string);
            let fp = out
                .lines()
                .find_map(|l| l.strip_prefix("this device's fingerprint: "))
                .map(str::to_string);
            if let Some(code) = code {
                show_recovery_code(&ui2, code);
            } else if let Some(fp) = fp {
                show_text(
                    &ui2,
                    || tr("Approve this computer"),
                    || {
                        tr(
                            "On a computer that already syncs, open Omacloud's Devices and approve the one showing \
                             this fingerprint.",
                        )
                    },
                    &fp,
                );
                ui2.refresh();
            } else {
                ui2.toast(&tr("This computer is set up"));
                ui2.refresh();
            }
        }
    });
}

/// A new account's recovery code, shown once: nobody can show it again.
fn show_recovery_code(ui: &Rc<Ui>, code: String) {
    let dialog = Dialog::new(Some(""), Some(""));
    dialog.set_heading_translated("Your recovery code");
    dialog.set_body_translated(
        "Write it down and keep it offline. With it you can add a computer when no other is at hand and recover the \
         account. It is shown only now: without it and without a computer, your files can't be recovered.",
    );
    // selected with the pointer, and no stop for the keyboard: the
    // dialog opens with the cursor where the code is typed back
    let label = gtk::Label::builder()
        .label(&code)
        .selectable(true)
        .can_focus(false)
        .css_classes(["title-2", "monospace"])
        .build();
    // typed back, so nobody clicks past the one chance to keep it
    let (check_row, check) = omui::entry_row("", "");
    check_row.set_title_translated("Type its last four characters");
    let typed_back = Group::new("", "");
    typed_back.add(&check_row.widget);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    body.append(&label);
    body.append(&typed_back.widget);
    dialog.set_extra_child(Some(body.upcast_ref()));
    dialog.add_response("copy", "");
    dialog.set_response_translated("copy", "Copy");
    dialog.add_response("done", "");
    dialog.set_response_translated("done", "I Wrote It Down");
    dialog.set_response_appearance("done", Appearance::Suggested);
    dialog.set_response_enabled("done", false);
    // Enter after the four characters is the button, once it is on
    dialog.set_default_response("done");
    check.set_activates_default(true);
    // copying leaves it open, the code still to be written down, and
    // Escape does nothing: only the code typed back closes it
    dialog.set_response_closes("copy", false);
    dialog.set_can_close(false);
    // were it put away all the same (its window closing), Done loses nothing more than any other answer would
    dialog.set_close_response("done");
    let tail: String = {
        let chars: Vec<char> = code.chars().filter(char::is_ascii_alphanumeric).collect();
        chars[chars.len().saturating_sub(4)..]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase()
    };
    {
        // weak: the dialog owns the entry
        let dialog = dialog.downgrade();
        check.connect_changed(move |e| {
            let typed: String = e
                .text()
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .collect::<String>()
                .to_ascii_lowercase();
            if let Some(dialog) = dialog.upgrade() {
                dialog.set_response_enabled("done", typed == tail);
            }
        });
    }
    let ui2 = ui.clone();
    dialog.connect_response(move |_, id| match id {
        "copy" => {
            ui2.window.clipboard().set_text(&code);
            ui2.toast(&tr("Copied"));
        }
        _ => {
            ui2.post_setup_ai.set(true);
            ui2.refresh();
        }
    });
    dialog.present(&ui.window);
}

/// The storage a new account can be on, with its `init` flags.
const PROVIDERS: [(&str, &str); 4] = [
    ("r2", "--account"),
    ("hetzner", "--location"),
    ("s3", "--endpoint"),
    ("folder", "--path"),
];

/// A folder on a drive or NAS, which takes no bucket and no key.
const FOLDER: usize = 3;

/// What a provider is called here, and the field that says where its bucket is, in the language of the moment.
fn provider_words(i: usize) -> (String, String) {
    match i {
        // names, as they are
        0 => ("Cloudflare R2".to_string(), tr("Cloudflare account ID")),
        1 => ("Hetzner".to_string(), tr("Location (fsn1, nbg1 or hel1)")),
        2 => (tr("Other S3"), tr("Endpoint (https://...)")),
        _ => (tr("A Drive or NAS"), tr("Folder on it (/run/media/...)")),
    }
}

fn provider_at(i: u32) -> usize {
    usize::try_from(i).unwrap_or(0).min(PROVIDERS.len() - 1)
}

fn setting_up_text() -> String {
    tr("Omacloud is setting up this computer, which can take a minute.")
}

/// A page of setup after the first, built on the pages under it.
type SetupPage = fn(&Rc<Ui>, &Nav) -> gtk::Box;

/// First run, one question at a time: what most people need comes first, and
/// the details of buckets and codes only for those who choose them. `at` is
/// the page to open on: a switch of language draws setup again where it was.
fn setup(ui: &Rc<Ui>, at: Option<&str>) -> gtk::Stack {
    let first = gtk::Box::new(gtk::Orientation::Vertical, 12);
    first.set_halign(gtk::Align::Center);
    let welcome = EmptyState::new(
        Some(name::CLOUD),
        &tr("Encrypted backup, sync and remote MCP for Omarchy"),
        Some(&tr(
            "Your files, settings, agents and keys, encrypted before anything leaves. Start with 1 GB free, or try 100 GB + 24/7 remote MCP free for 14 days.",
        )),
    );
    welcome.set_child(Some(first.upcast_ref()));
    let nav = Nav::new(&step(None, "Omacloud", &welcome.widget, None));
    let pages: [(&str, SetupPage); 5] = [
        ("hosted", hosted_step),
        ("gdrive", gdrive_step),
        ("dropbox", dropbox_step),
        ("join", join_step),
        ("bucket", bucket_step),
    ];
    let open = {
        // weak: the pages hold the buttons that open them
        let (ui, weak) = (ui.clone(), nav.downgrade());
        move |tag: &str| {
            let Some(nav) = weak.upgrade() else { return };
            if let Some((_, page)) = pages.iter().find(|(t, _)| *t == tag) {
                let page = page(&ui, &nav);
                nav.push(tag, &page);
                // The keyboard starts in the form (the page's last child), not on Back; setup drawn again for a
                // switch of language is not in the window yet, and puts the keyboard back where it was itself.
                if let Some(form) = page.last_child().filter(|form| form.root().is_some()) {
                    form.child_focus(gtk::DirectionType::TabForward);
                }
            }
        }
    };
    let open = Rc::new(open);
    let choice = |label: &str, class: Option<&str>, tag: &'static str| {
        let b = button(label, class);
        b.add_css_class("pill");
        let open = open.clone();
        b.connect_clicked(move |_| open(tag));
        first.append(&b);
    };
    // Storage at Omacloud first (14-day free trial or 1 GB free), then Google Drive and Dropbox
    choice(&tr("Use Omacloud's Storage"), Some("suggested-action"), "hosted");
    choice(&tr("Set Up With Google Drive"), None, "gdrive");
    choice(&tr("Set Up With Dropbox"), None, "dropbox");
    choice(&tr("I Already Use Omacloud"), None, "join");
    choice(&tr("Use My Own Storage"), Some("flat"), "bucket");
    if let Some(tag) = at {
        open(tag);
    }
    ui.setup_nav.replace(Some(nav.downgrade()));
    nav.widget
}

/// A page of setup, with its own way back (to the page under it in `nav`), and
/// its action always in view.
fn step(nav: Option<&Nav>, title: &str, content: &impl IsA<gtk::Widget>, action: Option<&gtk::Button>) -> gtk::Box {
    let header = omui::header(Some(&omui::Title::new(title, "").widget.upcast()));
    if let Some(nav) = nav {
        let back = omui::icon_button(name::BACK, &tr("Back"));
        let nav = nav.downgrade();
        back.connect_clicked(move |_| {
            if let Some(nav) = nav.upgrade() {
                nav.pop();
            }
        });
        header.pack_start(&back);
    }
    if let Some(action) = action {
        header.pack_end(action);
    }
    content.set_vexpand(true);
    let view = gtk::Box::new(gtk::Orientation::Vertical, 0);
    view.append(&header);
    view.append(content);
    view
}

/// For someone who lost every computer: out of the way of everyone else.
fn recovery_group() -> (Group, gtk::PasswordEntry) {
    let g = Group::new("", "");
    let more = ExpanderRow::new(&tr("Lost every computer?"), "");
    let (row, code) = omui::password_row(&tr("Recovery code"));
    more.add_row(&row.widget);
    g.add(&more.widget);
    (g, code)
}

/// Optional recovery code alongside a join code, to approve immediately.
fn join_recovery_group() -> (Group, gtk::PasswordEntry) {
    let g = Group::new("", "");
    let more = ExpanderRow::new(
        &tr("Have your recovery code too?"),
        &tr("Approve this computer right away without confirming on another computer."),
    );
    let (row, code) = omui::password_row(&tr("Recovery code"));
    more.add_row(&row.widget);
    g.add(&more.widget);
    (g, code)
}

/// The recovery code typed in, if any; `None` if it can't be one.
fn recovery_env(ui: &Rc<Ui>, entry: &gtk::PasswordEntry) -> Option<Vec<(String, String)>> {
    let typed = entry.text().to_string();
    match typed.chars().filter(char::is_ascii_alphanumeric).count() {
        0 => Some(Vec::new()),
        28 => Some(vec![("OMACLOUD_RECOVERY_CODE".to_string(), typed)]),
        _ => {
            ui.toast(&tr("That's not a recovery code (28 characters)"));
            None
        }
    }
}

fn oauth_step(ui: &Rc<Ui>, nav: &Nav, provider: &'static str, wait: fn() -> String) -> gtk::Box {
    let (page, column) = page();
    let (what, sync_args) = choose_what_syncs(ui, &column, true);
    column.append(&what);
    let (rescue_group, rescue) = recovery_group();
    column.append(&rescue_group.widget);
    let connect = button(&tr("Continue"), Some("suggested-action"));
    let (ui, rescue_weak) = (ui.clone(), rescue.downgrade());
    connect.connect_clicked(move |_| {
        let Some(rescue) = rescue_weak.upgrade() else { return };
        let Some(env) = recovery_env(&ui, &rescue) else {
            return;
        };
        let mut args = vec!["--provider".to_string(), provider.to_string()];
        args.extend(sync_args());
        run_init(&ui, args, env, wait);
    });
    step(Some(nav), &tr("What to Sync"), &page, Some(&connect))
}

fn gdrive_step(ui: &Rc<Ui>, nav: &Nav) -> gtk::Box {
    oauth_step(ui, nav, "gdrive", || {
        tr("Allow Omacloud in Google Drive in your browser. Setting up can then take a minute.")
    })
}

fn dropbox_step(ui: &Rc<Ui>, nav: &Nav) -> gtk::Box {
    oauth_step(ui, nav, "dropbox", || {
        tr("Allow Omacloud in Dropbox in your browser. Setting up can then take a minute.")
    })
}

fn hosted_step(ui: &Rc<Ui>, nav: &Nav) -> gtk::Box {
    let (page, column) = page();
    // Let new users choose a 14-day free trial (100 GB or 500 GB, home folders ON) or 1 GB free (folders OFF).
    let plan_names = [
        tr("100 GB · 14-day free trial ($3.99/mo)"),
        tr("500 GB · 14-day free trial ($9.99/mo)"),
        tr("Free (1 GB)"),
    ];
    let plan_refs: Vec<&str> = plan_names.iter().map(String::as_str).collect();
    let storage = Rc::new(Group::new(
        "",
        &tr(
            "14 days free, then renews until you cancel. Includes dedicated encrypted storage and unlimited 24/7 remote MCP.",
        ),
    ));
    let (plan_row, plan) = omui::combo_row(&tr("Plan"), "", &gtk::StringList::new(&plan_refs), 0);
    storage.add(&plan_row.widget);
    let (yearly_row, yearly) = omui::switch_row(&tr("Pay yearly (save 18%)"), "", false);
    storage.add(&yearly_row.widget);
    column.append(&storage.widget);
    let storage_weak = own_with(&column, storage);

    let (what, set_folders_on, sync_args) = choose_what_syncs_inner(ui, &column, true);
    column.append(&what);
    let (rescue_group, rescue) = recovery_group();
    column.append(&rescue_group.widget);
    let connect = button(&tr("Start 14-Day Free Trial"), Some("suggested-action"));
    {
        let yearly_widget = yearly_row.widget.downgrade();
        let connect_weak = connect.downgrade();
        plan.connect_selected_notify(move |p| {
            let paid = p.selected() != 2;
            if let Some(yearly_widget) = yearly_widget.upgrade() {
                yearly_widget.set_visible(paid);
            }
            set_folders_on(paid);
            if let Some(storage) = storage_weak.upgrade() {
                storage.set_description(&if paid {
                    tr("14 days free, then renews until you cancel. Includes dedicated encrypted storage and unlimited 24/7 remote MCP.")
                } else {
                    tr("1 GB is free for Omarchy settings, agents and small folders (+ 20 remote MCP preview calls). Upgrade anytime from Overview.")
                });
            }
            if let Some(connect) = connect_weak.upgrade() {
                connect.set_label(&if paid {
                    tr("Start 14-Day Free Trial")
                } else {
                    tr("Continue")
                });
            }
        });
    }
    let (ui, rescue_weak, plan_weak, yearly_weak) =
        (ui.clone(), rescue.downgrade(), plan.downgrade(), yearly.downgrade());
    let connect_for_click = connect.clone();
    connect_for_click.connect_clicked(move |_| {
        let (Some(rescue), Some(plan), Some(yearly)) =
            (rescue_weak.upgrade(), plan_weak.upgrade(), yearly_weak.upgrade())
        else {
            return;
        };
        let Some(env) = recovery_env(&ui, &rescue) else {
            return;
        };
        let recovering = !env.is_empty();
        let mut args = vec!["--provider".to_string(), "omacloud".to_string()];
        let paid_plan = if recovering {
            None
        } else {
            match plan.selected() {
                0 => Some("100gb"),
                1 => Some("500gb"),
                _ => None,
            }
        };
        if let Some(code) = paid_plan {
            args.push("--plan".to_string());
            args.push(code.to_string());
            if yearly.is_active() {
                args.push("--yearly".to_string());
            }
        }
        args.extend(sync_args());
        if paid_plan.is_some() {
            run_init(&ui, args, env, || {
                tr("Finish starting your 14-day free trial in your browser. Setting up goes on by itself.")
            });
        } else {
            run_init(&ui, args, env, setting_up_text);
        }
    });
    step(Some(nav), &tr("Storage at Omacloud"), &page, Some(&connect))
}

fn bucket_step(ui: &Rc<Ui>, nav: &Nav) -> gtk::Box {
    let (page, column) = page();
    let (what, sync_args) = choose_what_syncs(ui, &column, true);
    let create = Rc::new(Group::new(
        &tr("Your bucket"),
        &tr("Make a private bucket and a key that reaches it at your provider, then give them here."),
    ));
    let (rescue_group, rescue) = recovery_group();
    let names: Vec<String> = (0..PROVIDERS.len()).map(|i| provider_words(i).0).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let (provider_row, provider) = omui::combo_row(&tr("Provider"), "", &gtk::StringList::new(&names), 0);
    create.add(&provider_row.widget);
    let (place_row, place) = omui::entry_row(&provider_words(0).1, "");
    create.add(&place_row.widget);
    let place_row_weak = own_with(&column, Rc::new(place_row));
    let (bucket_row, bucket) = omui::entry_row(&tr("Bucket name"), "");
    create.add(&bucket_row.widget);
    let (key_id_row, key_id) = omui::entry_row(&tr("Access key ID"), "");
    create.add(&key_id_row.widget);
    let (secret_row, secret) = omui::password_row(&tr("Secret access key"));
    create.add(&secret_row.widget);
    column.append(&create.widget);
    let create_weak = own_with(&column, create);
    {
        // a folder has no bucket and no key, and isn't called a bucket
        let place_weak = place.downgrade();
        let rows = [
            bucket_row.widget.downgrade(),
            key_id_row.widget.downgrade(),
            secret_row.widget.downgrade(),
        ];
        provider.connect_selected_notify(move |p| {
            let idx = provider_at(p.selected());
            if let Some(place_row) = place_row_weak.upgrade() {
                place_row.set_title(&provider_words(idx).1);
            }
            if let Some(place) = place_weak.upgrade() {
                place.set_text("");
            }
            let bucket = idx != FOLDER;
            if let Some(create) = create_weak.upgrade() {
                if bucket {
                    create.set_title(&tr("Your bucket"));
                    create.set_description(&tr(
                        "Make a private bucket and a key that reaches it at your provider, then give them here.",
                    ));
                } else {
                    create.set_title(&tr("Your drive or NAS"));
                    create.set_description(&tr(
                        "Pick a folder on an external drive (ext4 or btrfs) or a mounted NAS share.",
                    ));
                }
            }
            for row in &rows {
                if let Some(row) = row.upgrade() {
                    row.set_visible(bucket);
                }
            }
        });
    }
    let create_button = button(&tr("Create Account"), Some("suggested-action"));
    {
        let (ui, place, bucket, key_id, secret, provider, rescue) = (
            ui.clone(),
            place.downgrade(),
            bucket.downgrade(),
            key_id.downgrade(),
            secret.downgrade(),
            provider.downgrade(),
            rescue.downgrade(),
        );
        create_button.connect_clicked(move |_| {
            let (Some(place), Some(bucket), Some(key_id), Some(secret), Some(provider), Some(rescue)) = (
                place.upgrade(),
                bucket.upgrade(),
                key_id.upgrade(),
                secret.upgrade(),
                provider.upgrade(),
                rescue.upgrade(),
            ) else {
                return;
            };
            let (place, bucket, key_id) = (
                place.text().trim().to_string(),
                bucket.text().trim().to_string(),
                key_id.text().trim().to_string(),
            );
            let (name, flag) = PROVIDERS[provider_at(provider.selected())];
            if provider_at(provider.selected()) == FOLDER {
                if place.is_empty() {
                    ui.toast(&tr("Say which folder, on the drive or NAS"));
                    return;
                }
                let mut args: Vec<String> = ["--provider", name, flag, &place].map(str::to_string).to_vec();
                args.extend(sync_args());
                let Some(env) = recovery_env(&ui, &rescue) else {
                    return;
                };
                run_init(&ui, args, env, setting_up_text);
                return;
            }
            if place.is_empty() || bucket.is_empty() || key_id.is_empty() || secret.text().is_empty() {
                ui.toast(&tr("Fill in where your bucket is, and its key"));
                return;
            }
            let mut args: Vec<String> = [
                "--provider",
                name,
                flag,
                &place,
                "--bucket",
                &bucket,
                "--access-key-id",
                &key_id,
            ]
            .map(str::to_string)
            .to_vec();
            args.extend(sync_args());
            let mut env = vec![("OMACLOUD_SECRET_ACCESS_KEY".to_string(), secret.text().to_string())];
            let Some(rescue) = recovery_env(&ui, &rescue) else {
                return;
            };
            env.extend(rescue);
            run_init(&ui, args, env, setting_up_text);
        });
    }
    column.append(&what);
    column.append(&rescue_group.widget);
    step(Some(nav), &tr("Your Own Storage"), &page, Some(&create_button))
}

fn join_step(ui: &Rc<Ui>, nav: &Nav) -> gtk::Box {
    let (page, column) = page();
    let (what, sync_args) = choose_what_syncs(ui, &column, true);
    let join = Group::new(
        &tr("Your code"),
        &tr(
            "Set up with Google Drive or Dropbox on your other computer? Go back and choose the same here: this \
             computer then asks to join, and that one approves it. Otherwise, on your other computer, open \
             Omacloud, go to Devices and click Show Join Code, then paste it here.",
        ),
    );
    let (jcode_row, jcode) = omui::password_row(&tr("Join code"));
    let (rescue_group, code) = join_recovery_group();
    join.add(&jcode_row.widget);
    let join_button = button(&tr("Add This Computer"), Some("suggested-action"));
    {
        let (ui, jcode, code) = (ui.clone(), jcode.downgrade(), code.downgrade());
        join_button.connect_clicked(move |_| {
            let (Some(jcode), Some(code)) = (jcode.upgrade(), code.upgrade()) else {
                return;
            };
            let j = jcode.text().trim().to_string();
            if j.is_empty() {
                if !code.text().trim().is_empty() {
                    ui.toast(&tr(
                        "To recover without another computer, go back and pick your storage provider first.",
                    ));
                } else {
                    ui.toast(&tr("Paste the join code"));
                }
                return;
            }
            let Some(mut env) = recovery_env(&ui, &code) else {
                return;
            };
            env.push(("OMACLOUD_JOIN_CODE".to_string(), j));
            run_init(&ui, sync_args(), env, setting_up_text);
        });
    }
    column.append(&join.widget);
    column.append(&what);
    column.append(&rescue_group.widget);
    step(Some(nav), &tr("Add This Computer"), &page, Some(&join_button))
}

/// When this computer last synced, `t` in seconds since the epoch: a while
/// ago in minutes, hours or days as the language counts them, and as a date
/// once it was more than a week ago.
fn synced_when(t: u64) -> String {
    let s = secs_since(t);
    match s {
        0..60 => tr("Synced just now"),
        60..3600 => trn!("Synced {n} minutes ago", s / 60),
        3600..86400 => trn!("Synced {n} hours ago", s / 3600),
        86400..604800 => trn!("Synced {n} days ago", s / 86400),
        _ => glib::DateTime::from_unix_local(i64::try_from(t).unwrap_or(0)).map_or_else(
            |_| tr("Synced long ago"),
            |when| tr!("Synced on {}", i18n::format_date(&when)),
        ),
    }
}

/// Find files by meaning: opens Recall. Only where Recall is installed.
fn recall_row(ui: &Rc<Ui>) -> Option<Row> {
    if !ui.has_recall {
        return None;
    }
    let search = row(
        &tr("Find files by meaning"),
        &tr("Optional Recall · searches folders selected in Recall settings"),
    );
    let launch = button(&tr("Open Recall"), None);
    let ui2 = ui.clone();
    launch.connect_clicked(move |_| {
        let ui = ui2.clone();
        omui::background(
            || {
                Command::new("recall")
                    .arg("toggle")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
            },
            move |result| {
                if !matches!(result, Ok(Ok(status)) if status.success()) {
                    ui.toast(&tr("Recall is unavailable. Use Open on a sync folder to browse files."));
                }
            },
        );
    });
    search.add_suffix(&launch);
    Some(search)
}

/// What the daemon says in the bar when something's happening or in the way: in the window's words, with its icon.
fn daemon_says(said: &Value) -> Option<(String, Option<&'static str>)> {
    match said["text"].as_str()? {
        "syncing" => Some((tr("Syncing…"), None)),
        "paused" => Some((tr("Paused"), Some(name::PAUSE))),
        "paused on battery" => Some((tr("Paused on battery"), Some(name::WARNING))),
        "storage is full: changes here wait" => {
            Some((tr("Your storage is full: changes here wait"), Some(name::WARNING)))
        }
        "waiting to be approved on another computer" => {
            Some((tr("Waiting to be approved on another computer"), Some(name::WARNING)))
        }
        "a computer is asking to join" => Some((tr("A computer is asking to join"), Some(name::WARNING))),
        "couldn't sync, trying again" => Some((tr("Couldn't sync, trying again"), Some(name::WARNING))),
        "your storage refused this computer's key" => {
            Some((tr("Your storage refused this computer's key"), Some(name::WARNING)))
        }
        "a setting changed on two computers: choose one" => Some((
            tr("A setting changed on two computers: choose one"),
            Some(name::WARNING),
        )),
        "stopped: verification failed" => Some((tr("Sync stopped: couldn't verify your account"), Some(name::WARNING))),
        "stopped: open Omacloud to see why" => Some((tr("Sync stopped"), Some(name::WARNING))),
        _ => None,
    }
}

fn overview(ui: &Rc<Ui>, s: &Value, again: bool) -> gtk::ScrolledWindow {
    let (page, column) = page();

    let sync = Group::new("", "");
    let folder_groups = what_syncs(ui, s, again);
    let daemon = s["daemon"].as_bool().unwrap_or(false);
    let synced_at = s["synced_at"].as_u64();
    let synced = synced_at.map_or_else(|| tr("Not synced yet"), synced_when);
    let repo = &s["repo"];
    let place = match repo["kind"].as_str() {
        Some("bucket") => tr!("{} at {}", text(&repo["bucket"]), text(&repo["endpoint"])),
        Some("dropbox") => tr("your Dropbox"),
        Some("gdrive") => tr("your Google Drive"),
        Some("path") => short_path(&text(&repo["repository"])),
        _ => text(&repo["repository"]),
    };
    // a daemon syncs at least every ten minutes: much longer, and something's wrong
    let fresh = synced_at.is_some_and(|t| secs_since(t) < 3600);
    // the daemon stops for good on a removed computer, and the bar sends the person here to see why
    let removed = s["this_device"]["role"] == "removed";
    let waiting_approval = s["this_device"]["role"] == "waiting";
    let offline = s["offline"] == Value::Bool(true);
    let manual_paused = s["paused"] == Value::Bool(true) || s["daemon_says"]["text"] == "paused";
    let sticky_stop = (!daemon && s["daemon_says"]["sticky"] == Value::Bool(true))
        .then(|| daemon_says(&s["daemon_says"]))
        .flatten();
    let verification_failed = !daemon
        && s["daemon_says"]["sticky"] == Value::Bool(true)
        && s["daemon_says"]["text"] == "stopped: verification failed";
    let (state, icon) = if removed {
        (tr("Removed from the account"), Some(name::WARNING))
    } else if let Some(said) = sticky_stop.clone() {
        said
    } else if !daemon {
        (tr("Not syncing"), Some(name::WARNING))
    } else if waiting_approval {
        (tr("Waiting to be approved on another computer"), Some(name::WARNING))
    } else if manual_paused {
        (tr("Paused"), Some(name::PAUSE))
    } else if let Some(said) = daemon_says(&s["daemon_says"]) {
        said
    } else if offline {
        (tr("Offline"), Some(name::OFFLINE))
    } else if fresh {
        (tr("Up to date"), Some(name::CHECK))
    } else if synced_at.is_some() {
        (tr("Not synced lately"), Some(name::WARNING))
    } else {
        (tr("Syncing…"), None)
    };
    let status_place = if s["storage"].is_object() {
        tr("Storage at Omacloud")
    } else {
        place.trim().to_string()
    };
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let paced_mins = s["daemon_says"]["paced_until"]
        .as_u64()
        .filter(|&until| until > now_unix && s["daemon_says"]["state"] != "syncing")
        .map(|until| (until - now_unix).div_ceil(60).max(1));
    let my_fp = text(&s["this_device"]["fingerprint"]);
    let status = row(
        &state,
        &if removed {
            tr("This computer was removed from the account. Its files here stay as they are.")
        } else if verification_failed {
            tr("Your storage returned data that couldn't be verified. Check your storage before restarting sync.")
        } else if waiting_approval && !my_fp.is_empty() {
            tr!("Approve this fingerprint on another computer: {}", my_fp)
        } else if manual_paused {
            tr("Syncing is paused on this computer. Changes wait until you resume.")
        } else if offline {
            tr("Your storage can't be reached: this is how things stood when it last could")
        } else if let Some(mins) = paced_mins {
            tr!(
                "{0} · {1}",
                trn!("Changes queued · next sync in ~{n} min", mins),
                status_place
            )
        } else if daemon {
            tr!("{} · in {}", synced, status_place)
        } else {
            tr("Nothing syncs until background sync starts")
        },
    );
    if let Some(icon) = icon {
        status.add_prefix(&omui::icon(icon));
    }
    if waiting_approval && !my_fp.is_empty() {
        let copy = button(&tr("Copy"), Some("flat"));
        let (ui2, fp) = (ui.clone(), my_fp.clone());
        copy.connect_clicked(move |_| {
            ui2.window.clipboard().set_text(&fp);
            ui2.toast(&tr("Copied"));
        });
        status.add_suffix(&copy);
    }
    if removed {
        let out = button(&tr("Sign Out…"), Some("destructive-action"));
        let ui2 = ui.clone();
        out.connect_clicked(move |_| confirm_sign_out(&ui2));
        status.add_suffix(&out);
    } else if daemon && s["daemon_says"]["text"] == "your storage refused this computer's key" {
        let reconnect = button(&tr("Reconnect…"), Some("suggested-action"));
        let ui2 = ui.clone();
        reconnect.connect_clicked(move |_| show_update_key(&ui2));
        status.add_suffix(&reconnect);
    }
    if !daemon && !removed {
        let start = button(&tr("Start"), Some("suggested-action"));
        let ui2 = ui.clone();
        start.connect_clicked(move |_| {
            ui2.act(&["systemctl", "--user", "start", "omacloud"], &tr("Started"));
        });
        status.add_suffix(&start);
    } else if daemon && manual_paused && !removed && !waiting_approval {
        let resume = button(&tr("Resume"), Some("suggested-action"));
        let ui2 = ui.clone();
        resume.connect_clicked(move |_| {
            ui2.act(&["omacloud", "sync", "resume"], &tr("Resumed"));
        });
        status.add_suffix(&resume);
    } else if daemon && !removed && !waiting_approval {
        let pause = gtk::Button::builder()
            .icon_name(name::PAUSE)
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let tip = tr("Pause syncing");
        pause.set_tooltip_text(Some(&tip));
        pause.update_property(&[gtk::accessible::Property::Label(&tip)]);
        let ui2 = ui.clone();
        pause.connect_clicked(move |_| {
            ui2.act(&["omacloud", "sync", "pause"], &tr("Paused"));
        });
        status.add_suffix(&pause);
    }
    sync.add(&status.widget);
    if daemon && s["daemon_says"]["state"] == "syncing" && s["daemon_says"]["progress"].is_object() {
        let (row, widgets) = progress_row(&s["daemon_says"]["progress"]);
        sync.add(&row);
        ui.progress.replace(Some(widgets));
    } else {
        ui.progress.replace(None);
    }
    if s["storage"].is_object() {
        sync.add(&storage_row(ui, &s["storage"]).widget);
        if let Some(meter) = storage_meter_row(&s["storage"]) {
            sync.add(&meter);
        }
    }
    let deleted = row(
        &tr("Recently Deleted"),
        &tr("Files deleted in the last 30 days, to put back"),
    );
    let show = button(&tr("Show…"), None);
    let ui2 = ui.clone();
    show.connect_clicked(move |_| show_deleted(&ui2));
    deleted.add_suffix(&show);
    let versions = row(
        &tr("Version History"),
        &tr("Restore an earlier version of any synced file"),
    );
    let browse_versions = button(&tr("Browse…"), None);
    let ui2 = ui.clone();
    browse_versions.connect_clicked(move |_| show_versions(&ui2));
    versions.add_suffix(&browse_versions);
    if ui.post_setup_ai.get() && matches!(s["repo"]["kind"].as_str(), Some("bucket" | "dropbox" | "gdrive")) {
        let can_write = matches!(s["repo"]["kind"].as_str(), Some("bucket" | "dropbox"));
        let has_paid_plan = matches!(s["storage"]["plan"].as_str(), Some("100gb" | "500gb"));
        let prompt = Group::new(&tr("Connect your AI"), "");
        let ai_row = row(
            &tr("Gemini, Claude, Codex, or ChatGPT"),
            &if has_paid_plan {
                tr("Unlimited 24/7 remote MCP access to your files is included with your plan.")
            } else {
                tr("Try 20 free remote MCP preview calls to chat with your files even when your PC is off.")
            },
        );
        let dismiss = button(&tr("Dismiss"), Some("flat"));
        {
            let ui2 = ui.clone();
            dismiss.connect_clicked(move |_| {
                ui2.post_setup_ai.set(false);
                ui2.render(false);
            });
        }
        let connect_ai = button(&tr("Connect AI…"), Some("suggested-action"));
        {
            let ui2 = ui.clone();
            connect_ai.connect_clicked(move |_| {
                ui2.post_setup_ai.set(false);
                ui2.render(false);
                show_connect_ai(&ui2, can_write, has_paid_plan);
            });
        }
        ai_row.add_suffix(&dismiss);
        ai_row.add_suffix(&connect_ai);
        prompt.add(&ai_row.widget);
        column.append(&prompt.widget);
    }
    column.append(&sync.widget);
    let file_conflicts = array(&s["file_conflicts"]);
    if !file_conflicts.is_empty() {
        let g = Group::new(
            &tr("File conflicts"),
            &tr("Edited on two computers at the same time. Choose which version to keep."),
        );
        for c in file_conflicts {
            let orig = text(&c["original"]);
            let dev = text(&c["device"]);
            let size = c["size"].as_u64().unwrap_or(0);
            let path = text(&c["path"]);
            let rw = row(&orig, &tr!("From {} · {}", dev, human(size)));
            for (label, keep) in [
                (tr("Keep Mine"), "mine"),
                (tr("Keep Theirs"), "theirs"),
                (tr("Keep Both"), "both"),
            ] {
                let b = button(&label, Some("flat"));
                let (ui2, path) = (ui.clone(), path.clone());
                b.connect_clicked(move |_| {
                    ui2.act(
                        &["omacloud", "conflicts", "resolve", "--keep", keep, "--yes", "--", &path],
                        &tr("Resolved"),
                    );
                });
                rw.add_suffix(&b);
            }
            g.add(&rw.widget);
        }
        column.append(&g.widget);
    }
    let noisy = array(&s["noisy"]);
    if !noisy.is_empty() {
        let g = Group::new(
            &tr("Changing often"),
            &tr("Synced every 30 minutes so they don't pile up versions."),
        );
        for n in noisy {
            let on_disk = text(&n["on_disk"]);
            let rel = text(&n["path"]);
            let shown = if !on_disk.is_empty() {
                short_path(&on_disk)
            } else {
                rel.clone()
            };
            let target = if !on_disk.is_empty() { on_disk } else { rel };
            let pushes = n["pushes"].as_u64().unwrap_or(0);
            let sub = if pushes > 0 {
                trn!("Changed {n} times in an hour", pushes)
            } else {
                String::new()
            };
            let rw = row(&shown, &sub);
            let stop = button(&tr("Stop Syncing"), Some("flat"));
            let ui2 = ui.clone();
            stop.connect_clicked(move |_| {
                ui2.act(
                    &["omacloud", "choose", "--", &target, "off"],
                    &tr("Stopped syncing here"),
                );
            });
            rw.add_suffix(&stop);
            g.add(&rw.widget);
        }
        column.append(&g.widget);
    }
    for g in &folder_groups {
        column.append(&g.widget);
    }
    let files = Group::new(
        &tr("Your files"),
        &tr("Anything named like name.nosync stays on this computer only."),
    );
    files.add(&deleted.widget);
    files.add(&versions.widget);
    let excluded = array(&s["folders"]["excluded"]);
    let excl_row = ExpanderRow::new(
        &tr("Excluded subfolders"),
        &if excluded.is_empty() {
            tr("Keep specific subfolders on this computer only")
        } else {
            trn!("{n} subfolders excluded here", excluded.len() as u64)
        },
    );
    let add_excl = button(&tr("Exclude…"), Some("flat"));
    {
        let ui2 = ui.clone();
        add_excl.connect_clicked(move |_| show_exclude_subfolder(&ui2));
    }
    excl_row.add_suffix(&add_excl);
    for ex in excluded {
        let sub = text(ex);
        let rw = row(&format!("~/{sub}"), "");
        let inc = button(&tr("Include"), Some("flat"));
        let (ui2, sub2) = (ui.clone(), sub.clone());
        inc.connect_clicked(move |_| {
            ui2.act(&["omacloud", "choose", "--", &sub2, "sync"], &tr("Included"));
        });
        rw.add_suffix(&inc);
        excl_row.add_row(&rw.widget);
    }
    files.add(&excl_row.widget);
    if !ui.post_setup_ai.get() && matches!(s["repo"]["kind"].as_str(), Some("bucket" | "dropbox" | "gdrive")) {
        let can_write = matches!(s["repo"]["kind"].as_str(), Some("bucket" | "dropbox"));
        let has_paid_plan = matches!(s["storage"]["plan"].as_str(), Some("100gb" | "500gb"));
        let ai = row(&tr("AI apps"), &tr("Gemini, Claude, Codex, or ChatGPT"));
        let connect = button(&tr("Connect AI…"), None);
        let ui2 = ui.clone();
        connect.connect_clicked(move |_| show_connect_ai(&ui2, can_write, has_paid_plan));
        ai.add_suffix(&connect);
        files.add(&ai.widget);
    }
    if let Some(search) = recall_row(ui) {
        files.add(&search.widget);
    }
    column.append(&files.widget);

    // for support and the curious
    let details = ExpanderRow::new(&tr("Details"), "");
    for (title, value) in [
        (tr("Stored in"), place.trim().to_string()),
        (tr("Account"), text(&s["account_fingerprint"])),
        (tr("Account ID"), text(&s["account"])),
        (
            tr("Version"),
            s["synced_head"]
                .as_i64()
                .map_or_else(|| tr("None yet"), i18n::format_int),
        ),
        (
            tr("Encryption version"),
            s["epoch"].as_i64().map_or_else(|| tr("No key yet"), i18n::format_int),
        ),
    ] {
        details.add_row(&row(&title, &value).widget);
    }
    let more = Group::new("", "");
    more.add(&details.widget);
    column.append(&more.widget);
    page
}

/// Update the live transfer progress widgets in place from a `bar.json` `progress` object.
fn apply_progress(widgets: &ProgressWidgets, p: &Value) {
    let phase = p["phase"].as_str().unwrap_or("syncing");
    let file = p["file"].as_str().unwrap_or("");
    let headline = match phase {
        "scanning" => tr("Scanning folders…"),
        "pushing" if !file.is_empty() => tr!("Uploading {}", file),
        "pushing" => tr("Uploading changes…"),
        "pulling" if !file.is_empty() => tr!("Downloading {}", file),
        "pulling" => tr("Downloading changes…"),
        _ => tr("Syncing…"),
    };
    let files_done = p["files_done"].as_u64().unwrap_or(0);
    let files_total = p["files_total"].as_u64().unwrap_or(0);
    let bytes_done = p["bytes_done"].as_u64().unwrap_or(0);
    let bytes_total = p["bytes_total"].as_u64().unwrap_or(0);
    let speed = p["speed_bps"].as_u64().unwrap_or(0);

    let mut meta = Vec::new();
    if files_total > 0 {
        meta.push(tr!(
            "{0} / {1} files",
            i18n::format_int(files_done as i64),
            i18n::format_int(files_total as i64)
        ));
    }
    if bytes_total > 0 {
        meta.push(tr!("{} / {}", human(bytes_done), human(bytes_total)));
    }
    if speed > 0 {
        meta.push(tr!("{}/s", human(speed)));
    }

    widgets.title.set_label(&headline);
    if bytes_total > 0 {
        widgets
            .bar
            .set_fraction((bytes_done as f64 / bytes_total as f64).clamp(0.0, 1.0));
    } else if files_total > 0 {
        widgets
            .bar
            .set_fraction((files_done as f64 / files_total as f64).clamp(0.0, 1.0));
    } else {
        widgets.bar.set_fraction(0.15);
    }
    if meta.is_empty() {
        widgets.meta.set_visible(false);
    } else {
        widgets.meta.set_label(&meta.join(" · "));
        widgets.meta.set_visible(true);
    }
}

/// Live transfer progress row inside Overview's top card.
fn progress_row(p: &Value) -> (gtk::ListBoxRow, ProgressWidgets) {
    let box_w = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_top(10)
        .margin_bottom(10)
        .margin_start(14)
        .margin_end(14)
        .build();
    let title = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    box_w.append(&title);

    let bar = gtk::ProgressBar::builder().css_classes(["sync-progress"]).build();
    box_w.append(&bar);

    let meta = gtk::Label::builder()
        .xalign(0.0)
        .css_classes(["dim-label", "caption"])
        .build();
    box_w.append(&meta);

    let widgets = ProgressWidgets { title, bar, meta };
    apply_progress(&widgets, p);

    let row = gtk::ListBoxRow::builder()
        .activatable(false)
        .selectable(false)
        .child(&box_w)
        .build();
    (row, widgets)
}

/// Visual storage bar right under the hosted storage row, colored by utilization.
fn storage_meter_row(storage: &Value) -> Option<gtk::ListBoxRow> {
    let quota = storage["quota"].as_u64().filter(|&q| q > 0)?;
    let used = storage["used"].as_u64().unwrap_or(0);
    let ratio = (used as f64 / quota as f64).clamp(0.0, 1.0);
    let bar = gtk::ProgressBar::builder()
        .fraction(ratio)
        .margin_top(6)
        .margin_bottom(10)
        .margin_start(14)
        .margin_end(14)
        .css_classes(["sync-progress"])
        .build();
    if ratio >= 0.95 {
        bar.add_css_class("storage-full");
    } else if ratio >= 0.80 {
        bar.add_css_class("storage-warn");
    }
    Some(
        gtk::ListBoxRow::builder()
            .activatable(false)
            .selectable(false)
            .child(&bar)
            .build(),
    )
}

/// Storage at Omacloud: how full it is, as the daemon last heard, and more of
/// it: Upgrade on the free 1 GB, 500 GB + Manage on 100 GB, Manage on 500 GB.
fn storage_row(ui: &Rc<Ui>, storage: &Value) -> Row {
    let (used, quota) = (
        human(storage["used"].as_u64().unwrap_or(0)),
        human(storage["quota"].as_u64().unwrap_or(0)),
    );
    let plan = storage["plan"].as_str().unwrap_or("free");
    let free = plan == "free";
    let subtitle = if free {
        tr!("{} of the free {} used", used, quota)
    } else {
        tr!("{} of {} used", used, quota)
    };
    let r = row(&tr("Storage at Omacloud"), &subtitle);
    if storage["used"].as_u64().unwrap_or(0) > 0 {
        let free_btn = button(&tr("Free Space…"), Some("flat"));
        let ui = ui.clone();
        free_btn.connect_clicked(move |_| confirm_compact(&ui));
        r.add_suffix(&free_btn);
    }
    if free {
        let more = button(&tr("Upgrade"), None);
        let ui = ui.clone();
        more.connect_clicked(move |_| upgrade(&ui));
        r.add_suffix(&more);
    } else {
        if plan == "100gb" {
            let bigger = button(&tr("500 GB…"), Some("flat"));
            let ui = ui.clone();
            bigger.connect_clicked(move |_| upgrade_to_500gb(&ui));
            r.add_suffix(&bigger);
        }
        let more = button(&tr("Manage"), None);
        let ui = ui.clone();
        more.connect_clicked(move |_| manage(&ui));
        r.add_suffix(&more);
    }
    r
}

/// Choose a hosted plan (100 GB or 500 GB, yearly or monthly) and open Stripe's payment page in the browser.
fn upgrade(ui: &Rc<Ui>) {
    let dialog = Dialog::new(Some(""), Some(""));
    dialog.add_response("cancel", "");
    dialog.set_response_translated("cancel", "Cancel");
    dialog.add_response("100gb", "");
    dialog.set_response_appearance("100gb", Appearance::Suggested);
    dialog.add_response("500gb", "");
    dialog.set_close_response("cancel");

    let (row, yearly_sw) = omui::switch_row(&tr("Pay yearly (save 18%)"), "", true);
    let group = Group::new("", "");
    group.add(&row.widget);
    dialog.set_extra_child(Some(group.widget.upcast_ref()));

    let set_labels = |dialog: &Dialog, yearly: bool| {
        dialog.set_response_label(
            "100gb",
            &if yearly {
                tr("100 GB ($39/yr)")
            } else {
                tr("100 GB ($3.99/mo)")
            },
        );
        dialog.set_response_label(
            "500gb",
            &if yearly {
                tr("500 GB ($99/yr)")
            } else {
                tr("500 GB ($9.99/mo)")
            },
        );
    };
    let sw_for_bind = yearly_sw.downgrade();
    dialog.bind(move |dialog| {
        dialog.set_heading(&tr("Upgrade storage"));
        dialog.set_body(&tr(
            "First 14 days free, then 100 GB ($39/yr or $3.99/mo) or 500 GB ($99/yr or $9.99/mo), including 24/7 \
             hosted remote MCP. Renews until you end it; storage holding more than 1 GB is deleted if the \
             subscription ends.",
        ));
        if let Some(sw) = sw_for_bind.upgrade() {
            set_labels(dialog, sw.is_active());
        }
    });
    let dialog_for_sw = dialog.downgrade();
    yearly_sw.connect_active_notify(move |sw| {
        if let Some(dialog) = dialog_for_sw.upgrade() {
            set_labels(&dialog, sw.is_active());
        }
    });

    let (ui2, sw_weak) = (ui.clone(), yearly_sw.downgrade());
    dialog.connect_response(move |_, plan| {
        if plan != "100gb" && plan != "500gb" {
            return;
        }
        let ui = ui2.clone();
        let mut args = vec!["omacloud", "plan", plan];
        if sw_weak.upgrade().is_some_and(|sw| sw.is_active()) {
            args.push("--yearly");
        }
        cli_then(&args, Vec::new(), move |r| match r {
            Ok(data) => match plan_checkout_url(&data) {
                Some(url) => {
                    run_then(&["xdg-open", url], |_| {});
                    ui.toast(&tr(
                        "Pay in your browser. Your storage grows within a minute of paying.",
                    ));
                }
                None => ui.toast(&tr("You're subscribed already")),
            },
            Err(e) => ui.toast(&e.shown()),
        });
    });
    dialog.present(&ui.window);
}

fn plan_checkout_url(data: &Value) -> Option<&str> {
    data["url"].as_str().map(str::trim).filter(|u| !u.is_empty())
}

/// Move an active 100 GB subscription up to 500 GB, preserving the current billing cycle
/// (monthly or yearly) unless the user opts to switch to yearly.
fn upgrade_to_500gb(ui: &Rc<Ui>) {
    let dialog = Dialog::new(Some(""), Some(""));
    dialog.add_response("cancel", "");
    dialog.set_response_translated("cancel", "Cancel");
    dialog.add_response("upgrade", "");
    dialog.set_response_translated("upgrade", "Upgrade");
    dialog.set_response_appearance("upgrade", Appearance::Suggested);
    dialog.set_close_response("cancel");
    dialog.bind(|dialog| {
        dialog.set_heading(&tr("Move to 500 GB?"));
        dialog.set_body(&tr(
            "500 GB for $99 a year ($9.99/mo), matching your current billing cycle. Stripe prorates the difference \
             for the rest of this billing period.",
        ));
    });
    let (row, yearly_sw) = omui::switch_row(&tr("Switch to yearly ($99/yr, save 18%)"), "", false);
    let group = Group::new("", "");
    group.add(&row.widget);
    dialog.set_extra_child(Some(group.widget.upcast_ref()));
    let (ui2, sw_weak) = (ui.clone(), yearly_sw.downgrade());
    dialog.connect_response(move |_, id| {
        if id != "upgrade" {
            return;
        }
        let mut args = vec!["omacloud", "plan", "500gb"];
        if sw_weak.upgrade().is_some_and(|sw| sw.is_active()) {
            args.push("--yearly");
        }
        args.push("--yes");
        let ui3 = ui2.clone();
        cli_then(&args, Vec::new(), move |r| {
            match r {
                Ok(data) => match plan_checkout_url(&data) {
                    Some(url) => {
                        run_then(&["xdg-open", url], |_| {});
                        ui3.toast(&tr(
                            "Pay in your browser. Your storage grows within a minute of paying.",
                        ));
                    }
                    None => ui3.toast(&tr("Upgraded to 500 GB")),
                },
                Err(e) => ui3.toast(&e.shown()),
            }
            ui3.refresh();
        });
    });
    dialog.present(&ui.window);
}

/// Stripe's page for the card or ending the subscription, once what ending it
/// deletes is said.
fn manage(ui: &Rc<Ui>) {
    let ui2 = ui.clone();
    cli_then(&["omacloud", "plan", "manage"], Vec::new(), move |r| {
        let url = match r {
            Ok(data) => plan_checkout_url(&data).map(str::to_owned),
            Err(e) => return ui2.toast(&e.shown()),
        };
        let Some(url) = url else {
            return ui2.toast(&tr("No active subscription to manage."));
        };
        let ui3 = ui2.clone();
        ui2.confirm(
            || tr("Your Subscription"),
            || {
                tr(
                    "Stripe's page changes the card or ends the subscription. If it ends while your storage holds \
                     more than the free 1 GB, that storage is deleted when your current billing period ends. The \
                     files on your computers stay.",
                )
            },
            &[
                ("export", || tr("Export Copy First…"), Appearance::Default),
                ("open", || tr("Open Stripe"), Appearance::Suggested),
            ],
            move |id| {
                if id == "export" {
                    show_export_dialog(&ui3);
                } else {
                    run_then(&["xdg-open", &url], |_| {});
                }
            },
        );
    });
}

/// Format an ISO 8601 timestamp from `omacloud versions --deleted` as a localized date.
fn deleted_when(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let dt = glib::DateTime::from_iso8601(raw, None).ok()?;
    let local = dt.to_local().unwrap_or(dt);
    Some(i18n::format_date(&local))
}

/// Subtitle for one Recently Deleted row.
fn deleted_subtitle(deleted_at: &str, device: &str, size: u64) -> String {
    match deleted_when(deleted_at) {
        Some(when) => tr!("{0} · from {1} · {2}", when, device, human(size)),
        None => tr!("From {} · {}", device, human(size)),
    }
}

/// Pick a non-colliding copy path beside `path` (`stem (restored).ext`).
fn copy_restore_path(path: &str) -> String {
    let p = std::path::Path::new(path);
    let parent = p.parent().unwrap_or_else(|| std::path::Path::new(""));
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = p.extension().and_then(|e| e.to_str());
    for n in 0..1000u32 {
        let suffix = if n == 0 {
            " (restored)".to_string()
        } else {
            format!(" (restored {n})")
        };
        let name = match ext {
            Some(e) => format!("{stem}{suffix}.{e}"),
            None => format!("{stem}{suffix}"),
        };
        let candidate = parent.join(name);
        if !candidate.exists() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    format!("{path}.restored")
}

/// Files deleted in the last 30 days, each with a button that writes its
/// last version back where it was.
fn show_deleted(ui: &Rc<Ui>) {
    struct DeletedRow {
        row: Row,
        button: gtk::Button,
        busy: Rc<Cell<bool>>,
        relative: String,
        deleted_at: String,
        device: String,
        size: u64,
    }
    const CHUNK: usize = 50;

    let (page, column) = page();
    let search = gtk::SearchEntry::builder()
        .placeholder_text(tr("Filter deleted files…"))
        .build();
    column.append(&search);
    let list = Rc::new(Group::new("", ""));
    column.append(&list.widget);
    let list_weak = own_with(&column, list);
    let dialog = Dialog::new(Some(""), None);
    dialog.set_heading_translated("Recently Deleted");
    dialog.set_extra_child(Some(page.upcast_ref()));
    // The list's own height; the heading and Close add 126 px, for the 520 the dialog had with libadwaita.
    dialog.set_content_size(560, 420);
    dialog.add_response("close", "");
    dialog.set_response_translated("close", "Close");
    dialog.set_close_response("close");
    // One language listener for the whole dialog and its live rows instead of two per row;
    // restored rows are pruned so nothing stays referenced after removal.
    let note: Rc<RefCell<Box<dyn Fn() -> String>>> =
        Rc::new(RefCell::new(Box::new(|| tr("Looking through your history…"))));
    let entries: Rc<RefCell<Vec<DeletedRow>>> = Rc::new(RefCell::new(Vec::new()));
    let entries_weak = own_with(&column, entries);
    let say = {
        let (list_weak, note) = (list_weak.clone(), note.clone());
        move || {
            if let Some(list) = list_weak.upgrade() {
                list.set_description(&note.borrow()());
            }
        }
    };
    {
        let entries_weak = entries_weak.clone();
        search.connect_search_changed(move |s| {
            let Some(entries) = entries_weak.upgrade() else { return };
            let q = s.text().trim().to_ascii_lowercase();
            for e in entries.borrow().iter() {
                let show = q.is_empty()
                    || e.relative.to_ascii_lowercase().contains(&q)
                    || e.device.to_ascii_lowercase().contains(&q);
                e.row.widget.set_visible(show);
            }
        });
    }
    {
        let (say, entries_weak, search_weak) = (say.clone(), entries_weak.clone(), search.downgrade());
        dialog.bind(move |_| {
            say();
            if let Some(s) = search_weak.upgrade() {
                s.set_placeholder_text(Some(&tr("Filter deleted files…")));
            }
            let Some(entries) = entries_weak.upgrade() else { return };
            let put_label = tr("Put Back");
            let putting_label = tr("Putting back…");
            let mut entries = entries.borrow_mut();
            entries.retain(|e| e.row.widget.parent().is_some());
            for e in entries.iter() {
                e.row.set_subtitle(&deleted_subtitle(&e.deleted_at, &e.device, e.size));
                e.button
                    .set_label(if e.busy.get() { &putting_label } else { &put_label });
            }
        });
    }
    dialog.present(&ui.window);
    let ui = ui.clone();
    let weak_dialog = dialog.downgrade();
    let focused_first = Rc::new(Cell::new(false));
    let search_weak = search.downgrade();
    cli_then(
        &["omacloud", "versions", "--deleted", "--limit", "0"],
        Vec::new(),
        move |r| {
            let files = match r {
                Ok(Value::Array(files)) => files,
                Ok(_) => Vec::new(),
                Err(e) => {
                    *note.borrow_mut() = Box::new(move || e.shown());
                    say();
                    return;
                }
            };
            let words: fn() -> String = if files.is_empty() {
                || tr("Nothing was deleted in the last 30 days.")
            } else {
                || tr("Put Back restores the last version where it was.")
            };
            *note.borrow_mut() = Box::new(words);
            say();
            if weak_dialog.upgrade().is_none() {
                return;
            }
            let remaining = Rc::new(RefCell::new(VecDeque::from(files)));
            let append_chunk = {
                let (remaining, list_weak, ui, entries_weak, focused_first, search_weak) = (
                    remaining.clone(),
                    list_weak.clone(),
                    ui.clone(),
                    entries_weak.clone(),
                    focused_first.clone(),
                    search_weak.clone(),
                );
                move || -> bool {
                    let (Some(list), Some(entries)) = (list_weak.upgrade(), entries_weak.upgrade()) else {
                        return false;
                    };
                    let put_label = tr("Put Back");
                    let mut rem = remaining.borrow_mut();
                    for _ in 0..CHUNK {
                        let Some(f) = rem.pop_front() else {
                            return false;
                        };
                        let size = f["size"].as_u64().unwrap_or(0);
                        let device = text(&f["device"]);
                        let deleted_at = text(&f["deleted_at"]);
                        let relative = text(&f["relative"]);
                        let rw = row(&relative, &deleted_subtitle(&deleted_at, &device, size));
                        let put = button(&put_label, Some("flat"));
                        // weak refs to the row and `entries` avoid list/entries -> button -> entries cycles
                        let (ui, rw2, entries2) = (ui.clone(), rw.widget.downgrade(), entries_weak.clone());
                        let (path, version) = (text(&f["path"]), f["version"].to_string());
                        let busy = Rc::new(Cell::new(false));
                        let (busy2, put_weak) = (busy.clone(), put.downgrade());
                        put.connect_clicked(move |btn| {
                            if busy2.replace(true) {
                                return;
                            }
                            let run_restore = {
                                let (ui, rw, busy, entries, put_weak, version, path) = (
                                    ui.clone(),
                                    rw2.clone(),
                                    busy2.clone(),
                                    entries2.clone(),
                                    put_weak.clone(),
                                    version.clone(),
                                    path.clone(),
                                );
                                move |dest: String, replace: bool| {
                                    if let Some(b) = put_weak.upgrade() {
                                        b.set_label(&tr("Putting back…"));
                                    }
                                    let mut args = vec!["omacloud", "restore", "--at", &version, "--to", &dest];
                                    if replace {
                                        args.push("--yes");
                                    }
                                    args.push("--");
                                    args.push(&path);
                                    cli_then(&args, Vec::new(), move |r| match r {
                                        Ok(_) => {
                                            if let Some(rw) = rw.upgrade() {
                                                hand_on_focus(&rw);
                                                if let Some(lb) = rw.parent().and_downcast::<gtk::ListBox>() {
                                                    lb.remove(&rw);
                                                    lb.set_visible(lb.first_child().is_some());
                                                }
                                                if let Some(entries) = entries.upgrade() {
                                                    entries.borrow_mut().retain(|e| e.row.widget != rw);
                                                }
                                            }
                                            ui.toast(&tr("Put back"));
                                        }
                                        Err(e) => {
                                            busy.set(false);
                                            if let Some(btn) = put_weak.upgrade() {
                                                btn.set_label(&tr("Put Back"));
                                            }
                                            ui.toast(&e.shown());
                                        }
                                    });
                                }
                            };
                            if std::path::Path::new(&path).exists() {
                                let (path_copy, ui_c, busy_c) = (path.clone(), ui.clone(), busy2.clone());
                                let run_restore = Rc::new(RefCell::new(Some(run_restore)));
                                let dialog = Dialog::new(Some(""), Some(""));
                                dialog.bind(|d| {
                                    d.set_heading(&tr("A file already exists there"));
                                    d.set_body(&tr("Restore as a copy beside it, or replace the existing file?"));
                                });
                                dialog.add_response("cancel", "");
                                dialog.set_response_translated("cancel", "Cancel");
                                dialog.add_response("copy", "");
                                dialog.set_response_translated("copy", "Restore as Copy");
                                dialog.set_response_appearance("copy", Appearance::Suggested);
                                dialog.add_response("replace", "");
                                dialog.set_response_translated("replace", "Replace");
                                dialog.set_response_appearance("replace", Appearance::Destructive);
                                dialog.set_close_response("cancel");
                                dialog.connect_response(move |_, id| {
                                    if let Some(run) = run_restore.borrow_mut().take() {
                                        match id {
                                            "copy" => run(copy_restore_path(&path_copy), false),
                                            "replace" => run(path_copy.clone(), true),
                                            _ => busy_c.set(false),
                                        }
                                    }
                                });
                                dialog.present(&ui_c.window);
                            } else {
                                let _ = btn;
                                run_restore(path.clone(), false);
                            }
                        });
                        rw.add_suffix(&put);
                        list.add(&rw.widget);
                        entries.borrow_mut().push(DeletedRow {
                            row: rw,
                            button: put.clone(),
                            busy,
                            relative,
                            deleted_at,
                            device,
                            size,
                        });
                        // Keep keyboard flow straight on the first Put Back button when opening the dialog.
                        if !focused_first.replace(true) && search_weak.upgrade().is_none_or(|s| s.text().is_empty()) {
                            put.grab_focus();
                        }
                    }
                    !rem.is_empty()
                }
            };
            if append_chunk() {
                glib::idle_add_local(move || {
                    if weak_dialog.upgrade().is_none() || !append_chunk() {
                        glib::ControlFlow::Break
                    } else {
                        glib::ControlFlow::Continue
                    }
                });
            }
        },
    );
}

/// Before `row` goes, moves the keyboard from inside it to the button of the row after it (or before it), or else
/// to the buttons of the dialog it is in, so that it is never left on nothing.
fn hand_on_focus(row: &gtk::ListBoxRow) {
    let Some(focus) = row.root().and_then(|root| root.focus()) else {
        return;
    };
    if !focus.is_ancestor(row) && focus != *row.upcast_ref::<gtk::Widget>() {
        return;
    }
    let any = |_: &gtk::Button| true;
    let next = row
        .next_sibling()
        .or_else(|| row.prev_sibling())
        .and_then(|other| button_in_view(&other, &any));
    if let Some(next) = next {
        next.grab_focus();
        return;
    }
    // the last one: the dialog's own buttons, below the list
    let mut at = row.parent();
    while let Some(widget) = at {
        if widget.has_css_class("dialog") {
            if let Some(close) = button_in_view(&widget, &|b| !b.is_ancestor(row)) {
                close.grab_focus();
            }
            return;
        }
        at = widget.parent();
    }
}

fn secs_since(t: u64) -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
        .saturating_sub(t)
}

/// `~/Documents` for a path in home.
fn short_path(path: &str) -> String {
    std::env::var("HOME")
        .ok()
        .and_then(|h| {
            let h = h.trim_end_matches('/');
            let rest = path.strip_prefix(h)?;
            (rest.is_empty() || rest.starts_with('/')).then(|| format!("~{rest}"))
        })
        .unwrap_or_else(|| path.to_string())
}

/// "2.4 GB", for a size in bytes, written as the language writes numbers.
fn human(bytes: u64) -> String {
    // units are as they are in every language
    let units = ["", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1000.0 && unit < units.len() - 1 {
        size /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        trn!("{n} bytes", bytes)
    } else {
        // "1 GB", as a plan's size is said, not "1.0 GB"
        let decimals = usize::from((size * 10.0).round() % 10.0 != 0.0);
        format!("{} {}", i18n::format_number(size, decimals), units[unit])
    }
}

fn format_folder_subtitle(path: &str, bytes: Option<u64>, peers: u64) -> String {
    let shown = short_path(path);
    let peer_suffix = (peers > 0).then(|| trn!("on {n} others", peers));
    match (bytes, &peer_suffix) {
        (Some(b), Some(p)) => tr!("{0} · {1} · {2}", shown, human(b), p),
        (Some(b), None) => tr!("{} · {}", shown, human(b)),
        (None, Some(p)) => tr!("{} · {}", shown, p),
        (None, None) => shown,
    }
}

/// Show `path`, optional peer count, and once measured, its size as `row`'s subtitle.
fn subtitle_with_size_and_peers(ui: &Rc<Ui>, row: &Row, path: &str, peers: u64, again: bool) {
    subtitle_with_size_inner(ui, row, path, peers, again, None);
}

fn subtitle_with_size_inner(
    ui: &Rc<Ui>,
    row: &Row,
    path: &str,
    peers: u64,
    again: bool,
    on_ready: Option<Rc<dyn Fn()>>,
) {
    let cached = ui.sizes.borrow().get(path).copied();
    row.set_subtitle(&format_folder_subtitle(path, cached.and_then(|(b, _)| b), peers));
    if again || cached.is_some_and(|(_, at)| at.elapsed() < SIZE_TTL) {
        if let Some(cb) = on_ready {
            cb();
        }
        return;
    }
    let first = {
        let mut sizing = ui.sizing.borrow_mut();
        let waiters = sizing.entry(path.to_string()).or_default();
        let first = waiters.is_empty();
        waiters.push((row.clone(), peers, on_ready));
        first
    };
    if !first {
        return;
    }
    let (ui, key) = (ui.clone(), path.to_string());
    let rx = ui.size_pool.probe(path.to_string());
    glib::MainContext::default().spawn_local(async move {
        let bytes = rx.recv().await.flatten();
        let waiters = ui.sizing.borrow_mut().remove(&key).unwrap_or_default();
        // Cache both successful measurements and failed probes for `SIZE_TTL`.
        ui.sizes.borrow_mut().insert(key.clone(), (bytes, Instant::now()));
        for (row, p, cb) in waiters {
            if let Some(bytes) = bytes
                && row.widget.root().is_some()
            {
                row.set_subtitle(&format_folder_subtitle(&key, Some(bytes), p));
            }
            if let Some(cb) = cb {
                cb();
            }
        }
    });
}

fn subtitle_with_size(ui: &Rc<Ui>, row: &Row, path: &str, again: bool) {
    subtitle_with_size_and_peers(ui, row, path, 0, again);
}

/// An iCloud-style switch row: `on` says what it shows; flipping it calls
/// `flip` with the wanted state, and the page is rebuilt from the result.
fn switch_row(title: &str, on: bool, flip: impl Fn(bool) + 'static) -> Row {
    let (row, switch) = omui::switch_row(title, "", on);
    switch.connect_state_set(move |_, want| {
        flip(want);
        // the state follows once the change is made and the page refreshed
        glib::Propagation::Stop
    });
    row
}

/// Your files in a browser on another device.
fn phone_button(ui: &Rc<Ui>) -> gtk::Button {
    let phone = button(&tr("Open on a Phone…"), Some("flat"));
    phone.set_tooltip_text(Some(&tr(
        "Your files in a browser on another device, at omacloud.computer",
    )));
    let ui2 = ui.clone();
    phone.connect_clicked(move |_| show_web_link(&ui2));
    phone
}

/// A web link as the code a phone's camera reads: Omacloud in a browser opens in
/// its browser with nothing typed. The link works for five minutes, and
/// closes with this dialog.
fn show_web_link(ui: &Rc<Ui>) {
    if ui.busy.web_link.replace(true) {
        return;
    }
    let ui2 = ui.clone();
    // it opens the account's files: printed only to a terminal
    tty_then(&["omacloud", "web", "link", "--keep"], Vec::new(), move |r| {
        ui2.busy.web_link.set(false);
        let link = match r {
            Err(e) => return ui2.toast(&e.shown()),
            Ok(out) => out
                .lines()
                .find(|l| l.contains("#link="))
                .unwrap_or_default()
                .trim()
                .to_string(),
        };
        if !ui2.is_open() {
            if !link.is_empty() {
                cli_then(&["omacloud", "web", "link", "--close"], Vec::new(), |_| {});
            }
            return;
        }
        if link.is_empty() {
            return ui2.toast(&tr("Couldn't draw the link"));
        }
        let Ok(code) = qrcode::QrCode::with_error_correction_level(&link, qrcode::EcLevel::L) else {
            return ui2.toast(&tr("Couldn't draw the link"));
        };
        let qr_width = code.width();
        let qr_dark: Vec<bool> = code.to_colors().into_iter().map(|c| c == qrcode::Color::Dark).collect();
        let picture = gtk::DrawingArea::builder()
            .content_width(300)
            .content_height(300)
            .halign(gtk::Align::Center)
            .build();
        picture.set_draw_func(move |_, cr, width, height| {
            // Black on white whatever the theme, and square-cornered: that's what a camera reads. The only colours
            // here that are not the theme's.
            const MARGIN: usize = 3;
            let side = qr_width + 2 * MARGIN;
            let cell = (f64::from(width.min(height)) / side as f64).floor().max(1.0);
            let start = (f64::from(width) - cell * side as f64) / 2.0;
            let top = (f64::from(height) - cell * side as f64) / 2.0;
            cr.set_source_rgb(1.0, 1.0, 1.0);
            cr.rectangle(start, top, cell * side as f64, cell * side as f64);
            _ = cr.fill();
            cr.set_source_rgb(0.0, 0.0, 0.0);
            for (i, &dark) in qr_dark.iter().enumerate() {
                if dark {
                    let (x, y) = (i % qr_width + MARGIN, i / qr_width + MARGIN);
                    cr.rectangle(start + cell * x as f64, top + cell * y as f64, cell, cell);
                }
            }
            _ = cr.fill();
        });
        let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        content.set_halign(gtk::Align::Center);
        content.append(&picture);
        let countdown = gtk::Label::builder()
            .css_classes(["dim-label", "numeric"])
            .halign(gtk::Align::Center)
            .build();
        let left = Rc::new(Cell::new(300u32));
        let format_left = |secs: u32| {
            if secs == 0 {
                tr("Link expired")
            } else {
                tr!("Expires in {}", format!("{}:{:02}", secs / 60, secs % 60))
            }
        };
        countdown.set_label(&format_left(left.get()));
        content.append(&countdown);
        let dialog = Dialog::new(Some(""), Some(""));
        dialog.set_heading_translated("Open on a phone");
        dialog.set_body_translated(
            "Point your phone's camera at this. Your files open in its browser, read straight from your storage. It \
             works for five minutes, or until you close this.",
        );
        show_only(&dialog, &content);
        dialog.add_response("copy", "");
        dialog.set_response_translated("copy", "Copy Link");
        dialog.add_response("close", "");
        dialog.set_response_translated("close", "Done");
        dialog.set_response_appearance("close", Appearance::Suggested);
        dialog.set_close_response("close");
        {
            let (left, countdown) = (left.clone(), countdown.downgrade());
            dialog.bind(move |_| {
                if let Some(label) = countdown.upgrade() {
                    label.set_label(&format_left(left.get()));
                }
            });
        }
        {
            let (weak_dialog, weak_pic, weak_label, left) = (
                dialog.downgrade(),
                picture.downgrade(),
                countdown.downgrade(),
                left.clone(),
            );
            glib::timeout_add_seconds_local(1, move || {
                let (Some(dialog), Some(label)) = (weak_dialog.upgrade(), weak_label.upgrade()) else {
                    return glib::ControlFlow::Break;
                };
                let next = left.get().saturating_sub(1);
                left.set(next);
                label.set_label(&format_left(next));
                if next == 0 {
                    if let Some(pic) = weak_pic.upgrade() {
                        pic.set_opacity(0.25);
                    }
                    dialog.set_response_enabled("copy", false);
                    return glib::ControlFlow::Break;
                }
                glib::ControlFlow::Continue
            });
        }
        let ui3 = ui2.clone();
        dialog.connect_response(move |_, id| {
            if id == "copy" {
                // it stays good for its five minutes, to be pasted elsewhere
                ui3.window.clipboard().set_text(&link);
                ui3.toast(&tr("Link copied: it works for five minutes"));
            } else {
                // Done, or the dialog put away: the link closes with it, as it said
                cli_then(&["omacloud", "web", "link", "--close"], Vec::new(), |_| {});
            }
        });
        dialog.present(&ui2.window);
    });
}

/// A flat icon button that opens `path` in the default file manager.
fn open_folder_button(ui: &Rc<Ui>, path: &str, name: &str) -> gtk::Button {
    let b = gtk::Button::builder()
        .icon_name(name::FOLDER_OPEN)
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    let tip = tr!("Open {}", name);
    b.set_tooltip_text(Some(&tip));
    b.update_property(&[gtk::accessible::Property::Label(&tip)]);
    let (ui, path) = (ui.clone(), path.to_string());
    b.connect_clicked(move |_| {
        let ui = ui.clone();
        run_then(&["xdg-open", &path], move |r| {
            if let Err(e) = r {
                ui.toast(&e.shown());
            }
        });
    });
    b
}

/// Inserts `before` directly ahead of `anchor` inside its parent box (keeping switches aligned).
fn insert_before_suffix(before: &impl IsA<gtk::Widget>, anchor: &impl IsA<gtk::Widget>) {
    if let Some(parent) = anchor.parent() {
        before.insert_before(&parent, Some(anchor));
    }
}

/// Target argument for `omacloud choose`: pass the full path whenever the directory
/// exists on disk (or is already tracked in the account) so home folders named after
/// settings keywords (`settings`, `apps`, `agents`, `shell`, `theme`, `chromium`, `wifi`)
/// never collide with settings groups; fall back to bare `name` only for uncreated usual folders.
fn choose_folder_target(name: &str, path: &str, in_account: bool) -> String {
    if !path.is_empty() && (in_account || std::path::Path::new(path).is_dir()) {
        path.to_string()
    } else {
        name.to_string()
    }
}

/// The `gtk::Revealer` inside an `omui::ExpanderRow`, used to defer `du` probes until expanded.
fn expander_revealer(expander: &ExpanderRow) -> Option<gtk::Revealer> {
    expander
        .widget
        .first_child()
        .and_then(|content| content.last_child())
        .and_downcast::<gtk::Revealer>()
}

/// The folders every Omarchy computer has, in their usual order. They are
/// the folders' names in home, so they are shown as they are.
const OMARCHY_FOLDERS: [&str; 6] = ["Desktop", "Documents", "Pictures", "Music", "Videos", "Downloads"];

/// What syncs on this computer, each with a switch, as iCloud lists what it
/// keeps in step: every folder, Omarchy's usual ones first and a person's
/// own after, all alike; and Omarchy settings.
fn what_syncs(ui: &Rc<Ui>, s: &Value, again: bool) -> Vec<Group> {
    let folders = &s["folders"];
    let held = array(&folders["held"]);
    let held_top: HashSet<String> = held
        .iter()
        .map(|h| text(&h["name"]))
        .filter(|n| !n.contains('/'))
        .collect();
    let mut rows: Vec<(String, String, &'static str, u64)> = Vec::new();
    for f in array(&folders["synced"]) {
        let name = text(&f["name"]);
        if !held_top.contains(&name) {
            rows.push((name, text(&f["path"]), "synced", f["peers"].as_u64().unwrap_or(0)));
        }
    }
    for f in array(&folders["skipped"]) {
        let name = text(&f["name"]);
        if !held_top.contains(&name) {
            rows.push((name, text(&f["path"]), "skipped", 0));
        }
    }
    for f in array(&folders["others"]) {
        let name = text(&f["name"]);
        if !held_top.contains(&name) {
            rows.push((name, text(&f["path"]), "off", 0));
        }
    }
    let order = |n: &str| OMARCHY_FOLDERS.iter().position(|u| *u == n);
    // the usual ones first, in their order, then a person's own by name
    rows.sort_by(|a, b| {
        let (oa, ob) = (order(&a.0), order(&b.0));
        oa.is_none()
            .cmp(&ob.is_none())
            .then_with(|| oa.cmp(&ob))
            .then_with(|| a.0.cmp(&b.0))
    });
    let folder_row = |(name, path, state, peers): (String, String, &'static str, u64)| {
        let (r, switch) = omui::switch_row(&name, "", state == "synced");
        if state == "synced" || std::path::Path::new(&path).is_dir() {
            let open = open_folder_button(ui, &path, &name);
            insert_before_suffix(&open, &switch);
        }
        let resetting = Rc::new(Cell::new(false));
        let in_account = state != "off";
        let (ui2, name2, path2, resetting2) = (ui.clone(), name.clone(), path.clone(), resetting.clone());
        switch.connect_state_set(move |sw, want| {
            if resetting2.get() {
                return glib::Propagation::Stop;
            }
            let name = name2.clone();
            let target = choose_folder_target(&name, &path2, in_account);
            if want {
                ui2.act(&["omacloud", "choose", "--", &target, "sync"], &tr("Syncing"));
            } else {
                let ui3 = ui2.clone();
                let (sw_weak, resetting3) = (sw.downgrade(), resetting2.clone());
                let dialog = Dialog::new(Some(""), Some(""));
                {
                    let name = name.clone();
                    dialog.bind(move |dialog| dialog.set_heading(&tr!("Stop syncing {} here?", name)));
                }
                dialog
                    .set_body_translated("Its files stay on this computer, and your other computers keep syncing it.");
                dialog.add_response("cancel", "");
                dialog.set_response_translated("cancel", "Cancel");
                dialog.add_response("remove", "");
                dialog.set_response_translated("remove", "Remove From Cloud…");
                dialog.add_response("skip", "");
                dialog.set_response_translated("skip", "Stop Syncing");
                dialog.set_response_appearance("skip", Appearance::Destructive);
                dialog.set_close_response("cancel");
                dialog.connect_response(move |_, id| {
                    if id == "skip" {
                        ui3.act(
                            &["omacloud", "choose", "--", &target, "off"],
                            &tr("Stopped syncing here"),
                        );
                    } else if id == "remove" {
                        if let Some(sw) = sw_weak.upgrade() {
                            resetting3.set(true);
                            sw.set_active(true);
                            resetting3.set(false);
                        }
                        let (ui4, n1, n2) = (ui3.clone(), name.clone(), name.clone());
                        ui3.confirm(
                            move || tr!("Remove {} from the cloud?", n1),
                            || {
                                tr(
                                    "No computer deletes its files. Every computer stops syncing it, and its earlier \
                                     versions expire within 30 days.",
                                )
                            },
                            &[("remove", || tr("Remove From Cloud"), Appearance::Destructive)],
                            move |_| {
                                ui4.act(
                                    &["omacloud", "choose", "--yes", "--", &n2, "remove"],
                                    &tr("Removed from cloud"),
                                );
                            },
                        );
                    } else if let Some(sw) = sw_weak.upgrade() {
                        // Snap just this switch back without rebuilding any page.
                        resetting3.set(true);
                        sw.set_active(true);
                        resetting3.set(false);
                    }
                });
                dialog.present(&ui2.window);
            }
            glib::Propagation::Stop
        });
        subtitle_with_size_and_peers(ui, &r, &path, peers, again);
        r
    };
    let folders_group = Group::new(&tr("Folders"), "");
    if matches!(s["repo"]["kind"].as_str(), Some("bucket" | "dropbox")) {
        folders_group.set_header_suffix(Some(phone_button(ui).upcast_ref()));
    } else if s["repo"]["kind"] == "gdrive" {
        let web_code = button(&tr("Web Code…"), Some("flat"));
        let ui2 = ui.clone();
        web_code.connect_clicked(move |_| show_web_code(&ui2));
        folders_group.set_header_suffix(Some(web_code.upcast_ref()));
    }
    for r in rows {
        folders_group.add(&folder_row(r).widget);
    }
    // every other folder of home, a switch each (defer `du` scans until expanded)
    let more = array(&folders["more"]);
    if !more.is_empty() {
        let x = ExpanderRow::new(&tr("Add a folder from your home"), "");
        let mut deferred_sizes: Vec<(Row, String)> = Vec::with_capacity(more.len());
        for f in more {
            let (name, path, ui2) = (text(&f["name"]), text(&f["path"]), ui.clone());
            let (name2, path2) = (name.clone(), path.clone());
            let r = switch_row(&name, false, move |_| {
                let target = choose_folder_target(&name2, &path2, false);
                ui2.act(&["omacloud", "choose", "--", &target, "sync"], &tr("Syncing"));
            });
            let cached_bytes = ui.sizes.borrow().get(&path).and_then(|(b, _)| *b);
            r.set_subtitle(&format_folder_subtitle(&path, cached_bytes, 0));
            x.add_row(&r.widget);
            deferred_sizes.push((r, path));
        }
        if let Some(revealer) = expander_revealer(&x) {
            let ui_weak = Rc::downgrade(ui);
            revealer.connect_reveal_child_notify(move |rev| {
                if rev.reveals_child()
                    && let Some(ui) = ui_weak.upgrade()
                {
                    for (r, path) in &deferred_sizes {
                        subtitle_with_size(&ui, r, path, false);
                    }
                }
            });
        } else {
            for (r, path) in &deferred_sizes {
                subtitle_with_size(ui, r, path, again);
            }
        }
        folders_group.add(&x.widget);
    }

    let mut groups = vec![folders_group];

    // folders kept in sync by another app (`.nosync`, such as iCloud for
    // Omarchy's Notes, Reminders and iCloud Drive): off by default, opt in here
    if !held.is_empty() {
        let other = Group::new(
            &tr("Other syncs"),
            &tr("Synced by another app, so off by default. Leave off on other computers that run that app."),
        );
        for h in held {
            let (name, path) = (text(&h["name"]), text(&h["path"]));
            let syncing = h["syncing"].as_bool().unwrap_or(false);
            let parent_synced = h["parent_synced"].as_bool().unwrap_or(true);
            if parent_synced {
                let (ui2, name2, path2) = (ui.clone(), name.clone(), path.clone());
                let (r, sw) = omui::switch_row(&name, "", syncing);
                if syncing || std::path::Path::new(&path).is_dir() {
                    let open = open_folder_button(ui, &path, &name);
                    insert_before_suffix(&open, &sw);
                }
                sw.connect_state_set(move |_, want| {
                    let word = if want { "sync" } else { "off" };
                    let toast = if want {
                        tr("Syncing")
                    } else {
                        tr("Stopped syncing here")
                    };
                    let target = choose_folder_target(&name2, &path2, false);
                    ui2.act(&["omacloud", "choose", "--", &target, word], &toast);
                    glib::Propagation::Stop
                });
                subtitle_with_size(ui, &r, &path, again);
                other.add(&r.widget);
            } else {
                let parent = name.split('/').next().unwrap_or("").to_string();
                let parent_path = std::path::Path::new(&path)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let r = row(&name, &tr!("~/{} isn't synced here", parent));
                let b = button(&tr!("Sync ~/{}", parent), Some("flat"));
                let (ui2, parent2, parent_path2) = (ui.clone(), parent, parent_path);
                b.connect_clicked(move |_| {
                    let target = choose_folder_target(&parent2, &parent_path2, false);
                    ui2.act(&["omacloud", "choose", "--", &target, "sync"], &tr("Syncing"));
                });
                r.add_suffix(&b);
                other.add(&r.widget);
            }
        }
        groups.push(other);
    }

    // Omarchy settings, beside the folders, as iCloud lists more than files
    let settings_group = Group::new(&tr("Settings"), "");
    let settings_on = s["settings"]["on"].as_bool().unwrap_or(false);
    let ui2 = ui.clone();
    let settings = switch_row(&tr("Omarchy settings"), settings_on, move |want| {
        let choice = if want { "sync" } else { "off" };
        ui2.act(
            &["omacloud", "choose", "settings", choice],
            &if want {
                tr("Omarchy settings sync")
            } else {
                tr("Omarchy settings stay here")
            },
        );
    });
    settings.set_subtitle(&settings_synced());
    settings_group.add(&settings.widget);

    groups.push(settings_group);
    groups
}

/// The setup page's choice of what syncs, as iCloud asks on a new Mac:
/// switches for the usual folders and Omarchy settings, with their sizes.
/// With `folders_on` false (the free 1 GB hosted tier), folders start off so
/// large home directories never stall day-1 sync while Omarchy settings sync immediately.
/// Returns the group and what to add to `omacloud init`.
type FolderMode = Rc<dyn Fn(bool)>;

fn choose_what_syncs(ui: &Rc<Ui>, owner: &gtk::Box, folders_on: bool) -> (gtk::Box, impl Fn() -> Vec<String> + use<>) {
    let (g, _, args) = choose_what_syncs_inner(ui, owner, folders_on);
    (g, args)
}

fn choose_what_syncs_inner(
    ui: &Rc<Ui>,
    owner: &gtk::Box,
    folders_on: bool,
) -> (gtk::Box, FolderMode, impl Fn() -> Vec<String> + use<>) {
    let g = Rc::new(Group::new(&tr("What to sync"), ""));
    let widget = g.widget.clone();
    let home = std::env::var("HOME").unwrap_or_default();
    let config_home = std::env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| format!("{home}/.config"));
    let dirs = std::fs::read_to_string(format!("{config_home}/user-dirs.dirs")).unwrap_or_default();
    // where this computer keeps each (a German one's Documents is Dokumente)
    // None when this computer points the folder at home itself, as Omarchy
    // does with Desktop: there's nothing to sync
    let local = |name: &str| -> Option<String> {
        let key = match name {
            "Downloads" => "DOWNLOAD".to_string(),
            other => other.to_uppercase(),
        };
        let set = dirs
            .lines()
            .find_map(|l| l.trim().strip_prefix(&format!("XDG_{key}_DIR=")).map(str::to_string))
            .map(|v| v.trim_matches('"').replace("$HOME", &home));
        match set {
            Some(v) if v.trim_end_matches('/') == home => None,
            Some(v) if !v.is_empty() => Some(v),
            _ => Some(format!("{home}/{name}")),
        }
    };
    type FolderSwitch = (&'static str, String, glib::WeakRef<gtk::Switch>);
    let entries: Rc<RefCell<Vec<FolderSwitch>>> = Rc::new(RefCell::new(Vec::new()));
    let free_limit: Rc<Cell<Option<u64>>> = Rc::new(Cell::new((!folders_on).then_some(1_000_000_000u64)));
    let g_weak = own_with(owner, g.clone());
    let update_total: Rc<dyn Fn()> = {
        let g_weak = g_weak.clone();
        let ui_weak = Rc::downgrade(ui);
        let entries = entries.clone();
        let free_limit = free_limit.clone();
        Rc::new(move || {
            let (Some(g), Some(ui)) = (g_weak.upgrade(), ui_weak.upgrade()) else {
                return;
            };
            let sizes = ui.sizes.borrow();
            let total: u64 = entries
                .borrow()
                .iter()
                .filter(|(_, _, sw)| sw.upgrade().is_some_and(|s| s.is_active()))
                .filter_map(|(_, path, _)| sizes.get(path).and_then(|(b, _)| *b))
                .sum();
            let desc = match (free_limit.get(), total) {
                (Some(limit), t) if t > limit => tr!(
                    "{} selected — over the free 1 GB tier. Start a 14-day free trial (100 GB) from Overview after setup, or uncheck large folders.",
                    human(t)
                ),
                (Some(_), t) if t > 0 => tr!("{} selected (fits in the free 1 GB tier)", human(t)),
                (None, t) if t > 0 => tr!("{} selected", human(t)),
                _ => String::new(),
            };
            g.set_description(&desc);
        })
    };
    for (name, on) in [
        ("Desktop", folders_on),
        ("Documents", folders_on),
        ("Pictures", folders_on),
        ("Music", false),
        ("Videos", false),
        ("Downloads", false),
    ] {
        let Some(path) = local(name) else {
            continue;
        };
        let (row, switch) = omui::switch_row(name, "", on);
        entries.borrow_mut().push((name, path.clone(), switch.downgrade()));
        let cb = update_total.clone();
        switch.connect_active_notify(move |_| cb());
        subtitle_with_size_inner(ui, &row, &path, 0, false, Some(update_total.clone()));
        g.add(&row.widget);
    }
    let (settings_row, settings) = omui::switch_row(&tr("Omarchy settings"), &settings_synced(), true);
    g.add(&settings_row.widget);
    update_total();
    let set_folders_on: Rc<dyn Fn(bool)> = {
        let entries = entries.clone();
        let free_limit = free_limit.clone();
        let update_total = update_total.clone();
        Rc::new(move |paid: bool| {
            free_limit.set((!paid).then_some(1_000_000_000u64));
            for (name, _, sw) in entries.borrow().iter() {
                if let Some(sw) = sw.upgrade() {
                    let default_on = paid && matches!(*name, "Desktop" | "Documents" | "Pictures");
                    sw.set_active(default_on);
                }
            }
            update_total();
        })
    };
    let settings_weak = settings.downgrade();
    let args = move || {
        let chosen: Vec<&str> = entries
            .borrow()
            .iter()
            .filter(|(_, _, r)| r.upgrade().is_some_and(|s| s.is_active()))
            .map(|(n, _, _)| *n)
            .collect();
        let mut args = vec!["--folders".to_string(), chosen.join(",")];
        if settings_weak.upgrade().is_some_and(|s| !s.is_active()) {
            args.push("--no-settings".into());
        }
        args
    };
    (widget, set_folders_on, args)
}

fn devices(ui: &Rc<Ui>, s: &Value) -> gtk::ScrolledWindow {
    let (page, column) = page();
    let me = &s["this_device"];
    let is_member = me["role"] == "member";
    let is_waiting = me["role"] == "waiting";

    if is_waiting {
        let fp = text(&me["fingerprint"]);
        let g = Group::new(
            &tr("Waiting for approval"),
            &tr("On a computer that already syncs, open Devices and approve the request matching this fingerprint."),
        );
        let rw = row(&tr("This device's fingerprint"), &fp);
        if !fp.is_empty() {
            let copy = button(&tr("Copy"), Some("flat"));
            let ui2 = ui.clone();
            copy.connect_clicked(move |_| {
                ui2.window.clipboard().set_text(&fp);
                ui2.toast(&tr("Copied"));
            });
            rw.add_suffix(&copy);
        }
        g.add(&rw.widget);
        column.append(&g.widget);
    }

    let requests = array(&s["requests"]);
    if is_member && !requests.is_empty() {
        let g = Group::new(
            &tr("Asking to join"),
            &tr("Approve a device only if it shows the same fingerprint."),
        );
        for r in requests {
            let (name, fp) = (text(&r["name"]), text(&r["fingerprint"]));
            let rw = row(&name, &fp);
            let approve = button(&tr("Approve…"), Some("suggested-action"));
            let ui2 = ui.clone();
            approve.connect_clicked(move |_| {
                let ui3 = ui2.clone();
                let fp2 = fp.clone();
                let (name, name2, fp) = (name.clone(), name.clone(), fp.clone());
                ui2.confirm(
                    move || tr!("Approve {}?", name),
                    move || {
                        tr!(
                            "Only if {0} shows this fingerprint:\n\n{1}\n\nIt will get the key to everything in this \
                             account.",
                            name2,
                            fp
                        )
                    },
                    &[("approve", || tr("Approve"), Appearance::Suggested)],
                    move |_| ui3.act(&["omacloud", "devices", "approve", &fp2], &tr("Approved")),
                );
            });
            rw.add_suffix(&approve);
            g.add(&rw.widget);
        }
        column.append(&g.widget);
    }

    let is_path = s["repo"]["kind"] == "path";
    let g = Group::new(
        &tr("Devices"),
        &if is_member && is_path {
            tr("To add another computer, choose Use My Own Storage → A Drive or NAS with the same folder.")
        } else {
            String::new()
        },
    );
    if is_member && !is_path {
        let add = button(&tr("Show Join Code"), Some("flat"));
        let ui2 = ui.clone();
        add.connect_clicked(move |_| show_join_code(&ui2));
        g.set_header_suffix(Some(add.upcast_ref()));
    }
    let storage_kind = if s["storage"].is_object() {
        StorageKind::Hosted
    } else {
        match s["repo"]["kind"].as_str() {
            Some("dropbox") => StorageKind::Dropbox,
            Some("gdrive") => StorageKind::Gdrive,
            Some("path") => StorageKind::Folder,
            _ => StorageKind::Bucket,
        }
    };
    for d in array(&s["devices"]) {
        let (name, fp) = (text(&d["name"]), text(&d["fingerprint"]));
        let rw = row(&name, &fp);
        if d["this"].as_bool() == Some(true) {
            let tag = gtk::Label::new(Some(&tr("This device")));
            tag.add_css_class("dim-label");
            rw.add_suffix(&tag);
        } else if is_member {
            let remove = button(&tr("Remove…"), Some("flat"));
            let ui2 = ui.clone();
            remove.connect_clicked(move |_| {
                let ui3 = ui2.clone();
                let fp2 = fp.clone();
                let name = name.clone();
                ui2.confirm(
                    move || tr!("Remove {}?", name),
                    || {
                        tr(
                            "It stops syncing, and its files stay on it. If it's lost or stolen, or someone else has \
                             it, Omacloud also changes your keys so it can't reach anything new. That uploads \
                             everything again, so it can take a while.",
                        )
                    },
                    &[
                        ("remove", || tr("Remove"), Appearance::Default),
                        ("lost", || tr("It's Lost or Stolen"), Appearance::Destructive),
                    ],
                    move |id| {
                        if id == "lost" {
                            cut_off(
                                &ui3,
                                &["omacloud", "devices", "revoke", fp2.as_str(), "--yes", "--lost"],
                                storage_kind,
                            );
                        } else {
                            ui3.act(
                                &["omacloud", "devices", "revoke", fp2.as_str(), "--yes"],
                                &tr("Removed"),
                            );
                        }
                    },
                );
            });
            rw.add_suffix(&remove);
        }
        g.add(&rw.widget);
    }
    column.append(&g.widget);

    let removed = array(&s["removed"]);
    if !removed.is_empty() {
        let g = Group::new(&tr("Removed"), "");
        for d in removed {
            g.add(&row(&text(&d["name"]), &text(&d["fingerprint"])).widget);
        }
        column.append(&g.widget);
    }
    page
}

#[derive(Clone, Copy)]
enum StorageKind {
    Hosted,
    Folder,
    Bucket,
    Dropbox,
    Gdrive,
}

/// A computer lost or stolen: removed by `argv`, and cut off as far as the
/// storage allows.
fn cut_off(ui: &Rc<Ui>, argv: &[&str], storage: StorageKind) {
    let wait = move || match storage {
        StorageKind::Dropbox => tr(
            "Changing your keys, which uploads everything again. Dropbox then asks you in your browser to allow \
             Omacloud once more.",
        ),
        StorageKind::Gdrive => tr(
            "Changing your keys, which uploads everything again. Google Drive then asks you in your browser to allow \
             Omacloud once more.",
        ),
        StorageKind::Hosted | StorageKind::Folder | StorageKind::Bucket => {
            tr("Changing your keys, which uploads everything again.")
        }
    };
    let done = match storage {
        StorageKind::Hosted => tr("Removed. Your keys were rotated and your other computers switch automatically."),
        StorageKind::Folder => tr("Removed. Your keys were rotated so it can't read anything new."),
        StorageKind::Dropbox => tr("Removed. It's cut off once your other computers have switched"),
        StorageKind::Gdrive => tr("Removed. Google Drive cut it off; allow Omacloud again on your other computers"),
        StorageKind::Bucket => tr("Removed. Now make a new key at your provider, and run omacloud bucket set-key"),
    };
    let ui2 = ui.clone();
    run_stoppable_waiting(ui, argv, Vec::new(), wait, move |removed| {
        ui2.toast(&removed.map_or_else(|e| e.shown(), |_| done));
        ui2.refresh();
    });
}

/// A join code for adding another computer to this account.
fn show_join_code(ui: &Rc<Ui>) {
    if ui.busy.join_code.replace(true) {
        return;
    }
    let ui2 = ui.clone();
    // it lets a computer into the account: printed only to a terminal
    tty_then(&["omacloud", "devices", "join-code"], Vec::new(), move |r| {
        ui2.busy.join_code.set(false);
        if !ui2.is_open() {
            return;
        }
        match r {
            Err(e) => ui2.toast(&e.shown()),
            Ok(out) => {
                let code = out
                    .lines()
                    .find(|l| l.starts_with("omacloud-join-"))
                    .unwrap_or_default()
                    .trim();
                if code.is_empty() {
                    ui2.toast(&Failure::local("app-silent", "omacloud").shown());
                    return;
                }
                show_text(
                    &ui2,
                    || tr("Join code"),
                    || {
                        tr(
                            "On the new computer, install Omacloud, open it, and paste this under I Already Use \
                             Omacloud. Then approve it here. Pass the code only to your own computers, and not \
                             through chat or email.",
                        )
                    },
                    code,
                );
            }
        }
    });
}

/// What the settings switch sends: passwords and keys are named, so nobody
/// turns it on thinking it's only themes.
fn settings_synced() -> String {
    tr("Shell, desktop and apps, Chromium, AI agents with any API keys in their settings, and Wi-Fi passwords")
}

fn settings(ui: &Rc<Ui>, s: &Value) -> gtk::ScrolledWindow {
    let (page, column) = page();
    let st = &s["settings"];
    let on = st["on"].as_bool().unwrap_or(false);
    let g = Group::new(
        &tr("Omarchy settings"),
        &tr(
            "Shared Omarchy config (bindings, look and feel, terminals, shell), AI agents' settings and skills, \
             Chromium's bookmarks and settings, and saved Wi-Fi networks. Machine-specific files like monitors are \
             backed up only; sign-in tokens stay on this computer. API keys inside settings files sync encrypted.",
        ),
    );
    let ui2 = ui.clone();
    let sw = switch_row(&tr("Sync settings on this device"), on, move |want| {
        if want {
            ui2.act(&["omacloud", "choose", "settings", "sync"], &tr("Settings sync is on"));
        } else {
            ui2.act(&["omacloud", "choose", "settings", "off"], &tr("Settings sync is off"));
        }
    });
    g.add(&sw.widget);
    // why it is paused is the CLI's, in its English
    if let Some(why) = st["dormant"].as_str().filter(|_| on) {
        g.add(&row(&tr("Paused"), why).widget);
    }
    column.append(&g.widget);

    let groups = array(&st["groups"]);
    let skipped_groups: HashSet<String> = array(&st["skipped"]).iter().map(text).collect();
    if on && (!groups.is_empty() || !skipped_groups.is_empty()) {
        let g = Group::new(
            &tr("What syncs"),
            &tr(
                "Edits on two computers merge. Chromium's are written in while it's closed; history, passwords, \
                 cookies and open tabs stay on each computer.",
            ),
        );
        let mut shown_groups = HashSet::new();
        for item in groups {
            let gid = text(&item["group"]);
            let is_on = !skipped_groups.contains(&gid);
            shown_groups.insert(gid);
            g.add(&setting_group(ui, item, is_on));
        }
        for (gid, title) in [
            ("shell", "Shell"),
            ("apps", "Apps"),
            ("agents", "AI Agents"),
            ("theme", "Theme"),
            ("chromium", "Chromium"),
            ("wifi", "Wi-Fi"),
        ] {
            if skipped_groups.contains(gid) && !shown_groups.contains(gid) {
                let ui2 = ui.clone();
                let gid_s = gid.to_string();
                let r = switch_row(title, false, move |want| {
                    let word = if want { "sync" } else { "off" };
                    let toast = if want {
                        tr("Syncing")
                    } else {
                        tr("Stopped syncing here")
                    };
                    ui2.act(&["omacloud", "choose", "--", &gid_s, word], &toast);
                });
                r.set_subtitle(&tr("Off on this device"));
                g.add(&r.widget);
            }
        }
        column.append(&g.widget);
    }

    let held = array(&st["held"]);
    if !held.is_empty() {
        let home = std::env::var("HOME").unwrap_or_default();
        let g = Group::new(
            &tr("Changed on two computers"),
            &tr(
                "These changed here and on another computer in ways that don't merge. This computer keeps its \
                 version until you choose. Keep Each backs up this computer's version only, and the others' stays \
                 synced.",
            ),
        );
        for p in held {
            let rel = text(p);
            let rw = row(&format!("~/{rel}"), "");
            if let Some(diff) = st["held_diffs"][&rel].as_str().filter(|d| !d.is_empty()) {
                let b = button(&tr("Diff…"), Some("flat"));
                let (ui2, rel2, diff2) = (ui.clone(), rel.clone(), diff.to_string());
                b.connect_clicked(move |_| show_diff_dialog(&ui2, &rel2, &diff2));
                rw.add_suffix(&b);
            }
            let path = format!("{home}/{rel}");
            for (label, keep) in [
                (tr("Keep Mine"), "local"),
                (tr("Keep Theirs"), "remote"),
                (tr("Keep Each"), "each"),
            ] {
                let b = button(&label, Some("flat"));
                let (ui, path) = (ui.clone(), path.clone());
                b.connect_clicked(move |_| {
                    ui.act(
                        &["omacloud", "conflicts", "resolve", "--keep", keep, "--yes", "--", &path],
                        &tr("Resolved"),
                    );
                });
                rw.add_suffix(&b);
            }
            g.add(&rw.widget);
        }
        column.append(&g.widget);
    }
    page
}

/// What a settings group's state reads as; the same as `omacloud status --scope settings`
/// says. Only Chromium waits for an app to close. A state this doesn't know
/// is shown as the CLI says it.
fn state_label(group: &str, state: &str) -> String {
    match (group, state) {
        (_, "synced") => tr("In sync"),
        (_, "new") => tr("Not synced yet"),
        ("chromium", "waiting") => tr("Waiting for Chromium to close"),
        (_, "waiting") => tr("Waiting to apply"),
        (_, "install") => tr("Extensions to install"),
        (_, "settled") => tr("Merged"),
        (_, "refused") => tr("Not applied"),
        (_, "failed") => tr("Can't write"),
        (_, "conflict") => tr("Choose below"),
        (_, "unavailable") => tr("Not available"),
        (_, other) => other.to_string(),
    }
}

/// One settings group: its toggle, state, extensions to install, and what stays
/// on this computer.
fn setting_group(ui: &Rc<Ui>, item: &Value, is_on: bool) -> gtk::ListBoxRow {
    let group_id = text(&item["group"]);
    let state = state_label(&group_id, item["state"].as_str().unwrap_or_default());
    let install = array(&item["install"]);
    let not_synced = array(&item["not_synced"]);
    let tag = gtk::Label::new(Some(&state));
    tag.add_css_class("dim-label");
    let make_switch = || {
        let sw = gtk::Switch::builder().active(is_on).valign(gtk::Align::Center).build();
        let (ui2, gid) = (ui.clone(), group_id.clone());
        sw.connect_state_set(move |_, want| {
            let word = if want { "sync" } else { "off" };
            let toast = if want {
                tr("Syncing")
            } else {
                tr("Stopped syncing here")
            };
            ui2.act(&["omacloud", "choose", "--", &gid, word], &toast);
            glib::Propagation::Stop
        });
        sw
    };
    if install.is_empty() && not_synced.is_empty() {
        let r = row(&text(&item["title"]), &text(&item["detail"]));
        r.add_suffix(&tag);
        if !group_id.is_empty() {
            r.add_suffix(&make_switch());
        }
        return r.widget;
    }
    let x = ExpanderRow::new(&text(&item["title"]), &text(&item["detail"]));
    x.add_suffix(&tag);
    if !group_id.is_empty() {
        x.add_suffix(&make_switch());
    }
    for i in install {
        let r = row(&text(&i["name"]), &text(&i["url"]));
        let b = button(&tr("Install"), Some("flat"));
        let argv: Vec<String> = array(&i["command"]).iter().map(text).collect();
        let ui = ui.clone();
        b.connect_clicked(move |_| {
            // Chromium opens the extension's page in that profile, where
            // Add to Chromium installs it; the browser stays open after
            let Some((program, args)) = argv.split_first() else {
                return;
            };
            let started = Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            match started {
                // reaped when it exits, however long the browser stays open
                Ok(mut child) => _ = std::thread::spawn(move || child.wait()),
                Err(e) => ui.toast(&Failure::local("app-run", format!("{program}: {e}")).shown()),
            }
        });
        r.add_suffix(&b);
        x.add_row(&r.widget);
    }
    for n in not_synced {
        x.add_row(&row(&tr("Not synced"), &text(n)).widget);
    }
    x.widget
}

fn secrets(ui: &Rc<Ui>, s: &Value) -> gtk::ScrolledWindow {
    let (page, column) = page();
    if s["settings"]["on"].as_bool() != Some(true) {
        let g = Group::new(
            &tr("Secrets"),
            &tr("SSH and GPG keys and tokens travel with settings sync. Turn it on under Omarchy."),
        );
        column.append(&g.widget);
        column.append(&if_you_lose_everything().widget);
        return page;
    }
    let g = Group::new(
        &tr("This device"),
        &tr(
            "Seal ~/.ssh, ~/.gnupg and token files (or what ~/.config/omacloud/secrets lists) so they travel with \
             your files. No device can open them: only your recovery code.",
        ),
    );
    let preview: Vec<String> = array(&s["secrets_preview"]).iter().map(text).collect();
    let rw = row(&tr("Save this device's secrets"), &tr("Replaces what was saved before"));
    let save = button(&tr("Save…"), Some("suggested-action"));
    {
        let ui = ui.clone();
        save.connect_clicked(move |_| {
            let ui2 = ui.clone();
            let preview = preview.clone();
            ui.confirm(
                || tr("Save secrets?"),
                move || {
                    if preview.is_empty() {
                        tr("They are sealed so that only your recovery code opens them.")
                    } else {
                        let shown: Vec<&str> = preview.iter().take(12).map(String::as_str).collect();
                        let extra = preview.len().saturating_sub(shown.len());
                        let mut body = shown.join("\n");
                        if extra > 0 {
                            body.push('\n');
                            body.push_str(&trn!("…and {n} more", extra as u64));
                        }
                        tr!(
                            "They are sealed so that only your recovery code opens them.\n\n{}",
                            body
                        )
                    }
                },
                &[("save", || tr("Save"), Appearance::Suggested)],
                move |_| ui2.act(&["omacloud", "secrets", "save"], &tr("Secrets saved")),
            );
        });
    }
    rw.add_suffix(&save);
    g.add(&rw.widget);
    column.append(&g.widget);

    let saved = array(&s["secrets"]);
    let g = Group::new(
        &tr("Saved"),
        &if saved.is_empty() {
            tr("No device has saved its secrets yet.")
        } else {
            String::new()
        },
    );
    for d in saved {
        let device = text(d);
        let rw = row(&device, "");
        let restore = button(&tr("Restore…"), Some("flat"));
        let ui = ui.clone();
        restore.connect_clicked(move |_| restore_secrets(&ui, &device));
        rw.add_suffix(&restore);
        g.add(&rw.widget);
    }
    column.append(&g.widget);
    column.append(&if_you_lose_everything().widget);
    page
}

/// A recovery code entry in a boxed list, for a dialog's extra child: its
/// title follows a switch of language while the dialog is open.
fn code_entry() -> (Group, gtk::PasswordEntry) {
    let (row, entry) = omui::password_row("");
    row.set_title_translated("Recovery code");
    let list = Group::new("", "");
    list.add(&row.widget);
    (list, entry)
}

/// What `secrets restore` would do to a file, as a word.
fn change_word(action: &str) -> String {
    match action {
        "replace" => tr("Replace"),
        "new" | "write" => tr("Write"),
        other => other.to_string(),
    }
}

fn restore_secrets(ui: &Rc<Ui>, device: &str) {
    if ui.busy.restore.get() {
        return;
    }
    let (list, entry) = code_entry();
    let dialog = Dialog::new(Some(""), Some(""));
    {
        let device = device.to_string();
        dialog.bind(move |dialog| dialog.set_heading(&tr!("Restore {}'s secrets?", device)));
    }
    dialog.set_body_translated("Enter your recovery code.");
    dialog.set_extra_child(Some(list.widget.upcast_ref()));
    dialog.add_response("cancel", "");
    dialog.set_response_translated("cancel", "Cancel");
    dialog.add_response("next", "");
    dialog.set_response_translated("next", "Continue");
    dialog.set_response_appearance("next", Appearance::Suggested);
    dialog.set_close_response("cancel");
    // Enter after the code goes on, as Continue does
    dialog.set_default_response("next");
    entry.set_activates_default(true);
    let (ui2, device) = (ui.clone(), device.to_string());
    dialog.connect_response(move |_, id| {
        if id != "next" || ui2.busy.restore.replace(true) {
            return;
        }
        let code = entry.text().to_string();
        let env = vec![("OMACLOUD_RECOVERY_CODE".to_string(), code.clone())];
        let (ui3, device2) = (ui2.clone(), device.clone());
        cli_then(&["omacloud", "secrets", "restore", "--from", &device], env, move |r| {
            ui3.busy.restore.set(false);
            if !ui3.is_open() {
                return;
            }
            match r {
                Err(e) => ui3.toast(&e.shown()),
                Ok(data) => {
                    let changes: Vec<(String, String)> = array(&data["changes"])
                        .iter()
                        .map(|c| (text(&c["action"]), text(&c["path"])))
                        .collect();
                    if changes.is_empty() {
                        ui3.toast(&tr("This computer already has those keys"));
                        return;
                    }
                    let ui4 = ui3.clone();
                    ui3.confirm(
                        || tr("Write these files?"),
                        // each change's word too is in the language of the moment
                        move || {
                            let lines: Vec<String> = changes
                                .iter()
                                .map(|(action, path)| format!("{:<8} {}", change_word(action), path))
                                .collect();
                            tr!("{}\n\nFiles this replaces are backed up first.", lines.join("\n"))
                        },
                        &[("write", || tr("Write"), Appearance::Destructive)],
                        move |_| {
                            let env = vec![("OMACLOUD_RECOVERY_CODE".to_string(), code.clone())];
                            let ui5 = ui4.clone();
                            cli_then(
                                &["omacloud", "secrets", "restore", "--from", &device2, "--yes"],
                                env,
                                move |r| {
                                    ui5.toast(&r.map_or_else(
                                        |e| e.shown(),
                                        |data| trn!("Wrote {n} files", data["written"].as_u64().unwrap_or(0)),
                                    ));
                                },
                            );
                        },
                    );
                }
            }
        });
    });
    dialog.present(&ui.window);
}

/// What's lost with the recovery code and every computer: said at the end of Keys.
fn if_you_lose_everything() -> Group {
    Group::new(
        &tr("If you lose everything"),
        &tr(
            "If you lose your recovery code and every computer, your files can't be recovered. Keep a copy of \
             the recovery code with someone you trust.",
        ),
    )
}

/// Whether `bin` is a program in one of `path`'s directories.
fn on_path(bin: &str, path: Option<&std::ffi::OsStr>) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.is_some_and(|path| {
        std::env::split_paths(path)
            .any(|d| std::fs::metadata(d.join(bin)).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
    })
}

/// Move from iCloud: iCloud for Omarchy's Notes, Reminders and iCloud Drive
/// handed to Omacloud (`icloud leave`). Optional and for good, so nothing is
/// chosen at the start, and leaving waits for the word `leave`.
fn move_from_icloud(ui: &Rc<Ui>) {
    if ui.busy.icloud.replace(true) {
        return;
    }
    let ui = ui.clone();
    // gone since the window opened: running it says so
    cli_then(&["icloud", "leave", "--dry-run"], Vec::new(), move |r| {
        ui.busy.icloud.set(false);
        if !ui.is_open() {
            return;
        }
        match r {
            Ok(data) => leave_dialog(&ui, &data),
            Err(e) => ui.toast(&e.shown()),
        }
    });
}

fn leave_dialog(ui: &Rc<Ui>, data: &Value) {
    let home = std::env::var("HOME").unwrap_or_default();
    let (page, column) = page();
    // Everything it says follows a switch of language while it is open.
    let intro = Group::new("", "");
    intro.set_description_translated(
        "Optional. Each app you choose syncs with iCloud a last time; then Omacloud syncs its folder and the app \
         stops using iCloud on this computer, for good. iCloud keeps its copy as it is: nothing there is deleted. \
         Do this on each of your computers.",
    );
    column.append(&intro.widget);
    let apps = Group::new("", "");
    apps.set_title_translated("Apps");
    let dialog = Dialog::new(Some(""), None);
    dialog.set_heading_translated("Move from iCloud");
    dialog.set_extra_child(Some(page.upcast_ref()));
    // As tall as what it says, which is all known now; a lower window scrolls it.
    page.set_propagate_natural_height(true);
    dialog.set_content_size(520, -1);
    dialog.add_response("cancel", "");
    dialog.set_response_translated("cancel", "Cancel");
    dialog.add_response("leave", "");
    dialog.set_response_translated("leave", "Leave iCloud");
    dialog.set_response_appearance("leave", Appearance::Destructive);
    dialog.set_response_enabled("leave", false);
    dialog.set_close_response("cancel");
    let chosen: Rc<RefCell<Vec<String>>> = Rc::default();
    // the word typed is `leave` in every language, as the label says
    let (confirm_row, confirm) = omui::entry_row("", "");
    confirm_row.set_title_translated("Type leave to confirm");
    let update = {
        // weak: the dialog owns `confirm` and `confirm`'s signal handler owns `update`
        let (chosen, dialog, confirm) = (chosen.clone(), dialog.downgrade(), confirm.downgrade());
        Rc::new(move || {
            if let (Some(dialog), Some(confirm)) = (dialog.upgrade(), confirm.upgrade()) {
                dialog.set_response_enabled("leave", !chosen.borrow().is_empty() && confirm.text().trim() == "leave");
            }
        })
    };
    for app in array(&data["apps"]) {
        let (word, name, state) = (text(&app["app"]), text(&app["name"]), text(&app["state"]));
        let folder = text(&app["folder"]);
        let shown = short_path(&folder);
        let ready = state == "ready";
        if state == "not_installed" {
            continue;
        }
        let (message, word2) = (text(&app["message"]), word.clone());
        let subtitle = move || match state.as_str() {
            "ready" if word2 == "reminders" => tr!(
                "{} goes to Omacloud. Alerts, priorities, flags, list colours, repeats, sections and shared lists \
                 stay in iCloud only",
                shown
            ),
            "ready" if word2 == "photos" => tr!(
                "{} goes to Omacloud. Every original is downloaded, then uploaded to your storage; albums become \
                 lists. An iPhone keeps sending new photos to iCloud",
                shown
            ),
            "ready" => tr!("{} goes to Omacloud", shown),
            "left" => tr("Left iCloud: Omacloud syncs it"),
            "not_used" => tr("Not used on this computer"),
            // what iCloud for Omarchy says, in its English
            _ => message.clone(),
        };
        let r = row(&name, "");
        {
            let r = r.clone();
            dialog.bind(move |_| r.set_subtitle(&subtitle()));
        }
        if ready {
            let check = gtk::CheckButton::builder().valign(gtk::Align::Center).build();
            let (chosen, update) = (chosen.clone(), update.clone());
            check.connect_toggled(move |c| {
                let mut list = chosen.borrow_mut();
                list.retain(|w| w != &word);
                if c.is_active() {
                    list.push(word.clone());
                }
                drop(list);
                update();
            });
            r.add_prefix(&check);
            r.set_activatable_widget(&check);
        } else if text(&app["code"]) == "omacloud_folder_off" {
            // its folder of home isn't synced here: turning it on is
            // Omacloud's own choice, made here in so many words
            let top = folder
                .strip_prefix(&format!("{home}/"))
                .and_then(|rest| rest.split('/').next())
                .filter(|s| !s.is_empty())
                .unwrap_or_default()
                .to_string();
            if !top.is_empty() {
                let b = button("", Some("flat"));
                {
                    let top = top.clone();
                    i18n::bind(&b, move |b| b.set_label(&tr!("Sync ~/{}", top)));
                }
                let (ui2, dialog2) = (ui.clone(), dialog.downgrade());
                b.connect_clicked(move |_| {
                    let (ui3, dialog3) = (ui2.clone(), dialog2.clone());
                    let path = format!("{}/{top}", std::env::var("HOME").unwrap_or_default());
                    cli_then(
                        &["omacloud", "choose", "--", &path, "sync"],
                        Vec::new(),
                        move |r| match r {
                            Ok(_) => {
                                if let Some(dialog) = dialog3.upgrade() {
                                    dialog.force_close();
                                }
                                ui3.refresh();
                                move_from_icloud(&ui3);
                            }
                            Err(e) => ui3.toast(&e.shown()),
                        },
                    );
                });
                r.add_suffix(&b);
                r.widget.set_sensitive(true);
            } else {
                r.widget.set_sensitive(false);
            }
        } else {
            r.widget.set_sensitive(false);
        }
        apps.add(&r.widget);
    }
    column.append(&apps.widget);
    let last = Group::new("", "");
    {
        let update = update.clone();
        confirm.connect_changed(move |_| update());
    }
    last.add(&confirm_row.widget);
    column.append(&last.widget);

    {
        let ui = ui.clone();
        dialog.connect_response(move |_, id| {
            if id != "leave" {
                return;
            }
            let mut argv = vec!["icloud".to_string(), "leave".to_string()];
            argv.extend(chosen.borrow().iter().cloned());
            argv.push("--yes".to_string());
            let busy = waiting(&ui, || {
                tr("Syncing with iCloud a last time, then handing the folders to Omacloud.")
            });
            let ui = ui.clone();
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            cli_then(&argv, Vec::new(), move |r| {
                busy.force_close();
                ui.toast(&match r {
                    Ok(d) => leave_outcome(&d),
                    Err(e) => e.shown(),
                });
                ui.refresh();
            });
        });
    }
    dialog.present(&ui.window);
}

/// What `icloud leave` did, in a sentence. The apps are Apple's
/// names, as they are; why one didn't leave is iCloud for Omarchy's English.
fn leave_outcome(d: &Value) -> String {
    let names = |app: &str| {
        match app {
            "notes" => "Notes",
            "reminders" => "Reminders",
            "drive" => "iCloud Drive",
            "photos" => "Photos",
            other => other,
        }
        .to_string()
    };
    let left: Vec<String> = array(&d["left"]).iter().map(|l| names(&text(&l["app"]))).collect();
    let failed = d["failed"]
        .is_object()
        .then(|| (names(&text(&d["failed"]["app"])), text(&d["failed"]["message"])));
    let apps = left.join(", ");
    match (left.len(), failed) {
        (0, None) => tr("Nothing left iCloud"),
        (0, Some((app, why))) => tr!("Nothing left iCloud. {} didn't: {}", app, why),
        (n, None) => trn!("{} left iCloud; Omacloud syncs them now", n, apps),
        (n, Some((app, why))) => trn!(
            "{0} left iCloud; Omacloud syncs them now. {1} didn't: {2}",
            n,
            apps,
            app,
            why
        ),
    }
}

/// Show a scrollable unified diff dialog for a conflicting settings file.
fn show_diff_dialog(ui: &Rc<Ui>, rel: &str, diff: &str) {
    let label = gtk::Label::builder()
        .label(diff)
        .selectable(true)
        .focusable(false)
        .xalign(0.0)
        .yalign(0.0)
        .css_classes(["monospace"])
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(14)
        .margin_end(14)
        .build();
    let scroller = gtk::ScrolledWindow::builder()
        .child(&label)
        .has_frame(true)
        .min_content_width(520)
        .min_content_height(300)
        .build();
    let dialog = Dialog::new(Some(""), None);
    let rel_s = rel.to_string();
    dialog.bind(move |d| d.set_heading(&tr!("Changes in ~/{}", rel_s)));
    dialog.set_extra_child(Some(scroller.upcast_ref()));
    dialog.add_response("close", "");
    dialog.set_response_translated("close", "Close");
    dialog.set_close_response("close");
    dialog.present(&ui.window);
}

/// Show a persistent read-only browser code (`omacloud web code`, used on Google Drive).
fn show_web_code(ui: &Rc<Ui>) {
    if ui.busy.web_link.replace(true) {
        return;
    }
    let ui2 = ui.clone();
    tty_then(&["omacloud", "web", "code"], Vec::new(), move |r| {
        ui2.busy.web_link.set(false);
        if !ui2.is_open() {
            return;
        }
        match r {
            Err(e) => ui2.toast(&e.shown()),
            Ok(out) => {
                let code = out
                    .lines()
                    .map(str::trim)
                    .find(|l| l.starts_with("omacloud-web-"))
                    .unwrap_or_default();
                if code.is_empty() {
                    ui2.toast(&Failure::local("app-silent", "omacloud").shown());
                    return;
                }
                show_text(
                    &ui2,
                    || tr("Web read-only code"),
                    || {
                        tr(
                            "Paste this at omacloud.computer to read your files in a browser. Keep it private: anyone \
                             with this code can read your files until keys are rotated.",
                        )
                    },
                    code,
                );
            }
        }
    });
}

/// Expand leading `~/` (or bare `~`) against `home`; when `relative_to_home` is true,
/// also resolve non-absolute paths against `home` instead of the app's arbitrary CWD.
fn expand_home_path(raw: &str, home: &str, relative_to_home: bool) -> String {
    let home = home.trim_end_matches('/');
    if raw == "~" && !home.is_empty() {
        return home.to_string();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return if home.is_empty() {
            raw.to_string()
        } else {
            format!("{home}/{rest}")
        };
    }
    if relative_to_home && !home.is_empty() && !std::path::Path::new(raw).is_absolute() {
        let rel = raw.strip_prefix("./").unwrap_or(raw);
        return format!("{home}/{rel}");
    }
    raw.to_string()
}

/// Version History browser: pick a synced file (or type its path) and restore any earlier version.
fn show_versions(ui: &Rc<Ui>) {
    let (page, column) = page();
    let home = std::env::var("HOME").unwrap_or_default();
    let pick_group = Group::new("", "");
    let (path_row, path_entry) = omui::entry_row(&tr("File path"), "");
    let choose_btn = button(&tr("Choose File…"), Some("flat"));
    path_row.add_suffix(&choose_btn);
    let lookup_btn = button(&tr("Look Up"), Some("suggested-action"));
    path_row.add_suffix(&lookup_btn);
    pick_group.add(&path_row.widget);
    column.append(&pick_group.widget);

    let results = Rc::new(Group::new(
        &tr("Versions"),
        &tr("Enter or choose a file inside a synced folder."),
    ));
    column.append(&results.widget);
    let results_weak = own_with(&column, results);
    let latest = omui::Latest::for_widget(&column);

    let dialog = Dialog::new(Some(""), None);
    dialog.set_heading_translated("Version History");
    dialog.set_extra_child(Some(page.upcast_ref()));
    dialog.set_content_size(580, 420);
    dialog.add_response("close", "");
    dialog.set_response_translated("close", "Close");
    dialog.set_close_response("close");

    {
        let (ui2, entry_weak) = (ui.clone(), path_entry.downgrade());
        choose_btn.connect_clicked(move |_| {
            let chooser = gtk::FileDialog::builder().title(tr("Choose a synced file")).build();
            let entry2 = entry_weak.clone();
            chooser.open(Some(&ui2.window), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res
                    && let Some(p) = file.path()
                    && let Some(entry) = entry2.upgrade()
                {
                    entry.set_text(&short_path(&p.to_string_lossy()));
                }
            });
        });
    }

    let lookup = {
        let (ui2, entry_weak, results_weak, latest, home) =
            (ui.clone(), path_entry.downgrade(), results_weak, latest, home);
        Rc::new(move || {
            let (Some(entry), Some(results)) = (entry_weak.upgrade(), results_weak.upgrade()) else {
                return;
            };
            let raw = entry.text().trim().to_string();
            if raw.is_empty() {
                ui2.toast(&tr("Enter or choose a file path"));
                return;
            }
            let full = expand_home_path(&raw, &home, true);
            let token = latest.next();
            results.set_description(&tr("Looking through your history…"));
            let (ui3, results_weak2, full2) = (ui2.clone(), results_weak.clone(), full.clone());
            cli_then(
                &["omacloud", "versions", "--limit", "0", "--", &full],
                Vec::new(),
                move |r| {
                    if token.is_stale() {
                        return;
                    }
                    let Some(results2) = results_weak2.upgrade() else {
                        return;
                    };
                    // Remove any prior version rows
                    omui::clear(&results2.list);
                    results2.list.set_visible(false);
                    match r {
                        Err(e) => results2.set_description(&e.shown()),
                        Ok(data) => {
                            let list = data["versions"]
                                .as_array()
                                .or_else(|| data.as_array())
                                .cloned()
                                .unwrap_or_default();
                            if list.is_empty() {
                                results2.set_description(&tr("No saved versions found for this file."));
                                return;
                            }
                            results2.set_description(&trn!("{n} saved versions", list.len() as u64));
                            for v in list.into_iter().rev() {
                                let seq = v["version"].as_u64().or_else(|| v["seq"].as_u64()).unwrap_or(0);
                                let dev = text(&v["device"]);
                                let when = deleted_when(&text(&v["time"])).unwrap_or_else(|| tr!("Version {}", seq));
                                let size_label = v["size"].as_u64().map_or_else(|| tr("Deleted"), human);
                                let rw = row(&when, &tr!("{0} · {1}", dev, size_label));
                                if v["size"].as_u64().is_some() {
                                    let copy_btn = button(&tr("Restore Copy"), Some("flat"));
                                    let (ui_c, p_c) = (ui3.clone(), full2.clone());
                                    let seq_s = seq.to_string();
                                    copy_btn.connect_clicked(move |_| {
                                        let dest = copy_restore_path(&p_c);
                                        ui_c.act(
                                            &["omacloud", "restore", "--at", &seq_s, "--to", &dest, "--", &p_c],
                                            &tr("Restored copy"),
                                        );
                                    });
                                    rw.add_suffix(&copy_btn);

                                    let repl_btn = button(&tr("Replace"), Some("flat"));
                                    let (ui_r, p_r) = (ui3.clone(), full2.clone());
                                    let seq_s = seq.to_string();
                                    repl_btn.connect_clicked(move |_| {
                                    let (ui_r2, p_r2, seq_s2) = (ui_r.clone(), p_r.clone(), seq_s.clone());
                                    ui_r.confirm(
                                        || tr("Replace current file?"),
                                        || tr("The current version on disk will be replaced with this earlier version."),
                                        &[("replace", || tr("Replace"), Appearance::Destructive)],
                                        move |_| {
                                            ui_r2.act(
                                                &[
                                                    "omacloud", "restore", "--at", &seq_s2, "--to", &p_r2, "--yes",
                                                    "--", &p_r2,
                                                ],
                                                &tr("Restored"),
                                            );
                                        },
                                    );
                                });
                                    rw.add_suffix(&repl_btn);
                                }
                                results2.add(&rw.widget);
                            }
                        }
                    }
                },
            );
        })
    };
    {
        let lookup = lookup.clone();
        lookup_btn.connect_clicked(move |_| lookup());
    }
    {
        let lookup = lookup.clone();
        path_entry.connect_activate(move |_| lookup());
    }
    dialog.present(&ui.window);
}

/// Approve an AI app (Gemini, Claude, Codex, or ChatGPT) using the 8-character code shown at omacloud.computer.
fn show_connect_ai(ui: &Rc<Ui>, can_write: bool, has_paid_plan: bool) {
    let dialog = Dialog::new(Some(""), Some(""));
    dialog.bind(move |d| {
        d.set_heading(&tr("Connect AI"));
        d.set_body(&if has_paid_plan {
            tr("Add the server URL in Gemini, Claude, Codex, or ChatGPT, then enter the 8-character code it shows.")
        } else {
            tr(
                "Add the server URL in Gemini, Claude, Codex, or ChatGPT, then enter the 8-character code it shows. \
                 Try 20 free preview calls on any account, or get unlimited 24/7 hosted remote MCP with 100 GB \
                 ($3.99/mo) and 500 GB ($9.99/mo) plans (14-day free trial), or run omacloud mcp locally for free.",
            )
        });
    });
    let g = Group::new("", "");
    let url = "https://omacloud.computer/mcp";
    let url_row = row(&tr("Server URL"), url);
    let copy_url = button(&tr("Copy"), Some("flat"));
    {
        let ui2 = ui.clone();
        copy_url.connect_clicked(move |_| {
            ui2.window.clipboard().set_text(url);
            ui2.toast(&tr("Copied"));
        });
    }
    url_row.add_suffix(&copy_url);
    g.add(&url_row.widget);
    let (code_row, code_entry) = omui::entry_row(&tr("Approval code"), "");
    g.add(&code_row.widget);
    let ro_switch = if can_write {
        let (ro_row, sw) = omui::switch_row(&tr("Read-only"), "", false);
        g.add(&ro_row.widget);
        Some(sw)
    } else {
        None
    };
    dialog.set_extra_child(Some(g.widget.upcast_ref()));
    dialog.add_response("cancel", "");
    dialog.set_response_translated("cancel", "Cancel");
    if !has_paid_plan {
        dialog.add_response("trial", "");
        dialog.set_response_translated("trial", "Start 14-Day Free Trial…");
    }
    dialog.add_response("approve", "");
    dialog.set_response_translated("approve", "Approve");
    dialog.set_response_appearance("approve", Appearance::Suggested);
    dialog.set_response_enabled("approve", false);
    dialog.set_default_response("approve");
    code_entry.set_activates_default(true);
    {
        let weak_dialog = dialog.downgrade();
        code_entry.connect_changed(move |e| {
            if let Some(d) = weak_dialog.upgrade() {
                d.set_response_enabled("approve", !e.text().trim().is_empty());
            }
        });
    }
    dialog.set_close_response("cancel");
    let (ui2, entry2) = (ui.clone(), code_entry.clone());
    dialog.connect_response(move |_, id| {
        if id == "trial" {
            upgrade(&ui2);
            return;
        }
        if id != "approve" {
            return;
        }
        let code = entry2.text().trim().to_string();
        if code.is_empty() {
            return;
        }
        let mut args = vec!["omacloud", "mcp", "approve"];
        if ro_switch.as_ref().is_some_and(gtk::Switch::is_active) {
            args.push("--read-only");
        }
        args.push("--");
        args.push(&code);
        let ui3 = ui2.clone();
        tty_then(&args, Vec::new(), move |r| {
            if !ui3.is_open() {
                return;
            }
            match r {
                Err(e) => ui3.toast(&e.shown()),
                Ok(out) => {
                    let msg = out
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| tr("Approved"));
                    ui3.toast(&msg);
                }
            }
        });
    });
    dialog.present(&ui.window);
    code_entry.grab_focus();
}

/// Dialog to exclude a subfolder inside a synced folder from this computer.
fn show_exclude_subfolder(ui: &Rc<Ui>) {
    let dialog = Dialog::new(Some(""), Some(""));
    dialog.bind(|d| {
        d.set_heading(&tr("Exclude subfolder"));
        d.set_body(&tr(
            "Files in this subfolder stay on this computer only (e.g. Documents/Scratch).",
        ));
    });
    let (r, entry) = omui::entry_row(&tr("Subfolder path"), "");
    let g = Group::new("", "");
    g.add(&r.widget);
    dialog.set_extra_child(Some(g.widget.upcast_ref()));
    dialog.add_response("cancel", "");
    dialog.set_response_translated("cancel", "Cancel");
    dialog.add_response("exclude", "");
    dialog.set_response_translated("exclude", "Exclude");
    dialog.set_response_appearance("exclude", Appearance::Suggested);
    dialog.set_default_response("exclude");
    entry.set_activates_default(true);
    dialog.set_close_response("cancel");
    let ui2 = ui.clone();
    dialog.connect_response(move |_, id| {
        if id != "exclude" {
            return;
        }
        let sub = entry.text().trim().trim_start_matches("~/").to_string();
        if sub.is_empty() {
            return;
        }
        ui2.act(&["omacloud", "choose", "--", &sub, "off"], &tr("Excluded"));
    });
    dialog.present(&ui.window);
}

/// Export a local restic copy of the account's repository before cancelling hosted storage.
fn show_export_dialog(ui: &Rc<Ui>) {
    let dialog = Dialog::new(Some(""), Some(""));
    dialog.bind(|d| {
        d.set_heading(&tr("Export a local copy"));
        d.set_body(&tr(
            "Copies your encrypted repository and all history into a local folder so you can restore anytime with \
             plain restic.",
        ));
    });
    let (r, entry) = omui::entry_row(&tr("Destination folder"), "");
    let g = Group::new("", "");
    g.add(&r.widget);
    dialog.set_extra_child(Some(g.widget.upcast_ref()));
    dialog.add_response("cancel", "");
    dialog.set_response_translated("cancel", "Cancel");
    dialog.add_response("export", "");
    dialog.set_response_translated("export", "Export");
    dialog.set_response_appearance("export", Appearance::Suggested);
    dialog.set_close_response("cancel");
    let ui2 = ui.clone();
    let home = std::env::var("HOME").unwrap_or_default();
    dialog.connect_response(move |_, id| {
        if id != "export" {
            return;
        }
        let raw = entry.text().trim().to_string();
        if raw.is_empty() {
            ui2.toast(&tr("Enter a destination folder"));
            return;
        }
        let dest = expand_home_path(&raw, &home, false);
        let ui3 = ui2.clone();
        run_stoppable_waiting(
            &ui2,
            &["omacloud", "export", "--to", &dest],
            Vec::new(),
            || tr("Copying your repository and history…"),
            move |res| match res {
                Err(e) => ui3.toast(&e.shown()),
                Ok(out) => show_text(
                    &ui3,
                    || tr("Export complete"),
                    || tr("Save this restore command so you can open the copy later with plain restic."),
                    out.trim(),
                ),
            },
        );
    });
    dialog.present(&ui.window);
}

fn bandwidth_options(current: &str) -> (Vec<String>, Vec<String>, u32) {
    let mut values: Vec<String> = ["", "1MiB", "5MiB", "20MiB", "50MiB"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut labels = vec![
        tr("Unlimited"),
        "1 MiB/s".to_string(),
        "5 MiB/s".to_string(),
        "20 MiB/s".to_string(),
        "50 MiB/s".to_string(),
    ];
    let cur = current.trim();
    let normalized = if cur.eq_ignore_ascii_case("none") || cur.eq_ignore_ascii_case("unlimited") {
        ""
    } else {
        cur
    };
    let idx = if let Some(pos) = values.iter().position(|v| v.eq_ignore_ascii_case(normalized)) {
        pos
    } else {
        let label = if normalized.to_ascii_lowercase().ends_with("/s") {
            normalized.to_string()
        } else if normalized.ends_with(['b', 'B', 'k', 'K', 'm', 'M', 'g', 'G']) {
            format!("{normalized}/s")
        } else {
            normalized.to_string()
        };
        values.push(normalized.to_string());
        labels.push(label);
        values.len() - 1
    };
    (values, labels, idx as u32)
}

fn battery_options(current: u64) -> (Vec<u8>, Vec<String>, u32) {
    let mut values: Vec<u8> = vec![0, 10, 20, 30, 50];
    let mut labels = vec![
        tr("Never"),
        "10%".to_string(),
        "20%".to_string(),
        "30%".to_string(),
        "50%".to_string(),
    ];
    let idx = if let Some(pos) = values.iter().position(|&v| u64::from(v) == current) {
        pos
    } else if let Ok(v) = u8::try_from(current)
        && v <= 100
    {
        values.push(v);
        labels.push(format!("{v}%"));
        values.len() - 1
    } else {
        2
    };
    (values, labels, idx as u32)
}

fn prefs_save_args(
    bw_changed: bool,
    bw_value: &str,
    bat_changed: bool,
    bat_value: u8,
    notify_changed: bool,
    notify_value: bool,
) -> Option<Vec<String>> {
    if !(bw_changed || bat_changed || notify_changed) {
        return None;
    }
    let mut argv = vec!["omacloud".to_string(), "sync".to_string(), "prefs".to_string()];
    if bw_changed {
        argv.push("--bandwidth".to_string());
        argv.push(if bw_value.is_empty() { "none" } else { bw_value }.to_string());
    }
    if bat_changed {
        argv.push("--battery".to_string());
        argv.push(bat_value.to_string());
    }
    if notify_changed {
        argv.push("--notifications".to_string());
        argv.push(if notify_value { "on" } else { "off" }.to_string());
    }
    Some(argv)
}

/// Preferences dialog: bandwidth cap, battery pause threshold, notifications, bar widget, and agent skill.
fn show_preferences(ui: &Rc<Ui>) {
    let status = ui.status.borrow().as_ref().and_then(|r| r.as_ref().ok()).cloned();
    let Some(s) = status else {
        return;
    };
    let limits = &s["limits"];
    let cur_bw = limits["bandwidth"].as_str().unwrap_or("");
    let (bw_values, bw_labels, bw_idx) = bandwidth_options(cur_bw);
    let bw_refs: Vec<&str> = bw_labels.iter().map(String::as_str).collect();

    let cur_bat = limits["pause_on_battery_below"].as_u64().unwrap_or(20);
    let (bat_values, bat_labels, bat_idx) = battery_options(cur_bat);
    let bat_refs: Vec<&str> = bat_labels.iter().map(String::as_str).collect();

    let cur_notify = limits["notifications"].as_bool().unwrap_or(true);
    let cur_bar = limits["bar"].as_bool().unwrap_or(false);
    let cur_skill = limits["skill"].as_bool().unwrap_or(false);

    let (page, column) = page();
    let sync_group = Group::new(&tr("Sync limits"), "");
    let (bw_row, bw_drop) = omui::combo_row(&tr("Bandwidth cap"), "", &gtk::StringList::new(&bw_refs), bw_idx);
    let (bat_row, bat_drop) = omui::combo_row(
        &tr("Pause on battery below"),
        "",
        &gtk::StringList::new(&bat_refs),
        bat_idx,
    );
    let (notify_row, notify_sw) = omui::switch_row(&tr("Desktop notifications"), "", cur_notify);
    sync_group.add(&bw_row.widget);
    sync_group.add(&bat_row.widget);
    sync_group.add(&notify_row.widget);
    column.append(&sync_group.widget);

    let desktop_group = Group::new(&tr("Desktop & Agents"), "");
    let wire_toggle = |sw: &gtk::Switch,
                       subcmd: &'static str,
                       on_verb: &'static str,
                       off_verb: &'static str,
                       on_done: String,
                       off_done: String| {
        let resetting = Rc::new(Cell::new(false));
        let ui2 = ui.clone();
        sw.connect_state_set(move |sw, want| {
            if resetting.get() {
                return glib::Propagation::Stop;
            }
            let verb = if want { on_verb } else { off_verb };
            let done = if want { on_done.clone() } else { off_done.clone() };
            let (ui3, sw_weak, resetting2) = (ui2.clone(), sw.downgrade(), resetting.clone());
            sw.set_sensitive(false);
            cli_then(&["omacloud", subcmd, verb], Vec::new(), move |r| {
                if let Some(sw2) = sw_weak.upgrade() {
                    sw2.set_sensitive(true);
                    match &r {
                        Ok(_) => sw2.set_state(want),
                        Err(_) => {
                            // Guard against GTK4 re-emitting `state-set(!want)` and firing the reverse command.
                            resetting2.set(true);
                            sw2.set_active(!want);
                            resetting2.set(false);
                        }
                    }
                }
                match r {
                    Ok(_) => {
                        ui3.toast(&done);
                        ui3.refresh();
                    }
                    Err(e) => ui3.toast(&e.shown()),
                }
            });
            glib::Propagation::Stop
        });
    };
    let (bar_row, bar_sw) = omui::switch_row(&tr("Show in Omarchy bar"), "", cur_bar);
    wire_toggle(
        &bar_sw,
        "bar",
        "on",
        "off",
        tr("Added to Omarchy bar"),
        tr("Removed from Omarchy bar"),
    );
    let (skill_row, skill_sw) = omui::switch_row(&tr("Install AI agent skill"), "", cur_skill);
    wire_toggle(
        &skill_sw,
        "skill",
        "install",
        "remove",
        tr("Agent skill installed"),
        tr("Agent skill removed"),
    );
    desktop_group.add(&bar_row.widget);
    desktop_group.add(&skill_row.widget);
    column.append(&desktop_group.widget);

    let dialog = Dialog::new(Some(""), None);
    dialog.set_heading_translated("Preferences");
    dialog.set_extra_child(Some(page.upcast_ref()));
    page.set_propagate_natural_height(true);
    dialog.set_content_size(500, -1);
    dialog.add_response("cancel", "");
    dialog.set_response_translated("cancel", "Cancel");
    dialog.add_response("save", "");
    dialog.set_response_translated("save", "Save");
    dialog.set_response_appearance("save", Appearance::Suggested);
    dialog.set_close_response("cancel");

    let ui2 = ui.clone();
    dialog.connect_response(move |_, id| {
        if id != "save" {
            return;
        }
        let bw_sel = bw_drop.selected();
        let bat_sel = bat_drop.selected();
        let bw = bw_values.get(bw_sel as usize).map(String::as_str).unwrap_or("");
        let bat = bat_values.get(bat_sel as usize).copied().unwrap_or(20);
        let notify = notify_sw.is_active();
        let Some(argv) = prefs_save_args(
            bw_sel != bw_idx,
            bw,
            bat_sel != bat_idx,
            bat,
            notify != cur_notify,
            notify,
        ) else {
            ui2.toast(&tr("Preferences saved"));
            return;
        };
        let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        ui2.act(&argv_refs, &tr("Preferences saved"));
    });
    dialog.present(&ui.window);
}

/// New Machine Catch-Up dialog wrapping `omacloud restore --machine`.
fn show_restore_machine(ui: &Rc<Ui>) {
    let status = ui.status.borrow().as_ref().and_then(|r| r.as_ref().ok()).cloned();
    let Some(s) = status else {
        return;
    };
    let others: Vec<String> = array(&s["devices"])
        .iter()
        .filter(|d| d["this"].as_bool() != Some(true))
        .map(|d| text(&d["name"]))
        .chain(array(&s["removed"]).iter().map(|d| text(&d["name"])))
        .filter(|n| !n.is_empty())
        .collect();
    if others.is_empty() {
        ui.toast(&tr("No other computers found in this account"));
        return;
    }
    let refs: Vec<&str> = others.iter().map(String::as_str).collect();
    let (from_row, from_drop) = omui::combo_row(&tr("Computer"), "", &gtk::StringList::new(&refs), 0);
    let (repl_row, repl_sw) = omui::switch_row(
        &tr("This computer replaces it"),
        &tr("Also bring backed-up-only files like monitor layout"),
        false,
    );
    let g = Group::new("", "");
    g.add(&from_row.widget);
    g.add(&repl_row.widget);

    let dialog = Dialog::new(Some(""), Some(""));
    dialog.bind(|d| {
        d.set_heading(&tr("Catch up from a computer"));
        d.set_body(&tr(
            "Turns on settings sync, syncs everything, and installs packages from the chosen computer.",
        ));
    });
    dialog.set_extra_child(Some(g.widget.upcast_ref()));
    dialog.add_response("cancel", "");
    dialog.set_response_translated("cancel", "Cancel");
    dialog.add_response("run", "");
    dialog.set_response_translated("run", "Catch Up");
    dialog.set_response_appearance("run", Appearance::Suggested);
    dialog.set_close_response("cancel");

    let ui2 = ui.clone();
    dialog.connect_response(move |_, id| {
        if id != "run" {
            return;
        }
        let Some(name) = others.get(from_drop.selected() as usize).cloned() else {
            return;
        };
        let mut argv = vec![
            "omacloud".to_string(),
            "restore".to_string(),
            "--machine".to_string(),
            "--from".to_string(),
            name.clone(),
            "--yes".to_string(),
        ];
        let replacing = repl_sw.is_active();
        if replacing {
            argv.push("--replacing".to_string());
        }
        let argv_ref: Vec<&str> = argv.iter().map(String::as_str).collect();
        let ui3 = ui2.clone();
        run_stoppable_json_waiting(
            &ui2,
            &argv_ref,
            Vec::new(),
            || tr("Catching up settings, files and packages…"),
            move |res| {
                match res {
                    Ok(outcome) => ui3.toast(&restore_machine_success(&outcome)),
                    Err(err) => match restore_machine_failure(&err, &name, replacing) {
                        RestoreFailure::NeedsSudo(cmd) => {
                            if ui3.is_open() {
                                show_text(
                                    &ui3,
                                    || tr("Finish in a terminal"),
                                    || {
                                        tr(
                                            "Installing packages needs your sudo password. Run this in a terminal to \
                                             finish.",
                                        )
                                    },
                                    &cmd,
                                );
                            }
                        }
                        RestoreFailure::Toast(msg) => ui3.toast(&msg),
                    },
                }
                ui3.refresh();
            },
        );
    });
    dialog.present(&ui.window);
}

#[derive(Debug, PartialEq, Eq)]
enum RestoreFailure {
    /// `sudo` could not prompt without a terminal: show the shell command to run.
    NeedsSudo(String),
    /// Any other failure: show in a toast.
    Toast(String),
}

fn shell_quote(s: &str) -> String {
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

fn stderr_lines_before_json(stderr: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines
        .last()
        .and_then(|l| serde_json::from_str::<Value>(l).ok())
        .is_some_and(|v| v["ok"].is_boolean())
    {
        lines.pop();
    }
    lines
}

fn restore_machine_success(outcome: &JsonOutput) -> String {
    if let Some(short) = &outcome.fell_short {
        return tr!("Caught up — {}", short.shown());
    }
    if outcome.data["daemon_started"].as_bool() == Some(false) {
        return tr("Caught up — background sync didn't start");
    }
    let aur = array(&outcome.data["packages"]["missing_aur"]).len();
    if aur > 0 {
        return trn!("Caught up. Install {n} AUR packages yourself", aur as u64);
    }
    tr("Caught up")
}

fn restore_machine_failure(err: &JsonFailure, from: &str, replacing: bool) -> RestoreFailure {
    if err.failure.code == "command_failed" {
        let lines = stderr_lines_before_json(&err.stderr);
        let needs_sudo = lines.iter().any(|l| {
            let lower = l.to_ascii_lowercase();
            lower.starts_with("sudo:") && !lower.contains("command not found")
        });
        if needs_sudo {
            let mut cmd = format!("omacloud restore --machine --from {} --yes", shell_quote(from));
            if replacing {
                cmd.push_str(" --replacing");
            }
            return RestoreFailure::NeedsSudo(cmd);
        }
        let detail = lines
            .iter()
            .rev()
            .find_map(|l| l.strip_prefix("error: "))
            .or_else(|| lines.iter().rev().copied().find(|l| !l.starts_with('[')));
        if let Some(detail) = detail {
            return RestoreFailure::Toast(tr!("Couldn't install packages: {}", detail));
        }
    }
    RestoreFailure::Toast(err.failure.shown())
}

/// Re-authenticate OAuth (Dropbox / Google Drive) or set a new S3 bucket access key.
fn show_update_key(ui: &Rc<Ui>) {
    let status = ui.status.borrow().as_ref().and_then(|r| r.as_ref().ok()).cloned();
    let Some(s) = status else {
        return;
    };
    if s["storage"].is_object() {
        ui.toast(&tr("Storage at Omacloud manages its keys automatically"));
        return;
    }
    match s["repo"]["kind"].as_str() {
        Some("path") => {
            ui.toast(&tr("A drive or NAS folder has no storage key"));
        }
        Some("dropbox" | "gdrive") => {
            let is_gdrive = s["repo"]["kind"] == "gdrive";
            let ui2 = ui.clone();
            ui.confirm(
                || tr("Reconnect storage?"),
                move || {
                    if is_gdrive {
                        tr("Opens Google Drive in your browser to allow Omacloud again on this computer.")
                    } else {
                        tr("Opens Dropbox in your browser to allow Omacloud again on this computer.")
                    }
                },
                &[("go", || tr("Reconnect"), Appearance::Suggested)],
                move |_| {
                    let ui3 = ui2.clone();
                    run_stoppable_waiting(
                        &ui2,
                        &["omacloud", "bucket", "set-key", "--here-only"],
                        Vec::new(),
                        move || {
                            if is_gdrive {
                                tr("Allow Omacloud in Google Drive in your browser.")
                            } else {
                                tr("Allow Omacloud in Dropbox in your browser.")
                            }
                        },
                        move |res| {
                            ui3.toast(&res.map_or_else(|e| e.shown(), |_| tr("Storage reconnected")));
                            ui3.refresh();
                        },
                    );
                },
            );
        }
        _ => {
            let (id_row, id_entry) = omui::entry_row(&tr("Access key ID"), "");
            let (sec_row, sec_entry) = omui::password_row(&tr("Secret access key"));
            let (here_row, here_sw) = omui::switch_row(
                &tr("This computer only"),
                &tr("Off publishes the new key to all your computers"),
                false,
            );
            let g = Group::new("", "");
            g.add(&id_row.widget);
            g.add(&sec_row.widget);
            g.add(&here_row.widget);
            let dialog = Dialog::new(Some(""), Some(""));
            dialog.bind(|d| {
                d.set_heading(&tr("Update storage key"));
                d.set_body(&tr("Enter the new bucket key from your storage provider."));
            });
            dialog.set_extra_child(Some(g.widget.upcast_ref()));
            dialog.add_response("cancel", "");
            dialog.set_response_translated("cancel", "Cancel");
            dialog.add_response("save", "");
            dialog.set_response_translated("save", "Update Key");
            dialog.set_response_appearance("save", Appearance::Suggested);
            dialog.set_close_response("cancel");
            let ui2 = ui.clone();
            dialog.connect_response(move |_, id| {
                if id != "save" {
                    return;
                }
                let key_id = id_entry.text().trim().to_string();
                let secret = sec_entry.text().to_string();
                if key_id.is_empty() || secret.is_empty() {
                    ui2.toast(&tr("Fill in the access key ID and secret"));
                    return;
                }
                let mut argv = vec![
                    "omacloud".to_string(),
                    "bucket".to_string(),
                    "set-key".to_string(),
                    "--access-key-id".to_string(),
                    key_id,
                ];
                if here_sw.is_active() {
                    argv.push("--here-only".to_string());
                }
                let argv_ref: Vec<&str> = argv.iter().map(String::as_str).collect();
                let ui3 = ui2.clone();
                cli_then(
                    &argv_ref,
                    vec![("OMACLOUD_SECRET_ACCESS_KEY".to_string(), secret)],
                    move |res| {
                        ui3.toast(&res.map_or_else(|e| e.shown(), |_| tr("Storage key updated")));
                        ui3.refresh();
                    },
                );
            });
            dialog.present(&ui.window);
        }
    }
}

/// Confirm and immediately compact cloud storage (`omacloud sync compact --keep-days 0 --yes`).
fn confirm_compact(ui: &Rc<Ui>) {
    let ui2 = ui.clone();
    ui.confirm(
        || tr("Free cloud space now?"),
        || {
            tr(
                "Drops earlier file versions and Recently Deleted history right away to reclaim cloud space. Your \
                 current synced files stay untouched.",
            )
        },
        &[("compact", || tr("Free Space Now"), Appearance::Suggested)],
        move |_| {
            ui2.act(
                &["omacloud", "sync", "compact", "--keep-days", "0", "--yes"],
                &tr("Cloud space freed"),
            );
        },
    );
}

/// Confirm signing out of Omacloud on this computer (leaves local files untouched).
fn confirm_sign_out(ui: &Rc<Ui>) {
    let ui2 = ui.clone();
    ui.confirm(
        || tr("Sign out of Omacloud?"),
        || {
            tr(
                "Stops syncing and removes Omacloud's configuration on this computer. All of your files here stay \
                 untouched.",
            )
        },
        &[("sign-out", || tr("Sign Out"), Appearance::Destructive)],
        move |_| ui2.act(&["omacloud", "devices", "sign-out", "--yes"], &tr("Signed out")),
    );
}

/// `content` in a dialog that copies it. The heading and the body are asked
/// for again after a switch of language.
fn show_text(ui: &Rc<Ui>, heading: impl Fn() -> String + 'static, body: impl Fn() -> String + 'static, content: &str) {
    // selected with the pointer, and no stop for the keyboard: Copy is
    let text = gtk::Label::builder()
        .label(content)
        .selectable(true)
        .can_focus(false)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::Char)
        .max_width_chars(40)
        .xalign(0.0)
        .css_classes(["monospace"])
        .margin_top(8)
        .margin_bottom(8)
        .margin_start(8)
        .margin_end(8)
        .build();
    let frame = gtk::Frame::new(None);
    frame.set_child(Some(&text));
    let dialog = Dialog::new(Some(""), Some(""));
    dialog.bind(move |dialog| {
        dialog.set_heading(&heading());
        dialog.set_body(&body());
    });
    show_only(&dialog, &frame);
    dialog.add_response("close", "");
    dialog.set_response_translated("close", "Close");
    dialog.add_response("copy", "");
    dialog.set_response_translated("copy", "Copy");
    dialog.set_response_appearance("copy", Appearance::Suggested);
    dialog.set_close_response("close");
    let (ui2, content) = (ui.clone(), content.to_string());
    dialog.connect_response(move |_, id| {
        if id == "copy" {
            ui2.window.clipboard().set_text(&content);
            ui2.toast(&tr("Copied"));
        }
    });
    dialog.present(&ui.window);
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    /// The English catalog, which holds the counted strings' forms, as `main` registers it.
    fn english() {
        omui::i18n::register_all(&[("en", include_str!("i18n/en.json"))]);
    }

    /// The catalogs list every string the window shows, and only those.
    #[test]
    fn the_catalogs_match_the_sources() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        omui::i18n::CatalogCheck::new(root.join("src"), root.join("src/i18n")).assert_ok();
    }

    /// The CLI's failure is the error object on the last line of stderr,
    /// after any warning, and stdout is empty; its code reaches the pages.
    #[test]
    fn a_failure_is_read_from_stderr() {
        let stderr = b"[2026-11-21T10:00:00Z WARN omacloud] the bucket was slow\n\
            {\"ok\":false,\"error\":{\"code\":\"not_set_up\",\"kind\":\"setup\",\"message\":\"not set up\",\"hint\":\"run init\"}}\n";
        let failure = super::envelope(b"", stderr, "omacloud").unwrap_err();
        assert_eq!(
            (
                failure.code.as_str(),
                failure.kind.as_str(),
                failure.message.as_str(),
                failure.hint.as_str()
            ),
            ("not_set_up", "setup", "not set up", "run init")
        );
    }

    /// A failure whose code has a fixed meaning is said in the window's own
    /// words (and so in its language); any other is the CLI's English, with
    /// its hint. Another program's codes are its own business.
    #[test]
    fn known_failures_are_said_in_the_windows_words() {
        let failure = |code: &str| super::Failure {
            code: code.into(),
            kind: "setup".into(),
            omacloud: true,
            ..super::Failure::said("raw message", "raw hint")
        };
        assert_eq!(
            failure("recovery_code_rejected").shown(),
            "That recovery code doesn't open this account. Check it and try again."
        );
        assert_eq!(failure("something_new").shown(), "raw message. Raw hint");
        let elsewhere = super::Failure {
            omacloud: false,
            ..failure("not_set_up")
        };
        assert_eq!(elsewhere.shown(), "raw message. Raw hint");
        assert_eq!(
            super::Failure::local("app-silent", "du").shown(),
            "du failed without saying why."
        );
    }

    /// A result on stdout stands, even beside a failure on stderr (a command
    /// that did its work and fell short of one thing, exit 1).
    #[test]
    fn a_result_is_read_from_stdout() {
        let stdout = b"{\n  \"ok\": true,\n  \"data\": {\"from\": \"pier\"},\n  \"summary\": \"set up\"\n}\n";
        let stderr =
            b"{\"ok\":false,\"error\":{\"code\":\"unavailable\",\"kind\":\"unavailable\",\"message\":\"no unit\"}}\n";
        assert_eq!(
            super::envelope(stdout, stderr, "omacloud").ok().unwrap()["from"],
            "pier"
        );
        assert_eq!(super::envelope(stdout, b"", "omacloud").ok().unwrap()["from"], "pier");
    }

    /// An older CLI's error on stdout, and a CLI that crashed with no
    /// envelope at all, still come back as a failure that says something.
    #[test]
    fn an_older_or_crashed_cli_still_fails_readably() {
        let old = b"{\"ok\": false, \"error\": {\"code\": \"usage\", \"message\": \"bad\"}}";
        assert_eq!(super::envelope(old, b"", "omacloud").unwrap_err().code, "usage");
        let crashed = super::envelope(b"", b"thread 'main' panicked\n", "omacloud").unwrap_err();
        assert_eq!(
            (crashed.code.as_str(), crashed.message.as_str()),
            ("", "thread 'main' panicked")
        );
        let silent = super::envelope(b"", b"", "omacloud").unwrap_err();
        assert_eq!(silent.shown(), "omacloud failed without saying why.");
    }

    /// Sizes and counts are counted strings and the language's numbers.
    #[test]
    fn sizes_and_times_are_counted_and_written_as_the_language_writes_them() {
        english();
        assert_eq!(super::human(1), "1 byte");
        assert_eq!(super::human(999), "999 bytes");
        assert_eq!(super::human(482_133), "482.1 KB");
        assert_eq!(super::human(3_204_551_000), "3.2 GB");
        assert_eq!(super::human(1_000_000_000), "1 GB");
        assert_eq!(super::human(420_040_000), "420 MB");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(super::synced_when(now), "Synced just now");
        assert_eq!(super::synced_when(now - 60), "Synced 1 minute ago");
        assert_eq!(super::synced_when(now - 7200), "Synced 2 hours ago");
        assert_eq!(super::synced_when(now - 86400), "Synced 1 day ago");
        assert!(super::synced_when(now - 30 * 86400).starts_with("Synced on "));
    }

    /// `cli_tty` against a stand-in CLI that starts a child holding none of
    /// its stdio (a process it leaves running), checks it has a
    /// terminal, and asks a question nobody answers. It must come back as
    /// soon as the CLI is done, not when that child is.
    #[test]
    fn cli_tty_returns_with_the_cli_not_with_what_it_started() {
        let dir = std::env::temp_dir().join(format!("omacloud-app-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("stand-in-cli");
        let pidfile = dir.join("bg.pid");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\n\
                 sleep 3 </dev/null >/dev/null 2>&1 &\n\
                 echo $! >> '{}'\n\
                 [ -t 0 ] && [ -t 1 ] && echo 'on a terminal'\n\
                 read answer\n\
                 echo \"answer: [$answer]\"\n\
                 case \"$1\" in\n\
                   fail) echo 'error: it broke' >&2; echo 'hint: do this' >&2; exit 3;;\n\
                   fail-json) echo '{{\"ok\":false,\"error\":{{\"code\":\"key_refused\",\"kind\":\"setup\",\"message\":\"bad key\",\"hint\":\"check it\"}}}}' >&2; exit 1;;\n\
                 esac\n\
                 echo the-secret\n",
                pidfile.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bin_str = bin.to_string_lossy().into_owned();

        let start = Instant::now();
        let out = super::cli_tty(&[bin_str.clone(), "recovery".into()], &[], None)
            .unwrap_or_else(|e| panic!("{}", e.shown()));
        assert!(start.elapsed() < Duration::from_secs(2), "waited {:?}", start.elapsed());
        assert_eq!(out, "on a terminal\nanswer: []\nthe-secret\n");

        let e = super::cli_tty(&[bin_str.clone(), "fail".into()], &[], None)
            .err()
            .unwrap();
        assert_eq!(e.shown(), "it broke. Do this");
        let ej = super::cli_tty(&[bin_str, "fail-json".into()], &[], None).err().unwrap();
        assert_eq!(ej.code, "key_refused");
        assert!(start.elapsed() < Duration::from_secs(2));

        // clean up the background sleep children spawned by the test
        if let Ok(pids) = std::fs::read_to_string(&pidfile) {
            for line in pids.lines() {
                if let Ok(pid) = line.trim().parse::<libc::pid_t>() {
                    // SAFETY: sending SIGTERM to our own child sleep process
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                }
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `cli_json` runs without a PTY (and detached from `/dev/tty`), passes `--json`,
    /// preserves `fell_short` errors alongside `ok: true` stdout, surfaces `sudo` / `pacman`
    /// diagnostics, and stops promptly on Cancel (including pre-spawn cancellation).
    #[test]
    fn cli_json_runs_without_pty_preserves_fell_short_and_cancels() {
        english();
        let dir = std::env::temp_dir().join(format!("omacloud-app-json-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("stand-in-json-cli");
        std::fs::write(
            &bin,
            "#!/bin/sh\n\
             if [ -t 0 ] || [ -t 1 ]; then echo 'error: unexpected tty' >&2; exit 2; fi\n\
             if sh -c ': </dev/tty' 2>/dev/null; then echo 'error: controlling tty still attached' >&2; exit 2; fi\n\
             has_json=0\n\
             for a in \"$@\"; do [ \"$a\" = '--json' ] && has_json=1; done\n\
             if [ \"$has_json\" -ne 1 ]; then echo 'error: missing --json' >&2; exit 2; fi\n\
             case \"$1\" in\n\
               ok)\n\
                 printf '{\"ok\":true,\"data\":{\"from\":\"pier-desktop\",\"daemon_started\":true,\"packages\":{\"missing\":[],\"missing_aur\":[],\"installed\":true}},\"summary\":\"set up\"}\\n'\n\
                 exit 0;;\n\
               aur)\n\
                 printf '{\"ok\":true,\"data\":{\"from\":\"pier-desktop\",\"daemon_started\":true,\"packages\":{\"missing\":[],\"missing_aur\":[\"yay-bin\",\"paru-bin\"],\"installed\":false}},\"summary\":\"set up\"}\\n'\n\
                 exit 0;;\n\
               aur1)\n\
                 printf '{\"ok\":true,\"data\":{\"from\":\"pier-desktop\",\"daemon_started\":true,\"packages\":{\"missing\":[],\"missing_aur\":[\"yay-bin\"],\"installed\":false}},\"summary\":\"set up\"}\\n'\n\
                 exit 0;;\n\
               fell-short)\n\
                 printf 'resolving dependencies...\\n' >&2\n\
                 printf '{\"ok\":true,\"data\":{\"from\":\"pier-desktop\",\"daemon_started\":false},\"summary\":\"set up\"}\\n'\n\
                 printf '{\"ok\":false,\"error\":{\"code\":\"unavailable\",\"kind\":\"unavailable\",\"message\":\"the systemd user unit omacloud did not start\",\"hint\":\"Try: systemctl --user status omacloud\"}}\\n' >&2\n\
                 exit 1;;\n\
               sudo-fail)\n\
                 printf 'sudo: a terminal is required to read the password; either use the -S option to read from standard input or configure an askpass helper\\n' >&2\n\
                 printf 'sudo: a password is required\\n' >&2\n\
                 printf '{\"ok\":false,\"error\":{\"code\":\"command_failed\",\"kind\":\"error\",\"message\":\"pacman did not finish\",\"hint\":\"Check pacman output above and retry.\"}}\\n' >&2\n\
                 exit 1;;\n\
               pacman-fail)\n\
                 printf ':: Synchronizing package databases...\\n' >&2\n\
                 printf 'error: target not found: nonexistent-pkg\\n' >&2\n\
                 printf '{\"ok\":false,\"error\":{\"code\":\"command_failed\",\"kind\":\"error\",\"message\":\"pacman did not finish\",\"hint\":\"Check pacman output above and retry.\"}}\\n' >&2\n\
                 exit 1;;\n\
               slow)\n\
                 exec sleep 15;;\n\
             esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bin_str = bin.to_string_lossy().into_owned();

        let ok = super::cli_json(&[bin_str.clone(), "ok".into()], &[], None).unwrap();
        assert!(ok.fell_short.is_none());
        assert_eq!(super::restore_machine_success(&ok), "Caught up");

        let aur = super::cli_json(&[bin_str.clone(), "aur".into()], &[], None).unwrap();
        assert_eq!(
            super::restore_machine_success(&aur),
            "Caught up. Install 2 AUR packages yourself"
        );
        let aur1 = super::cli_json(&[bin_str.clone(), "aur1".into()], &[], None).unwrap();
        assert_eq!(
            super::restore_machine_success(&aur1),
            "Caught up. Install 1 AUR package yourself"
        );

        let short = super::cli_json(&[bin_str.clone(), "fell-short".into()], &[], None).unwrap();
        assert_eq!(short.data["from"], "pier-desktop");
        assert_eq!(short.fell_short.as_ref().unwrap().code, "unavailable");
        assert_eq!(
            super::restore_machine_success(&short),
            "Caught up — the systemd user unit omacloud did not start. Try: systemctl --user status omacloud"
        );

        let sudo_err = super::cli_json(&[bin_str.clone(), "sudo-fail".into()], &[], None).unwrap_err();
        assert_eq!(
            super::restore_machine_failure(&sudo_err, "pier-desktop", true),
            super::RestoreFailure::NeedsSudo("omacloud restore --machine --from pier-desktop --yes --replacing".into())
        );
        assert_eq!(
            super::restore_machine_failure(&sudo_err, "my laptop", false),
            super::RestoreFailure::NeedsSudo("omacloud restore --machine --from 'my laptop' --yes".into())
        );

        let pacman_err = super::cli_json(&[bin_str.clone(), "pacman-fail".into()], &[], None).unwrap_err();
        assert_eq!(
            super::restore_machine_failure(&pacman_err, "pier-desktop", false),
            super::RestoreFailure::Toast("Couldn't install packages: target not found: nonexistent-pkg".into())
        );

        let daemon_off = super::JsonOutput {
            data: serde_json::json!({"from": "pier-desktop", "daemon_started": false}),
            fell_short: None,
        };
        assert_eq!(
            super::restore_machine_success(&daemon_off),
            "Caught up — background sync didn't start"
        );
        assert_eq!(
            super::restore_machine_failure(&sudo_err, "bob's pc", false),
            super::RestoreFailure::NeedsSudo("omacloud restore --machine --from 'bob'\\''s pc' --yes".into())
        );
        let no_pacman = super::JsonFailure {
            failure: super::Failure {
                code: "command_failed".into(),
                kind: "error".into(),
                omacloud: true,
                ..super::Failure::said("pacman did not finish", "Check pacman output above and retry.")
            },
            stderr: "sudo: pacman: command not found\n{\"ok\":false,\"error\":{\"code\":\"command_failed\"}}\n".into(),
        };
        assert_eq!(
            super::restore_machine_failure(&no_pacman, "pier-desktop", false),
            super::RestoreFailure::Toast("Couldn't install packages: sudo: pacman: command not found".into())
        );
        let not_found = super::JsonFailure {
            failure: super::Failure {
                code: "not_found".into(),
                kind: "not_found".into(),
                omacloud: true,
                ..super::Failure::said("no package list from pier-desktop", "Try: omacloud restore --packages")
            },
            stderr: String::new(),
        };
        assert_eq!(
            super::restore_machine_failure(&not_found, "pier-desktop", false),
            super::RestoreFailure::Toast("no package list from pier-desktop. Try: omacloud restore --packages".into())
        );

        // Active cancellation stops the child promptly and clears `pid`.
        let stoppable = std::sync::Arc::new(super::Stoppable::default());
        let s2 = stoppable.clone();
        let bin2 = bin_str.clone();
        let start = Instant::now();
        let handle = std::thread::spawn(move || super::cli_json(&[bin2, "slow".into()], &[], Some(s2)));
        while stoppable.pid() == 0 {
            assert!(start.elapsed() < Duration::from_secs(2), "child never recorded pid");
            std::thread::sleep(Duration::from_millis(10));
        }
        stoppable.stop();
        assert!(handle.join().unwrap().is_err());
        assert!(start.elapsed() < Duration::from_secs(2), "waited {:?}", start.elapsed());
        assert_eq!(stoppable.pid(), 0);

        // Pre-spawn cancellation returns immediately without leaving a running child or pid.
        let pre = std::sync::Arc::new(super::Stoppable::default());
        pre.stop();
        let start = Instant::now();
        assert!(super::cli_json(&[bin_str, "slow".into()], &[], Some(pre.clone())).is_err());
        assert!(start.elapsed() < Duration::from_secs(2), "waited {:?}", start.elapsed());
        assert_eq!(pre.pid(), 0);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `Stoppable` across `cli_tty`, post-spawn `attach()` after early cancel, and
    /// `disarm_before_wait()` clearing `pid` to `0` prior to `child.wait()`.
    #[test]
    fn stoppable_cancels_cli_tty_and_disarms_before_wait() {
        let dir = std::env::temp_dir().join(format!("omacloud-app-stop-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("stand-in-tty-slow");
        std::fs::write(&bin, "#!/bin/sh\nexec sleep 15\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bin_str = bin.to_string_lossy().into_owned();

        // Active cancellation stops a `cli_tty` child promptly and clears `pid`.
        let stoppable = std::sync::Arc::new(super::Stoppable::default());
        let s2 = stoppable.clone();
        let bin2 = bin_str.clone();
        let start = Instant::now();
        let handle = std::thread::spawn(move || super::cli_tty(&[bin2], &[], Some(s2)));
        while stoppable.pid() == 0 {
            assert!(start.elapsed() < Duration::from_secs(2), "tty child never recorded pid");
            std::thread::sleep(Duration::from_millis(10));
        }
        stoppable.stop();
        assert!(handle.join().unwrap().is_err());
        assert!(start.elapsed() < Duration::from_secs(2), "waited {:?}", start.elapsed());
        assert_eq!(stoppable.pid(), 0);

        // Pre-spawn cancellation on `cli_tty` returns immediately with `pid == 0`.
        let pre = std::sync::Arc::new(super::Stoppable::default());
        pre.stop();
        let start = Instant::now();
        assert!(super::cli_tty(std::slice::from_ref(&bin_str), &[], Some(pre.clone())).is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(pre.pid(), 0);

        // Cancel arriving between `spawn()` and `attach()` still terminates the child,
        // and `disarm_before_wait()` zeroes `pid` before reaping via `child.wait()`.
        let race = super::Stoppable::default();
        race.stop();
        let mut child = std::process::Command::new(&bin_str).spawn().unwrap();
        race.attach(child.id());
        race.disarm_before_wait();
        assert_eq!(race.pid(), 0);
        let status = child.wait().unwrap();
        assert!(!status.success());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refresh_gate_and_bar_updates_handle_fast_syncs_races_and_stopped_state() {
        let mut cur = serde_json::json!({
            "daemon": true,
            "daemon_says": { "state": "syncing", "text": "syncing", "at": 100 }
        });
        // Live progress tick patches in place without triggering a full status refresh.
        let (patched, need_full) = super::apply_bar_update(
            &mut cur,
            serde_json::json!({
                "state": "syncing",
                "text": "syncing",
                "at": 101,
                "progress": { "phase": "pushing", "bytes_done": 10, "bytes_total": 100 }
            }),
        );
        assert!(patched);
        assert!(!need_full);
        assert_eq!(cur["daemon"], serde_json::json!(true));

        // Clean daemon stop marks `daemon: false` immediately and schedules full refresh.
        let (patched, need_full) = super::apply_bar_update(
            &mut cur,
            serde_json::json!({ "state": "stopped", "text": "not running", "at": 102 }),
        );
        assert!(patched);
        assert!(need_full);
        assert_eq!(cur["daemon"], serde_json::json!(false));

        // Sticky stop also marks `daemon: false`.
        cur["daemon"] = serde_json::json!(true);
        let (patched, need_full) = super::apply_bar_update(
            &mut cur,
            serde_json::json!({
                "state": "attention",
                "text": "stopped: verification failed",
                "sticky": true,
                "at": 103
            }),
        );
        assert!(patched);
        assert!(need_full);
        assert_eq!(cur["daemon"], serde_json::json!(false));

        // RefreshGate: fast (<5s) transition is deferred until cooldown, never dropped.
        let t0 = Instant::now();
        let mut gate = super::RefreshGate::new(Duration::from_secs(5));
        assert_eq!(gate.on_bar_state_changed(t0), super::RefreshPlan::Now);
        gate.on_start_status(t0);
        assert_eq!(
            gate.on_status_done(t0 + Duration::from_millis(200)),
            (false, super::RefreshPlan::Defer)
        );
        let plan = gate.on_bar_state_changed(t0 + Duration::from_secs(2));
        assert_eq!(plan, super::RefreshPlan::After(Duration::from_secs(3)));
        // Duplicate transition while timer is armed doesn't stack timers.
        assert_eq!(
            gate.on_bar_state_changed(t0 + Duration::from_secs(3)),
            super::RefreshPlan::Defer
        );
        assert_eq!(
            gate.on_timer_fired(t0 + Duration::from_secs(5)),
            super::RefreshPlan::Now
        );

        // RefreshGate: transition arriving while `ask_status` is in flight flags `stale_bar`
        // and immediately flushes a follow-up status on completion.
        let t1 = t0 + Duration::from_secs(10);
        gate.on_start_status(t1);
        assert_eq!(
            gate.on_bar_state_changed(t1 + Duration::from_millis(100)),
            super::RefreshPlan::Defer
        );
        assert_eq!(
            gate.on_status_done(t1 + Duration::from_millis(250)),
            (true, super::RefreshPlan::Now)
        );

        // Window focus quiet refresh respects cooldown without arming a spurious timer.
        gate.on_start_status(t1 + Duration::from_millis(250));
        assert_eq!(
            gate.on_status_done(t1 + Duration::from_millis(300)),
            (false, super::RefreshPlan::Defer)
        );
        assert_eq!(
            gate.on_quiet_request(t1 + Duration::from_secs(2)),
            super::RefreshPlan::Defer
        );
        assert_eq!(
            gate.on_quiet_request(t1 + Duration::from_secs(6)),
            super::RefreshPlan::Now
        );
    }

    #[test]
    fn size_pool_bounds_concurrency_and_probes_dirs() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (a2, p2) = (active.clone(), peak.clone());
        let pool = super::SizePool::with_probe(2, move |path| {
            let cur = a2.fetch_add(1, Ordering::SeqCst) + 1;
            p2.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(25));
            a2.fetch_sub(1, Ordering::SeqCst);
            path.parse::<u64>().ok()
        });
        let rxs: Vec<_> = ["10", "20", "bad", "40", "50", "60"]
            .into_iter()
            .map(|p| pool.probe(p.to_string()))
            .collect();
        let results: Vec<Option<u64>> = rxs.into_iter().map(|rx| rx.recv_blocking().flatten()).collect();
        assert_eq!(results, vec![Some(10), Some(20), None, Some(40), Some(50), Some(60)]);
        assert!(
            peak.load(Ordering::SeqCst) <= 2,
            "peak concurrency was {}",
            peak.load(Ordering::SeqCst)
        );

        // Real directory probe returns Some; missing path returns None.
        let dir = std::env::temp_dir().join(format!("omacloud-app-du-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        assert!(super::probe_dir_size(&dir.to_string_lossy()).is_some_and(|n| n >= 5));
        assert!(super::probe_dir_size(&dir.join("missing").to_string_lossy()).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn choose_folder_target_avoids_settings_keyword_collisions() {
        let dir = std::env::temp_dir().join(format!("omacloud-app-choose-test-{}", std::process::id()));
        for kw in ["settings", "apps", "agents", "shell", "theme", "chromium", "wifi"] {
            let p = dir.join(kw);
            std::fs::create_dir_all(&p).unwrap();
            let p_str = p.to_string_lossy().into_owned();
            assert_eq!(super::choose_folder_target(kw, &p_str, false), p_str);
        }
        // Uncreated usual folder falls back to bare name; already-tracked folder keeps full path.
        let missing = dir.join("Videos").to_string_lossy().into_owned();
        assert_eq!(super::choose_folder_target("Videos", &missing, false), "Videos");
        let skipped_kw = dir.join("skipped-apps").to_string_lossy().into_owned();
        assert_eq!(super::choose_folder_target("apps", &skipped_kw, true), skipped_kw);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn expand_home_path_handles_tilde_relative_and_absolute() {
        assert_eq!(
            super::expand_home_path("~/Documents/a.pdf", "/home/alice", true),
            "/home/alice/Documents/a.pdf"
        );
        assert_eq!(
            super::expand_home_path("Documents/a.pdf", "/home/alice/", true),
            "/home/alice/Documents/a.pdf"
        );
        assert_eq!(
            super::expand_home_path("./Documents/a.pdf", "/home/alice", true),
            "/home/alice/Documents/a.pdf"
        );
        assert_eq!(
            super::expand_home_path("/var/tmp/a.pdf", "/home/alice", true),
            "/var/tmp/a.pdf"
        );
        assert_eq!(
            super::expand_home_path("~/backup/repo", "/home/alice", false),
            "/home/alice/backup/repo"
        );
        assert_eq!(super::expand_home_path("~", "/home/alice", false), "/home/alice");
        assert_eq!(
            super::expand_home_path("/run/media/usb/backup", "/home/alice", false),
            "/run/media/usb/backup"
        );
    }

    #[test]
    fn preferences_preserve_custom_cli_values_and_send_only_changed_flags() {
        english();
        let (vals, labels, idx) = super::bandwidth_options("10MiB");
        assert_eq!(idx, 5);
        assert_eq!(vals[5], "10MiB");
        assert_eq!(labels[5], "10MiB/s");

        let (vals_preset, _, idx_preset) = super::bandwidth_options("5mib");
        assert_eq!(vals_preset.len(), 5);
        assert_eq!(idx_preset, 2);

        let (_, _, idx_none) = super::bandwidth_options("none");
        assert_eq!(idx_none, 0);

        let (bvals, blabels, bidx) = super::battery_options(15);
        assert_eq!(bidx, 5);
        assert_eq!(bvals[5], 15);
        assert_eq!(blabels[5], "15%");

        let (bvals_p, _, bidx_p) = super::battery_options(20);
        assert_eq!(bvals_p.len(), 5);
        assert_eq!(bidx_p, 2);

        // No changes -> None (no CLI clobber).
        assert_eq!(super::prefs_save_args(false, "10MiB", false, 15, false, true), None);
        // Only notifications changed -> custom bandwidth and battery are not sent.
        assert_eq!(
            super::prefs_save_args(false, "10MiB", false, 15, true, false),
            Some(vec![
                "omacloud".into(),
                "sync".into(),
                "prefs".into(),
                "--notifications".into(),
                "off".into(),
            ])
        );
        // Clearing bandwidth sends `--bandwidth none`.
        assert_eq!(
            super::prefs_save_args(true, "", true, 30, false, true),
            Some(vec![
                "omacloud".into(),
                "sync".into(),
                "prefs".into(),
                "--bandwidth".into(),
                "none".into(),
                "--battery".into(),
                "30".into(),
            ])
        );
    }

    #[test]
    fn plan_checkout_url_detects_checkout_and_empty_manage_url() {
        assert_eq!(
            super::plan_checkout_url(&serde_json::json!({"url": "https://omacloud.computer/subscribe/abc"})),
            Some("https://omacloud.computer/subscribe/abc")
        );
        assert_eq!(
            super::plan_checkout_url(&serde_json::json!({"plan": "500gb", "changed": true})),
            None
        );
        assert_eq!(super::plan_checkout_url(&serde_json::json!({"url": "   "})), None);
        assert_eq!(
            super::plan_checkout_url(&serde_json::json!({"active": false, "status": "none"})),
            None
        );
    }

    /// README.md's table of shortcuts lists every key the app takes, and so
    /// does the overlay `?` opens, where keys that do the same share a row.
    #[test]
    fn the_readme_and_the_overlay_list_every_shortcut() {
        let readme = include_str!("../../../README.md");
        let listed: Vec<String> = super::shortcut_sections()
            .into_iter()
            .flat_map(|section| section.keys.into_iter().map(|(key, _)| key))
            .flat_map(|keys| keys.split(" / ").map(str::to_string).collect::<Vec<_>>())
            .collect();
        let keys = super::SHORTCUTS.iter().map(|(_, _, key)| *key).chain(super::OMUI_KEYS);
        for key in keys {
            assert!(
                readme.contains(&format!("| `{key}` |")),
                "README.md has no row for {key}"
            );
            assert!(listed.iter().any(|k| k == key), "the overlay doesn't list {key}");
        }
    }

    /// Omarchy's one name, `omacloud`, is the command, the `.desktop` file,
    /// its icon, the class Hyprland matches the window by, and what both
    /// packages install; the window's own program is out of `bin`, and the
    /// old `omacloud-app` command still opens it.
    #[test]
    fn one_name_everywhere() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let desktop = std::fs::read_to_string(root.join(format!("contrib/{}.desktop", super::NAME))).unwrap();
        for line in [
            "Exec=omacloud open",
            "Icon=omacloud",
            "StartupWMClass=omacloud",
            "TryExec=omacloud",
        ] {
            assert!(desktop.lines().any(|l| l == line), "the desktop entry has no {line}");
        }
        assert!(root.join("contrib/omacloud.svg").is_file());
        for pkgbuild in ["pkgbuild/PKGBUILD", "packaging/omarchy-pkgs/omacloud/PKGBUILD"] {
            let text = std::fs::read_to_string(root.join(pkgbuild)).unwrap();
            for installed in [
                "/usr/share/applications/omacloud.desktop",
                "/usr/share/icons/hicolor/scalable/apps/omacloud.svg",
                "/usr/lib/omacloud/omacloud-app",
                "/usr/bin/omacloud-app",
            ] {
                assert!(text.contains(installed), "{pkgbuild} doesn't install {installed}");
            }
            // The old command is the window's own program, which opens the window as `omacloud open` does, so key
            // bindings and notification actions that still run it keep working.
            assert!(
                text.contains(r#"ln -s ../lib/omacloud/omacloud-app "$pkgdir/usr/bin/omacloud-app""#),
                "{pkgbuild} doesn't link the old omacloud-app command to the window"
            );
            assert!(
                !text.contains("com.ferdousbhai.Omacloud"),
                "{pkgbuild} still uses the old name"
            );
        }
        let widget = std::fs::read_to_string(root.join("contrib/omarchy-plugin/Widget.qml")).unwrap();
        assert!(widget.contains("run(\"omacloud open\")"));
    }

    /// A program is on PATH when one of its directories holds it executable: the menu that leaves iCloud and
    /// the Recall row show only then.
    #[test]
    fn a_program_on_path_is_one_that_runs() {
        let root = std::env::temp_dir().join(format!("omacloud-app-on-path-{}", std::process::id()));
        let (bin, nonexec) = (root.join("bin"), root.join("nonexec"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&nonexec).unwrap();
        std::fs::write(bin.join("icloud"), "").unwrap();
        std::fs::set_permissions(bin.join("icloud"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(nonexec.join("icloud"), "").unwrap();
        let path = |dirs: &[&std::path::Path]| std::env::join_paths(dirs).unwrap();
        assert!(super::on_path("icloud", Some(&path(&[&bin]))));
        assert!(super::on_path("icloud", Some(&path(&[&nonexec, &bin]))));
        assert!(!super::on_path("icloud", Some(&path(&[&nonexec]))));
        assert!(!super::on_path("icloud", Some(&path(&[&root]))));
        assert!(!super::on_path("recall", Some(&path(&[&bin]))));
        assert!(!super::on_path("icloud", None));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn leave_outcome_names_what_left_and_what_failed() {
        english();
        let d = serde_json::json!({"left": [{"app": "notes"}, {"app": "drive"}], "skipped": [], "failed": null});
        assert_eq!(
            super::leave_outcome(&d),
            "Notes, iCloud Drive left iCloud; Omacloud syncs them now"
        );
        let d = serde_json::json!({"left": [{"app": "notes"}], "failed": null});
        assert_eq!(super::leave_outcome(&d), "Notes left iCloud; Omacloud syncs it now");
        let d = serde_json::json!({"left": [], "failed": {"app": "reminders", "message": "the folder is not in step"}});
        assert_eq!(
            super::leave_outcome(&d),
            "Nothing left iCloud. Reminders didn't: the folder is not in step"
        );
    }

    #[test]
    fn page_keys_isolate_unrelated_status_changes() {
        english();
        let base = serde_json::json!({
            "daemon": true,
            "synced_at": 1_700_000_000u64,
            "synced_head": 10,
            "epoch": 0,
            "offline": false,
            "account": "abc",
            "account_fingerprint": "1234",
            "repo": { "kind": "bucket", "bucket": "b", "endpoint": "e" },
            "this_device": { "role": "member" },
            "folders": { "synced": [], "skipped": [], "others": [], "more": [], "held": [] },
            "devices": [{ "name": "laptop", "fingerprint": "aaaa", "this": true }],
            "removed": [],
            "requests": [],
            "settings": { "on": true, "groups": [], "held": [] },
            "secrets": ["laptop"],
        });
        let mut moved = base.clone();
        moved["synced_head"] = serde_json::json!(11);
        assert_ne!(super::overview_key(&base, false), super::overview_key(&moved, false));
        assert_ne!(super::overview_key(&base, false), super::overview_key(&base, true));
        assert_eq!(super::devices_key(&base), super::devices_key(&moved));
        assert_eq!(super::settings_key(&base), super::settings_key(&moved));
        assert_eq!(super::secrets_key(&base), super::secrets_key(&moved));

        let mut new_device = base.clone();
        new_device["requests"] = serde_json::json!([{ "name": "desk", "fingerprint": "bbbb" }]);
        assert_ne!(super::devices_key(&base), super::devices_key(&new_device));
        assert_eq!(
            super::overview_key(&base, false),
            super::overview_key(&new_device, false)
        );
        assert_eq!(super::settings_key(&base), super::settings_key(&new_device));
        assert_eq!(super::secrets_key(&base), super::secrets_key(&new_device));

        // Transitioning between non-hosted and hosted storage invalidates `devices_key` so
        // Devices updates `StorageKind::Hosted`, while quota usage ticks do not.
        let mut hosted = base.clone();
        hosted["storage"] = serde_json::json!({ "used": 100, "quota": 1_000_000_000, "plan": "free" });
        assert_ne!(super::devices_key(&base), super::devices_key(&hosted));
        let mut hosted_used = hosted.clone();
        hosted_used["storage"]["used"] = serde_json::json!(200);
        assert_eq!(super::devices_key(&hosted), super::devices_key(&hosted_used));

        // 30s bar heartbeats (`at`) and live `progress` ticks do not invalidate `overview_key`.
        let mut heartbeat = base.clone();
        heartbeat["daemon_says"] = serde_json::json!({ "state": "synced", "text": "up to date", "at": 100 });
        let mut heartbeat2 = base.clone();
        heartbeat2["daemon_says"] = serde_json::json!({ "state": "synced", "text": "up to date", "at": 130 });
        assert_eq!(
            super::overview_key(&heartbeat, false),
            super::overview_key(&heartbeat2, false)
        );

        let mut syncing_no_prog = base.clone();
        syncing_no_prog["daemon_says"] = serde_json::json!({ "state": "syncing", "text": "syncing", "at": 200 });
        let mut syncing_p1 = base.clone();
        syncing_p1["daemon_says"] = serde_json::json!({
            "state": "syncing",
            "text": "syncing",
            "at": 201,
            "progress": { "phase": "pushing", "bytes_done": 100, "bytes_total": 1000 }
        });
        let mut syncing_p2 = base.clone();
        syncing_p2["daemon_says"] = serde_json::json!({
            "state": "syncing",
            "text": "syncing",
            "at": 202,
            "progress": { "phase": "pushing", "bytes_done": 800, "bytes_total": 1000, "speed_bps": 400 }
        });
        assert_ne!(
            super::overview_key(&syncing_no_prog, false),
            super::overview_key(&syncing_p1, false)
        );
        assert_eq!(
            super::overview_key(&syncing_p1, false),
            super::overview_key(&syncing_p2, false)
        );
    }
}
