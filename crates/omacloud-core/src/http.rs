//! Self-contained pooled blocking HTTP/1.1 client over plain TCP and system `libcurl` TLS (`crate::curl`),
//! plus URL parsing/encoding and UTC/HTTP date helpers.

use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, IoSlice, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_HEAD_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 128;
const MAX_CHUNK_LINE_BYTES: usize = 4 * 1024;
const POOL_IDLE_TTL: Duration = Duration::from_secs(45);
const POOL_MAX_IDLE: usize = 32;
const POOL_MAX_PER_HOST: usize = 16;
const MAX_REDIRECTS: usize = 5;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_USER_AGENT: &str = concat!("omacloud/", env!("CARGO_PKG_VERSION"));

/// Errors produced by [`HttpClient`].
#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("connect failed: {0}")]
    Connect(io::Error),
    #[error("request timed out: {0}")]
    Timeout(io::Error),
    #[error("HTTP I/O error: {0}")]
    Io(io::Error),
    #[error("{message}")]
    OutOfReach { host: String, message: &'static str },
}

impl HttpError {
    #[must_use]
    pub fn is_connect(&self) -> bool {
        matches!(self, Self::Connect(_))
    }

    #[must_use]
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout(_))
            || matches!(
                self,
                Self::Connect(e) | Self::Io(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)
            )
    }

    #[must_use]
    pub fn is_network(&self) -> bool {
        matches!(
            self,
            Self::Connect(_) | Self::Timeout(_) | Self::OutOfReach { .. } | Self::Io(_)
        )
    }

    #[must_use]
    pub fn is_out_of_reach(&self) -> bool {
        matches!(self, Self::OutOfReach { .. })
    }
}

fn classify_io_err(err: io::Error) -> HttpError {
    if matches!(err.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) {
        HttpError::Timeout(err)
    } else {
        HttpError::Io(err)
    }
}

// ── URL & Percent Encoding ──────────────────────────────────────────────

/// Parsed URL matching the fields Omacloud's HTTP client, OAuth flows, and MCP server check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    scheme: String,
    has_authority: bool,
    userinfo: Option<String>,
    /// Host as returned by `host_str()` (IPv6 keeps brackets `[::1]`, matching the `url` crate).
    host: Option<String>,
    /// Explicit non-default port (`None` if omitted or equal to scheme default 80/443).
    port: Option<u16>,
    path: String,
    query: Option<String>,
    fragment: Option<String>,
}

fn default_port_for(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    }
}

