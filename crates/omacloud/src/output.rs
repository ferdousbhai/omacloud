//! The shared product output contract: human text on a terminal, a JSON
//! envelope when piped. `--json` forces the envelope, `--styled` forces text,
//! `--quiet` prints only `data`, `--ids-only` one id per line, `--count` the
//! number of results. The flags may be combined; the mode is picked by
//! precedence: ids-only > count > quiet > json > styled > (terminal ? text :
//! envelope).
//!
//! Envelope: `{"ok":true,"data":…,"summary":"…"}` on stdout. A
//! failure goes to stderr, so that stdout only ever holds a result: the
//! object `{"ok":false,"error":{"code","kind","message","hint"?}}` on one line
//! in the machine modes, `error:`/`hint:` lines in text mode. `ok` is always
//! the first key. The exit code is Omarchy's: 0 done, 1 anything failed; what
//! failed is the error's `code`, and its broad class its `kind` ([`Kind`]),
//! both stable strings a script branches on.
//!
//! Vendored from icloud-for-omarchy's `session/src/output.rs` (the generic
//! parts), which mirrors cloudmail's; keep them alike.

use std::fmt;
use std::io::{IsTerminal, Write};

use serde::Serialize;
use serde_json::Value;

pub const EXIT_OK: u8 = 0;
/// Any failure: the error's `code` and `kind` say which.
pub const EXIT_ERROR: u8 = 1;

/// A failure's broad class, the error object's `kind`. These were once exit
/// codes 1 to 5; Omarchy's commands exit 1 for every failure, so the class
/// travels in the JSON instead, for a script that acts on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Anything else.
    Error,
    /// Invalid usage or request: a bad argument, a destructive command
    /// without `--yes` when nobody can be asked, an ambiguous name,
    /// something already there.
    Usage,
    /// Not set up, not joined or approved, or a key, code or share refused.
    Setup,
    /// What was asked for doesn't exist: a device, a version, a bundle.
    NotFound,
    /// A service or tool is out of reach: the storage, the network, systemd.
    Unavailable,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Error => "error",
            Kind::Usage => "usage",
            Kind::Setup => "setup",
            Kind::NotFound => "not_found",
            Kind::Unavailable => "unavailable",
        }
    }
}

/// How a result is rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Human-readable text (default on a terminal).
    Human,
    /// The full JSON envelope (default when stdout is not a terminal).
    Json,
    /// Only the `data` field as JSON.
    Quiet,
    /// One id per line.
    Ids,
    /// Only the number of results.
    Count,
}

impl Mode {
    /// Anything but [`Mode::Human`]: the output is for a machine.
    pub fn is_machine(self) -> bool {
        self != Mode::Human
    }
}

