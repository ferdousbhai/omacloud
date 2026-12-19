//! Shared HTTP client for every request to storage (S3, Dropbox, Google Drive).
//!
//! Gives up a connection not made in ten seconds, and marks storage whose
//! connections keep failing as out of reach for a while: its requests fail at
//! once, without retries, so a command fails in seconds when the storage can't
//! be reached (Wi-Fi with no internet behind it) instead of waiting through
//! each request's timeouts and retries. One connection made ends that.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use crate::http::{HttpClient, HttpError, HttpResponse, StreamingResponse, Url};

/// What a request to storage that's out of reach fails with, at once.
pub const OUT_OF_REACH: &str = "the storage is out of reach: its connections have failed for a while";

/// How long a connection may take to be made.
const CONNECT: Duration = Duration::from_secs(10);

/// Default per-request deadline when a caller does not override it.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// Shared storage HTTP client used across all remote backends and coordinators.
pub fn storage_client() -> &'static FailFastClient {
    static CLIENT: OnceLock<FailFastClient> = OnceLock::new();
    CLIENT.get_or_init(|| {
        FailFastClient::new(
            HttpClient::with_timeouts(CONNECT, DEFAULT_TIMEOUT),
            Duration::from_secs(10),
            Duration::from_secs(30),
        )
    })
}

/// A host whose connections have failed for `failing_for`, with none made in
/// between, is out of reach for `out_of_reach_for`: its requests fail at
/// once, as not worth retrying. Then one is let through again.
#[derive(Debug)]
pub struct FailFastClient {
    inner: HttpClient,
    failing_for: Duration,
    out_of_reach_for: Duration,
    /// by host: since when its connections fail, and until when it's out of reach
    hosts: Mutex<HashMap<String, (Instant, Option<Instant>)>>,
}

impl FailFastClient {
    #[must_use]
    pub fn new(inner: HttpClient, failing_for: Duration, out_of_reach_for: Duration) -> Self {
        Self {
            inner,
            failing_for,
            out_of_reach_for,
            hosts: Mutex::default(),
        }
    }

    fn out_of_reach(&self, host: &str) -> bool {
        let hosts = self.hosts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        hosts
            .get(host)
            .and_then(|&(_, until)| until)
            .is_some_and(|until| Instant::now() < until)
    }

    fn note(&self, host: String, connected: bool) {
        let mut hosts = self.hosts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if connected {
            _ = hosts.remove(&host);
            return;
        }
        let now = Instant::now();
        let (since, until) = hosts.entry(host).or_insert((now, None));
        if now.duration_since(*since) >= self.failing_for {
            *until = Some(now + self.out_of_reach_for);
        }
    }

    /// Send an HTTP request and return a streaming response, applying fail-fast host gating.
    ///
    /// # Errors
    ///
    /// Returns [`HttpError::OutOfReach`] immediately if the host is currently marked unreachable,
    /// or the underlying [`HttpError`].
    pub fn send_stream(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Option<Duration>,
    ) -> Result<StreamingResponse, HttpError> {
        let host = Url::parse(url).map(|u| u.host_header()).unwrap_or_default();
        if !host.is_empty() && self.out_of_reach(&host) {
            return Err(HttpError::OutOfReach {
                host,
                message: OUT_OF_REACH,
            });
        }
        let fetched = self.inner.send_stream(method, url, headers, body, timeout);
        if !host.is_empty() {
            match &fetched {
                Ok(_) => self.note(host, true),
                Err(e) if e.is_connect() || e.is_timeout() => self.note(host, false),
                Err(_) => {}
            }
        }
        fetched
    }

    /// Send an HTTP request and read the full response body up to `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`HttpError::OutOfReach`] immediately if the host is currently marked unreachable,
    /// or the underlying [`HttpError`].
    pub fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Option<Duration>,
        max_bytes: u64,
    ) -> Result<HttpResponse, HttpError> {
        let host = Url::parse(url).map(|u| u.host_header()).unwrap_or_default();
        let resp = self.send_stream(method, url, headers, body, timeout)?;
        let out = resp.into_response(max_bytes);
        if !host.is_empty()
            && let Err(e) = &out
            && e.is_timeout()
        {
            self.note(host, false);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(client: &FailFastClient, port: u16) -> HttpError {
        match client.request("GET", &format!("http://127.0.0.1:{port}/config"), &[], None, None, 1024) {
            Err(e) => e,
            Ok(r) => panic!("answered {}", r.status),
        }
    }

    // storage that refuses connections: out of reach once it has for a while,
    // failing at once then and called unreachable; one connection made ends it
    #[test]
    fn storage_that_keeps_refusing_connections_fails_at_once() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let t = FailFastClient::new(
            HttpClient::with_timeouts(Duration::from_secs(2), Duration::from_secs(5)),
            Duration::from_millis(100),
            Duration::from_millis(500),
        );
        let first = refused(&t, port);
        assert!(first.is_connect() || first.is_timeout(), "{first}");
        assert!(!t.out_of_reach(&format!("127.0.0.1:{port}")));
        // not yet failing for long enough: still tried
        let again = refused(&t, port);
        assert!(again.is_connect() || again.is_timeout(), "{again}");
        std::thread::sleep(Duration::from_millis(120));
        let third = refused(&t, port);
        assert!(third.is_connect() || third.is_timeout(), "{third}");
        // now out of reach: at once, not retried, and said as unreachable
        let at_once = refused(&t, port);
        assert!(at_once.to_string().contains(OUT_OF_REACH), "{at_once}");
        assert!(at_once.is_out_of_reach());
        assert!(crate::bucket::unreachable(
            &anyhow::Error::from(at_once).context("listing devices")
        ));
        // until the while is over; then a connection made ends it
        std::thread::sleep(Duration::from_millis(520));
        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        let answer = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            _ = stream.read(&mut request).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        assert_eq!(
            t.request("GET", &format!("http://127.0.0.1:{port}/config"), &[], None, None, 1024)
                .unwrap()
                .status,
            200
        );
        answer.join().unwrap();
        assert!(t.hosts.lock().unwrap().is_empty());
    }
}