impl Url {
    /// Parse a URL string (`http://`, `https://`, or custom app schemes like `claude://...`).
    ///
    /// # Errors
    ///
    /// If the URL is malformed or missing a valid scheme/host.
    pub fn parse(input: &str) -> Result<Self, String> {
        let input = input.trim();
        if input.is_empty() || input.bytes().any(|b| b <= 0x1f || b == 0x7f) {
            return Err("empty or control-character URL".into());
        }
        let Some((scheme_raw, after_colon)) = input.split_once(':') else {
            return Err("URL is missing a scheme".into());
        };
        if scheme_raw.is_empty()
            || !scheme_raw.as_bytes()[0].is_ascii_alphabetic()
            || !scheme_raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return Err("invalid URL scheme".into());
        }
        let scheme = scheme_raw.to_ascii_lowercase();
        let (before_frag, fragment) = match after_colon.split_once('#') {
            Some((a, f)) => (a, Some(f.to_string())),
            None => (after_colon, None),
        };
        let (before_query, query) = match before_frag.split_once('?') {
            Some((a, q)) => (a, Some(q.to_string())),
            None => (before_frag, None),
        };
        if let Some(rest) = before_query.strip_prefix("//") {
            let (authority, path_raw) = match rest.find('/') {
                Some(idx) => (&rest[..idx], &rest[idx..]),
                None => (rest, ""),
            };
            let (userinfo, hostport) = match authority.rsplit_once('@') {
                Some((u, hp)) => (Some(u.to_string()), hp),
                None => (None, authority),
            };
            let is_http = matches!(scheme.as_str(), "http" | "https" | "ws" | "wss");
            if is_http && hostport.is_empty() {
                return Err("URL is missing a host".into());
            }
            let (host, raw_port) = if hostport.is_empty() {
                (None, None)
            } else if let Some(after_bracket) = hostport.strip_prefix('[') {
                let Some((ipv6, tail)) = after_bracket.split_once(']') else {
                    return Err("unterminated IPv6 address in URL".into());
                };
                if ipv6.is_empty() || ipv6.bytes().any(|b| b <= b' ' || b == 0x7f) {
                    return Err("invalid IPv6 host in URL".into());
                }
                let port = if tail.is_empty() {
                    None
                } else if let Some(p) = tail.strip_prefix(':') {
                    Some(p.parse::<u16>().map_err(|_| "invalid port in URL")?)
                } else {
                    return Err("invalid host in URL".into());
                };
                (Some(format!("[{}]", ipv6.to_ascii_lowercase())), port)
            } else if let Some((h, p)) = hostport.rsplit_once(':') {
                if h.is_empty() || h.bytes().any(|b| b <= b' ' || b == 0x7f) {
                    return Err("invalid host in URL".into());
                }
                let port = if p.is_empty() {
                    None
                } else {
                    Some(p.parse::<u16>().map_err(|_| "invalid port in URL")?)
                };
                (Some(h.to_ascii_lowercase()), port)
            } else {
                if hostport.bytes().any(|b| b <= b' ' || b == 0x7f) {
                    return Err("invalid host in URL".into());
                }
                (Some(hostport.to_ascii_lowercase()), None)
            };
            let port = match (raw_port, default_port_for(&scheme)) {
                (Some(p), Some(def)) if p == def => None,
                (p, _) => p,
            };
            let path = if path_raw.is_empty() && is_http {
                "/".to_string()
            } else {
                path_raw.to_string()
            };
            Ok(Self {
                scheme,
                has_authority: true,
                userinfo,
                host,
                port,
                path,
                query,
                fragment,
            })
        } else {
            if matches!(scheme.as_str(), "http" | "https") {
                return Err("HTTP(S) URL must start with http:// or https://".into());
            }
            Ok(Self {
                scheme,
                has_authority: false,
                userinfo: None,
                host: None,
                port: None,
                path: before_query.to_string(),
                query,
                fragment,
            })
        }
    }

    /// Parse `base` and append percent-encoded `params` to its query string.
    ///
    /// # Errors
    ///
    /// If `base` is not a valid URL.
    pub fn parse_with_params<'a, I>(base: &str, params: I) -> Result<String, String>
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let parsed = Self::parse(base)?;
        let mut out = String::new();
        out.push_str(&parsed.scheme);
        out.push(':');
        if parsed.has_authority {
            out.push_str("//");
            if let Some(u) = &parsed.userinfo {
                out.push_str(u);
                out.push('@');
            }
            if let Some(h) = &parsed.host {
                out.push_str(h);
            }
            if let Some(p) = parsed.port {
                let _ = write!(out, ":{p}");
            }
        }
        out.push_str(&parsed.path);
        let mut first = true;
        if let Some(existing) = &parsed.query
            && !existing.is_empty()
        {
            out.push('?');
            out.push_str(existing);
            first = false;
        }
        for (k, v) in params {
            out.push(if first { '?' } else { '&' });
            first = false;
            out.push_str(&percent_encode(k));
            out.push('=');
            out.push_str(&percent_encode(v));
        }
        if let Some(frag) = &parsed.fragment {
            out.push('#');
            out.push_str(frag);
        }
        Ok(out)
    }

    #[must_use]
    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    #[must_use]
    pub fn is_tls(&self) -> bool {
        matches!(self.scheme.as_str(), "https" | "wss")
    }

    #[must_use]
    pub fn host_str(&self) -> Option<&str> {
        self.host.as_deref()
    }

    /// Host without IPv6 brackets, suitable for `TcpStream` / `libcurl`.
    #[must_use]
    pub fn connect_host(&self) -> Option<&str> {
        self.host.as_deref().map(|h| h.trim_matches(['[', ']']))
    }

    /// Explicit non-default port, if specified.
    #[must_use]
    pub fn port(&self) -> Option<u16> {
        self.port
    }

    #[must_use]
    pub fn effective_port(&self) -> Option<u16> {
        self.port.or_else(|| default_port_for(&self.scheme))
    }

    /// HTTP `Host` header value (omits default port 80/443).
    #[must_use]
    pub fn host_header(&self) -> String {
        let h = self.host.as_deref().unwrap_or("");
        match self.port {
            Some(p) => format!("{h}:{p}"),
            None => h.to_string(),
        }
    }

    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    #[must_use]
    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }

    #[must_use]
    pub fn fragment(&self) -> Option<&str> {
        self.fragment.as_deref()
    }

    /// Request-target (`path` + optional `?query`) for HTTP/1.1 request lines.
    #[must_use]
    pub fn target(&self) -> String {
        let base = if self.path.is_empty() { "/" } else { &self.path };
        match &self.query {
            Some(q) => format!("{base}?{q}"),
            None => base.to_string(),
        }
    }

    /// Decoded query key-value pairs (`+` decoded as space, `%XX` percent-decoded).
    #[must_use]
    pub fn query_pairs(&self) -> Vec<(String, String)> {
        let Some(q) = &self.query else {
            return Vec::new();
        };
        q.split('&')
            .filter(|pair| !pair.is_empty())
            .filter_map(|pair| {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                let decode = |s: &str| percent_decode(&s.replace('+', " "));
                Some((decode(k)?, decode(v)?))
            })
            .collect()
    }
}

/// RFC 3986 percent-encoding (all bytes except unreserved `A-Za-z0-9-._~`).
#[must_use]
pub fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// RFC 3986 path-segment encoding: preserves `/` separators, encodes every other non-unreserved byte.
#[must_use]
pub fn percent_encode_path(path: &str) -> String {
    path.split('/').map(percent_encode).collect::<Vec<_>>().join("/")
}

/// Decode `%XX` sequences as UTF-8.
#[must_use]
pub fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let pair = input.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(pair, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Encode key-value pairs as `application/x-www-form-urlencoded`.
#[must_use]
pub fn form_encode(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode(k));
        out.push('=');
        out.push_str(&percent_encode(v));
    }
    out
}

// ── UTC & HTTP Date Helpers ─────────────────────────────────────────────

/// Convert Unix seconds (since 1970-01-01T00:00:00Z) to `(year, month, day, hour, minute, second)`.
#[must_use]
pub fn unix_to_ymdhms(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = (rem / 3600) as u32;
    let minute = ((rem % 3600) / 60) as u32;
    let second = (rem % 60) as u32;
    // Howard Hinnant's civil-from-days algorithm
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = y + i64::from(month <= 2);
    (year, month, day, hour, minute, second)
}

/// Convert a UTC civil date-time to Unix seconds.
#[must_use]
pub fn ymdhms_to_unix(year: i64, month: u32, day: u32, hour: u64, minute: u64, second: u64) -> Option<u64> {
    if year < 1970 || !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60
    {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400 + hour * 3600 + minute * 60 + second.min(59))
}

/// Current UTC `(year, month, day, hour, minute, second)`.
#[must_use]
pub fn utc_now_ymdhms() -> (i64, u32, u32, u32, u32, u32) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    unix_to_ymdhms(secs)
}