/// Whether a command may ask the user something: only in text mode with both
/// stdin and stdout a terminal. Everywhere else a command that would ask must
/// refuse instead (e.g. a destructive command without `--yes`: exit 2).
pub fn interactive(mode: Mode) -> bool {
    mode == Mode::Human && std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Whether what a command prints goes to a person at a terminal: text mode,
/// with stdin and stdout both a terminal. Commands that print a secret print
/// it only then. Asking stdin too turns away the harnesses that give a
/// command a terminal for its output only; one that gives it a whole
/// terminal (as `script` does) gets the secret: see docs/design.md.
pub fn to_terminal(mode: Mode) -> bool {
    interactive(mode)
}

/// The five global output flags. [`Flags::mode`] resolves them against the
/// terminal.
#[derive(Debug, Clone, Copy, Default)]
pub struct Flags {
    pub json: bool,
    pub styled: bool,
    pub quiet: bool,
    pub ids_only: bool,
    pub count: bool,
}

impl Flags {
    /// The mode: the strongest flag given wins, else text on a terminal and
    /// the JSON envelope when piped.
    pub fn mode(self) -> Mode {
        self.resolve(std::io::stdout().is_terminal())
    }

    fn resolve(self, tty: bool) -> Mode {
        if self.ids_only {
            Mode::Ids
        } else if self.count {
            Mode::Count
        } else if self.quiet {
            Mode::Quiet
        } else if self.json {
            Mode::Json
        } else if self.styled || tty {
            Mode::Human
        } else {
            Mode::Json
        }
    }

    /// Sets the flag `arg` names (`--json`, …); false for anything else.
    fn set(&mut self, arg: &str) -> bool {
        match arg {
            "--json" => self.json = true,
            "--styled" => self.styled = true,
            "--quiet" => self.quiet = true,
            "--ids-only" => self.ids_only = true,
            "--count" => self.count = true,
            _ => return false,
        }
        true
    }
}

/// The global output flags as `clap` arguments, flattened into the parser.
/// They may be repeated and combined (see [`Flags`]).
#[derive(Debug, Clone, Copy, clap::Args)]
pub struct OutputFlags {
    /// JSON envelope on stdout (the default when piped)
    #[arg(long, global = true, overrides_with = "json")]
    pub json: bool,
    /// Human-readable text (the default on a terminal)
    #[arg(long, global = true, overrides_with = "styled")]
    pub styled: bool,
    /// Only the result data, as JSON
    #[arg(long, global = true, overrides_with = "quiet")]
    pub quiet: bool,
    /// One id per line
    #[arg(long = "ids-only", global = true, overrides_with = "ids_only")]
    pub ids_only: bool,
    /// Only the number of results
    #[arg(long, global = true, overrides_with = "count")]
    pub count: bool,
}

impl From<OutputFlags> for Flags {
    fn from(f: OutputFlags) -> Self {
        Flags {
            json: f.json,
            styled: f.styled,
            quiet: f.quiet,
            ids_only: f.ids_only,
            count: f.count,
        }
    }
}

impl OutputFlags {
    pub fn mode(self) -> Mode {
        Flags::from(self).mode()
    }

    /// The mode the flags ask for, text without one: for a daemon, whose
    /// stdout is a log rather than a pipe to a program.
    pub fn asked_mode(self) -> Mode {
        Flags::from(self).resolve(true)
    }
}

/// The output [`Mode`] from the process arguments (before `clap` parses), for
/// reporting a usage error the contract's way. Stops at `--`.
pub fn argv_mode() -> Mode {
    mode_of(std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned())).mode()
}

fn mode_of(args: impl IntoIterator<Item = String>) -> Flags {
    let mut flags = Flags::default();
    for arg in args {
        if arg == "--" {
            break;
        }
        flags.set(&arg);
    }
    flags
}

/// clap's error message on one line, without its `error:` prefix, usage and
/// "try --help" lines.
pub fn usage_message(e: &clap::Error) -> String {
    flatten_clap_message(&e.render().to_string())
}

fn flatten_clap_message(rendered: &str) -> String {
    let first = rendered.split("\n\n").next().unwrap_or_default();
    let message = first.strip_prefix("error: ").unwrap_or(first);
    message.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The hint a usage error carries when no more specific suggestion applies.
pub fn usage_hint(bin: &str) -> String {
    format!("Try: {bin} --help")
}

/// Walks `cmd`'s subcommand tree against `args` (skipping flags and their
/// values) to recover the matched command prefix (e.g. `omacloud open`) even
/// when clap omits a `Usage:` line on `InvalidValue` / `UnknownArgument`.
pub fn subcommand_prefix(cmd: &clap::Command, args: &[String]) -> String {
    let mut parts = vec![cmd.get_name().to_string()];
    let mut cur = cmd;
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if arg.starts_with('-') {
            if !arg.contains('=') {
                let takes_val = cur.get_arguments().chain(cmd.get_arguments()).any(|a| {
                    let long_match = a.get_long().is_some_and(|l| arg.strip_prefix("--") == Some(l));
                    let short_match = a
                        .get_short()
                        .is_some_and(|s| arg.len() == 2 && arg.starts_with('-') && arg.ends_with(s));
                    (long_match || short_match) && a.get_action().takes_values()
                });
                if takes_val {
                    _ = iter.next();
                }
            }
            continue;
        }
        if let Some(sub) = cur.find_subcommand(arg) {
            parts.push(sub.get_name().to_string());
            cur = sub;
        } else {
            break;
        }
    }
    parts.join(" ")
}

