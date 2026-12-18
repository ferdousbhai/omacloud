//! Pure-Rust NetworkManager D-Bus client for read-only Wi-Fi queries.
//!
//! Speaks D-Bus 1.0 over the Linux system bus Unix socket (`EXTERNAL` SASL auth)
//! with zero C libraries or extra crate dependencies (preserving `scripts/check-links.sh`).
//! Replaces `3 + N` `nmcli` subprocess forks in `Wifi::ready`/`saved`/`active`;
//! callers fall back to `nmcli` if the system bus is unavailable.

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};

use crate::wifi::{Saved, build_saved};

const NM_DEST: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const NM_SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
const NM_SETTINGS_IFACE: &str = "org.freedesktop.NetworkManager.Settings";
const NM_CONN_IFACE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const NM_ACTIVE_IFACE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const DBUS_DEST: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_IFACE: &str = "org.freedesktop.DBus";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;

const HDR_PATH: u8 = 1;
const HDR_INTERFACE: u8 = 2;
const HDR_MEMBER: u8 = 3;
const HDR_ERROR_NAME: u8 = 4;
const HDR_REPLY_SERIAL: u8 = 5;
const HDR_DESTINATION: u8 = 6;
const HDR_SIGNATURE: u8 = 8;

const MAX_HEADER_FIELDS: usize = 1024 * 1024;
const MAX_BODY_LEN: usize = 16 * 1024 * 1024;
const MAX_SIG_DEPTH: usize = 64;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// A D-Bus `ERROR` reply returned by the bus or service.
#[derive(Debug, Clone)]
struct DbusError {
    name: String,
    message: String,
}

impl std::fmt::Display for DbusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            write!(f, "D-Bus error {}", self.name)
        } else {
            write!(f, "D-Bus error {}: {}", self.name, self.message)
        }
    }
}

impl std::error::Error for DbusError {}

#[derive(Debug, Clone, PartialEq)]
enum DbusVal {
    Byte(u8),
    Bool(bool),
    I16(i16),
    U16(u16),
    I32(i32),
    U32(u32),
    I64(i64),
    U64(u64),
    F64(f64),
    Str(String),
    Bytes(Vec<u8>),
    Array(Vec<DbusVal>),
    Dict(Vec<(DbusVal, DbusVal)>),
    Struct(Vec<DbusVal>),
    Variant(Box<DbusVal>),
}

