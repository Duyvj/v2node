//! The panel's HTTP client as `panel.New` configures go-resty v2.17.2 on Go's net/http:
//! request bytes (header order, Title-Case names, empty `If-None-Match:`), sorted Go-escaped
//! query, cookie jar, transparent gzip, per-attempt timeout, resty's retry/backoff and its log
//! lines, and Go's error texts (`Get "<url>": <cause>`).

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

pub const USER_AGENT: &str = "v2node go-resty/2.17.2 (https://github.com/go-resty/resty)";

/// A failed request: Go's error text, and whether `errors.Is(err, context.DeadlineExceeded)`.
#[derive(Debug, Clone)]
pub struct Fail {
    pub text: String,
    pub deadline: bool,
}

pub struct Resp {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
    /// With `stream` (`SetDoNotParseResponse`): the error that cut the body short. The caller
    /// decodes what arrived and reports this one; resty does not retry it.
    pub body_err: Option<Fail>,
}

/// Why one wire request failed: the cause, whether it is a deadline, and whether Go reports it
/// bare (body read errors) rather than as `*url.Error`.
struct Wire {
    cause: String,
    deadline: bool,
    raw: bool,
}

/// A caller's `context.WithTimeout` deadline (`None`: `context.Background()`).
pub type Ctx = Option<tokio::time::Instant>;

/// One request of a redirect chain.
struct Hop<'a> {
    method: Method,
    url: &'a Url,
    body: &'a Option<Vec<u8>>,
    referer: Option<&'a str>,
    deadline: tokio::time::Instant,
    stream: bool,
}

fn wire(cause: impl Into<String>, deadline: bool) -> Wire {
    Wire {
        cause: cause.into(),
        deadline,
        raw: false,
    }
}

impl Resp {
    /// `http.Header.Get`: the first value, `""` when absent.
    pub fn header(&self, name: &str) -> String {
        self.headers
            .get(name)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .unwrap_or_default()
    }
}

/// Go `url.QueryEscape`.
pub fn query_escape(s: &str) -> String {
    let mut out = String::new();
    for &c in s.as_bytes() {
        match c {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(c as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{c:02X}")),
        }
    }
    out
}

#[derive(Clone)]
struct Url {
    https: bool,
    /// As written (`host[:port]`), for the Host header and error texts.
    authority: String,
    host: String,
    port: u16,
    /// Path and query (request-target).
    target: String,
    full: String,
}

fn parse_url(s: &str) -> Result<Url, String> {
    let (https, rest) = if let Some(r) = s.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = s.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!(
            "unsupported protocol scheme \"{}\"",
            s.split("://")
                .next()
                .filter(|_| s.contains("://"))
                .unwrap_or("")
        ));
    };
    let (authority, target) = match rest.find(['/', '?']) {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let target = if target.starts_with('?') {
        format!("/{target}")
    } else {
        target
    };
    let authority = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .to_string();
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || authority.starts_with('[') => match p.parse::<u16>() {
            Ok(port) if !p.is_empty() => (
                h.trim_start_matches('[').trim_end_matches(']').to_string(),
                port,
            ),
            _ => (authority.clone(), if https { 443 } else { 80 }),
        },
        _ => (
            authority
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string(),
            if https { 443 } else { 80 },
        ),
    };
    if host.is_empty() {
        return Err("no Host in request URL".into());
    }
    Ok(Url {
        https,
        authority,
        host,
        port,
        target,
        full: s.to_string(),
    })
}

use crate::conf::errno_text;

// ---------------------------------------------------------------- cookie jar

#[derive(Clone)]
struct Cookie {
    name: String,
    value: String,
    domain: String,
    path: String,
    expires: Option<Instant>,
    seq: u64,
}

#[derive(Default)]
struct Jar {
    cookies: Vec<Cookie>,
    seq: u64,
}

