//! TCP header obfuscation `http` (xray `transport/internet/headers/http`, server side), as
//! the TCP transport applies it inside TLS/REALITY and before the proxy protocol.
//!
//! The client's request header is read up to its blank line (at most 8 KiB) and its path must
//! be one of the configured paths (nothing else is compared: not the method, nor the Host).
//! What follows the header is the protocol's first bytes. The response header is written
//! ahead of the first bytes sent back. A request that does not fit is answered with xray's
//! 404 (path mismatch) or 400 (too long, malformed) and closed; a connection closed before
//! anything was sent back gets the 400 as well.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::async_stream::{AsyncPing, AsyncStream};
use crate::tcp::tcp_handler::{TcpServerHandler, TcpServerSetupResult};

/// `maxHeaderLength`.
const MAX_HEADER: usize = 8192;
const ENDING: &[u8] = b"\r\n\r\n";

/// A header with its candidate values; one is picked at random per connection (`pickString`).
type Header = (String, Vec<String>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpHeaderConfig {
    /// `RequestConfig.Uri`: the accepted paths.
    paths: Vec<String>,
    version: String,
    status: String,
    reason: String,
    headers: Vec<Header>,
}

/// xray's `StringList`: an array of strings, or one string split at commas.
fn string_list(value: &Value) -> Result<Vec<String>, String> {
    match value {
        Value::String(text) => Ok(text.split(',').map(str::to_string).collect()),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| "a string list holds a non-string".to_string())
            })
            .collect(),
        _ => Err("not a string list".to_string()),
    }
}

/// A `headers` map, by sorted name (`sortMapKeys`).
fn headers(value: Option<&Value>) -> Result<Option<Vec<Header>>, String> {
    let Some(map) = value
        .and_then(Value::as_object)
        .filter(|map| !map.is_empty())
    else {
        return Ok(None);
    };
    let mut names: Vec<&String> = map.keys().collect();
    names.sort();
    names
        .into_iter()
        .map(|name| match &map[name] {
            Value::Null => Err(format!("empty HTTP header value: {name}")),
            value => Ok((name.clone(), string_list(value)?)),
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

fn text<'a>(object: Option<&'a Value>, key: &str) -> &'a str {
    object
        .and_then(|o| o.get(key))
        .and_then(Value::as_str)
        .unwrap_or("")
}

impl HttpHeaderConfig {
    /// From `network_settings.header` (`TCPConfig.HeaderConfig`): `None` for no header or type
    /// `none`.
    pub fn from_tcp_header(header: Option<&Value>) -> Result<Option<Self>, String> {
        let Some(header) = header.filter(|h| !h.is_null()) else {
            return Ok(None);
        };
        match header.get("type").and_then(Value::as_str).unwrap_or("none") {
            "none" => return Ok(None),
            "http" => {}
            other => return Err(format!("unknown header type {other}")),
        }
        // `Authenticator.Build`: a request and a response config, both with defaults.
        let request = header.get("request");
        let paths = match request.and_then(|r| r.get("path")) {
            Some(path) if !path.is_null() => string_list(path)?,
            _ => Vec::new(),
        };
        // Request headers only matter to clients, but invalid ones fail the build in xray.
        headers(request.and_then(|r| r.get("headers")))?;
        let response = header.get("response");
        let (mut status, mut reason) = (text(response, "status"), text(response, "reason"));
        if status.is_empty() {
            status = "200";
        }
        if reason.is_empty() {
            reason = "OK";
        }
        let version = match text(response, "version") {
            "" => "1.1",
            version => version,
        };
        let headers = headers(response.and_then(|r| r.get("headers")))?.unwrap_or_else(|| {
            [
                (
                    "Content-Type",
                    &["application/octet-stream", "video/mpeg"][..],
                ),
                ("Transfer-Encoding", &["chunked"]),
                ("Connection", &["keep-alive"]),
                ("Pragma", &["no-cache"]),
                ("Cache-Control", &["private", "no-cache"]),
            ]
            .iter()
            .map(|(name, values)| {
                (
                    name.to_string(),
                    values.iter().map(|v| v.to_string()).collect(),
                )
            })
            .collect()
        });
        Ok(Some(Self {
            paths: if paths.is_empty() {
                vec!["/".to_string()]
            } else {
                paths
            },
            version: version.to_string(),
            status: status.to_string(),
            reason: reason.to_string(),
            headers,
        }))
    }

    /// The header v2node's `buildShadowsocks` configures from `path` and `host`
    /// (`core/inbound.go`); `None` when both are empty.
    pub fn for_shadowsocks(path: &str, host: &str) -> Option<Self> {
        if path.is_empty() && host.is_empty() {
            return None;
        }
        let path = if path.is_empty() { "/" } else { path };
        let mut request = serde_json::json!({ "path": [path] });
        if !host.is_empty() {
            request["headers"] = serde_json::json!({ "Host": [host] });
        }
        Self::from_tcp_header(Some(
            &serde_json::json!({ "type": "http", "request": request }),
        ))
        .ok()
        .flatten()
    }

    /// `formResponseHeader` for this connection.
    fn response(&self) -> Vec<u8> {
        form_response(&self.version, &self.status, &self.reason, &self.headers)
    }
}

fn pick(values: &[String]) -> &str {
    match values.len() {
        0 => "",
        n => &values[rand::random::<u64>() as usize % n],
    }
}

fn form_response(version: &str, status: &str, reason: &str, headers: &[Header]) -> Vec<u8> {
    let mut out = format!("HTTP/{version} {status} {reason}\r\n");
    for (name, values) in headers {
        out.push_str(&format!("{name}: {}\r\n", pick(values)));
    }
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("Date"))
    {
        out.push_str(&format!(
            "Date: {}\r\n",
            httpdate::fmt_http_date(std::time::SystemTime::now())
        ));
    }
    out.push_str("\r\n");
    out.into_bytes()
}

