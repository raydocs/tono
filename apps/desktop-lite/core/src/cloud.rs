//! The account server over HTTPS: `tono-core`'s transport on reqwest.
//!
//! AI Home never blocks the account server, so any path may work at any time:
//! the name as the system resolves it, the same name at known addresses, then
//! Tono's relays. The next path is tried only when a connection was never
//! made, so no code or token is ever sent twice. No proxy, cookies or
//! redirects, and every path checks the server's certificate.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tono_core::auth::{
    ApiError, ApiRequest, ApiResponse, DEFAULT_BASE_URL, HttpMethod, HttpTransport, TransportKind,
    retry_after_seconds,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

const HOST: &str = "api.afk.ccwu.cc";
/// The released app's `API_BOOTSTRAP_IPS`.
const PINS: [Ipv4Addr; 2] = [
    Ipv4Addr::new(104, 20, 26, 170),
    Ipv4Addr::new(172, 66, 162, 98),
];
/// The released app's `API_RELAY_HOST` and `API_RELAYS`: they pass TLS on
/// unopened, under a name some networks let through where they cut `HOST`.
const RELAY_HOST: &str = "static.bicon.dev";
const RELAYS: [([u8; 4], u16); 2] = [([179, 253, 244, 3], 2053), ([179, 255, 154, 17], 2053)];

const CLIENT: &str = if cfg!(target_os = "macos") {
    concat!("macos/", env!("CARGO_PKG_VERSION"))
} else {
    concat!("windows/", env!("CARGO_PKG_VERSION"))
};

/// The account server. A debug build may name one on this machine in
/// `TONO_LITE_API`; `tono-core` refuses any other plain `http:` address, and
/// a release build refuses those too.
pub fn base_url() -> String {
    cfg!(debug_assertions)
        .then(|| std::env::var("TONO_LITE_API").ok())
        .flatten()
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
}

struct Path {
    /// What the server records as `X-Tono-Path`.
    label: &'static str,
    host: &'static str,
    client: reqwest::Client,
}

pub struct Cloud {
    paths: Vec<Path>,
    /// The path that last answered goes first.
    preferred: AtomicUsize,
}

impl Cloud {
    pub fn new() -> Result<Self, ApiError> {
        let relays = RELAYS.map(|(ip, port)| SocketAddr::from((ip, port)));
        let pins = PINS.map(|ip| SocketAddr::from((ip, 443)));
        Self::over(&[
            ("system_dns", HOST, &[]),
            ("pinned", HOST, &pins),
            ("relay", RELAY_HOST, &relays[..1]),
            ("relay", RELAY_HOST, &relays[1..]),
        ])
    }

    fn over(paths: &[(&'static str, &'static str, &[SocketAddr])]) -> Result<Self, ApiError> {
        let paths = paths
            .iter()
            .map(|&(label, host, addresses)| {
                let mut builder = reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .connect_timeout(CONNECT_TIMEOUT)
                    .timeout(TOTAL_TIMEOUT);
                if !addresses.is_empty() {
                    builder = builder.resolve_to_addrs(host, addresses);
                }
                let client = builder
                    .build()
                    .map_err(|_| ApiError::InvalidConfiguration)?;
                Ok(Path {
                    label,
                    host,
                    client,
                })
            })
            .collect::<Result<_, ApiError>>()?;
        Ok(Self {
            paths,
            preferred: AtomicUsize::new(0),
        })
    }

