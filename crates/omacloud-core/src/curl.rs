//! HTTPS/TLS transport backed by the system's `libcurl.so.4`.
//!
//! Uses `libcurl` (`CURLOPT_CONNECT_ONLY` + `HTTP/1.1`) rather than linking OpenSSL directly so
//! binaries stay portable across OpenSSL SONAME upgrades (`libcurl.so.4` keeps a stable ABI) while
//! using the system certificate trust store.

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_void};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::{Mutex, Once};
use std::time::Duration;

#[repr(C)]
struct Easy {
    _opaque: [u8; 0],
}

#[link(name = "curl")]
unsafe extern "C" {
    fn curl_global_init(flags: c_long) -> c_int;
    fn curl_easy_init() -> *mut Easy;
    fn curl_easy_setopt(easy: *mut Easy, option: c_int, ...) -> c_int;
    fn curl_easy_perform(easy: *mut Easy) -> c_int;
    fn curl_easy_getinfo(easy: *mut Easy, info: c_int, ...) -> c_int;
    fn curl_easy_recv(easy: *mut Easy, buffer: *mut c_void, length: usize, received: *mut usize) -> c_int;
    fn curl_easy_send(easy: *mut Easy, buffer: *const c_void, length: usize, sent: *mut usize) -> c_int;
    fn curl_easy_cleanup(easy: *mut Easy);
    fn curl_easy_strerror(code: c_int) -> *const c_char;
}

// Stable numeric constants from <curl/curl.h> (libcurl guarantees these are never reused).
const GLOBAL_DEFAULT: c_long = 3;
const OPT_HTTP_VERSION: c_int = 84;
const OPT_NOSIGNAL: c_int = 99;
const OPT_CONNECT_ONLY: c_int = 141;
const OPT_CONNECTTIMEOUT_MS: c_int = 156;
const OPT_URL: c_int = 10002;
const OPT_ERRORBUFFER: c_int = 10010;
const INFO_ACTIVESOCKET: c_int = 0x500000 + 44;
const HTTP_VERSION_1_1: c_long = 2;
const E_OK: c_int = 0;
const E_COULDNT_RESOLVE_PROXY: c_int = 5;
const E_COULDNT_RESOLVE_HOST: c_int = 6;
const E_COULDNT_CONNECT: c_int = 7;
const E_OPERATION_TIMEDOUT: c_int = 28;
const E_AGAIN: c_int = 81;
const ERROR_SIZE: usize = 256;

/// A TLS connection owned by a libcurl easy handle, carrying raw bytes via `curl_easy_recv`/`send`.
pub(crate) struct Stream {
    easy: *mut Easy,
    said: Box<[c_char; ERROR_SIZE]>,
    socket: Option<TcpStream>,
    timeouts: Mutex<(Option<Duration>, Option<Duration>)>,
}

// `easy` is only touched via `&mut self`; `&self` only reads `socket` and `timeouts`.
unsafe impl Send for Stream {}
unsafe impl Sync for Stream {}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: `self.easy` was created by `curl_easy_init` and is cleaned up once here.
        unsafe { curl_easy_cleanup(self.easy) };
    }
}

/// Connects to `host:port` over TLS verified against the system trust store, negotiating HTTP/1.1 ALPN.
pub(crate) fn connect(host: &str, port: u16, timeout: Option<Duration>) -> io::Result<Stream> {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // SAFETY: `curl_global_init` is called once before creating any easy handle.
        unsafe {
            _ = curl_global_init(GLOBAL_DEFAULT);
        }
    });
    // SAFETY: `curl_global_init` has completed.
    let easy = unsafe { curl_easy_init() };
    if easy.is_null() {
        return Err(io::Error::other("TLS is unavailable: libcurl gave no handle"));
    }
    let mut stream = Stream {
        easy,
        said: Box::new([0; ERROR_SIZE]),
        socket: None,
        timeouts: Mutex::new((timeout, timeout)),
    };
    let bare = host.trim_matches(['[', ']']);
    let url_str = if bare.contains(':') {
        format!("https://[{bare}]:{port}/")
    } else {
        format!("https://{bare}:{port}/")
    };
    let url = CString::new(url_str)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "host contains an interior NUL byte"))?;
    let timeout_ms = timeout.map_or(0, |d| c_long::try_from(d.as_millis().max(1)).unwrap_or(c_long::MAX));

    // SAFETY: `easy` is valid; `stream.said` lives as long as `stream` (and is dropped after `easy`).
    unsafe {
        _ = curl_easy_setopt(easy, OPT_ERRORBUFFER, stream.said.as_mut_ptr());
        _ = curl_easy_setopt(easy, OPT_URL, url.as_ptr());
        _ = curl_easy_setopt(easy, OPT_CONNECT_ONLY, 1 as c_long);
        _ = curl_easy_setopt(easy, OPT_HTTP_VERSION, HTTP_VERSION_1_1);
        _ = curl_easy_setopt(easy, OPT_NOSIGNAL, 1 as c_long);
        _ = curl_easy_setopt(easy, OPT_CONNECTTIMEOUT_MS, timeout_ms);
    }

    // SAFETY: `easy` is configured and `stream.said` is pinned on the heap inside `stream`.
    match unsafe { curl_easy_perform(easy) } {
        E_OK => {}
        code => return Err(stream.error(code)),
    }

    let mut descriptor: c_int = -1;
    // SAFETY: `descriptor` is a valid `curl_socket_t` (`c_int` on Linux).
    let code = unsafe { curl_easy_getinfo(easy, INFO_ACTIVESOCKET, &raw mut descriptor) };
    if code != E_OK || descriptor < 0 {
        return Err(io::Error::other("TLS is unavailable: libcurl kept no socket"));
    }
    // Duplicate the underlying socket so we can poll, check liveness, and configure nodelay cleanly.
    // SAFETY: `descriptor` is open and owned by `easy`.
    let dup = unsafe { BorrowedFd::borrow_raw(descriptor) }.try_clone_to_owned()?;
    let tcp = TcpStream::from(dup);
    let _ = tcp.set_nodelay(true);
    stream.socket = Some(tcp);
    Ok(stream)
}

