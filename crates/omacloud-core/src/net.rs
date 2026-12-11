//! The HTTP client of every request to storage through OpenDAL: the
//! repository's (given to the vendored rustic_backend) and Omacloud's own.
//! It is OpenDAL's reqwest client with two changes. A connection that isn't
//! made in ten seconds is given up, where the system waits two minutes. And
//! storage whose connections keep failing counts as out of reach for a while:
//! its requests fail at once, without retries, so a command fails in seconds
//! when the storage can't be reached (Wi-Fi with no internet behind it)
//! instead of after each request's timeouts and retries. One connection made
//! ends that.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use http::{Request, Response};
use opendal::{Buffer, HttpBody, HttpTransport, HttpTransporter};
use opendal_http_transport_reqwest::ReqwestTransport;

/// What a request to storage that's out of reach fails with, at once.
pub const OUT_OF_REACH: &str = "the storage is out of reach: its connections have failed for a while";

/// How long a connection may take to be made.
const CONNECT: Duration = Duration::from_secs(10);

/// The client every OpenDAL operator of Omacloud's uses.
pub fn transport() -> HttpTransporter {
    static TRANSPORT: OnceLock<HttpTransporter> = OnceLock::new();
    TRANSPORT
        .get_or_init(|| {
            let client = reqwest::Client::builder()
                .connect_timeout(CONNECT)
                .build()
                .unwrap_or_default();
            HttpTransporter::new(FailFast::new(
                ReqwestTransport::new(client),
                Duration::from_secs(10),
                Duration::from_secs(30),
            ))
        })
        .clone()
}

/// A host whose connections have failed for `failing_for`, with none made in
/// between, is out of reach for `out_of_reach_for`: its requests fail at
/// once, as not worth retrying. Then one is let through again.
struct FailFast<T> {
    inner: T,
    failing_for: Duration,
    out_of_reach_for: Duration,
    /// by host: since when its connections fail, and until when it's out of reach
    hosts: Mutex<HashMap<String, (Instant, Option<Instant>)>>,
}

impl<T> FailFast<T> {
    fn new(inner: T, failing_for: Duration, out_of_reach_for: Duration) -> Self {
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
}

/// Whether a request failed for want of a connection.
fn not_connected(e: &opendal::Error) -> bool {
    std::error::Error::source(e)
        .and_then(|source| source.downcast_ref::<reqwest::Error>())
        .is_some_and(|e| e.is_connect() || e.is_timeout())
}

impl<T: HttpTransport> HttpTransport for FailFast<T> {
    async fn fetch(&self, req: Request<Buffer>) -> opendal::Result<Response<HttpBody>> {
        let host = req.uri().authority().map(ToString::to_string).unwrap_or_default();
        if self.out_of_reach(&host) {
            return Err(opendal::Error::new(opendal::ErrorKind::Unexpected, OUT_OF_REACH).with_context("host", host));
        }
        let fetched = self.inner.fetch(req).await;
        match &fetched {
            Ok(_) => self.note(host, true),
            Err(e) if not_connected(e) => self.note(host, false),
            Err(_) => {}
        }
        fetched
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(port: u16) -> Request<Buffer> {
        Request::get(format!("http://127.0.0.1:{port}/config"))
            .body(Buffer::new())
            .unwrap()
    }

    async fn refused(t: &FailFast<ReqwestTransport>, port: u16) -> opendal::Error {
        match t.fetch(get(port)).await {
            Err(e) => e,
            Ok(r) => panic!("answered {}", r.status()),
        }
    }

    // storage that refuses connections: out of reach once it has for a while,
    // failing at once then and called unreachable; one connection made ends it
    #[test]
    fn storage_that_keeps_refusing_connections_fails_at_once() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let t = FailFast::new(
            ReqwestTransport::default(),
            Duration::from_millis(100),
            Duration::from_millis(500),
        );
        runtime.block_on(async {
            let first = refused(&t, port).await;
            assert!(not_connected(&first), "{first}");
            assert!(!t.out_of_reach(&format!("127.0.0.1:{port}")));
            // not yet failing for long enough: still tried
            let again = refused(&t, port).await;
            assert!(not_connected(&again), "{again}");
            tokio::time::sleep(Duration::from_millis(120)).await;
            assert!(not_connected(&refused(&t, port).await));
            // now out of reach: at once, not retried, and said as unreachable
            let at_once = refused(&t, port).await;
            assert!(at_once.to_string().contains(OUT_OF_REACH), "{at_once}");
            assert!(!at_once.is_temporary());
            assert!(crate::bucket::unreachable(
                &anyhow::Error::from(at_once).context("listing devices")
            ));
            // until the while is over; then a connection made ends it
            tokio::time::sleep(Duration::from_millis(520)).await;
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
            assert_eq!(t.fetch(get(port)).await.unwrap().status(), 200);
            answer.join().unwrap();
            assert!(t.hosts.lock().unwrap().is_empty());
        });
    }
}