/// Parse an ISO-8601 UTC timestamp (`2026-11-04T00:00:00Z`, `2026-11-04T00:00:00.000Z`, or `+00:00`).
#[must_use]
pub fn parse_iso8601_utc(raw: &str) -> Option<SystemTime> {
    let s = raw.trim();
    let s = s.strip_suffix('Z').or_else(|| s.strip_suffix("+00:00"))?;
    let (date, time_raw) = s.split_once('T').or_else(|| s.split_once(' '))?;
    let time = time_raw.split('.').next()?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() {
        return None;
    }
    let mut t = time.split(':');
    let hour: u64 = t.next()?.parse().ok()?;
    let minute: u64 = t.next()?.parse().ok()?;
    let second: u64 = t.next()?.parse().ok()?;
    if t.next().is_some() {
        return None;
    }
    let secs = ymdhms_to_unix(year, month, day, hour, minute, second)?;
    Some(UNIX_EPOCH + Duration::from_secs(secs))
}

/// Parse an RFC 9110 IMF-fixdate (`Wed, 04 Nov 2026 00:00:00 GMT`) into `SystemTime`.
#[must_use]
pub fn parse_http_date(raw: &str) -> Option<SystemTime> {
    let (_, rest) = raw.trim().split_once(',')?;
    let mut parts = rest.split_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    let month: u32 = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    let tz = parts.next()?;
    if tz != "GMT" || parts.next().is_some() {
        return None;
    }
    let mut hms = time.split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let minute: u64 = hms.next()?.parse().ok()?;
    let second: u64 = hms.next()?.parse().ok()?;
    if hms.next().is_some() {
        return None;
    }
    let secs = ymdhms_to_unix(year, month, day, hour, minute, second)?;
    Some(UNIX_EPOCH + Duration::from_secs(secs))
}

/// Parse an HTTP `Retry-After` header (delta-seconds or IMF-fixdate), capped at 60 s.
#[must_use]
pub fn parse_retry_after(headers: &[(String, String)]) -> Option<Duration> {
    let raw = header_value(headers, "retry-after")?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER));
    }
    let target = parse_http_date(raw)?.duration_since(UNIX_EPOCH).ok()?.as_secs();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(target.saturating_sub(now)).min(MAX_RETRY_AFTER))
}

// ── Connection & HTTP/1.1 Wire Framing ──────────────────────────────────

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

fn has_crlf_or_nul(text: &str) -> bool {
    text.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0'))
}

fn validate_outgoing(method: &str, target: &str, host: &str, headers: &[(&str, &str)]) -> io::Result<()> {
    if method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || target.is_empty()
        || !target.starts_with('/')
        || target.bytes().any(|b| b <= b' ' || b == 0x7f)
        || host.is_empty()
        || has_crlf_or_nul(host)
        || host.bytes().any(|b| b.is_ascii_whitespace())
    {
        return Err(bad("invalid outgoing request line or host"));
    }
    for (name, value) in headers {
        if name.is_empty() || name.bytes().any(|b| b <= b' ' || b == b':' || b == 0x7f) || has_crlf_or_nul(value) {
            return Err(bad("invalid outgoing header"));
        }
    }
    Ok(())
}

enum Connection {
    Plain(TcpStream),
    Tls(crate::curl::Stream),
}

impl Connection {
    fn connect(host: &str, port: u16, tls: bool, timeout: Option<Duration>) -> io::Result<Self> {
        if tls {
            return Ok(Self::Tls(crate::curl::connect(host, port, timeout)?));
        }
        let addrs: Vec<SocketAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
            vec![SocketAddr::new(ip, port)]
        } else {
            (host, port).to_socket_addrs()?.collect()
        };
        let mut last = io::Error::new(io::ErrorKind::HostUnreachable, format!("{host}: no address"));
        let mut connected = None;
        for addr in addrs {
            let res = match timeout {
                Some(t) => TcpStream::connect_timeout(&addr, t),
                None => TcpStream::connect(addr),
            };
            match res {
                Ok(s) => {
                    connected = Some(s);
                    break;
                }
                Err(e) => last = e,
            }
        }
        let stream = connected.ok_or(last)?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
        Ok(Self::Plain(stream))
    }

    fn socket(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            Self::Tls(s) => s.socket(),
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.set_read_timeout(timeout),
            Self::Tls(s) => {
                s.set_read_timeout(timeout);
                Ok(())
            }
        }
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.set_write_timeout(timeout),
            Self::Tls(s) => {
                s.set_write_timeout(timeout);
                Ok(())
            }
        }
    }
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

fn read_line_bounded<R: Read>(
    reader: &mut BufReader<R>,
    out: &mut Vec<u8>,
    max: usize,
    label: &str,
) -> io::Result<usize> {
    let mut added = 0;
    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if available.is_empty() {
            return Ok(added);
        }
        let (take, done) = match available.iter().position(|&b| b == b'\n') {
            Some(at) => (at + 1, true),
            None => (available.len(), false),
        };
        if out.len() + take > max {
            return Err(bad(label));
        }
        out.extend_from_slice(&available[..take]);
        reader.consume(take);
        added += take;
        if done {
            return Ok(added);
        }
    }
}

fn read_head<R: Read>(reader: &mut BufReader<R>) -> io::Result<Vec<u8>> {
    let mut head = Vec::new();
    loop {
        let before = head.len();
        if read_line_bounded(reader, &mut head, MAX_HEAD_BYTES, "response head too large")? == 0 {
            if before == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before response",
                ));
            }
            return Err(bad("connection closed mid-head"));
        }
        let line = &head[before..];
        if line == b"\r\n" || line == b"\n" {
            return Ok(head);
        }
    }
}

struct ResponseHead {
    is_http11: bool,
    status: u16,
    headers: Vec<(String, String)>,
}