/// Extracts the full `Usage: ...` line from clap's rendered error output.
fn usage_line(rendered: &str) -> Option<&str> {
    rendered
        .lines()
        .find_map(|l| l.trim().strip_prefix("Usage: "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Builds a self-healing `Try: ...` hint from a `clap::Error` (suggestions,
/// valid values, usage line, and subcommand-specific `--help`).
pub fn clap_usage_hint(e: &clap::Error, prefix: &str) -> String {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    let rendered = e.render().to_string();
    let usage = usage_line(&rendered);

    if let Some(ContextValue::Strings(vals)) = e.get(ContextKind::SuggestedSubcommand)
        && let Some(first) = vals.first()
    {
        return format!("Try: {prefix} {first}  (or `{prefix} --help`)");
    }
    if let Some(ContextValue::String(s)) = e.get(ContextKind::SuggestedSubcommand) {
        return format!("Try: {prefix} {s}  (or `{prefix} --help`)");
    }
    if let Some(ContextValue::Strings(vals)) = e.get(ContextKind::SuggestedArg)
        && let Some(first) = vals.first()
    {
        return format!("Try: {prefix} {first}  (or `{prefix} --help`)");
    }
    if let Some(ContextValue::String(s)) = e.get(ContextKind::SuggestedArg) {
        return format!("Try: {prefix} {s}  (or `{prefix} --help`)");
    }
    if let Some(ContextValue::Strings(vals)) = e.get(ContextKind::ValidValue)
        && !vals.is_empty()
    {
        return format!("Valid values: {}. Try: {prefix} --help", vals.join(", "));
    }
    if matches!(
        e.kind(),
        ErrorKind::MissingRequiredArgument
            | ErrorKind::MissingSubcommand
            | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    ) && let Some(line) = usage
    {
        return format!("Try: {line}  (or `{prefix} --help`)");
    }
    usage_hint(prefix)
}

/// Parses the process arguments. `--help`/`--version` print and give
/// `Err(EXIT_OK)`; a usage error gives `Err(EXIT_ERROR)` after reporting the
/// contract error object (machine modes) or ANSI-free `error:`/`hint:` lines
/// (text mode) with a self-healing `Try: ...` hint.
#[allow(dead_code)]
pub fn parse<P: clap::Parser>() -> Result<P, u8> {
    parse_with(|_, _| None)
}

/// Like [`parse`], allowing the caller to supply a domain-specific recovery
/// hint (given the clap error and matched subcommand prefix) before falling
/// back to [`clap_usage_hint`].
pub fn parse_with<P: clap::Parser>(suggest: impl Fn(&clap::Error, &str) -> Option<String>) -> Result<P, u8> {
    P::try_parse().map_err(|e| {
        if !e.use_stderr() {
            let _ = e.print();
            return EXIT_OK;
        }
        let mode = argv_mode();
        let args: Vec<String> = std::env::args_os().map(|a| a.to_string_lossy().into_owned()).collect();
        let prefix = subcommand_prefix(&P::command(), &args);
        let hint = suggest(&e, &prefix).unwrap_or_else(|| clap_usage_hint(&e, &prefix));
        CliError::new("usage", Kind::Usage, usage_message(&e))
            .hint(hint)
            .report(mode)
    })
}

/// What a command produced; rendered according to the [`Mode`] by
/// [`Response::print`].
#[derive(Debug, Default)]
pub struct Response {
    data: Value,
    summary: String,
    human: String,
    ids: Option<Vec<String>>,
    count: Option<usize>,
    short: Option<CliError>,
}

/// `{"ok":true,"data","summary"}`, in this key order.
#[derive(Serialize)]
struct Envelope<'a> {
    ok: bool,
    data: &'a Value,
    summary: &'a str,
}

impl Response {
    /// `data` (anything `Serialize`; `null` if it cannot be serialized) and
    /// the one-line `summary`, which is also the text-mode output unless
    /// [`Response::human`] gives more.
    pub fn new(data: impl Serialize, summary: impl Into<String>) -> Self {
        Self {
            data: serde_json::to_value(data).unwrap_or(Value::Null),
            summary: summary.into(),
            ..Default::default()
        }
    }

    /// Text for [`Mode::Human`] (when the summary alone is not enough).
    pub fn human(mut self, text: impl Into<String>) -> Self {
        self.human = text.into();
        self
    }

    /// The ids for `--ids-only`, one per line. Without them `--ids-only`
    /// prints `data` with a note on stderr.
    pub fn ids(mut self, ids: Vec<String>) -> Self {
        self.ids = Some(ids);
        self
    }

    /// The number `--count` prints. Without it: the number of ids if set,
    /// else the length of an array `data`, 0 for `null`, 1 for anything else.
    pub fn count(mut self, n: usize) -> Self {
        self.count = Some(n);
        self
    }

    /// What a command that produced its result didn't get done: the result
    /// still goes to stdout, this goes to stderr as any failure does, and
    /// the command exits 1.
    pub fn fell_short(mut self, failure: CliError) -> Self {
        self.short = Some(failure);
        self
    }

    /// The data, for a command built from another's result.
    pub fn data(&self) -> &Value {
        &self.data
    }

    /// The text-mode output, for a command built from another's result.
    pub fn text(&self) -> &str {
        if self.human.trim().is_empty() {
            &self.summary
        } else {
            &self.human
        }
    }

    fn envelope(&self) -> Envelope<'_> {
        Envelope {
            ok: true,
            data: &self.data,
            summary: &self.summary,
        }
    }

    fn number(&self) -> usize {
        if let Some(n) = self.count {
            return n;
        }
        match (&self.ids, &self.data) {
            (Some(ids), _) => ids.len(),
            (None, Value::Array(a)) => a.len(),
            (None, Value::Null) => 0,
            _ => 1,
        }
    }

    /// What goes to stdout in `mode`, and a note for stderr if any.
    fn render(&self, mode: Mode) -> (String, Option<&'static str>) {
        let text = match mode {
            Mode::Json => pretty(&self.envelope()),
            Mode::Quiet => pretty(&self.data),
            Mode::Count => self.number().to_string(),
            Mode::Ids => match &self.ids {
                Some(ids) => ids
                    .iter()
                    .map(|id| terminal_safe(id).replace(['\n', '\t'], " "))
                    .collect::<Vec<_>>()
                    .join("\n"),
                None => {
                    return (
                        pretty(&self.data),
                        Some("note: this command has no ids to list; printing its result instead"),
                    );
                }
            },
            Mode::Human => terminal_safe(self.text()),
        };
        (text, None)
    }

    /// Writes the result to stdout in `mode` and returns the exit code: 0,
    /// or 1 after what it [fell short](Response::fell_short) of.
    pub fn print(&self, mode: Mode) -> u8 {
        let (text, note) = self.render(mode);
        if let Some(note) = note {
            eprintln!("{note}");
        }
        write_line(&text);
        match &self.short {
            Some(failure) => failure.report(mode),
            None => EXIT_OK,
        }
    }
}

/// `{"ok":false,"error":{…}}`, in this key order.
#[derive(Serialize)]
struct ErrorEnvelope<'a> {
    ok: bool,
    error: ErrorBody<'a>,
}

/// `{"code","kind","message","hint"?}`, in this key order.
#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    kind: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<&'a str>,
}