impl Jar {
    /// `cookiejar.Jar.SetCookies` (host-only cookies, Path and Max-Age/Expires honoured).
    fn set(&mut self, host: &str, req_path: &str, headers: &HeaderMap) {
        for v in headers.get_all("set-cookie") {
            let line = String::from_utf8_lossy(v.as_bytes()).into_owned();
            let mut parts = line.split(';');
            let Some((name, value)) = parts.next().and_then(|p| p.split_once('=')) else {
                continue;
            };
            let name = name.trim().to_string();
            if name.is_empty() {
                continue;
            }
            let value = value.trim().trim_matches('"').to_string();
            let mut path = None;
            let mut expires: Option<Option<Instant>> = None;
            let mut remove = false;
            for attr in parts {
                let (k, v) = attr.split_once('=').unwrap_or((attr, ""));
                match k.trim().to_ascii_lowercase().as_str() {
                    "path" if v.trim().starts_with('/') => path = Some(v.trim().to_string()),
                    "max-age" => match v.trim().parse::<i64>() {
                        Ok(s) if s <= 0 => remove = true,
                        Ok(s) => {
                            expires = Some(Some(Instant::now() + Duration::from_secs(s as u64)))
                        }
                        Err(_) => {}
                    },
                    _ => {}
                }
            }
            let path = path.unwrap_or_else(|| match req_path.rfind('/') {
                Some(0) | None => "/".into(),
                Some(i) => req_path[..i].to_string(),
            });
            let domain = host.to_ascii_lowercase();
            let pos = self
                .cookies
                .iter()
                .position(|c| c.name == name && c.domain == domain && c.path == path);
            if remove {
                if let Some(p) = pos {
                    self.cookies.remove(p);
                }
                continue;
            }
            self.seq += 1;
            let c = Cookie {
                name,
                value,
                domain,
                path,
                expires: expires.flatten(),
                seq: pos.map_or(self.seq, |p| self.cookies[p].seq),
            };
            match pos {
                Some(p) => self.cookies[p] = c,
                None => self.cookies.push(c),
            }
        }
    }

    /// The `Cookie` header value, ordered like Go (longer path first, then older first).
    fn header(&mut self, host: &str, req_path: &str) -> Option<String> {
        let now = Instant::now();
        self.cookies.retain(|c| c.expires.is_none_or(|e| e > now));
        let host = host.to_ascii_lowercase();
        let mut m: Vec<&Cookie> = self
            .cookies
            .iter()
            .filter(|c| c.domain == host)
            .filter(|c| {
                req_path == c.path
                    || (req_path.starts_with(&c.path)
                        && (c.path.ends_with('/')
                            || req_path.as_bytes().get(c.path.len()) == Some(&b'/')))
            })
            .collect();
        if m.is_empty() {
            return None;
        }
        m.sort_by(|a, b| b.path.len().cmp(&a.path.len()).then(a.seq.cmp(&b.seq)));
        Some(
            m.iter()
                .map(|c| format!("{}={}", c.name, c.value))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

// ---------------------------------------------------------------- client

enum Sender {
    H1(hyper::client::conn::http1::SendRequest<Full<Bytes>>),
    H2(hyper::client::conn::http2::SendRequest<Full<Bytes>>),
}

pub struct Client {
    base: String,
    query: String,
    pub timeout: Duration,
    pub retry: i64,
    jar: Mutex<Jar>,
    pool: tokio::sync::Mutex<HashMap<(bool, String, u16), Sender>>,
    tls: Arc<rustls::ClientConfig>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

impl Method {
    fn op(self) -> &'static str {
        match self {
            Method::Get => "Get",
            Method::Post => "Post",
        }
    }
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    // ring: no C build step beyond `cc` for the musl targets; Go also offers X25519MLKEM768 (ADR-019 note).
    #[expect(
        deprecated,
        reason = "ring has no post-quantum key exchange; aws-lc-rs would need cmake for musl"
    )]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap_or_else(|_| unreachable!("ring supports the default protocol versions"))
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Arc::new(cfg)
}

/// A small xorshift for resty's backoff jitter.
fn jitter(max: u64) -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut x = STATE.load(Ordering::Relaxed);
    if x == 0 {
        x = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0x9E37_79B9, |d| d.as_nanos() as u64)
            | 1;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    STATE.store(x, Ordering::Relaxed);
    if max == 0 { 0 } else { x % max }
}