impl DbusVal {
    fn unwrap_variant(&self) -> &Self {
        match self {
            Self::Variant(inner) => inner.unwrap_variant(),
            other => other,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self.unwrap_variant() {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self.unwrap_variant() {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self.unwrap_variant() {
            Self::I16(v) => Some(i64::from(*v)),
            Self::U16(v) => Some(i64::from(*v)),
            Self::I32(v) => Some(i64::from(*v)),
            Self::U32(v) => Some(i64::from(*v)),
            Self::I64(v) => Some(*v),
            Self::U64(v) => i64::try_from(*v).ok(),
            _ => None,
        }
    }

    fn as_bytes(&self) -> Option<&[u8]> {
        match self.unwrap_variant() {
            Self::Bytes(b) => Some(b.as_slice()),
            _ => None,
        }
    }

    fn as_dict(&self) -> Option<&[(DbusVal, DbusVal)]> {
        match self.unwrap_variant() {
            Self::Dict(d) => Some(d.as_slice()),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[DbusVal]> {
        match self.unwrap_variant() {
            Self::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }
}

/// Resolve the system D-Bus Unix socket path.
fn system_bus_path() -> Result<PathBuf> {
    if let Ok(addr) = std::env::var("DBUS_SYSTEM_BUS_ADDRESS") {
        for part in addr.split(';') {
            let Some(rest) = part.strip_prefix("unix:") else {
                continue;
            };
            for kv in rest.split(',') {
                if let Some(raw) = kv.strip_prefix("path=") {
                    let decoded = percent_decode(raw)?;
                    if !decoded.is_empty() {
                        return Ok(PathBuf::from(decoded));
                    }
                }
            }
        }
        bail!("unsupported DBUS_SYSTEM_BUS_ADDRESS");
    }
    for candidate in ["/run/dbus/system_bus_socket", "/var/run/dbus/system_bus_socket"] {
        let p = Path::new(candidate);
        if p.exists() {
            return Ok(p.to_path_buf());
        }
    }
    bail!("system D-Bus socket not found")
}

fn percent_decode(s: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                bail!("malformed percent escape in D-Bus address");
            }
            let hex_str = std::str::from_utf8(&bytes[i + 1..i + 3])?;
            out.push(u8::from_str_radix(hex_str, 16)?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(String::from_utf8(out)?)
}

struct CallReply {
    le: bool,
    sig: String,
    body: Vec<u8>,
}

struct Connection {
    stream: BufReader<UnixStream>,
    next_serial: u32,
}

impl Connection {
    fn connect_system() -> Result<Self> {
        let path = system_bus_path()?;
        Self::connect_path(&path)
    }

    fn connect_path(path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(path).with_context(|| format!("connecting to {}", path.display()))?;
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        let mut conn = Self {
            stream: BufReader::new(stream),
            next_serial: 1,
        };
        conn.auth_external()?;
        _ = conn.call(DBUS_DEST, DBUS_PATH, DBUS_IFACE, "Hello", "", &[])?;
        Ok(conn)
    }

    fn auth_external(&mut self) -> Result<()> {
        // SAFETY: geteuid is always safe to call and has no failure modes.
        let uid = unsafe { libc::geteuid() };
        let uid_hex = hex::encode(uid.to_string().as_bytes());
        let w = self.stream.get_mut();
        w.write_all(b"\0")?;
        w.write_all(format!("AUTH EXTERNAL {uid_hex}\r\n").as_bytes())?;
        w.flush()?;

        let mut line = String::new();
        let n = self.stream.by_ref().take(4096).read_line(&mut line)?;
        if n == 0 || !line.starts_with("OK ") {
            bail!("D-Bus EXTERNAL auth failed");
        }
        let w = self.stream.get_mut();
        w.write_all(b"BEGIN\r\n")?;
        w.flush()?;
        Ok(())
    }

    fn call(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        body_sig: &str,
        body: &[u8],
    ) -> Result<Result<CallReply, DbusError>> {
        let serial = self.next_serial;
        self.next_serial = self.next_serial.checked_add(1).unwrap_or(1);
        let msg = encode_method_call(serial, dest, path, iface, member, body_sig, body);
        {
            let w = self.stream.get_mut();
            w.write_all(&msg)?;
            w.flush()?;
        }
        loop {
            let reply = read_message(&mut self.stream)?;
            if reply.reply_serial != Some(serial) {
                continue;
            }
            match reply.msg_type {
                MSG_METHOD_RETURN => {
                    return Ok(Ok(CallReply {
                        le: reply.little_endian,
                        sig: reply.signature,
                        body: reply.body,
                    }));
                }
                MSG_ERROR => {
                    let message = if reply.signature.starts_with('s') {
                        DbusReader::new(&reply.body, reply.little_endian)
                            .read_string()
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    return Ok(Err(DbusError {
                        name: reply
                            .error_name
                            .unwrap_or_else(|| "org.freedesktop.DBus.Error.Failed".into()),
                        message,
                    }));
                }
                _ => continue,
            }
        }
    }
}

struct WireMessage {
    little_endian: bool,
    msg_type: u8,
    reply_serial: Option<u32>,
    error_name: Option<String>,
    signature: String,
    body: Vec<u8>,
}

fn align_up(pos: usize, align: usize) -> usize {
    if align <= 1 {
        pos
    } else {
        (pos + align - 1) & !(align - 1)
    }
}

fn pad_to(buf: &mut Vec<u8>, align: usize) {
    let target = align_up(buf.len(), align);
    buf.resize(target, 0);
}

fn write_dbus_str(buf: &mut Vec<u8>, s: &str) {
    pad_to(buf, 4);
    buf.extend_from_slice(&(u32::try_from(s.len()).expect("str len")).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
}

fn write_dbus_sig(buf: &mut Vec<u8>, s: &str) {
    buf.push(u8::try_from(s.len()).expect("sig len"));
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
}

fn write_header_field(fields: &mut Vec<u8>, code: u8, sig: &str, value: &str) {
    pad_to(fields, 8);
    fields.push(code);
    write_dbus_sig(fields, sig);
    if sig == "g" {
        write_dbus_sig(fields, value);
    } else {
        write_dbus_str(fields, value);
    }
}

fn encode_method_call(
    serial: u32,
    dest: &str,
    path: &str,
    iface: &str,
    member: &str,
    body_sig: &str,
    body: &[u8],
) -> Vec<u8> {
    let mut fields = Vec::with_capacity(128);
    write_header_field(&mut fields, HDR_PATH, "o", path);
    write_header_field(&mut fields, HDR_INTERFACE, "s", iface);
    write_header_field(&mut fields, HDR_MEMBER, "s", member);
    write_header_field(&mut fields, HDR_DESTINATION, "s", dest);
    if !body_sig.is_empty() {
        write_header_field(&mut fields, HDR_SIGNATURE, "g", body_sig);
    }

    let mut out = Vec::with_capacity(16 + align_up(fields.len(), 8) + body.len());
    out.push(b'l');
    out.push(MSG_METHOD_CALL);
    out.push(0);
    out.push(1);
    out.extend_from_slice(&(u32::try_from(body.len()).expect("body len")).to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&(u32::try_from(fields.len()).expect("fields len")).to_le_bytes());
    out.extend_from_slice(&fields);
    pad_to(&mut out, 8);
    out.extend_from_slice(body);
    out
}

fn read_u32_raw(bytes: &[u8], le: bool) -> u32 {
    let arr: [u8; 4] = bytes.try_into().expect("4 bytes");
    if le {
        u32::from_le_bytes(arr)
    } else {
        u32::from_be_bytes(arr)
    }
}

fn read_message(r: &mut impl Read) -> Result<WireMessage> {
    let mut fixed = [0u8; 16];
    r.read_exact(&mut fixed)?;
    let little_endian = match fixed[0] {
        b'l' => true,
        b'B' => false,
        other => bail!("invalid D-Bus endian byte {other}"),
    };
    let msg_type = fixed[1];
    if fixed[3] != 1 {
        bail!("unsupported D-Bus protocol version {}", fixed[3]);
    }
    let body_len = usize::try_from(read_u32_raw(&fixed[4..8], little_endian))?;
    let fields_len = usize::try_from(read_u32_raw(&fixed[12..16], little_endian))?;
    if fields_len > MAX_HEADER_FIELDS || body_len > MAX_BODY_LEN {
        bail!("D-Bus message exceeds size limit");
    }
    let padded_fields = align_up(fields_len, 8);
    let mut fields_buf = vec![0u8; padded_fields];
    r.read_exact(&mut fields_buf)?;
    let mut body = vec![0u8; body_len];
    r.read_exact(&mut body)?;

    let mut reply_serial = None;
    let mut error_name = None;
    let mut signature = String::new();

    let mut reader = DbusReader::new(&fields_buf[..fields_len], little_endian);
    while reader.pos < reader.data.len() {
        reader.align(8)?;
        let code = reader.read_u8()?;
        let val = reader.read_variant(0)?;
        match code {
            HDR_REPLY_SERIAL => {
                if let DbusVal::U32(s) = val.unwrap_variant() {
                    reply_serial = Some(*s);
                }
            }
            HDR_ERROR_NAME => {
                if let Some(s) = val.as_str() {
                    error_name = Some(s.to_string());
                }
            }
            HDR_SIGNATURE => {
                if let Some(s) = val.as_str() {
                    signature = s.to_string();
                }
            }
            _ => {}
        }
    }

    Ok(WireMessage {
        little_endian,
        msg_type,
        reply_serial,
        error_name,
        signature,
        body,
    })
}

struct DbusReader<'a> {
    data: &'a [u8],
    pos: usize,
    le: bool,
}

impl<'a> DbusReader<'a> {
    fn new(data: &'a [u8], le: bool) -> Self {
        Self { data, pos: 0, le }
    }

    fn align(&mut self, n: usize) -> Result<()> {
        let next = align_up(self.pos, n);
        if next > self.data.len() {
            bail!("unexpected EOF aligning D-Bus stream");
        }
        self.pos = next;
        Ok(())
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| anyhow!("D-Bus offset overflow"))?;
        if end > self.data.len() {
            bail!("unexpected EOF reading D-Bus stream");
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16> {
        self.align(2)?;
        let b: [u8; 2] = self.take(2)?.try_into().expect("2 bytes");
        Ok(if self.le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    }

    fn read_i16(&mut self) -> Result<i16> {
        self.align(2)?;
        let b: [u8; 2] = self.take(2)?.try_into().expect("2 bytes");
        Ok(if self.le {
            i16::from_le_bytes(b)
        } else {
            i16::from_be_bytes(b)
        })
    }

    fn read_u32(&mut self) -> Result<u32> {
        self.align(4)?;
        let b = self.take(4)?;
        Ok(read_u32_raw(b, self.le))
    }

    fn read_i32(&mut self) -> Result<i32> {
        self.align(4)?;
        let b: [u8; 4] = self.take(4)?.try_into().expect("4 bytes");
        Ok(if self.le {
            i32::from_le_bytes(b)
        } else {
            i32::from_be_bytes(b)
        })
    }

    fn read_u64(&mut self) -> Result<u64> {
        self.align(8)?;
        let b: [u8; 8] = self.take(8)?.try_into().expect("8 bytes");
        Ok(if self.le {
            u64::from_le_bytes(b)
        } else {
            u64::from_be_bytes(b)
        })
    }

    fn read_i64(&mut self) -> Result<i64> {
        self.align(8)?;
        let b: [u8; 8] = self.take(8)?.try_into().expect("8 bytes");
        Ok(if self.le {
            i64::from_le_bytes(b)
        } else {
            i64::from_be_bytes(b)
        })
    }

    fn read_f64(&mut self) -> Result<f64> {
        self.align(8)?;
        let b: [u8; 8] = self.take(8)?.try_into().expect("8 bytes");
        Ok(if self.le {
            f64::from_le_bytes(b)
        } else {
            f64::from_be_bytes(b)
        })
    }

    fn read_string(&mut self) -> Result<String> {
        let len = usize::try_from(self.read_u32()?)?;
        let bytes = self.take(len)?;
        let nul = self.read_u8()?;
        if nul != 0 {
            bail!("missing NUL terminator in D-Bus string");
        }
        Ok(std::str::from_utf8(bytes)?.to_string())
    }

    fn read_sig(&mut self) -> Result<String> {
        let len = usize::from(self.read_u8()?);
        let bytes = self.take(len)?;
        let nul = self.read_u8()?;
        if nul != 0 {
            bail!("missing NUL terminator in D-Bus signature");
        }
        Ok(std::str::from_utf8(bytes)?.to_string())
    }

    fn read_variant(&mut self, depth: usize) -> Result<DbusVal> {
        if depth > MAX_SIG_DEPTH {
            bail!("D-Bus variant nesting too deep");
        }
        let sig = self.read_sig()?;
        let (first, rest) = split_single_type(sig.as_bytes(), depth)?;
        if !rest.is_empty() {
            bail!("D-Bus variant must contain a single complete type");
        }
        let inner = self.read_value(first, depth + 1)?;
        Ok(DbusVal::Variant(Box::new(inner)))
    }

    fn read_value(&mut self, sig: &[u8], depth: usize) -> Result<DbusVal> {
        if depth > MAX_SIG_DEPTH || sig.is_empty() {
            bail!("invalid D-Bus type signature");
        }
        match sig[0] {
            b'y' => Ok(DbusVal::Byte(self.read_u8()?)),
            b'b' => Ok(DbusVal::Bool(self.read_u32()? != 0)),
            b'n' => Ok(DbusVal::I16(self.read_i16()?)),
            b'q' => Ok(DbusVal::U16(self.read_u16()?)),
            b'i' => Ok(DbusVal::I32(self.read_i32()?)),
            b'u' | b'h' => Ok(DbusVal::U32(self.read_u32()?)),
            b'x' => Ok(DbusVal::I64(self.read_i64()?)),
            b't' => Ok(DbusVal::U64(self.read_u64()?)),
            b'd' => Ok(DbusVal::F64(self.read_f64()?)),
            b's' | b'o' => Ok(DbusVal::Str(self.read_string()?)),
            b'g' => Ok(DbusVal::Str(self.read_sig()?)),
            b'v' => self.read_variant(depth + 1),
            b'a' => {
                let elem_sig = &sig[1..];
                if elem_sig.is_empty() {
                    bail!("empty D-Bus array element type");
                }
                let byte_len = usize::try_from(self.read_u32()?)?;
                let elem_align = type_alignment(elem_sig);
                self.align(elem_align)?;
                let end = self
                    .pos
                    .checked_add(byte_len)
                    .ok_or_else(|| anyhow!("D-Bus array overflow"))?;
                if end > self.data.len() {
                    bail!("D-Bus array exceeds message bounds");
                }
                if elem_sig == b"y" {
                    let bytes = self.take(byte_len)?.to_vec();
                    return Ok(DbusVal::Bytes(bytes));
                }
                if elem_sig[0] == b'{' {
                    let inner = &elem_sig[1..elem_sig.len() - 1];
                    let (key_sig, val_sig) = split_single_type(inner, depth + 1)?;
                    let mut entries = Vec::new();
                    while self.pos < end {
                        self.align(8)?;
                        let k = self.read_value(key_sig, depth + 1)?;
                        let v = self.read_value(val_sig, depth + 1)?;
                        entries.push((k, v));
                    }
                    if self.pos != end {
                        bail!("D-Bus dict entry overran array bounds");
                    }
                    return Ok(DbusVal::Dict(entries));
                }
                let mut items = Vec::new();
                while self.pos < end {
                    items.push(self.read_value(elem_sig, depth + 1)?);
                }
                if self.pos != end {
                    bail!("D-Bus array element overran array bounds");
                }
                Ok(DbusVal::Array(items))
            }
            b'(' => {
                self.align(8)?;
                let mut rem = &sig[1..sig.len() - 1];
                let mut fields = Vec::new();
                while !rem.is_empty() {
                    let (field_sig, rest) = split_single_type(rem, depth + 1)?;
                    fields.push(self.read_value(field_sig, depth + 1)?);
                    rem = rest;
                }
                Ok(DbusVal::Struct(fields))
            }
            other => bail!("unsupported D-Bus type byte {other}"),
        }
    }
}

fn type_alignment(sig: &[u8]) -> usize {
    match sig.first().copied() {
        Some(b'y' | b'g' | b'v') => 1,
        Some(b'n' | b'q') => 2,
        Some(b'b' | b'i' | b'u' | b'h' | b's' | b'o' | b'a') => 4,
        Some(b'x' | b't' | b'd' | b'(' | b'{') => 8,
        _ => 1,
    }
}

fn split_single_type(sig: &[u8], depth: usize) -> Result<(&[u8], &[u8])> {
    if depth > MAX_SIG_DEPTH || sig.is_empty() {
        bail!("invalid D-Bus signature");
    }
    match sig[0] {
        b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g' | b'v' | b'h' => {
            Ok((&sig[..1], &sig[1..]))
        }
        b'a' => {
            let (elem, rest) = split_single_type(&sig[1..], depth + 1)?;
            Ok((&sig[..1 + elem.len()], rest))
        }
        b'(' | b'{' => {
            let close = if sig[0] == b'(' { b')' } else { b'}' };
            let mut rem = &sig[1..];
            let mut consumed = 1usize;
            while !rem.is_empty() && rem[0] != close {
                let (part, next) = split_single_type(rem, depth + 1)?;
                consumed += part.len();
                rem = next;
            }
            if rem.first().copied() != Some(close) {
                bail!("unterminated D-Bus container signature");
            }
            consumed += 1;
            Ok((&sig[..consumed], &sig[consumed..]))
        }
        other => bail!("unknown D-Bus signature byte {other}"),
    }
}

fn parse_nested_settings(le: bool, body: &[u8], sig: &str) -> Result<BTreeMap<String, BTreeMap<String, DbusVal>>> {
    if sig != "a{sa{sv}}" {
        bail!("unexpected NetworkManager settings signature {sig:?}");
    }
    let val = DbusReader::new(body, le).read_value(b"a{sa{sv}}", 0)?;
    let mut out = BTreeMap::new();
    for (sec_k, sec_v) in val.as_dict().unwrap_or_default() {
        let Some(sec_name) = sec_k.as_str() else {
            continue;
        };
        let mut inner = BTreeMap::new();
        for (k, v) in sec_v.as_dict().unwrap_or_default() {
            if let Some(key) = k.as_str() {
                _ = inner.insert(key.to_string(), v.clone());
            }
        }
        _ = out.insert(sec_name.to_string(), inner);
    }
    Ok(out)
}

fn parse_string_dict(le: bool, body: &[u8], sig: &str) -> Result<BTreeMap<String, String>> {
    if sig != "a{ss}" {
        bail!("unexpected D-Bus string dict signature {sig:?}");
    }
    let val = DbusReader::new(body, le).read_value(b"a{ss}", 0)?;
    let mut out = BTreeMap::new();
    for (k, v) in val.as_dict().unwrap_or_default() {
        if let (Some(ks), Some(vs)) = (k.as_str(), v.as_str()) {
            _ = out.insert(ks.to_string(), vs.to_string());
        }
    }
    Ok(out)
}

fn is_service_missing(err: &DbusError) -> bool {
    matches!(
        err.name.as_str(),
        "org.freedesktop.DBus.Error.ServiceUnknown" | "org.freedesktop.DBus.Error.NameHasNoOwner"
    )
}

/// Check NetworkManager reachability and modify permissions over D-Bus.
///
/// Returns `Err(_)` only on D-Bus transport/protocol failure (caller falls back to `nmcli`).
/// Returns `Ok(Ok(()))` when ready, or `Ok(Err(reason))` for an authoritative user-facing reason.
pub(crate) fn ready() -> Result<Result<(), String>> {
    let mut conn = Connection::connect_system()?;
    ready_on(&mut conn)
}

fn ready_on(conn: &mut Connection) -> Result<Result<(), String>> {
    match conn.call(NM_DEST, NM_PATH, NM_DEST, "GetPermissions", "", &[])? {
        Ok(r) => {
            let perms = parse_string_dict(r.le, &r.body, &r.sig)?;
            let yes = |p: &str| perms.get(p).is_some_and(|v| v == "yes");
            if yes("org.freedesktop.NetworkManager.settings.modify.system")
                || yes("org.freedesktop.NetworkManager.settings.modify.own")
            {
                Ok(Ok(()))
            } else {
                Ok(Err(
                    "NetworkManager doesn't let this user change saved networks without a password".into(),
                ))
            }
        }
        Err(err) if is_service_missing(&err) => {
            let mut body = Vec::new();
            write_dbus_str(&mut body, "net.connman.iwd");
            let iwd = conn
                .call(DBUS_DEST, DBUS_PATH, DBUS_IFACE, "NameHasOwner", "s", &body)
                .ok()
                .and_then(Result::ok)
                .and_then(|r| {
                    (r.sig == "b")
                        .then(|| DbusReader::new(&r.body, r.le).read_value(b"b", 0).ok())
                        .flatten()
                        .and_then(|v| v.as_bool())
                })
                .unwrap_or(false);
            Ok(Err(if iwd {
                "Wi-Fi here is managed by iwd, whose saved networks only root can read (/var/lib/iwd)".into()
            } else {
                "NetworkManager isn't running".into()
            }))
        }
        Err(err) => Err(err.into()),
    }
}

/// Read all saved Wi-Fi connections and their readable WPA/SAE keys over D-Bus.
pub(crate) fn saved() -> Result<Vec<Saved>> {
    let mut conn = Connection::connect_system()?;
    saved_on(&mut conn)
}

fn saved_on(conn: &mut Connection) -> Result<Vec<Saved>> {
    let r = conn.call(NM_DEST, NM_SETTINGS_PATH, NM_SETTINGS_IFACE, "ListConnections", "", &[])??;
    if r.sig != "ao" {
        bail!("unexpected ListConnections signature {:?}", r.sig);
    }
    let val = DbusReader::new(&r.body, r.le).read_value(b"ao", 0)?;
    let paths: Vec<String> = val
        .as_array()
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();

    let mut out = Vec::new();
    for path in paths {
        let s = match conn.call(NM_DEST, &path, NM_CONN_IFACE, "GetSettings", "", &[])? {
            Ok(ok) => ok,
            // A connection deleted between ListConnections and GetSettings.
            Err(err) if err.name.ends_with("UnknownObject") || err.name.ends_with("UnknownMethod") => continue,
            Err(err) => return Err(err.into()),
        };
        let settings = parse_nested_settings(s.le, &s.body, &s.sig)?;
        let Some(conn_sec) = settings.get("connection") else {
            continue;
        };
        if conn_sec.get("type").and_then(DbusVal::as_str) != Some("802-11-wireless") {
            continue;
        }
        let uuid = conn_sec.get("uuid").and_then(DbusVal::as_str).unwrap_or_default();
        let name = conn_sec.get("id").and_then(DbusVal::as_str).unwrap_or_default();
        let autoconnect = conn_sec.get("autoconnect").and_then(DbusVal::as_bool).unwrap_or(true);
        let priority = conn_sec
            .get("autoconnect-priority")
            .and_then(DbusVal::as_i64)
            .unwrap_or(0);

        let wifi = settings.get("802-11-wireless");
        let ssid = wifi
            .and_then(|w| w.get("ssid"))
            .and_then(DbusVal::as_bytes)
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        let mode = wifi
            .and_then(|w| w.get("mode"))
            .and_then(DbusVal::as_str)
            .unwrap_or_default();
        let hidden = wifi
            .and_then(|w| w.get("hidden"))
            .and_then(DbusVal::as_bool)
            .unwrap_or(false);

        let sec = settings.get("802-11-wireless-security");
        let mgmt = sec
            .and_then(|w| w.get("key-mgmt"))
            .and_then(DbusVal::as_str)
            .unwrap_or_default();
        let mut psk = sec
            .and_then(|w| w.get("psk"))
            .and_then(DbusVal::as_str)
            .unwrap_or_default()
            .to_string();

        if matches!(mgmt, "wpa-psk" | "sae")
            && psk.is_empty()
            && !ssid.is_empty()
            && (mode.is_empty() || mode == "infrastructure")
        {
            let mut req = Vec::new();
            write_dbus_str(&mut req, "802-11-wireless-security");
            if let Ok(Ok(sec_r)) = conn.call(NM_DEST, &path, NM_CONN_IFACE, "GetSecrets", "s", &req)
                && let Ok(secrets) = parse_nested_settings(sec_r.le, &sec_r.body, &sec_r.sig)
                && let Some(found) = secrets
                    .get("802-11-wireless-security")
                    .and_then(|m| m.get("psk"))
                    .and_then(DbusVal::as_str)
            {
                psk = found.to_string();
            }
        }

        out.push(build_saved(
            uuid,
            name,
            &ssid,
            mode,
            mgmt,
            &psk,
            hidden,
            autoconnect,
            priority,
        ));
    }
    Ok(out)
}

/// Read UUIDs of currently active NetworkManager connections over D-Bus.
pub(crate) fn active() -> Result<Vec<String>> {
    let mut conn = Connection::connect_system()?;
    active_on(&mut conn)
}

fn active_on(conn: &mut Connection) -> Result<Vec<String>> {
    let mut req = Vec::new();
    write_dbus_str(&mut req, NM_DEST);
    write_dbus_str(&mut req, "ActiveConnections");
    let r = conn.call(NM_DEST, NM_PATH, PROPS_IFACE, "Get", "ss", &req)??;
    if r.sig != "v" {
        bail!("unexpected ActiveConnections property signature {:?}", r.sig);
    }
    let val = DbusReader::new(&r.body, r.le).read_variant(0)?;
    let paths: Vec<String> = val
        .as_array()
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();

    let mut uuids = Vec::with_capacity(paths.len());
    for path in paths {
        let mut prop_req = Vec::new();
        write_dbus_str(&mut prop_req, NM_ACTIVE_IFACE);
        write_dbus_str(&mut prop_req, "Uuid");
        if let Ok(Ok(p)) = conn.call(NM_DEST, &path, PROPS_IFACE, "Get", "ss", &prop_req)
            && p.sig == "v"
            && let Ok(v) = DbusReader::new(&p.body, p.le).read_variant(0)
            && let Some(uuid) = v.as_str()
        {
            uuids.push(uuid.to_string());
        }
    }
    Ok(uuids)
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use super::*;

    fn encode_reply(reply_serial: u32, body_sig: &str, body: &[u8]) -> Vec<u8> {
        let mut fields = Vec::new();
        // HDR_REPLY_SERIAL (5) -> variant "u"
        pad_to(&mut fields, 8);
        fields.push(HDR_REPLY_SERIAL);
        write_dbus_sig(&mut fields, "u");
        pad_to(&mut fields, 4);
        fields.extend_from_slice(&reply_serial.to_le_bytes());
        if !body_sig.is_empty() {
            write_header_field(&mut fields, HDR_SIGNATURE, "g", body_sig);
        }
        let mut out = vec![b'l', MSG_METHOD_RETURN, 0, 1];
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&(reply_serial + 100).to_le_bytes());
        out.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        out.extend_from_slice(&fields);
        pad_to(&mut out, 8);
        out.extend_from_slice(body);
        out
    }

    fn encode_error(reply_serial: u32, name: &str, msg: &str) -> Vec<u8> {
        let mut body = Vec::new();
        write_dbus_str(&mut body, msg);
        let mut fields = Vec::new();
        pad_to(&mut fields, 8);
        fields.push(HDR_REPLY_SERIAL);
        write_dbus_sig(&mut fields, "u");
        pad_to(&mut fields, 4);
        fields.extend_from_slice(&reply_serial.to_le_bytes());
        write_header_field(&mut fields, HDR_ERROR_NAME, "s", name);
        write_header_field(&mut fields, HDR_SIGNATURE, "g", "s");
        let mut out = vec![b'l', MSG_ERROR, 0, 1];
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&(reply_serial + 100).to_le_bytes());
        out.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        out.extend_from_slice(&fields);
        pad_to(&mut out, 8);
        out.extend_from_slice(&body);
        out
    }

    fn write_array(buf: &mut Vec<u8>, elem_align: usize, f: impl FnOnce(&mut Vec<u8>)) {
        pad_to(buf, 4);
        let len_pos = buf.len();
        buf.extend_from_slice(&0u32.to_le_bytes());
        pad_to(buf, elem_align);
        let start = buf.len();
        f(buf);
        let byte_len = (buf.len() - start) as u32;
        buf[len_pos..len_pos + 4].copy_from_slice(&byte_len.to_le_bytes());
    }

    fn write_sv_str(buf: &mut Vec<u8>, k: &str, v: &str) {
        pad_to(buf, 8);
        write_dbus_str(buf, k);
        write_dbus_sig(buf, "s");
        write_dbus_str(buf, v);
    }

    fn write_sv_bool(buf: &mut Vec<u8>, k: &str, v: bool) {
        pad_to(buf, 8);
        write_dbus_str(buf, k);
        write_dbus_sig(buf, "b");
        pad_to(buf, 4);
        buf.extend_from_slice(&(u32::from(v)).to_le_bytes());
    }

    fn write_sv_i32(buf: &mut Vec<u8>, k: &str, v: i32) {
        pad_to(buf, 8);
        write_dbus_str(buf, k);
        write_dbus_sig(buf, "i");
        pad_to(buf, 4);
        buf.extend_from_slice(&v.to_le_bytes());
    }

    fn write_sv_bytes(buf: &mut Vec<u8>, k: &str, v: &[u8]) {
        pad_to(buf, 8);
        write_dbus_str(buf, k);
        write_dbus_sig(buf, "ay");
        write_array(buf, 1, |b| b.extend_from_slice(v));
    }

    fn read_client_call(r: &mut impl Read) -> (u32, String, String, Vec<u8>) {
        let mut fixed = [0u8; 16];
        r.read_exact(&mut fixed).unwrap();
        let body_len = read_u32_raw(&fixed[4..8], true) as usize;
        let serial = read_u32_raw(&fixed[8..12], true);
        let fields_len = read_u32_raw(&fixed[12..16], true) as usize;
        let mut fields = vec![0u8; align_up(fields_len, 8)];
        r.read_exact(&mut fields).unwrap();
        let mut body = vec![0u8; body_len];
        r.read_exact(&mut body).unwrap();
        let mut path = String::new();
        let mut member = String::new();
        let mut rd = DbusReader::new(&fields[..fields_len], true);
        while rd.pos < rd.data.len() {
            rd.align(8).unwrap();
            let code = rd.read_u8().unwrap();
            let val = rd.read_variant(0).unwrap();
            if code == HDR_PATH {
                path = val.as_str().unwrap().to_string();
            } else if code == HDR_MEMBER {
                member = val.as_str().unwrap().to_string();
            }
        }
        (serial, path, member, body)
    }

    #[test]
    fn mock_dbus_reads_permissions_saved_and_active() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("system_bus_socket");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // SASL EXTERNAL handshake
            let mut nul = [0u8; 1];
            stream.read_exact(&mut nul).unwrap();
            assert_eq!(nul[0], 0);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut auth = String::new();
            reader.read_line(&mut auth).unwrap();
            assert!(auth.starts_with("AUTH EXTERNAL "));
            stream.write_all(b"OK 12345678\r\n").unwrap();
            let mut begin = String::new();
            reader.read_line(&mut begin).unwrap();
            assert_eq!(begin, "BEGIN\r\n");

            // 1. Hello
            let (serial, _, member, _) = read_client_call(&mut reader);
            assert_eq!(member, "Hello");
            let mut hello_body = Vec::new();
            write_dbus_str(&mut hello_body, ":1.42");
            stream.write_all(&encode_reply(serial, "s", &hello_body)).unwrap();

            // 2. GetPermissions
            let (serial, _, member, _) = read_client_call(&mut reader);
            assert_eq!(member, "GetPermissions");
            let mut perms = Vec::new();
            write_array(&mut perms, 8, |b| {
                pad_to(b, 8);
                write_dbus_str(b, "org.freedesktop.NetworkManager.settings.modify.system");
                write_dbus_str(b, "yes");
            });
            stream.write_all(&encode_reply(serial, "a{ss}", &perms)).unwrap();

            // 3. ListConnections
            let (serial, _, member, _) = read_client_call(&mut reader);
            assert_eq!(member, "ListConnections");
            let mut conns = Vec::new();
            write_array(&mut conns, 4, |b| {
                write_dbus_str(b, "/org/freedesktop/NetworkManager/Settings/1");
                write_dbus_str(b, "/org/freedesktop/NetworkManager/Settings/2");
                write_dbus_str(b, "/org/freedesktop/NetworkManager/Settings/3");
            });
            stream.write_all(&encode_reply(serial, "ao", &conns)).unwrap();

            // 4. GetSettings for /1 (wired -> skipped)
            let (serial, path, member, _) = read_client_call(&mut reader);
            assert_eq!(
                (path.as_str(), member.as_str()),
                ("/org/freedesktop/NetworkManager/Settings/1", "GetSettings")
            );
            let mut wired = Vec::new();
            write_array(&mut wired, 8, |b| {
                pad_to(b, 8);
                write_dbus_str(b, "connection");
                write_array(b, 8, |c| {
                    write_sv_str(c, "type", "802-3-ethernet");
                    write_sv_str(c, "uuid", "u-eth");
                });
            });
            stream.write_all(&encode_reply(serial, "a{sa{sv}}", &wired)).unwrap();

            // 5. GetSettings for /2 (wpa-psk Wi-Fi with complex ipv6 field to verify generic decoder)
            let (serial, path, member, _) = read_client_call(&mut reader);
            assert_eq!(
                (path.as_str(), member.as_str()),
                ("/org/freedesktop/NetworkManager/Settings/2", "GetSettings")
            );
            let mut wifi = Vec::new();
            write_array(&mut wifi, 8, |b| {
                pad_to(b, 8);
                write_dbus_str(b, "connection");
                write_array(b, 8, |c| {
                    write_sv_str(c, "type", "802-11-wireless");
                    write_sv_str(c, "uuid", "u-home");
                    write_sv_str(c, "id", "Home");
                    write_sv_bool(c, "autoconnect", true);
                    write_sv_i32(c, "autoconnect-priority", 7);
                });
                pad_to(b, 8);
                write_dbus_str(b, "802-11-wireless");
                write_array(b, 8, |c| {
                    write_sv_bytes(c, "ssid", b"Ho:me");
                    write_sv_bool(c, "hidden", true);
                    write_sv_str(c, "mode", "infrastructure");
                });
                pad_to(b, 8);
                write_dbus_str(b, "802-11-wireless-security");
                write_array(b, 8, |c| {
                    write_sv_str(c, "key-mgmt", "wpa-psk");
                });
                // Empty complex array `a(ayuay)` verifies 0-length array alignment handling!
                pad_to(b, 8);
                write_dbus_str(b, "ipv6");
                write_array(b, 8, |c| {
                    pad_to(c, 8);
                    write_dbus_str(c, "addresses");
                    write_dbus_sig(c, "a(ayuay)");
                    write_array(c, 8, |_| {});
                });
            });
            stream.write_all(&encode_reply(serial, "a{sa{sv}}", &wifi)).unwrap();

            // 6. GetSecrets for /2
            let (serial, path, member, _) = read_client_call(&mut reader);
            assert_eq!(
                (path.as_str(), member.as_str()),
                ("/org/freedesktop/NetworkManager/Settings/2", "GetSecrets")
            );
            let mut secrets = Vec::new();
            write_array(&mut secrets, 8, |b| {
                pad_to(b, 8);
                write_dbus_str(b, "802-11-wireless-security");
                write_array(b, 8, |c| {
                    write_sv_str(c, "psk", "secret-pass");
                });
            });
            stream.write_all(&encode_reply(serial, "a{sa{sv}}", &secrets)).unwrap();

            // 7. GetSettings for /3 (agent-owned psk -> GetSecrets returns error)
            let (serial, path, member, _) = read_client_call(&mut reader);
            assert_eq!(
                (path.as_str(), member.as_str()),
                ("/org/freedesktop/NetworkManager/Settings/3", "GetSettings")
            );
            let mut agent_wifi = Vec::new();
            write_array(&mut agent_wifi, 8, |b| {
                pad_to(b, 8);
                write_dbus_str(b, "connection");
                write_array(b, 8, |c| {
                    write_sv_str(c, "type", "802-11-wireless");
                    write_sv_str(c, "uuid", "u-agent");
                    write_sv_str(c, "id", "Office");
                });
                pad_to(b, 8);
                write_dbus_str(b, "802-11-wireless");
                write_array(b, 8, |c| {
                    write_sv_bytes(c, "ssid", b"Office");
                });
                pad_to(b, 8);
                write_dbus_str(b, "802-11-wireless-security");
                write_array(b, 8, |c| {
                    write_sv_str(c, "key-mgmt", "sae");
                });
            });
            stream
                .write_all(&encode_reply(serial, "a{sa{sv}}", &agent_wifi))
                .unwrap();

            let (serial, path, member, _) = read_client_call(&mut reader);
            assert_eq!(
                (path.as_str(), member.as_str()),
                ("/org/freedesktop/NetworkManager/Settings/3", "GetSecrets")
            );
            stream
                .write_all(&encode_error(
                    serial,
                    "org.freedesktop.NetworkManager.AgentManager.NoSecrets",
                    "no secrets",
                ))
                .unwrap();

            // 8. ActiveConnections + Uuid
            let (serial, _, member, _) = read_client_call(&mut reader);
            assert_eq!(member, "Get");
            let mut active = Vec::new();
            write_dbus_sig(&mut active, "ao");
            write_array(&mut active, 4, |b| {
                write_dbus_str(b, "/org/freedesktop/NetworkManager/ActiveConnection/1");
            });
            stream.write_all(&encode_reply(serial, "v", &active)).unwrap();

            let (serial, path, member, _) = read_client_call(&mut reader);
            assert_eq!(
                (path.as_str(), member.as_str()),
                ("/org/freedesktop/NetworkManager/ActiveConnection/1", "Get")
            );
            let mut uuid_v = Vec::new();
            write_dbus_sig(&mut uuid_v, "s");
            write_dbus_str(&mut uuid_v, "u-home");
            stream.write_all(&encode_reply(serial, "v", &uuid_v)).unwrap();
        });

        let mut conn = Connection::connect_path(&sock).unwrap();
        assert_eq!(ready_on(&mut conn).unwrap(), Ok(()));

        let saved = saved_on(&mut conn).unwrap();
        assert_eq!(saved.len(), 2);
        let n0 = saved[0].network.as_ref().unwrap();
        assert_eq!(saved[0].uuid, "u-home");
        assert_eq!(
            (n0.ssid.as_str(), n0.security.as_str(), n0.hidden, n0.priority),
            ("Ho:me", "wpa-psk", true, 7)
        );
        assert_eq!(n0.psk.as_deref(), Some("secret-pass"));
        assert!(saved[1].network.as_ref().unwrap_err().contains("keyring"));
        assert_eq!(saved[1].key.as_deref(), Some("sae Office"));

        assert_eq!(active_on(&mut conn).unwrap(), vec!["u-home".to_string()]);
        server.join().unwrap();
    }

    #[test]
    fn mock_dbus_reports_iwd_and_denied_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("system_bus_socket");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = std::thread::spawn(move || {
            for case in [0u8, 1u8] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut nul = [0u8; 1];
                stream.read_exact(&mut nul).unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                stream.write_all(b"OK 1\r\n").unwrap();
                line.clear();
                reader.read_line(&mut line).unwrap();

                let (serial, _, _, _) = read_client_call(&mut reader);
                let mut hello_body = Vec::new();
                write_dbus_str(&mut hello_body, ":1.1");
                stream.write_all(&encode_reply(serial, "s", &hello_body)).unwrap();

                let (serial, _, member, _) = read_client_call(&mut reader);
                assert_eq!(member, "GetPermissions");
                if case == 0 {
                    // NM missing -> client queries NameHasOwner("net.connman.iwd")
                    stream
                        .write_all(&encode_error(
                            serial,
                            "org.freedesktop.DBus.Error.ServiceUnknown",
                            "not running",
                        ))
                        .unwrap();
                    let (serial, _, member, _) = read_client_call(&mut reader);
                    assert_eq!(member, "NameHasOwner");
                    let body = 1u32.to_le_bytes();
                    stream.write_all(&encode_reply(serial, "b", &body)).unwrap();
                } else {
                    // NM running but neither modify permission is "yes"
                    let mut perms = Vec::new();
                    write_array(&mut perms, 8, |b| {
                        pad_to(b, 8);
                        write_dbus_str(b, "org.freedesktop.NetworkManager.settings.modify.system");
                        write_dbus_str(b, "auth");
                    });
                    stream.write_all(&encode_reply(serial, "a{ss}", &perms)).unwrap();
                }
            }
        });

        let mut c0 = Connection::connect_path(&sock).unwrap();
        let err0 = ready_on(&mut c0).unwrap().unwrap_err();
        assert!(err0.contains("iwd"), "{err0}");

        let mut c1 = Connection::connect_path(&sock).unwrap();
        let err1 = ready_on(&mut c1).unwrap().unwrap_err();
        assert!(err1.contains("without a password"), "{err1}");

        server.join().unwrap();
    }
}