/// `resp400` / `resp404`.
fn error_response(status: &str, reason: &str) -> Vec<u8> {
    let headers = [
        ("Connection", "close"),
        ("Cache-Control", "private"),
        ("Content-Length", "0"),
    ]
    .map(|(name, value)| (name.to_string(), vec![value.to_string()]));
    form_response("1.1", status, reason, &headers)
}

#[derive(Debug)]
enum RequestError {
    TooLong,
    Mismatch,
    Malformed(String),
    Io(io::Error),
}

fn percent_decode(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// What Go's `http.ReadRequest` checks of the header, and the decoded `URL.Path`.
fn request_path(header: &[u8]) -> Result<String, String> {
    let text = std::str::from_utf8(header).map_err(|_| "header is not UTF-8".to_string())?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.splitn(3, ' ');
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(format!("malformed HTTP request {request_line:?}"));
    };
    let token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
    if method.is_empty() || !method.chars().all(token) {
        return Err(format!("invalid method {method:?}"));
    }
    let version_ok = version
        .strip_prefix("HTTP/")
        .and_then(|v| v.split_once('.'))
        .is_some_and(|(major, minor)| {
            !major.is_empty()
                && !minor.is_empty()
                && major.chars().all(|c| c.is_ascii_digit())
                && minor.chars().all(|c| c.is_ascii_digit())
        });
    if !version_ok {
        return Err(format!("malformed HTTP version {version:?}"));
    }
    for (index, line) in lines.enumerate() {
        if line.is_empty() {
            break;
        }
        if index == 0 && line.starts_with([' ', '\t']) {
            return Err(format!("malformed MIME header initial line: {line:?}"));
        }
        if !line.starts_with([' ', '\t']) && !line.contains(':') {
            return Err(format!("malformed MIME header line: {line:?}"));
        }
    }
    // `url.ParseRequestURI`: origin form, absolute form (path after the authority) or `*`.
    let path = if target.starts_with('/') || target == "*" {
        target
    } else if let Some((_, rest)) = target.split_once("://") {
        rest.find('/').map_or("", |slash| &rest[slash..])
    } else {
        return Err(format!("invalid URI for request {target:?}"));
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    percent_decode(path).ok_or_else(|| format!("invalid URL escape in {target:?}"))
}

/// `HeaderReader.Read` with an expected request: returns what followed the header.
async fn read_request<S: AsyncRead + Unpin + ?Sized>(
    stream: &mut S,
    paths: &[String],
) -> Result<Vec<u8>, RequestError> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    // Where the search for the blank line resumes: an ending may straddle two reads.
    let mut searched_from = 0;
    let end = loop {
        if let Some(at) = buffer[searched_from..]
            .windows(ENDING.len())
            .position(|w| w == ENDING)
        {
            break searched_from + at;
        }
        searched_from = buffer.len().saturating_sub(ENDING.len() - 1);
        if buffer.len() >= MAX_HEADER + ENDING.len() {
            return Err(RequestError::TooLong);
        }
        let n = stream.read(&mut chunk).await.map_err(RequestError::Io)?;
        if n == 0 {
            return Err(RequestError::Io(io::ErrorKind::UnexpectedEof.into()));
        }
        buffer.extend_from_slice(&chunk[..n]);
    };
    let path = request_path(&buffer[..end + 2]).map_err(RequestError::Malformed)?;
    if !paths.contains(&path) {
        return Err(RequestError::Mismatch);
    }
    Ok(buffer.split_off(end + ENDING.len()))
}