/// A failure, rendered according to the [`Mode`] on stderr: the contract
/// error object for a machine, `error:`/`hint:` lines for a person. Put the
/// remediation in the hint, not the message. It is a `std::error::Error`, so
/// it travels inside an `anyhow::Error` until the command returns.
#[derive(Debug, Clone)]
pub struct CliError {
    pub code: String,
    pub message: String,
    pub hint: Option<String>,
    pub kind: Kind,
}

impl CliError {
    pub fn new(code: &str, kind: Kind, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            hint: None,
            kind,
        }
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    fn envelope(&self) -> ErrorEnvelope<'_> {
        ErrorEnvelope {
            ok: false,
            error: ErrorBody {
                code: &self.code,
                kind: self.kind.as_str(),
                message: &self.message,
                hint: self.hint.as_deref(),
            },
        }
    }

    /// The text-mode lines: `error: …` and maybe `hint: …`.
    fn text(&self) -> String {
        let mut msg = format!("error: {}", self.message);
        if let Some(h) = &self.hint {
            msg.push_str(&format!("\nhint: {h}"));
        }
        terminal_safe(&msg)
    }

    /// Prints the error on stderr and returns the exit code, 1. For a
    /// machine (or when `OMACLOUD_ERROR_FORMAT=json` is set by a PTY host like
    /// the desktop app) it is the error object on one line, the last on stderr,
    /// after any warning logged before it: a reader takes the last line.
    pub fn report(&self, mode: Mode) -> u8 {
        let json_err = mode.is_machine() || std::env::var_os("OMACLOUD_ERROR_FORMAT").is_some_and(|v| v == "json");
        if json_err {
            eprintln!("{}", self.json());
        } else {
            eprintln!("{}", self.text());
        }
        EXIT_ERROR
    }

    /// The error object, on one line.
    fn json(&self) -> String {
        compact(&self.envelope())
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

/// JSON, pretty-printed, with the DEL and C1 controls escaped (terminals act
/// on C1 codes, and strings can carry device names another computer chose).
pub fn pretty<T: Serialize + ?Sized>(v: &T) -> String {
    json_safe(&serde_json::to_string_pretty(v).unwrap_or_default())
}

/// [`pretty`], on one line.
pub fn compact<T: Serialize + ?Sized>(v: &T) -> String {
    json_safe(&serde_json::to_string(v).unwrap_or_default())
}

/// Escapes U+007F–U+009F as `\u00XX`. They only occur inside JSON strings, so
/// the JSON is unchanged.
pub fn json_safe(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if ('\u{7f}'..='\u{9f}').contains(&c) {
            out.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// Text safe for a terminal: every control character except newline and tab
/// becomes `?`, so a device name cannot drive the terminal.
pub fn terminal_safe(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                '?'
            } else {
                c
            }
        })
        .collect()
}