/// resty's `log.New(os.Stderr, "", log.Ldate|log.Lmicroseconds)` line.
fn resty_log(level: &str, msg: &str) {
    use std::io::Write;
    let now = chrono::Local::now().format("%Y/%m/%d %H:%M:%S%.6f");
    let mut line = format!("{now} {level} RESTY {msg}");
    if !line.ends_with('\n') {
        line.push('\n');
    }
    let _ = std::io::stderr().write_all(line.as_bytes());
}

impl Client {
    /// `panel.New`: base URL without trailing slashes, the three query parameters.
    pub fn new(api_host: &str, node_id: i64, key: &str, timeout_secs: i64, retry: i64) -> Self {
        let mut params = [
            ("node_id", node_id.to_string()),
            ("node_type", "v2node".to_string()),
            ("token", key.to_string()),
        ];
        params.sort();
        let query = params
            .iter()
            .map(|(k, v)| format!("{}={}", query_escape(k), query_escape(v)))
            .collect::<Vec<_>>()
            .join("&");
        let secs = if timeout_secs > 0 {
            timeout_secs
        } else {
            crate::conf::DEFAULT_NODE_TIMEOUT
        };
        Client {
            base: api_host.trim_end_matches('/').to_string(),
            query,
            timeout: Duration::from_secs(secs as u64),
            retry,
            jar: Mutex::new(Jar::default()),
            pool: tokio::sync::Mutex::new(HashMap::new()),
            tls: tls_config(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}?{}", self.base, self.query)
    }

    async fn connect(&self, u: &Url) -> Result<Sender, String> {
        let addr = format!("{}:{}", u.host, u.port);
        let tcp =
            match tokio::time::timeout(Duration::from_secs(30), TcpStream::connect(&addr)).await {
                Err(_) => return Err(format!("dial tcp {addr}: i/o timeout")),
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                    return Err(format!("dial tcp {addr}: connect: {}", errno_text(&e)));
                }
                Ok(Err(e)) => {
                    let lookup = u.host.parse::<std::net::IpAddr>().is_err();
                    return Err(if lookup && e.raw_os_error().is_none() {
                        format!("dial tcp: lookup {}: no such host", u.host)
                    } else {
                        format!("dial tcp {addr}: connect: {}", errno_text(&e))
                    });
                }
                Ok(Ok(s)) => s,
            };
        let _ = tcp.set_nodelay(true);
        if !u.https {
            let (send, conn) = hyper::client::conn::http1::Builder::new()
                .title_case_headers(true)
                .handshake(TokioIo::new(tcp))
                .await
                .map_err(|e| e.to_string())?;
            tokio::spawn(conn);
            return Ok(Sender::H1(send));
        }
        let name = rustls::pki_types::ServerName::try_from(u.host.clone())
            .map_err(|e| format!("tls: {e}"))?;
        let tls = tokio_rustls::TlsConnector::from(self.tls.clone());
        let stream =
            match tokio::time::timeout(Duration::from_secs(10), tls.connect(name, tcp)).await {
                Err(_) => return Err("net/http: TLS handshake timeout".into()),
                Ok(Err(e)) => return Err(format!("tls: failed to verify certificate: {e}")),
                Ok(Ok(s)) => s,
            };
        let h2 = stream.get_ref().1.alpn_protocol() == Some(b"h2");
        if h2 {
            let (send, conn) =
                hyper::client::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
                    .handshake(TokioIo::new(stream))
                    .await
                    .map_err(|e| e.to_string())?;
            tokio::spawn(conn);
            Ok(Sender::H2(send))
        } else {
            let (send, conn) = hyper::client::conn::http1::Builder::new()
                .title_case_headers(true)
                .handshake(TokioIo::new(stream))
                .await
                .map_err(|e| e.to_string())?;
            tokio::spawn(conn);
            Ok(Sender::H1(send))
        }
    }