fn parse_response_head(head: &[u8]) -> io::Result<ResponseHead> {
    let text = std::str::from_utf8(head).map_err(|_| bad("non-UTF-8 response head"))?;
    let mut lines = text.split('\n');
    let status_line = lines
        .next()
        .ok_or_else(|| bad("empty response"))?
        .trim_end_matches('\r');
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    let is_http11 = match version {
        "HTTP/1.1" => true,
        "HTTP/1.0" => false,
        _ => return Err(bad("malformed HTTP status line")),
    };
    let status_str = parts.next().ok_or_else(|| bad("missing HTTP status code"))?;
    if status_str.len() != 3 || !status_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad("invalid HTTP status code"));
    }
    let status: u16 = status_str.parse().map_err(|_| bad("invalid HTTP status code"))?;

    let mut headers = Vec::new();
    for raw in lines {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(bad("too many response headers"));
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(bad("malformed HTTP header"));
        };
        let name = name.trim();
        if name.is_empty() {
            return Err(bad("empty HTTP header name"));
        }
        headers.push((name.to_ascii_lowercase(), val.trim().to_string()));
    }
    Ok(ResponseHead {
        is_http11,
        status,
        headers,
    })
}

#[must_use]
pub fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn connection_has(headers: &[(String, String)], token: &str) -> bool {
    headers
        .iter()
        .filter(|(k, _)| k == "connection")
        .flat_map(|(_, v)| v.split(','))
        .any(|part| part.trim().eq_ignore_ascii_case(token))
}

#[derive(Debug)]
enum Framing {
    Length(u64),
    Chunked { left: u64, done: bool },
    UntilClose,
}

fn determine_framing(method: &str, status: u16, headers: &[(String, String)]) -> io::Result<Framing> {
    if method == "HEAD" || (100..200).contains(&status) || status == 204 || status == 304 {
        return Ok(Framing::Length(0));
    }
    if header_value(headers, "transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        return Ok(Framing::Chunked { left: 0, done: false });
    }
    let mut content_length: Option<u64> = None;
    for (k, v) in headers {
        if k == "content-length" {
            let parsed = v.trim().parse::<u64>().map_err(|_| bad("bad content-length"))?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(bad("conflicting content-length headers"));
            }
            content_length = Some(parsed);
        }
    }
    match content_length {
        Some(len) => Ok(Framing::Length(len)),
        None => Ok(Framing::UntilClose),
    }
}

fn write_both(stream: &mut TcpStream, mut head: &[u8], mut body: &[u8]) -> io::Result<()> {
    while !head.is_empty() || !body.is_empty() {
        let written = if head.is_empty() {
            stream.write(body)
        } else if body.is_empty() {
            stream.write(head)
        } else {
            stream.write_vectored(&[IoSlice::new(head), IoSlice::new(body)])
        };
        match written {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write request")),
            Ok(n) => {
                if n >= head.len() {
                    body = &body[n - head.len()..];
                    head = &[];
                } else {
                    head = &head[n..];
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn write_request(conn: &mut Connection, head: &[u8], body: Option<&[u8]>) -> io::Result<()> {
    match (conn, body) {
        (Connection::Plain(s), Some(b)) => write_both(s, head, b),
        (Connection::Plain(s), None) => s.write_all(head),
        (Connection::Tls(tls), Some(b)) if b.len() <= 16_384 => {
            let mut combined = Vec::with_capacity(head.len() + b.len());
            combined.extend_from_slice(head);
            combined.extend_from_slice(b);
            tls.write_all(&combined)
        }
        (Connection::Tls(tls), Some(b)) => {
            tls.write_all(head)?;
            tls.write_all(b)
        }
        (Connection::Tls(tls), None) => tls.write_all(head),
    }
}

fn pooled_conn_alive(reader: &BufReader<Connection>) -> bool {
    if !reader.buffer().is_empty() {
        return false;
    }
    let fd = reader.get_ref().socket().as_raw_fd();
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN | libc::POLLRDHUP,
        revents: 0,
    };
    // SAFETY: `fd` is owned by `reader` for the duration of this non-blocking poll.
    let ready = unsafe { libc::poll(&raw mut pfd, 1, 0) };
    if ready == 0 {
        return true;
    }
    if ready < 0 || pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL | libc::POLLRDHUP) != 0 {
        return false;
    }
    if pfd.revents & libc::POLLIN != 0 {
        let mut byte = [0u8; 1];
        // SAFETY: non-blocking peek of one byte.
        let n = unsafe { libc::recv(fd, byte.as_mut_ptr().cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
        if n == 0 {
            return false;
        }
        if n > 0 {
            return matches!(reader.get_ref(), Connection::Tls(_));
        }
        return io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock;
    }
    true
}

fn is_stale_reuse_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
    )
}

/// Whether retrying a request on a fresh socket after a stale keep-alive
/// disconnect cannot double-apply side effects or turn a committed create-only
/// write (`PUT` with `If-None-Match: *`) into a false conflict.
fn is_idempotent_for_reuse_retry(method: &str, headers: &[(&str, &str)]) -> bool {
    match method {
        "GET" | "HEAD" | "OPTIONS" => true,
        "PUT" | "DELETE" => !headers.iter().any(|(k, _)| {
            k.eq_ignore_ascii_case("if-none-match")
                || k.eq_ignore_ascii_case("if-match")
                || k.eq_ignore_ascii_case("if-unmodified-since")
                || k.eq_ignore_ascii_case("if-modified-since")
        }),
        _ => false,
    }
}

// ── Connection Pool ─────────────────────────────────────────────────────

#[derive(Clone, PartialEq, Eq)]
struct PoolKey {
    host: String,
    port: u16,
    tls: bool,
}

struct IdleConn {
    key: PoolKey,
    at: Instant,
    reader: BufReader<Connection>,
}

#[derive(Default)]
struct Pool {
    idle: Mutex<Vec<IdleConn>>,
}

impl Pool {
    fn take(&self, key: &PoolKey) -> Option<BufReader<Connection>> {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        idle.retain(|c| c.at.elapsed() < POOL_IDLE_TTL && pooled_conn_alive(&c.reader));
        idle.iter()
            .rposition(|c| c.key == *key)
            .map(|idx| idle.remove(idx).reader)
    }

    fn put(&self, key: PoolKey, reader: BufReader<Connection>) {
        if !pooled_conn_alive(&reader) {
            return;
        }
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        idle.retain(|c| c.at.elapsed() < POOL_IDLE_TTL && pooled_conn_alive(&c.reader));
        let per_host = idle.iter().filter(|c| c.key == key).count();
        if per_host >= POOL_MAX_PER_HOST
            && let Some(pos) = idle.iter().position(|c| c.key == key)
        {
            _ = idle.remove(pos);
        }
        if idle.len() >= POOL_MAX_IDLE {
            _ = idle.remove(0);
        }
        idle.push(IdleConn {
            key,
            at: Instant::now(),
            reader,
        });
    }
}

// ── Responses ───────────────────────────────────────────────────────────

/// Completed HTTP response with buffered body.
#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        header_value(&self.headers, name)
    }

    #[must_use]
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    #[must_use]
    pub fn text_lossy(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Streaming HTTP response: headers and status are available immediately before reading the body.
/// Dropping before EOF closes the connection instead of draining or returning it to the pool.
pub struct StreamingResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    reader: Option<BufReader<Connection>>,
    framing: Framing,
    reusable: bool,
    pool: Arc<Pool>,
    key: PoolKey,
    peer_addr: Option<SocketAddr>,
    deadline: Instant,
}

impl StreamingResponse {
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        header_value(&self.headers, name)
    }

    #[must_use]
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Remote socket address that served this response, when available.
    #[must_use]
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer_addr
    }

    fn return_to_pool(&mut self) {
        if let Some(reader) = self.reader.take()
            && self.reusable
        {
            self.pool.put(self.key.clone(), reader);
        }
    }

    /// Read the complete body up to `max_bytes`, returning the connection to the pool when reusable.
    ///
    /// # Errors
    ///
    /// If reading fails, times out, or exceeds `max_bytes`.
    pub fn into_bytes(mut self, max_bytes: u64) -> Result<Vec<u8>, HttpError> {
        if let Framing::Length(n) = self.framing {
            if n > max_bytes {
                return Err(HttpError::Io(bad("response body exceeds size limit")));
            }
            if n == 0 {
                self.return_to_pool();
                return Ok(Vec::new());
            }
        }
        let mut out = match self.framing {
            Framing::Length(n) => Vec::with_capacity(usize::try_from(n).unwrap_or(0).min(64 * 1024)),
            _ => Vec::new(),
        };
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = self.read(&mut buf).map_err(classify_io_err)?;
            if n == 0 {
                break;
            }
            if (out.len() as u64) + (n as u64) > max_bytes {
                return Err(HttpError::Io(bad("response body exceeds size limit")));
            }
            out.extend_from_slice(&buf[..n]);
        }
        Ok(out)
    }

    /// Read the complete body into a [`HttpResponse`] up to `max_bytes`.
    ///
    /// # Errors
    ///
    /// If reading fails, times out, or exceeds `max_bytes`.
    pub fn into_response(self, max_bytes: u64) -> Result<HttpResponse, HttpError> {
        let status = self.status;
        let headers = self.headers.clone();
        let body = self.into_bytes(max_bytes)?;
        Ok(HttpResponse { status, headers, body })
    }
}