    async fn attempt(&self, path: &Path, request: &ApiRequest) -> Result<ApiResponse, ApiError> {
        let mut url =
            reqwest::Url::parse(&request.url).map_err(|_| ApiError::InvalidConfiguration)?;
        // A debug build's server on this machine has one path, as given.
        if url.host_str() == Some(HOST) && url.set_host(Some(path.host)).is_err() {
            return Err(ApiError::InvalidConfiguration);
        }
        let method = match request.method {
            HttpMethod::Get => reqwest::Method::GET,
            HttpMethod::Post => reqwest::Method::POST,
            HttpMethod::Delete => reqwest::Method::DELETE,
        };
        let mut builder = path
            .client
            .request(method, url)
            .header("Accept", "application/json")
            .header("X-Tono-Client", CLIENT)
            .header("X-Tono-Path", path.label);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        if let Some(token) = &request.bearer {
            builder = builder.bearer_auth(token);
        }
        if let Some(body) = &request.json_body {
            builder = builder
                .header("Content-Type", "application/json")
                .body(body.clone());
        }
        let mut response = builder.send().await.map_err(failed)?;
        let retry_after_secs = response
            .headers()
            .get("retry-after")
            .and_then(|value| retry_after_seconds(value.to_str().ok()?));
        let status = response.status().as_u16();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(failed)? {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_RESPONSE_BYTES {
                return Err(ApiError::InvalidResponse);
            }
        }
        Ok(ApiResponse {
            retry_after_secs,
            status,
            body,
        })
    }
}

/// `is_connect` covers the name, TCP and TLS: no request had left yet. The
/// text names the kind only, never an address.
fn failed(error: reqwest::Error) -> ApiError {
    let (kind, message) = if error.is_connect() {
        (TransportKind::Connect, "connect")
    } else if error.is_timeout() {
        (TransportKind::Timeout, "timeout")
    } else {
        (TransportKind::Other, "other")
    };
    ApiError::Transport {
        kind,
        message: message.to_owned(),
    }
}

#[async_trait]
impl HttpTransport for Cloud {
    async fn send(&self, request: ApiRequest) -> Result<ApiResponse, ApiError> {
        let first = self.preferred.load(Ordering::Relaxed);
        let mut last = Err(ApiError::InvalidConfiguration);
        for step in 0..self.paths.len() {
            let index = (first + step) % self.paths.len();
            last = self.attempt(&self.paths[index], &request).await;
            match &last {
                Err(ApiError::Transport {
                    kind: TransportKind::Connect,
                    ..
                }) => continue,
                Ok(_) => self.preferred.store(index, Ordering::Relaxed),
                Err(_) => {}
            }
            break;
        }
        last
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn request(port: u16) -> ApiRequest {
        ApiRequest {
            method: HttpMethod::Post,
            url: format!("http://server.example:{port}/x"),
            bearer: None,
            json_body: Some("{}".to_owned()),
            binary_body: None,
            headers: Vec::new(),
        }
    }

    /// Port 0 of an address: the URL's own port.
    fn at(last: u8) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, last], 0))
    }

    #[tokio::test]
    async fn an_unreachable_path_gives_way_and_the_one_that_answered_goes_first() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut seen = [0; 2048];
                let length = stream.read(&mut seen).unwrap();
                assert!(String::from_utf8_lossy(&seen[..length]).contains("x-tono-path: relay"));
                stream
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .unwrap();
            }
        });
        // The server listens on 127.0.0.1 alone.
        let closed = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0));
        let cloud = Cloud::over(&[
            ("pinned", "server.example", &[closed]),
            ("relay", "server.example", &[at(1)]),
        ])
        .unwrap();
        for _ in 0..2 {
            assert_eq!(cloud.send(request(port)).await.unwrap().status, 204);
            assert_eq!(cloud.preferred.load(Ordering::Relaxed), 1);
        }
        server.join().unwrap();
    }

    #[tokio::test]
    async fn a_request_that_may_have_arrived_is_not_sent_on_another_path() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 2048]);
            drop(stream);
            listener.set_nonblocking(true).unwrap();
            std::thread::sleep(Duration::from_millis(500));
            listener.accept().is_err()
        });
        let address = [at(1)];
        let cloud = Cloud::over(&[
            ("pinned", "server.example", &address),
            ("relay", "server.example", &address),
        ])
        .unwrap();
        assert!(cloud.send(request(port)).await.is_err());
        assert!(server.join().unwrap(), "sent twice");
    }
}