    /// One request on the wire (no redirects): send, read the whole body, undo gzip.
    async fn send_one(&self, hop: Hop<'_>, extra: &[(&str, String)]) -> Result<Resp, Wire> {
        let Hop {
            method,
            url: u,
            body,
            referer,
            deadline,
            stream,
        } = hop;
        const HEADERS_TIMEOUT: &str =
            "context deadline exceeded (Client.Timeout exceeded while awaiting headers)";
        const BODY_TIMEOUT: &str =
            "context deadline exceeded (Client.Timeout or context cancellation while reading body)";
        let cookie = self
            .jar
            .lock()
            .map(|mut j| j.header(&u.host, path_of(&u.target)))
            .unwrap_or(None);
        let mut sorted: Vec<(String, String)> = Vec::new();
        if body.is_some() {
            sorted.push(("Content-Type".into(), "application/json".into()));
        }
        if let Some(c) = cookie {
            sorted.push(("Cookie".into(), c));
        }
        if let Some(r) = referer {
            sorted.push(("Referer".into(), r.to_string()));
        }
        for (k, v) in extra {
            sorted.push(((*k).to_string(), v.clone()));
        }
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let key = (u.https, u.host.clone(), u.port);
        let pooled = self.pool.lock().await.remove(&key);
        let mut sender = match pooled {
            Some(s)
                if match &s {
                    Sender::H1(x) => x.is_ready(),
                    Sender::H2(x) => x.is_ready(),
                } =>
            {
                s
            }
            _ => match tokio::time::timeout_at(deadline, self.connect(u)).await {
                Err(_) => return Err(wire(HEADERS_TIMEOUT, true)),
                Ok(r) => r.map_err(|e| wire(e, false))?,
            },
        };
        let h2 = matches!(sender, Sender::H2(_));
        let mut headers = HeaderMap::new();
        let mut put = |name: &str, value: &str| {
            if let (Ok(n), Ok(v)) = (
                HeaderName::from_bytes(name.to_ascii_lowercase().as_bytes()),
                HeaderValue::from_bytes(value.as_bytes()),
            ) {
                headers.append(n, v);
            }
        };
        if !h2 {
            put("Host", &u.authority);
        }
        put("User-Agent", USER_AGENT);
        let payload = body.clone().unwrap_or_default();
        if body.is_some() {
            put("Content-Length", &payload.len().to_string());
        }
        for (k, v) in &sorted {
            put(k, v);
        }
        put("Accept-Encoding", "gzip");
        let uri = if h2 {
            format!("https://{}{}", u.authority, u.target)
        } else {
            u.target.clone()
        };
        let mut req = Request::builder()
            .method(match method {
                Method::Get => hyper::Method::GET,
                Method::Post => hyper::Method::POST,
            })
            .uri(uri)
            .body(Full::new(Bytes::from(payload)))
            .map_err(|e| wire(e.to_string(), false))?;
        *req.headers_mut() = headers;
        let sent = match &mut sender {
            Sender::H1(s) => tokio::time::timeout_at(deadline, s.send_request(req)).await,
            Sender::H2(s) => tokio::time::timeout_at(deadline, s.send_request(req)).await,
        };
        let resp = match sent {
            Err(_) => return Err(wire(HEADERS_TIMEOUT, true)),
            Ok(r) => r.map_err(|e| wire(transport_text(&e), false))?,
        };
        let status = resp.status().as_u16();
        let mut headers = resp.headers().clone();
        if let Ok(mut j) = self.jar.lock() {
            j.set(&u.host, path_of(&u.target), &headers);
        }
        let mut body = resp.into_body();
        let mut data = Vec::new();
        let mut body_err: Option<Wire> = None;
        loop {
            match tokio::time::timeout_at(deadline, body.frame()).await {
                Err(_) => {
                    body_err = Some(wire(BODY_TIMEOUT, true));
                    break;
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => {
                    body_err = Some(wire(body_read_text(&e), false));
                    break;
                }
                Ok(Some(Ok(frame))) => {
                    if let Some(d) = frame.data_ref() {
                        data.extend_from_slice(d);
                    }
                }
            }
        }
        if body_err.is_none() {
            self.pool.lock().await.insert(key, sender);
        }
        let gz = headers
            .get("content-encoding")
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"gzip"));
        if gz && status != 204 && status != 304 && body_err.is_none() {
            match gunzip(&data) {
                Ok(out) => data = out,
                Err(e) => body_err = Some(wire(e, false)),
            }
            headers.remove("content-encoding");
            headers.remove("content-length");
        }
        let body_err = match body_err {
            None => None,
            Some(w) if stream => Some(Fail {
                text: w.cause,
                deadline: w.deadline,
            }),
            Some(mut w) => {
                w.raw = true;
                return Err(w);
            }
        };
        Ok(Resp {
            status,
            headers,
            body: data,
            body_err,
        })
    }

    /// One attempt: Go `Client.Do` with the default redirect policy, all hops within the
    /// client timeout. The error carries the URL Go reports.
    async fn attempt(
        &self,
        method: Method,
        start: &Url,
        extra: &[(&str, String)],
        body: &Option<Vec<u8>>,
        stream: bool,
        ctx: Ctx,
    ) -> Result<Resp, (Wire, String)> {
        let client_deadline = tokio::time::Instant::now() + self.timeout;
        // The caller's context ends first: net/http reports its error, not Client.Timeout.
        let ctx_first = ctx.is_some_and(|c| c < client_deadline);
        let deadline = ctx.map_or(client_deadline, |c| c.min(client_deadline));
        let mut u = start.clone();
        let mut m = method;
        let mut body = body.clone();
        let mut referer: Option<String> = None;
        let mut hops = 0;
        loop {
            let resp = self
                .send_one(
                    Hop {
                        method: m,
                        url: &u,
                        body: &body,
                        referer: referer.as_deref(),
                        deadline,
                        stream,
                    },
                    extra,
                )
                .await
                .map_err(|mut w| {
                    if ctx_first
                        && w.cause
                            .ends_with("(Client.Timeout exceeded while awaiting headers)")
                    {
                        w.cause = "context deadline exceeded".into();
                    }
                    (w, u.full.clone())
                })?;
            if !matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
                return Ok(resp);
            }
            let loc = resp.header("location");
            if loc.is_empty() {
                return Ok(resp);
            }
            let next = resolve(&u, &loc).map_err(|e| {
                let q = crate::gofmt::quote(loc.as_bytes());
                let cause = format!(
                    "failed to parse Location header {}: {e}",
                    String::from_utf8_lossy(&q)
                );
                (wire(cause, false), u.full.clone())
            })?;
            hops += 1;
            if hops >= 10 {
                return Err((wire("stopped after 10 redirects", false), loc));
            }
            if matches!(resp.status, 301..=303) {
                body = None;
                m = Method::Get;
            }
            referer = if u.https && !next.https {
                None
            } else {
                Some(u.full.clone())
            };
            u = next;
        }
    }

    /// resty `Execute`: `Ok(None)` when `RetryCount < 0` (nothing is sent). `stream` is
    /// `SetDoNotParseResponse`: body errors come back in `Resp::body_err` instead.
    pub async fn request(
        &self,
        method: Method,
        path: &str,
        extra: &[(&str, String)],
        body: Option<Vec<u8>>,
        stream: bool,
        ctx: Ctx,
    ) -> Result<Option<Resp>, Fail> {
        let full = self.url(path);
        let attempts = match self.retry {
            n if n < 0 => return Ok(None),
            0 => 1,
            n => n + 1,
        };
        let u = parse_url(&full).map_err(|e| Fail {
            text: format!("{} {:?}: {e}", method.op(), full),
            deadline: false,
        })?;
        let mut last = Fail {
            text: String::new(),
            deadline: false,
        };
        for attempt in 0..attempts {
            let fail = match self.attempt(method, &u, extra, &body, stream, ctx).await {
                Ok(r) => return Ok(Some(r)),
                Err((w, _)) if w.raw => Fail {
                    text: w.cause,
                    deadline: w.deadline,
                },
                Err((w, at)) => Fail {
                    text: format!("{} \"{at}\": {}", method.op(), w.cause),
                    deadline: w.deadline,
                },
            };
            if self.retry > 0 {
                resty_log("WARN", &format!("{}, Attempt {}", fail.text, attempt + 1));
            }
            last = fail;
            let now = tokio::time::Instant::now();
            // retry.go: an expired caller context stops the retries.
            if ctx.is_some_and(|c| now >= c) {
                break;
            }
            if attempt + 1 < attempts {
                let cap = (100u64 << attempt.min(20)).min(2000) / 2;
                let wait = Duration::from_millis((cap + jitter(cap)).max(100));
                if let Some(c) = ctx.filter(|c| *c < now + wait) {
                    // Waiting aborts on ctx done and returns ctx.Err().
                    tokio::time::sleep_until(c).await;
                    last = Fail {
                        text: "context deadline exceeded".into(),
                        deadline: true,
                    };
                    break;
                }
                tokio::time::sleep(wait).await;
            }
        }
        if self.retry > 0 {
            resty_log("ERROR", &last.text);
        }
        crate::logrus::log(crate::logrus::Level::Error, last.text.as_bytes(), &[]);
        Err(last)
    }
}