impl Read for StreamingResponse {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let Some(reader) = self.reader.as_mut() else {
            return Ok(0);
        };
        let remaining = self
            .deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "request timed out"))?;
        let _ = reader.get_ref().set_read_timeout(Some(remaining));

        match &mut self.framing {
            Framing::Length(left) => {
                if *left == 0 {
                    self.return_to_pool();
                    return Ok(0);
                }
                let want = buf.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
                let n = reader.read(&mut buf[..want])?;
                if n == 0 {
                    self.reader = None;
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "response body ended early",
                    ));
                }
                *left -= n as u64;
                if *left == 0 {
                    self.return_to_pool();
                }
                Ok(n)
            }
            Framing::UntilClose => {
                let n = reader.read(buf)?;
                if n == 0 {
                    self.reader = None;
                }
                Ok(n)
            }
            Framing::Chunked { left, done } => {
                if *done {
                    self.return_to_pool();
                    return Ok(0);
                }
                if *left == 0 {
                    let mut line = Vec::new();
                    if read_line_bounded(reader, &mut line, MAX_CHUNK_LINE_BYTES, "bad chunk size")? == 0 {
                        self.reader = None;
                        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "chunk size missing"));
                    }
                    let text = std::str::from_utf8(&line).map_err(|_| bad("bad chunk size"))?;
                    let hex = text.trim().split(';').next().unwrap_or("");
                    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                        self.reader = None;
                        return Err(bad("bad chunk size"));
                    }
                    let size = u64::from_str_radix(hex, 16).map_err(|_| bad("bad chunk size"))?;
                    if size == 0 {
                        let mut trailers = Vec::new();
                        loop {
                            let before = trailers.len();
                            if read_line_bounded(reader, &mut trailers, MAX_HEAD_BYTES, "trailers too large")? == 0 {
                                break;
                            }
                            let l = &trailers[before..];
                            if l == b"\r\n" || l == b"\n" {
                                break;
                            }
                        }
                        *done = true;
                        self.return_to_pool();
                        return Ok(0);
                    }
                    *left = size;
                }
                let want = buf.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
                let n = reader.read(&mut buf[..want])?;
                if n == 0 {
                    self.reader = None;
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "chunk ended early"));
                }
                *left -= n as u64;
                if *left == 0 {
                    let mut crlf = [0u8; 2];
                    reader.read_exact(&mut crlf)?;
                    if crlf != *b"\r\n" {
                        self.reader = None;
                        return Err(bad("bad chunk terminator"));
                    }
                }
                Ok(n)
            }
        }
    }
}

// ── Client ──────────────────────────────────────────────────────────────