/// Puts the `http` header obfuscation in front of a protocol handler.
#[derive(Debug)]
pub struct HttpHeaderHandler {
    config: Arc<HttpHeaderConfig>,
    inner: Box<dyn TcpServerHandler>,
}

impl HttpHeaderHandler {
    pub fn new(config: HttpHeaderConfig, inner: Box<dyn TcpServerHandler>) -> Self {
        Self {
            config: Arc::new(config),
            inner,
        }
    }
}

#[async_trait]
impl TcpServerHandler for HttpHeaderHandler {
    async fn setup_server_stream(
        &self,
        mut stream: Box<dyn AsyncStream>,
    ) -> io::Result<TcpServerSetupResult> {
        let (response, error) = match read_request(&mut stream, &self.config.paths).await {
            Ok(rest) => {
                let stream = HttpHeaderStream {
                    inner: stream,
                    rest,
                    rest_offset: 0,
                    response: Some((self.config.response(), 0)),
                };
                return self.inner.setup_server_stream(Box::new(stream)).await;
            }
            Err(RequestError::Mismatch) => (
                error_response("404", "Not Found"),
                io::Error::new(io::ErrorKind::InvalidData, "HTTP header mismatch"),
            ),
            Err(RequestError::TooLong) => (
                error_response("400", "Bad Request"),
                io::Error::new(io::ErrorKind::InvalidData, "HTTP header too long"),
            ),
            Err(RequestError::Malformed(reason)) => (
                error_response("400", "Bad Request"),
                io::Error::new(io::ErrorKind::InvalidData, format!("HTTP header: {reason}")),
            ),
            Err(RequestError::Io(error)) => (error_response("400", "Bad Request"), error),
        };
        // `Conn.Close` without a response sent: the error response by reason.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            stream.write_all(&response).await?;
            stream.flush().await?;
            stream.shutdown().await
        })
        .await;
        Err(error)
    }
}

/// The connection behind a matched request header.
struct HttpHeaderStream {
    inner: Box<dyn AsyncStream>,
    /// Read past the request header.
    rest: Vec<u8>,
    rest_offset: usize,
    /// The response header and how much of it is written; `None` once written.
    response: Option<(Vec<u8>, usize)>,
}