/// Go `URL.Parse(loc)` relative to the current request URL (reference resolution).
fn resolve(base: &Url, loc: &str) -> Result<Url, String> {
    if loc.contains("://") {
        return parse_url(loc);
    }
    let scheme = if base.https { "https" } else { "http" };
    if let Some(rest) = loc.strip_prefix("//") {
        return parse_url(&format!("{scheme}://{rest}"));
    }
    let origin = format!("{scheme}://{}", base.authority);
    if loc.starts_with('/') {
        return parse_url(&format!("{origin}{loc}"));
    }
    let path = path_of(&base.target);
    if loc.starts_with('?') {
        return parse_url(&format!("{origin}{path}{loc}"));
    }
    let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
    let (p, q) = match loc.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (loc, None),
    };
    let mut segs: Vec<&str> = Vec::new();
    let joined = format!("{dir}{p}");
    let trailing = joined.ends_with("/.") || joined.ends_with("/..") || joined.ends_with('/');
    for s in joined.split('/') {
        match s {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            s => segs.push(s),
        }
    }
    let mut out = format!("/{}", segs.join("/"));
    if trailing && out != "/" {
        out.push('/');
    }
    if let Some(q) = q {
        out.push('?');
        out.push_str(q);
    }
    parse_url(&format!("{origin}{out}"))
}