/// Pooled keep-alive blocking HTTP/1.1 client. Cheap to clone (`Arc` pool).
#[derive(Clone)]
pub struct HttpClient {
    pool: Arc<Pool>,
    connect_timeout: Duration,
    default_timeout: Duration,
    user_agent: String,
    follow_redirects: bool,
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient")
            .field("connect_timeout", &self.connect_timeout)
            .field("default_timeout", &self.default_timeout)
            .field("follow_redirects", &self.follow_redirects)
            .finish_non_exhaustive()
    }
}

impl HttpClient {
    #[must_use]
    pub fn new(default_timeout: Duration) -> Self {
        Self::with_timeouts(DEFAULT_CONNECT_TIMEOUT, default_timeout)
    }

    #[must_use]
    pub fn with_timeouts(connect_timeout: Duration, default_timeout: Duration) -> Self {
        Self {
            pool: Arc::new(Pool::default()),
            connect_timeout,
            default_timeout,
            user_agent: DEFAULT_USER_AGENT.to_string(),
            follow_redirects: true,
        }
    }

    /// Return a client that returns HTTP 3xx responses directly without following redirects.
    #[must_use]
    pub fn without_redirects(mut self) -> Self {
        self.follow_redirects = false;
        self
    }

    /// Send an HTTP request and return a streaming response (headers parsed, body unread).
    /// Follows up to 5 HTTP 3xx redirects unless disabled via [`Self::without_redirects`].
    ///
    /// # Errors
    ///
    /// If URL parsing, connecting, sending, or reading response headers fails or times out.
    pub fn send_stream(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Option<Duration>,
    ) -> Result<StreamingResponse, HttpError> {
        let total_timeout = timeout.unwrap_or(self.default_timeout);
        let deadline = Instant::now() + total_timeout;
        let mut cur_method = method.to_string();
        let mut cur_url = url.to_string();
        let mut cur_body = body;
        let mut strip_auth = false;
        let max_redirects = if self.follow_redirects { MAX_REDIRECTS } else { 0 };

        for redirect in 0..=max_redirects {
            let parsed = Url::parse(&cur_url).map_err(HttpError::InvalidUrl)?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(HttpError::InvalidUrl("URL must start with https:// or http://".into()));
            }
            if parsed.userinfo.is_some() {
                return Err(HttpError::InvalidUrl("URL userinfo is not supported".into()));
            }
            let filtered: Vec<(&str, &str)> = headers
                .iter()
                .copied()
                .filter(|(k, _)| !strip_auth || !k.eq_ignore_ascii_case("authorization"))
                .filter(|(k, _)| cur_body.is_some() || !k.eq_ignore_ascii_case("content-type"))
                .collect();
            let resp = self.send_once(&cur_method, &parsed, &filtered, cur_body, deadline)?;
            let status = resp.status;
            let is_redirect = matches!(status, 301 | 302 | 303 | 307 | 308);
            if !is_redirect || redirect == max_redirects {
                return Ok(resp);
            }
            let Some(location) = resp.header("location").map(str::to_string) else {
                return Ok(resp);
            };
            // Drain small redirect body (if any) so keep-alive connection stays reusable, otherwise drop.
            let _ = resp.into_bytes(64 * 1024);
            let next_url = resolve_redirect(&parsed, &location)?;
            let next_parsed = Url::parse(&next_url).map_err(HttpError::InvalidUrl)?;
            if (
                next_parsed.is_tls(),
                next_parsed.host_str(),
                next_parsed.effective_port(),
            ) != (parsed.is_tls(), parsed.host_str(), parsed.effective_port())
            {
                strip_auth = true;
            }
            match status {
                303 => {
                    if cur_method != "GET" && cur_method != "HEAD" {
                        cur_method = "GET".into();
                        cur_body = None;
                    }
                }
                301 | 302 if cur_method == "POST" => {
                    cur_method = "GET".into();
                    cur_body = None;
                }
                _ => {}
            }
            cur_url = next_url;
        }
        Err(HttpError::Io(bad("too many redirects")))
    }

    /// Send an HTTP request and read the full body up to `max_bytes`.
    ///
    /// # Errors
    ///
    /// If sending, receiving, or reading the response fails.
    pub fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Option<Duration>,
        max_bytes: u64,
    ) -> Result<HttpResponse, HttpError> {
        self.send_stream(method, url, headers, body, timeout)?
            .into_response(max_bytes)
    }

    fn send_once(
        &self,
        method: &str,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        deadline: Instant,
    ) -> Result<StreamingResponse, HttpError> {
        let connect_host = url
            .connect_host()
            .ok_or_else(|| HttpError::InvalidUrl("URL is missing a host".into()))?;
        let port = url
            .effective_port()
            .ok_or_else(|| HttpError::InvalidUrl("URL is missing a port".into()))?;
        let host_header = url.host_header();
        let target = url.target();
        validate_outgoing(method, &target, &host_header, headers).map_err(HttpError::Io)?;

        let has_ua = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("user-agent"));
        let has_cl = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-length"));

        let mut head = format!("{method} {target} HTTP/1.1\r\nhost: {host_header}\r\nconnection: keep-alive\r\n");
        if !has_ua {
            let _ = write!(head, "user-agent: {}\r\n", self.user_agent);
        }
        for (name, value) in headers {
            if !name.eq_ignore_ascii_case("host") && !name.eq_ignore_ascii_case("connection") {
                let _ = write!(head, "{name}: {value}\r\n");
            }
        }
        if !has_cl {
            if let Some(b) = body {
                let _ = write!(head, "content-length: {}\r\n", b.len());
            } else if matches!(method, "POST" | "PUT" | "PATCH") {
                head.push_str("content-length: 0\r\n");
            }
        }
        head.push_str("\r\n");

        let key = PoolKey {
            host: connect_host.to_string(),
            port,
            tls: url.is_tls(),
        };
        let retryable_reuse = is_idempotent_for_reuse_retry(method, headers);

        let mut attempt = 0;
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| HttpError::Timeout(io::Error::new(io::ErrorKind::TimedOut, "request timed out")))?;
            let (mut reader, reused) = match self.pool.take(&key) {
                Some(existing) => (existing, true),
                None => {
                    let conn_timeout = remaining.min(self.connect_timeout);
                    let conn =
                        Connection::connect(connect_host, port, url.is_tls(), Some(conn_timeout)).map_err(|e| {
                            if e.kind() == io::ErrorKind::TimedOut {
                                HttpError::Timeout(e)
                            } else {
                                HttpError::Connect(e)
                            }
                        })?;
                    (BufReader::new(conn), false)
                }
            };
            let _ = reader.get_ref().set_read_timeout(Some(remaining));
            let _ = reader.get_ref().set_write_timeout(Some(remaining));

            let send_and_head = write_request(reader.get_mut(), head.as_bytes(), body).and_then(|()| {
                loop {
                    let raw = read_head(&mut reader)?;
                    let parsed = parse_response_head(&raw)?;
                    if (100..200).contains(&parsed.status) && parsed.status != 101 {
                        continue;
                    }
                    return Ok(parsed);
                }
            });

            let ResponseHead {
                is_http11,
                status,
                headers: resp_headers,
            } = match send_and_head {
                Ok(parsed) => parsed,
                Err(err) if reused && attempt == 0 && retryable_reuse && is_stale_reuse_error(&err) => {
                    attempt += 1;
                    continue;
                }
                Err(err) => return Err(classify_io_err(err)),
            };

            let peer_addr = reader.get_ref().socket().peer_addr().ok();
            let framing = determine_framing(method, status, &resp_headers).map_err(HttpError::Io)?;
            let peer_closes = if is_http11 {
                connection_has(&resp_headers, "close")
            } else {
                !connection_has(&resp_headers, "keep-alive")
            };
            let reusable = !peer_closes && !matches!(framing, Framing::UntilClose);
            let reader = if matches!(framing, Framing::Length(0)) {
                if reusable {
                    self.pool.put(key.clone(), reader);
                }
                None
            } else {
                Some(reader)
            };

            return Ok(StreamingResponse {
                status,
                headers: resp_headers,
                reader,
                framing,
                reusable,
                pool: Arc::clone(&self.pool),
                key,
                peer_addr,
                deadline,
            });
        }
    }
}