impl HttpHeaderStream {
    fn poll_write_response(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while let Some((response, written)) = &mut self.response {
            if *written == response.len() {
                self.response = None;
                break;
            }
            let n = ready!(Pin::new(&mut self.inner).poll_write(cx, &response[*written..]))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            *written += n;
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for HttpHeaderStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.rest_offset < this.rest.len() {
            let n = (this.rest.len() - this.rest_offset).min(buf.remaining());
            buf.put_slice(&this.rest[this.rest_offset..this.rest_offset + n]);
            this.rest_offset += n;
            if this.rest_offset == this.rest.len() {
                this.rest = Vec::new();
                this.rest_offset = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for HttpHeaderStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        ready!(this.poll_write_response(cx))?;
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this
            .response
            .as_ref()
            .is_some_and(|(_, written)| *written > 0)
        {
            ready!(this.poll_write_response(cx))?;
        }
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Some((_, 0)) = &this.response {
            // Nothing was sent back: `Conn.Close` answers with the 400 response.
            this.response = Some((error_response("400", "Bad Request"), 0));
        }
        ready!(this.poll_write_response(cx))?;
        ready!(Pin::new(&mut this.inner).poll_flush(cx))?;
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

impl AsyncPing for HttpHeaderStream {
    fn supports_ping(&self) -> bool {
        false
    }

    fn poll_write_ping(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        Poll::Ready(Ok(false))
    }
}

impl AsyncStream for HttpHeaderStream {
    fn local_addr(&self) -> Option<std::net::SocketAddr> {
        self.inner.local_addr()
    }

    fn peer_addr(&self) -> Option<std::net::SocketAddr> {
        self.inner.peer_addr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    fn config(header: Value) -> HttpHeaderConfig {
        HttpHeaderConfig::from_tcp_header(Some(&header))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn configuration_follows_xray_defaults() {
        assert_eq!(HttpHeaderConfig::from_tcp_header(None).unwrap(), None);
        assert_eq!(
            HttpHeaderConfig::from_tcp_header(Some(&serde_json::json!({"type": "none"}))).unwrap(),
            None
        );
        assert!(
            HttpHeaderConfig::from_tcp_header(Some(&serde_json::json!({"type": "srtp"}))).is_err()
        );
        let default = config(serde_json::json!({"type": "http"}));
        assert_eq!(default.paths, ["/"]);
        let response = String::from_utf8(default.response()).unwrap();
        assert!(
            response.starts_with("HTTP/1.1 200 OK\r\nContent-Type: "),
            "{response}"
        );
        assert!(response.contains("\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\nPragma: no-cache\r\nCache-Control: "));
        assert!(response.contains("\r\nDate: ") && response.ends_with(" GMT\r\n\r\n"));

        let custom = config(serde_json::json!({"type": "http",
            "request": {"path": "/a,/b", "headers": {"Host": ["x.example"]}},
            "response": {"version": "1.0", "status": "201", "headers": {"Server": "nginx", "Date": ["today"]}}}));
        assert_eq!(custom.paths, ["/a", "/b"]);
        assert_eq!(
            custom.response(),
            b"HTTP/1.0 201 OK\r\nDate: today\r\nServer: nginx\r\n\r\n"
        );

        let ss = HttpHeaderConfig::for_shadowsocks("", "cdn.example").unwrap();
        assert_eq!(ss.paths, ["/"]);
        assert_eq!(
            HttpHeaderConfig::for_shadowsocks("/ss", "").unwrap().paths,
            ["/ss"]
        );
        assert!(HttpHeaderConfig::for_shadowsocks("", "").is_none());
    }

    #[test]
    fn request_paths_are_read_as_go_reads_them() {
        let path = |h: &str| request_path(h.as_bytes());
        assert_eq!(path("GET /a?x=1 HTTP/1.1\r\nHost: h\r\n").unwrap(), "/a");
        assert_eq!(path("POST /a%20b HTTP/1.0\r\n").unwrap(), "/a b");
        assert_eq!(
            path("GET http://h.example/p/q HTTP/1.1\r\n").unwrap(),
            "/p/q"
        );
        assert_eq!(path("GET http://h.example HTTP/1.1\r\n").unwrap(), "");
        assert!(path("GET /a HTTP/x\r\n").is_err());
        assert!(path("GET /a\r\n").is_err());
        assert!(path("G(T /a HTTP/1.1\r\n").is_err());
        assert!(path("GET /a HTTP/1.1\r\nno colon\r\n").is_err());
        assert!(path("GET /%zz HTTP/1.1\r\n").is_err());
    }

    /// Every async test here ends within 10 s, so a hang fails instead of blocking.
    async fn within(test: impl std::future::Future<Output = ()>) {
        tokio::time::timeout(std::time::Duration::from_secs(10), test)
            .await
            .expect("test timed out");
    }

    #[tokio::test]
    async fn matching_requests_are_unwrapped_and_answered_once() {
        within(matching_request()).await;
    }

    async fn matching_request() {
        let config = config(serde_json::json!({"type": "http", "request": {"path": ["/x"]}}));
        let (server, mut client) = tokio::io::duplex(1 << 16);
        client
            .write_all(b"GET /x HTTP/1.1\r\nHost: a\r\n\r\npayload")
            .await
            .unwrap();
        let mut server: Box<dyn AsyncStream> = Box::new(server);
        let rest = read_request(&mut server, &config.paths).await.unwrap();
        let mut stream = HttpHeaderStream {
            inner: server,
            rest,
            rest_offset: 0,
            response: Some((config.response(), 0)),
        };
        let mut got = [0u8; 7];
        stream.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"payload");
        stream.write_all(b"one").await.unwrap();
        stream.write_all(b"two").await.unwrap();
        stream.shutdown().await.unwrap();
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).await.unwrap();
        let reply = String::from_utf8(reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(reply.ends_with("\r\n\r\nonetwo"), "{reply}");
        assert_eq!(reply.matches("HTTP/1.1").count(), 1);
    }

    #[tokio::test]
    async fn a_connection_closed_before_any_reply_gets_the_400() {
        within(closed_before_reply()).await;
    }

    async fn closed_before_reply() {
        let (server, mut client) = tokio::io::duplex(1 << 16);
        let mut stream = HttpHeaderStream {
            inner: Box::new(server),
            rest: Vec::new(),
            rest_offset: 0,
            response: Some((b"HTTP/1.1 200 OK\r\n\r\n".to_vec(), 0)),
        };
        stream.shutdown().await.unwrap();
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).await.unwrap();
        assert!(reply.starts_with(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n"));
    }

    #[derive(Debug)]
    struct Unreachable;

    #[async_trait]
    impl TcpServerHandler for Unreachable {
        async fn setup_server_stream(
            &self,
            _: Box<dyn AsyncStream>,
        ) -> io::Result<TcpServerSetupResult> {
            unreachable!("a refused request does not reach the protocol")
        }
    }

    #[tokio::test]
    async fn wrong_paths_get_404_and_oversized_headers_400() {
        within(refusals()).await;
    }

    async fn refusals() {
        let handler = HttpHeaderHandler::new(
            config(serde_json::json!({"type": "http", "request": {"path": ["/x"]}})),
            Box::new(Unreachable),
        );
        for (request, status) in [
            (b"GET /y HTTP/1.1\r\n\r\n".to_vec(), "404 Not Found"),
            (
                [b"GET /x HTTP/1.1\r\nA: ".as_slice(), &[b'a'; 9000]].concat(),
                "400 Bad Request",
            ),
            (b"\x16\x03\x01 not http\r\n\r\n".to_vec(), "400 Bad Request"),
        ] {
            let (server, mut client) = tokio::io::duplex(1 << 16);
            client.write_all(&request).await.unwrap();
            assert!(handler.setup_server_stream(Box::new(server)).await.is_err());
            let mut reply = Vec::new();
            client.read_to_end(&mut reply).await.unwrap();
            let reply = String::from_utf8(reply).unwrap();
            assert!(
                reply.starts_with(&format!("HTTP/1.1 {status}\r\n")),
                "{reply}"
            );
        }
    }
}