fn write_line(text: &str) {
    if !text.is_empty() {
        // a closed pipe (`… | head`) ends quietly
        let _ = writeln!(std::io::stdout(), "{text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn flags(names: &[&str]) -> Flags {
        mode_of(names.iter().map(|s| s.to_string()))
    }

    #[test]
    fn mode_resolves_flags_by_precedence_then_the_tty() {
        let m = |names: &[&str], tty| flags(names).resolve(tty);
        assert_eq!(m(&[], true), Mode::Human);
        assert_eq!(m(&[], false), Mode::Json);
        assert_eq!(m(&["--json"], true), Mode::Json);
        assert_eq!(m(&["--styled"], false), Mode::Human);
        assert_eq!(m(&["--quiet"], true), Mode::Quiet);
        assert_eq!(m(&["--ids-only"], true), Mode::Ids);
        assert_eq!(m(&["--count"], true), Mode::Count);
        // combinations: ids-only > count > quiet > json > styled
        assert_eq!(m(&["--json", "--ids-only", "--count", "--quiet"], false), Mode::Ids);
        assert_eq!(m(&["--count", "--quiet", "--json"], false), Mode::Count);
        assert_eq!(m(&["--json", "--quiet"], false), Mode::Quiet);
        assert_eq!(m(&["--styled", "--json"], true), Mode::Json);
        // nothing after `--` is a flag
        assert_eq!(m(&["--", "--json"], true), Mode::Human);
        assert_eq!(m(&["devices", "--quiet", "--", "--count"], true), Mode::Quiet);
    }

    #[test]
    fn envelope_is_ok_data_summary_in_order() {
        let r = Response::new(json!({ "z": 1 }), "2 things");
        let s = compact(&r.envelope());
        assert_eq!(s, r#"{"ok":true,"data":{"z":1},"summary":"2 things"}"#);
        let (out, note) = r.render(Mode::Json);
        assert!(note.is_none());
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["data"]["z"], 1);
        assert!(out.trim_start().starts_with("{\n  \"ok\": true,"), "{out}");
    }

    #[test]
    fn error_is_ok_error_code_message_hint_in_order() {
        let e = CliError::new("no_device", Kind::NotFound, "no such device").hint("list the devices");
        assert_eq!(
            e.json(),
            r#"{"ok":false,"error":{"code":"no_device","kind":"not_found","message":"no such device","hint":"list the devices"}}"#
        );
        let e = CliError::new("usage", Kind::Usage, "bad");
        assert_eq!(
            e.json(),
            r#"{"ok":false,"error":{"code":"usage","kind":"usage","message":"bad"}}"#
        );
        assert_eq!(e.text(), "error: bad");
        let e = CliError::new("x", Kind::Error, "a\u{1b}[2Jb").hint("do \u{9b}this");
        assert_eq!(e.text(), "error: a?[2Jb\nhint: do ?this");
    }

    #[test]
    fn count_override_then_ids_then_array_length() {
        assert_eq!(Response::new(json!({ "a": 1 }), "").ids(vec!["x".into()]).number(), 1);
        assert_eq!(Response::new(json!([1, 2, 3]), "").number(), 3);
        assert_eq!(Response::new(Value::Null, "").number(), 0);
        assert_eq!(Response::new(json!({ "a": 1 }), "").number(), 1);
        let r = Response::new(json!({ "points": [1, 2, 3, 4] }), "").count(4);
        assert_eq!(r.render(Mode::Count).0, "4");
        let r = Response::new(json!([1]), "").ids(vec!["a".into(), "b".into()]).count(0);
        assert_eq!(r.render(Mode::Count).0, "0");
    }

    #[test]
    fn quiet_is_data_and_human_falls_back_to_summary() {
        let r = Response::new(json!({ "a": 1 }), "one thing");
        assert_eq!(
            serde_json::from_str::<Value>(&r.render(Mode::Quiet).0).unwrap(),
            json!({ "a": 1 })
        );
        assert_eq!(r.render(Mode::Human).0, "one thing");
        let r = r.human("line 1\n\tline 2 \u{1b}[31m");
        assert_eq!(r.render(Mode::Human).0, "line 1\n\tline 2 ?[31m");
    }

    #[test]
    fn ids_are_one_per_line_and_fall_back_to_data() {
        let r = Response::new(json!([]), "").ids(vec!["a".into(), "b\nc".into(), "d\u{1b}e".into()]);
        assert_eq!(r.render(Mode::Ids), ("a\nb c\nd?e".to_string(), None));
        let (out, note) = Response::new(json!({ "k": "v" }), "").render(Mode::Ids);
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), json!({ "k": "v" }));
        assert!(note.unwrap().starts_with("note: "));
    }

    #[test]
    fn clap_messages_flatten_to_one_line() {
        let rendered = "error: the following required arguments were not provided:\n  <NAME>\n\n\
                        Usage: omacloud folders remove <NAME>\n\nFor more information, try '--help'.\n";
        assert_eq!(
            flatten_clap_message(rendered),
            "the following required arguments were not provided: <NAME>"
        );
        assert_eq!(flatten_clap_message("no prefix here"), "no prefix here");
        assert_eq!(usage_hint("omacloud"), "Try: omacloud --help");
    }

    #[test]
    fn clap_usage_hint_gives_subcommand_help_and_suggestions() {
        use clap::{CommandFactory, Parser, Subcommand};
        #[derive(Parser, Debug)]
        #[command(name = "t")]
        struct T {
            #[command(subcommand)]
            cmd: Sub,
        }
        #[derive(Subcommand, Debug)]
        enum Sub {
            Status {
                #[arg(long)]
                scope: Option<Scope>,
            },
            Add {
                name: String,
            },
        }
        #[derive(clap::ValueEnum, Clone, Copy, Debug)]
        enum Scope {
            Overview,
            Devices,
        }
        let cmd = T::command();
        let hint_for = |argv: &[&str]| {
            let args: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
            let prefix = subcommand_prefix(&cmd, &args);
            let e = T::try_parse_from(argv).unwrap_err();
            clap_usage_hint(&e, &prefix)
        };
        // Missing required argument names the exact usage + subcommand --help.
        let hint = hint_for(&["t", "add"]);
        assert!(hint.contains("Try: t add <NAME>"), "{hint}");
        assert!(hint.contains("t add --help"), "{hint}");

        // Typo on subcommand suggests the closest subcommand.
        let hint = hint_for(&["t", "statu"]);
        assert!(hint.contains("Try: t status"), "{hint}");

        // Invalid enum value lists valid values + subcommand --help.
        let hint = hint_for(&["t", "status", "--scope", "bogus"]);
        assert!(hint.contains("overview") && hint.contains("devices"), "{hint}");
        assert!(hint.contains("Try: t status --help"), "{hint}");
    }

    #[test]
    fn usage_message_from_a_real_clap_error() {
        use clap::Parser;
        #[derive(Parser, Debug)]
        #[command(name = "t")]
        struct T {
            #[command(flatten)]
            out: OutputFlags,
            name: String,
        }
        let e = T::try_parse_from(["t"]).unwrap_err();
        assert_eq!(
            usage_message(&e),
            "the following required arguments were not provided: <NAME>"
        );
        // output flags combine and repeat without a usage error
        let t = T::try_parse_from(["t", "--json", "x", "--quiet", "--quiet", "--styled", "--count"]).unwrap();
        assert_eq!(Flags::from(t.out).resolve(false), Mode::Count);
    }

    #[test]
    fn terminal_safe_keeps_newline_and_tab_only() {
        assert_eq!(terminal_safe("a\u{1b}[2J\u{7}b\u{9b}c\u{0}\n\td"), "a?[2J?b?c?\n\td");
        assert_eq!(terminal_safe("Dous’s laptop"), "Dous’s laptop");
    }

    #[test]
    fn json_output_escapes_c1_controls() {
        let v = json!({ "name": "a\u{9b}2Jb\u{7f}" });
        let out = pretty(&v);
        assert!(!out.contains('\u{9b}') && !out.contains('\u{7f}'), "{out:?}");
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), v);
    }
}