fn resolve_redirect(base: &Url, location: &str) -> Result<String, HttpError> {
    let loc = location.trim();
    if loc.starts_with("https://") || loc.starts_with("http://") {
        return Ok(loc.to_string());
    }
    let scheme = base.scheme();
    if let Some(rest) = loc.strip_prefix("//") {
        return Ok(format!("{scheme}://{rest}"));
    }
    if loc.starts_with('/') {
        return Ok(format!("{scheme}://{}{loc}", base.host_header()));
    }
    let base_path = base.path();
    let prefix = match base_path.rfind('/') {
        Some(idx) => &base_path[..=idx],
        None => "/",
    };
    Ok(format!("{scheme}://{}{prefix}{loc}", base.host_header()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn url_parsing_matches_http_ipv6_and_custom_schemes() {
        let u = Url::parse("https://example.com:443/a/b?k=v#frag").unwrap();
        assert_eq!(u.scheme(), "https");
        assert_eq!(u.host_str(), Some("example.com"));
        assert_eq!(u.port(), None);
        assert_eq!(u.effective_port(), Some(443));
        assert_eq!(u.host_header(), "example.com");
        assert_eq!(u.path(), "/a/b");
        assert_eq!(u.query(), Some("k=v"));
        assert_eq!(u.fragment(), Some("frag"));

        let v6 = Url::parse("http://[::1]:8080/cb?code=abc&state=x+y").unwrap();
        assert_eq!(v6.host_str(), Some("[::1]"));
        assert_eq!(v6.connect_host(), Some("::1"));
        assert_eq!(v6.port(), Some(8080));
        assert_eq!(v6.host_header(), "[::1]:8080");
        assert_eq!(
            v6.query_pairs(),
            vec![("code".into(), "abc".into()), ("state".into(), "x y".into())]
        );

        let custom = Url::parse("claude://callback/oauth").unwrap();
        assert_eq!(custom.scheme(), "claude");
        assert_eq!(custom.host_str(), Some("callback"));
        assert_eq!(custom.path(), "/oauth");

        let bare_custom = Url::parse("cursor:callback").unwrap();
        assert_eq!(bare_custom.scheme(), "cursor");
        assert_eq!(bare_custom.host_str(), None);
    }

    #[test]
    fn url_with_params_encodes_properly() {
        let built = Url::parse_with_params(
            "https://www.googleapis.com/drive/v3/files",
            [("q", "name = 'O\\'Brien'"), ("pageSize", "1000")],
        )
        .unwrap();
        assert_eq!(
            built,
            "https://www.googleapis.com/drive/v3/files?q=name%20%3D%20%27O%5C%27Brien%27&pageSize=1000"
        );
    }

    #[test]
    fn date_parsing_round_trips() {
        let t1 = parse_iso8601_utc("2026-11-04T00:00:00.000Z").unwrap();
        let t2 = parse_http_date("Wed, 04 Nov 2026 00:00:00 GMT").unwrap();
        assert_eq!(t1, t2);
        let secs = t1.duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(unix_to_ymdhms(secs), (2026, 11, 4, 0, 0, 0));
    }

    #[test]
    fn keep_alive_pool_reuses_connection_and_handles_chunked() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            for body in [
                b"4\r\nping\r\n0\r\n\r\n".as_slice(),
                b"4\r\npong\r\n0\r\n\r\n".as_slice(),
            ] {
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 {
                    if line == "\r\n" {
                        break;
                    }
                    line.clear();
                }
                writer
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                    .unwrap();
                writer.write_all(body).unwrap();
                writer.flush().unwrap();
            }
        });

        let client = HttpClient::new(Duration::from_secs(5));
        let r1 = client
            .request("GET", &format!("http://{addr}/1"), &[], None, None, 1024)
            .unwrap();
        let r2 = client
            .request("GET", &format!("http://{addr}/2"), &[], None, None, 1024)
            .unwrap();
        assert_eq!(r1.body, b"ping");
        assert_eq!(r2.body, b"pong");
        assert_eq!(accepts.load(Ordering::SeqCst), 1);
        handle.join().unwrap();
    }

    #[test]
    fn without_redirects_returns_3xx_without_contacting_target() {
        let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        target_listener.set_nonblocking(true).unwrap();

        let redirect_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let redirect_addr = redirect_listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = redirect_listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 {
                if line == "\r\n" {
                    break;
                }
                line.clear();
            }
            let reply = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(reply.as_bytes()).unwrap();
            stream.flush().unwrap();
        });

        let client = HttpClient::new(Duration::from_secs(5)).without_redirects();
        let resp = client
            .send_stream("GET", &format!("http://{redirect_addr}/meta"), &[], None, None)
            .unwrap();
        assert_eq!(resp.status, 302);
        assert_eq!(resp.peer_addr(), Some(redirect_addr));
        assert_eq!(
            resp.header("location"),
            Some(format!("http://{target_addr}/secret").as_str())
        );
        assert!(
            matches!(target_listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock),
            "redirect target must never be contacted when redirects are disabled"
        );
        handle.join().unwrap();
    }

    fn read_one_request(reader: &mut BufReader<TcpStream>) -> bool {
        let mut cl = 0usize;
        let mut any = false;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return any,
                Ok(_) => {
                    any = true;
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        cl = v.trim().parse().unwrap_or(0);
                    }
                }
            }
        }
        if cl > 0 {
            let mut body = vec![0u8; cl];
            let _ = reader.read_exact(&mut body);
        }
        true
    }

    #[test]
    fn stale_keep_alive_retries_only_idempotent_requests() {
        // Helper: warms one keep-alive socket with a GET, then reads the next request on
        // that reused socket and closes it without answering. Returns how many times the
        // second logical request was received across connections.
        let run_case =
            |method: &'static str, headers: &'static [(&'static str, &'static str)], body: Option<&'static [u8]>| {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                let second_hits = Arc::new(AtomicUsize::new(0));
                let hits_srv = Arc::clone(&second_hits);
                listener.set_nonblocking(false).unwrap();
                let handle = std::thread::spawn(move || {
                    // Connection 1: answer warmup GET with keep-alive, then read the reused
                    // request and drop the socket without replying (simulating post-commit close).
                    let (stream, _) = listener.accept().unwrap();
                    let mut writer = stream.try_clone().unwrap();
                    let mut reader = BufReader::new(stream);
                    assert!(read_one_request(&mut reader));
                    writer
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .unwrap();
                    writer.flush().unwrap();
                    if read_one_request(&mut reader) {
                        hits_srv.fetch_add(1, Ordering::SeqCst);
                    }
                    drop(writer);
                    drop(reader);

                    // Connection 2: accept a retry if the client opens one.
                    let _ = listener.set_nonblocking(true);
                    let start = Instant::now();
                    while start.elapsed() < Duration::from_millis(200) {
                        match listener.accept() {
                            Ok((stream2, _)) => {
                                let mut writer2 = stream2.try_clone().unwrap();
                                let mut reader2 = BufReader::new(stream2);
                                if read_one_request(&mut reader2) {
                                    hits_srv.fetch_add(1, Ordering::SeqCst);
                                    writer2
                                        .write_all(
                                            b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nretried",
                                        )
                                        .unwrap();
                                    writer2.flush().unwrap();
                                }
                                break;
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                });

                let client = HttpClient::new(Duration::from_secs(5));
                let warm = client
                    .request("GET", &format!("http://{addr}/warm"), &[], None, None, 1024)
                    .unwrap();
                assert_eq!(warm.body, b"ok");
                let res = client.request(method, &format!("http://{addr}/op"), headers, body, None, 1024);
                handle.join().unwrap();
                (res, second_hits.load(Ordering::SeqCst))
            };

        // Idempotent GET and unconditional PUT retry once on stale keep-alive EOF.
        let (get_res, get_hits) = run_case("GET", &[], None);
        assert_eq!(get_res.unwrap().body, b"retried");
        assert_eq!(get_hits, 2);

        let (put_res, put_hits) = run_case("PUT", &[], Some(b"data"));
        assert_eq!(put_res.unwrap().body, b"retried");
        assert_eq!(put_hits, 2);

        // Conditional create-only PUT (If-None-Match: *) and POST MUST NOT retry.
        let (cas_res, cas_hits) = run_case("PUT", &[("if-none-match", "*")], Some(b"head"));
        assert!(cas_res.is_err(), "create-only PUT must fail instead of retrying");
        assert_eq!(cas_hits, 1);

        let (post_res, post_hits) = run_case("POST", &[], Some(b"upload"));
        assert!(post_res.is_err(), "POST must fail instead of retrying");
        assert_eq!(post_hits, 1);
    }

    #[test]
    fn http10_closes_by_default_so_subsequent_post_opens_fresh_connection() {
        use std::io::Write as _;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for reply in ["first", "second"] {
                let (stream, _) = listener.accept().unwrap();
                let mut writer = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                assert!(read_one_request(&mut reader));
                writer
                    .write_all(format!("HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{reply}", reply.len()).as_bytes())
                    .unwrap();
                writer.flush().unwrap();
                // Delay socket close slightly so a naive pool would have seen it alive on put().
                std::thread::sleep(Duration::from_millis(15));
            }
        });

        let client = HttpClient::new(Duration::from_secs(5));
        let first = client
            .request("GET", &format!("http://{addr}/one"), &[], None, None, 1024)
            .unwrap();
        assert_eq!(first.body, b"first");
        let second = client
            .request("POST", &format!("http://{addr}/two"), &[], Some(b"body"), None, 1024)
            .unwrap();
        assert_eq!(second.body, b"second");
        handle.join().unwrap();
    }
}