/// Go `compress/gzip` reading a whole body: a short header or stream is `unexpected EOF`,
/// a bad magic `gzip: invalid header`, a bad trailer `gzip: invalid checksum`.
fn gunzip(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 10 {
        return Err(if data.is_empty() {
            "EOF"
        } else {
            "unexpected EOF"
        }
        .into());
    }
    if data[0] != 0x1f || data[1] != 0x8b || data[2] != 8 {
        return Err("gzip: invalid header".into());
    }
    let mut out = Vec::new();
    match flate2::read::MultiGzDecoder::new(data).read_to_end(&mut out) {
        Ok(_) => Ok(out),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Err("unexpected EOF".into()),
        Err(e) if e.to_string().contains("checksum") || e.to_string().contains("crc") => {
            Err("gzip: invalid checksum".into())
        }
        Err(_) => Err("flate: corrupt input before offset 0".into()),
    }
}

/// Go's wording for a body that stopped early (best-effort).
fn body_read_text(e: &(dyn std::error::Error + 'static)) -> String {
    let t = transport_text(e);
    if t == "EOF" {
        "unexpected EOF".into()
    } else {
        t
    }
}

fn path_of(target: &str) -> &str {
    target.split('?').next().unwrap_or("/")
}

/// Go's wording for a broken connection (best-effort).
fn transport_text(e: &(dyn std::error::Error + 'static)) -> String {
    let mut src: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(s) = src {
        if let Some(io) = s.downcast_ref::<std::io::Error>() {
            return match io.kind() {
                std::io::ErrorKind::ConnectionReset => "read: connection reset by peer".into(),
                std::io::ErrorKind::UnexpectedEof => "EOF".into(),
                _ => errno_text(io),
            };
        }
        src = s.source();
    }
    if e.to_string().contains("connection closed") || e.to_string().contains("incomplete") {
        return "EOF".into();
    }
    e.to_string()
}