impl Stream {
    /// Underlying TCP socket (duplicated fd).
    pub(crate) fn socket(&self) -> &TcpStream {
        self.socket.as_ref().expect("connected stream has a socket")
    }

    /// Sets how long `read` waits for socket readiness; `None` waits indefinitely.
    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) {
        self.timeouts.lock().unwrap_or_else(|e| e.into_inner()).0 = timeout;
    }

    /// Sets how long `write` waits for socket readiness; `None` waits indefinitely.
    pub(crate) fn set_write_timeout(&self, timeout: Option<Duration>) {
        self.timeouts.lock().unwrap_or_else(|e| e.into_inner()).1 = timeout;
    }

    fn error(&self, code: c_int) -> io::Error {
        // SAFETY: `self.said` is NUL-terminated by libcurl (or initialized to 0).
        let said = unsafe { CStr::from_ptr(self.said.as_ptr()) }.to_string_lossy();
        let message = match said.trim() {
            "" => {
                // SAFETY: `curl_easy_strerror` returns a static NUL-terminated C string.
                unsafe { CStr::from_ptr(curl_easy_strerror(code)) }
                    .to_string_lossy()
                    .into_owned()
            }
            s => s.to_string(),
        };
        let kind = match code {
            E_OPERATION_TIMEDOUT => io::ErrorKind::TimedOut,
            E_COULDNT_CONNECT => io::ErrorKind::ConnectionRefused,
            E_COULDNT_RESOLVE_HOST | E_COULDNT_RESOLVE_PROXY => io::ErrorKind::HostUnreachable,
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, message)
    }

    fn wait(&self, events: libc::c_short) -> io::Result<()> {
        let timeouts = *self.timeouts.lock().unwrap_or_else(|e| e.into_inner());
        let patience = if events & libc::POLLOUT != 0 {
            timeouts.1
        } else {
            timeouts.0
        };
        let ms = patience.map_or(-1, |d| c_int::try_from(d.as_millis().max(1)).unwrap_or(c_int::MAX));
        let mut pfd = libc::pollfd {
            fd: self.socket().as_raw_fd(),
            events,
            revents: 0,
        };
        loop {
            // SAFETY: `pfd` points to one valid `pollfd`.
            match unsafe { libc::poll(&raw mut pfd, 1, ms) } {
                0 => return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out")),
                -1 => {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::Interrupted {
                        return Err(err);
                    }
                }
                _ => {
                    if pfd.revents & libc::POLLNVAL != 0 {
                        return Err(io::Error::new(io::ErrorKind::BrokenPipe, "socket closed"));
                    }
                    return Ok(());
                }
            }
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut received = 0usize;
            self.said[0] = 0;
            // SAFETY: `buf` is valid writable memory of length `buf.len()`.
            match unsafe { curl_easy_recv(self.easy, buf.as_mut_ptr().cast(), buf.len(), &raw mut received) } {
                E_OK => return Ok(received),
                E_AGAIN => self.wait(libc::POLLIN)?,
                code => return Err(self.error(code)),
            }
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut sent = 0usize;
            self.said[0] = 0;
            // SAFETY: `buf` is valid readable memory of length `buf.len()`.
            match unsafe { curl_easy_send(self.easy, buf.as_ptr().cast(), buf.len(), &raw mut sent) } {
                E_OK => return Ok(sent),
                E_AGAIN => self.wait(libc::POLLOUT)?,
                code => return Err(self.error(code)),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
