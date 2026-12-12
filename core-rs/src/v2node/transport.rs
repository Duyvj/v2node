//! The HTTP-based transports of a node (xray `streamSettings.network`): WebSocket,
//! HTTPUpgrade, gRPC ([`super::grpc`]) and XHTTP ([`super::xhttp`]), between
//! the TLS/REALITY layer and the protocol handler.
//!
//! The panel's `network_settings` are read as xray reads them (`infra/conf/transport_method.go`)
//! and the server side behaves as xray's hubs do (`transport/internet/*/hub.go`). Every proxied
//! stream still goes through the protocol handler, with the client address the limiter and the
//! online list must see (`X-Forwarded-For` only from a trusted front).

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use super::panel::{NodeInfo, SECURITY_REALITY};
use crate::async_stream::{AsyncPing, AsyncStream};
use crate::config::WebsocketPingType;
use crate::resolver::Resolver;
use crate::tcp::tcp_handler::{TcpServerHandler, TcpServerSetupResult};

/// xray policy `Handshake` for a stream a multiplexed transport carries, and the outbound
/// connection allowance (as in `node.rs`).
pub(super) const STREAM_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(4);
pub(super) const STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Go's `http.Server{MaxHeaderBytes: 8192}` reads up to 4096 bytes more before it answers 431.
const WS_HEADER_LIMIT: usize = 8192 + 4096;
/// `io.LimitReader(conn, 12288)` in the HTTPUpgrade hub.
const UPGRADE_REQUEST_LIMIT: usize = 12288;

fn unsupported(what: impl std::fmt::Display) -> String {
    format!("v2node-core-rs does not support {what}")
}

/// The transport of a node, with its settings as xray builds them.
#[derive(Debug, Clone)]
pub(super) enum Transport {
    Tcp,
    Ws(WsConfig),
    HttpUpgrade(UpgradeConfig),
    Grpc(GrpcConfig),
    Xhttp(Box<super::xhttp::XhttpConfig>),
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct WsConfig {
    /// `host`, or a `host` key of `headers`; empty: any Host.
    pub host: String,
    /// `GetNormalizedPath()` of the path without its `ed` parameter.
    pub path: String,
    pub heartbeat_period: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct UpgradeConfig {
    pub host: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct GrpcConfig {
    /// `getServiceName()`, `getTunStreamName()`, `getTunMultiStreamName()`.
    pub service: String,
    pub tun: String,
    pub tun_multi: String,
    pub idle_timeout: u32,
    pub health_check_timeout: u32,
}

impl Transport {
    /// The transport `buildVLess`/`buildVMess`/`buildTrojan`/`buildAnyTLS` give the node, or the
    /// error the Go core returns for it. What this core cannot serve is refused as unsupported.
    pub(super) fn of(info: &NodeInfo) -> Result<Self, String> {
        let kind = info.node_type.as_str();
        let given = info.network_settings_given;
        // VLESS and VMess take the network only together with its settings.
        if !given && matches!(kind, "vless" | "vmess") {
            if !info.trusted_x_forwarded_for.is_empty() {
                return Err(
                    "stream settings must be configured to set trusted X-Forwarded-For headers"
                        .into(),
                );
            }
            return Ok(Self::Tcp);
        }
        let network = match (kind, info.network.as_str()) {
            // Trojan maps an empty network to tcp; AnyTLS nodes are sent with "tcp" (an empty
            // one is accepted as tcp here).
            ("trojan" | "anytls", "") => "tcp",
            (_, network) => network,
        };
        let allowed: &[&str] = if kind == "trojan" {
            &["tcp", "ws", "grpc"]
        } else {
            &["tcp", "ws", "grpc", "httpupgrade", "splithttp", "xhttp"]
        };
        if given && !allowed.contains(&network) {
            return Err("the network type is not vail".into());
        }
        let null = Value::Null;
        let settings = info.network_settings.as_ref().unwrap_or(&null);
        let transport = match network {
            "tcp" | "raw" => {
                check_tcp(settings)?;
                Self::Tcp
            }
            "ws" | "websocket" => Self::Ws(ws_config(settings)?),
            "httpupgrade" => Self::HttpUpgrade(upgrade_config(settings)?),
            "grpc" => Self::Grpc(grpc_config(settings)?),
            "xhttp" | "splithttp" => {
                Self::Xhttp(Box::new(super::xhttp::XhttpConfig::build(settings)?))
            }
            other => return Err(unsupported(format_args!("network {other}"))),
        };
        if info.security == SECURITY_REALITY
            && matches!(transport, Self::Ws(_) | Self::HttpUpgrade(_))
        {
            return Err("REALITY only supports RAW, XHTTP and gRPC for now.".into());
        }
        Ok(transport)
    }

    pub(super) fn is_tcp(&self) -> bool {
        matches!(self, Self::Tcp)
    }

    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Ws(_) => "ws",
            Self::HttpUpgrade(_) => "httpupgrade",
            Self::Grpc(_) => "grpc",
            Self::Xhttp(_) => "xhttp",
        }
    }

    /// Puts the transport in front of the protocol handler.
    pub(super) fn wrap(
        &self,
        protocol: Box<dyn TcpServerHandler>,
        trusted_xff: &[String],
        resolver: &Arc<dyn Resolver>,
    ) -> io::Result<Box<dyn TcpServerHandler>> {
        let trusted: Arc<[String]> = trusted_xff.into();
        Ok(match self {
            Self::Tcp => protocol,
            Self::Ws(config) => Box::new(WsServer {
                config: config.clone(),
                trusted,
                inner: protocol,
            }),
            Self::HttpUpgrade(config) => Box::new(UpgradeServer {
                config: config.clone(),
                trusted,
                inner: protocol,
            }),
            Self::Grpc(config) => Box::new(super::grpc::GrpcServer::new(
                config,
                protocol.into(),
                resolver.clone(),
                trusted,
            )),
            Self::Xhttp(config) => Box::new(super::xhttp::XhttpServer::new(
                (**config).clone(),
                protocol.into(),
                resolver.clone(),
                trusted,
            )),
        })
    }
}

/// The ALPN list of the node's TLS server: xray's default `["h2", "http/1.1"]`
/// (`tls/config.go`), and only `h2` for gRPC (`WithNextProto("h2")`).
pub(super) fn tls_alpn(info: &NodeInfo) -> Vec<String> {
    match Transport::of(info) {
        Ok(Transport::Grpc(_)) => vec!["h2".into()],
        _ => vec!["h2".into(), "http/1.1".into()],
    }
}

/// Go's `json.Unmarshal` into a struct of the settings: unknown fields are ignored, `null` is
/// the zero value, a wrong type is an error.
fn settings_of<T: for<'de> Deserialize<'de> + Default>(
    settings: &Value,
    what: &str,
) -> Result<T, String> {
    match settings {
        Value::Null => Ok(T::default()),
        // PHP's empty array: no settings (the panel sends `[]` for an empty object).
        Value::Array(items) if items.is_empty() => Ok(T::default()),
        _ => serde_json::from_value(settings.clone())
            .map_err(|e| format!("unmarshal {what} settings error: {e}")),
    }
}

fn check_tcp(settings: &Value) -> Result<(), String> {
    #[derive(Default, Deserialize)]
    struct Tcp {
        header: Option<Value>,
        #[serde(rename = "acceptProxyProtocol")]
        _accept_proxy_protocol: Option<bool>,
    }
    let tcp: Tcp = settings_of(settings, "tcp")?;
    // `none` or `http` (xray's TCP header obfuscation, served by `http_header`).
    super::http_header::HttpHeaderConfig::from_tcp_header(tcp.header.as_ref())
        .map(|_| ())
        .map_err(|_| unsupported("network setting header"))
}

/// `GetNormalizedPath()` of ws and httpupgrade.
fn normalized_path(path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

/// `WebSocketConfig.Build` / `HttpUpgradeConfig.Build`: a non-empty `ed` query parameter is the
/// client's early-data size and is taken out of the path the server compares.
fn strip_early_data(path: &str) -> String {
    let Some((base, query)) = path.split_once('?') else {
        return path.to_string();
    };
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    if !pairs
        .iter()
        .find(|(name, _)| name == "ed")
        .is_some_and(|(_, value)| !value.is_empty())
    {
        return path.to_string();
    }
    // `url.Values.Encode` sorts by key.
    let mut rest: Vec<_> = pairs.into_iter().filter(|(name, _)| name != "ed").collect();
    rest.sort_by(|a, b| a.0.cmp(&b.0));
    if rest.is_empty() {
        return base.to_string();
    }
    let mut encoded = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in &rest {
        encoded.append_pair(name, value);
    }
    format!("{base}?{}", encoded.finish())
}

fn ws_config(settings: &Value) -> Result<WsConfig, String> {
    #[derive(Default, Deserialize)]
    struct Ws {
        host: Option<String>,
        path: Option<String>,
        headers: Option<HashMap<String, String>>,
        #[serde(rename = "acceptProxyProtocol")]
        _accept_proxy_protocol: Option<bool>,
        #[serde(rename = "heartbeatPeriod")]
        heartbeat_period: Option<u32>,
    }
    let ws: Ws = settings_of(settings, "ws")?;
    let mut host = ws.host.unwrap_or_default();
    if host.is_empty()
        && let Some(value) =
            ws.headers.iter().flatten().find_map(|(name, value)| {
                name.eq_ignore_ascii_case("host").then_some(value.clone())
            })
    {
        host = value;
    }
    Ok(WsConfig {
        host,
        path: normalized_path(&strip_early_data(&ws.path.unwrap_or_default())),
        heartbeat_period: ws.heartbeat_period.unwrap_or(0),
    })
}

fn upgrade_config(settings: &Value) -> Result<UpgradeConfig, String> {
    #[derive(Default, Deserialize)]
    struct Upgrade {
        host: Option<String>,
        path: Option<String>,
        headers: Option<HashMap<String, String>>,
        #[serde(rename = "acceptProxyProtocol")]
        _accept_proxy_protocol: Option<bool>,
    }
    let upgrade: Upgrade = settings_of(settings, "httpupgrade")?;
    if upgrade
        .headers
        .iter()
        .flatten()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"))
    {
        return Err(
            "Failed to build HTTPUpgrade config. > \"headers\" can't contain \"host\"".into(),
        );
    }
    Ok(UpgradeConfig {
        host: upgrade.host.unwrap_or_default(),
        path: normalized_path(&strip_early_data(&upgrade.path.unwrap_or_default())),
    })
}

/// Go's `url.PathEscape`.
fn path_escape(segment: &str) -> String {
    const ESCAPE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~')
        .remove(b'$')
        .remove(b'&')
        .remove(b'+')
        .remove(b',')
        .remove(b':')
        .remove(b'=')
        .remove(b'@');
    percent_encoding::utf8_percent_encode(segment, ESCAPE).to_string()
}

/// `grpc/config.go`: a plain service name serves `/<name>/Tun` and `/<name>/TunMulti`; a name
/// starting with `/` is a custom path `/<a>/<b>/<tun>|<tunMulti>`.
fn grpc_names(service_name: &str) -> (String, String, String) {
    if !service_name.starts_with('/') {
        return (
            path_escape(service_name),
            "Tun".to_string(),
            "TunMulti".to_string(),
        );
    }
    let last = service_name.rfind('/').unwrap_or(0);
    let service = service_name[1..last.max(1)]
        .split('/')
        .map(path_escape)
        .collect::<Vec<_>>()
        .join("/");
    let ending = &service_name[last + 1..];
    let names: Vec<&str> = ending.split('|').collect();
    let tun = path_escape(names[0]);
    let tun_multi = path_escape(names.get(1).copied().unwrap_or(names[0]));
    (service, tun, tun_multi)
}

fn grpc_config(settings: &Value) -> Result<GrpcConfig, String> {
    #[derive(Default, Deserialize)]
    struct Grpc {
        #[serde(rename = "serviceName")]
        service_name: Option<String>,
        idle_timeout: Option<i32>,
        health_check_timeout: Option<i32>,
        // Client-side settings, read so that a wrong type is the Go error.
        #[serde(rename = "multiMode")]
        _multi_mode: Option<bool>,
        #[serde(rename = "authority")]
        _authority: Option<String>,
        #[serde(rename = "permit_without_stream")]
        _permit_without_stream: Option<bool>,
        #[serde(rename = "initial_windows_size")]
        _initial_windows_size: Option<i32>,
        #[serde(rename = "user_agent")]
        _user_agent: Option<String>,
    }
    let grpc: Grpc = settings_of(settings, "grpc")?;
    let (service, tun, tun_multi) = grpc_names(&grpc.service_name.unwrap_or_default());
    Ok(GrpcConfig {
        service,
        tun,
        tun_multi,
        idle_timeout: grpc.idle_timeout.unwrap_or(0).max(0) as u32,
        health_check_timeout: grpc.health_check_timeout.unwrap_or(0).max(0) as u32,
    })
}

/// xray's `Int32Range`: a number, or a string `"a"`, `"a-b"` (negative bounds allowed), with
/// `From <= To`.
pub(super) fn int32_range(value: Option<&Value>, name: &str) -> Result<(i32, i32), String> {
    let invalid = || {
        format!(
            "unmarshal xhttp settings error: {name}: Invalid integer range, expected either string of form \"1-2\" or plain integer."
        )
    };
    let (a, b) = match value {
        None | Some(Value::Null) => (0, 0),
        Some(Value::Number(n)) => {
            let n = n
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(invalid)?;
            (n, n)
        }
        Some(Value::String(s)) => {
            if s.is_empty() {
                (0, 0)
            } else if let Ok(n) = s.parse::<i32>() {
                (n, n)
            } else {
                // "-114-514", "-1919--810", "114-514": split at the dash after the first number.
                let start = usize::from(s.starts_with('-'));
                let dash = s[start..].find('-').ok_or_else(invalid)? + start;
                let left = s[..dash].trim().parse::<i32>().map_err(|_| invalid())?;
                let right = s[dash + 1..].trim().parse::<i32>().map_err(|_| invalid())?;
                (left, right)
            }
        }
        Some(_) => return Err(invalid()),
    };
    Ok((a.min(b), a.max(b)))
}

/// `internet.IsValidHTTPHost`: the request's host (without its port) equals the configured
/// one, ignoring case.
pub(super) fn is_valid_http_host(request: &str, config: &str) -> bool {
    let request = request.to_ascii_lowercase();
    let config = config.to_ascii_lowercase();
    if request.contains(':') {
        return split_host_port(&request).is_some_and(|host| host == config);
    }
    request == config
}

/// The host part of Go's `net.SplitHostPort`, `None` where Go fails.
fn split_host_port(value: &str) -> Option<&str> {
    let colon = value.rfind(':')?;
    if let Some(rest) = value.strip_prefix('[') {
        let end = rest.find(']')?;
        // "]" must be followed by ":port".
        if colon != end + 2 {
            return None;
        }
        let host = &rest[..end];
        if host.contains('[') || host.contains(']') {
            return None;
        }
        return Some(host);
    }
    let host = &value[..colon];
    if host.contains(':') || host.contains('[') || host.contains(']') {
        return None;
    }
    Some(host)
}

/// xray's `net.ParseAddress` when it yields an IP.
fn parse_ip(value: &str) -> Option<IpAddr> {
    let mut value = value;
    if value.len() >= 2 && value.starts_with('[') && value.ends_with(']') {
        value = &value[1..value.len() - 1];
    }
    let edge = |c: Option<char>| c.is_some_and(|c| !c.is_ascii_alphanumeric());
    if edge(value.chars().next()) || edge(value.chars().last()) {
        value = value.trim();
    }
    value.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
}

/// `ApplyTrustedXForwardedFor` (`common/protocol/http/headers.go`): the first
/// `X-Forwarded-For` address replaces the peer when the request carries one of the trusted
/// headers (the node's `trusted_x_forwarded_for` names headers a trusted front adds).
pub(crate) fn apply_trusted_xff(
    headers: &http::HeaderMap,
    trusted: &[String],
    peer: Option<SocketAddr>,
) -> Option<SocketAddr> {
    let Some(value) = headers
        .get("x-forwarded-for")
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .filter(|v| !v.is_empty())
    else {
        return peer;
    };
    for name in trusted {
        let present = http::HeaderName::from_bytes(name.as_bytes())
            .is_ok_and(|name| headers.contains_key(name));
        if present {
            let first = value.split(',').next().unwrap_or("");
            return match parse_ip(first) {
                Some(ip) => Some(SocketAddr::new(ip, 0)),
                None => peer,
            };
        }
    }
    // Client-controlled text stays below warning (xray logs these at warning and error).
    if trusted.is_empty() {
        log::debug!(
            "received X-Forwarded-For from {peer:?} but trusted_x_forwarded_for is not configured; using the real remote address"
        );
    } else {
        log::info!("ignored potentially forged X-Forwarded-For from {peer:?}: {value}");
    }
    peer
}

/// One HTTP/1.x request head, as Go's `http.ReadRequest` sees it.
#[derive(Debug)]
pub(super) struct RequestHead {
    pub method: String,
    pub minor_version: u8,
    pub headers: http::HeaderMap,
    /// `req.Host`: the host of an absolute target, else the first `Host` header.
    pub host: String,
    /// `req.URL.Path`, unescaped; `None` for a target Go cannot parse.
    pub path: Option<Vec<u8>>,
}

impl RequestHead {
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
    }

    /// gorilla's `tokenListContainsValue`.
    fn has_token(&self, name: &str, token: &str) -> bool {
        self.headers.get_all(name).iter().any(|value| {
            String::from_utf8_lossy(value.as_bytes())
                .split(',')
                .any(|item| item.trim().eq_ignore_ascii_case(token))
        })
    }

    fn has_body(&self) -> bool {
        self.headers.contains_key(http::header::TRANSFER_ENCODING)
            || self
                .header("content-length")
                .is_some_and(|v| v.trim() != "0")
    }
}

/// `url.PathUnescape` of the path of a request target.
fn unescape_path(path: &str) -> Option<Vec<u8>> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let text = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(text, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

/// The host and unescaped path of a request target (`url.ParseRequestURI`).
fn parse_target(target: &str) -> (Option<String>, Option<Vec<u8>>) {
    let without_query = target.split_once('?').map_or(target, |(path, _)| path);
    if without_query.starts_with('/') {
        return (None, unescape_path(without_query));
    }
    if target == "*" {
        return (None, Some(b"*".to_vec()));
    }
    if let Some((scheme, rest)) = without_query.split_once("://")
        && !scheme.is_empty()
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        let (authority, path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, ""),
        };
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        return (Some(host.to_string()), unescape_path(path));
    }
    (None, None)
}

pub(super) enum ReadError {
    /// The connection ended or failed before a complete head.
    Io(io::Error),
    /// Not HTTP/1.x: Go's server answers 400.
    Malformed,
    /// The head exceeds the limit.
    TooLarge,
}

/// Reads one request head. `buffer` holds bytes already read; on success it keeps what follows
/// the head.
pub(super) async fn read_request(
    stream: &mut Box<dyn AsyncStream>,
    buffer: &mut Vec<u8>,
    limit: usize,
) -> Result<RequestHead, ReadError> {
    loop {
        let mut headers = [httparse::EMPTY_HEADER; 100];
        let mut request = httparse::Request::new(&mut headers);
        match request.parse(buffer) {
            Ok(httparse::Status::Complete(length)) => {
                let head = head_of(&request).ok_or(ReadError::Malformed)?;
                buffer.drain(..length);
                return Ok(head);
            }
            Ok(httparse::Status::Partial) => {}
            Err(httparse::Error::TooManyHeaders) => return Err(ReadError::TooLarge),
            Err(_) => return Err(ReadError::Malformed),
        }
        if buffer.len() >= limit {
            return Err(ReadError::TooLarge);
        }
        let start = buffer.len();
        buffer.resize(limit, 0);
        let read = stream.read(&mut buffer[start..]).await;
        match read {
            Ok(0) => {
                buffer.truncate(start);
                return Err(ReadError::Io(io::ErrorKind::UnexpectedEof.into()));
            }
            Ok(count) => buffer.truncate(start + count),
            Err(error) => {
                buffer.truncate(start);
                return Err(ReadError::Io(error));
            }
        }
    }
}

fn head_of(request: &httparse::Request<'_, '_>) -> Option<RequestHead> {
    let mut headers = http::HeaderMap::new();
    for header in request.headers.iter() {
        let name = http::HeaderName::from_bytes(header.name.as_bytes()).ok()?;
        let value = http::HeaderValue::from_bytes(header.value).ok()?;
        headers.append(name, value);
    }
    let target = request.path?;
    let (url_host, path) = parse_target(target);
    let host = url_host.unwrap_or_else(|| {
        headers
            .get(http::header::HOST)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .unwrap_or_default()
    });
    Some(RequestHead {
        method: request.method?.to_string(),
        minor_version: request.version?,
        headers,
        host,
        path,
    })
}

/// An HTTP/1.1 response as Go's server writes it for an empty or `http.Error` reply.
fn response(status: http::StatusCode, gorilla: bool, close: bool) -> Vec<u8> {
    let reason = status.canonical_reason().unwrap_or("");
    let date = httpdate::fmt_http_date(std::time::SystemTime::now());
    let mut text = format!("HTTP/1.1 {} {reason}\r\n", status.as_u16());
    if close {
        text.push_str("Connection: close\r\n");
    }
    if gorilla {
        let body = format!("{reason}\n");
        text.push_str(&format!(
            "Content-Length: {}\r\nContent-Type: text/plain; charset=utf-8\r\nDate: {date}\r\nSec-Websocket-Version: 13\r\nX-Content-Type-Options: nosniff\r\n\r\n{body}",
            body.len()
        ));
    } else if close && status == http::StatusCode::BAD_REQUEST {
        // The server's own reply to an unparsable request.
        text.push_str("Content-Type: text/plain; charset=utf-8\r\n\r\n400 Bad Request");
    } else {
        text.push_str(&format!("Date: {date}\r\nContent-Length: 0\r\n\r\n"));
    }
    text.into_bytes()
}

fn closed(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}

/// The early data of a `Sec-WebSocket-Protocol` header (`replacer` + `RawURLEncoding`).
pub(super) fn early_data(protocol: &str) -> Option<Vec<u8>> {
    let replaced: String = protocol
        .chars()
        .filter(|c| *c != '=')
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            c => c,
        })
        .collect();
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        base64::engine::GeneralPurposeConfig::new()
            .with_encode_padding(false)
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone),
    );
    engine.decode(replaced).ok().filter(|data| !data.is_empty())
}

/// gorilla's `isValidChallengeKey`.
fn is_valid_challenge_key(key: &str) -> bool {
    !key.is_empty()
        && base64::engine::general_purpose::STANDARD
            .decode(key)
            .is_ok_and(|key| key.len() == 16)
}

/// What the WebSocket hub does with a request head.
#[derive(Debug, PartialEq)]
pub(super) enum WsDecision {
    /// Reply with this status (gorilla's `http.Error` replies when `gorilla`) and wait for the
    /// next request on the connection.
    Reply {
        status: http::StatusCode,
        gorilla: bool,
    },
    Upgrade {
        accept: String,
        protocol: Option<String>,
        early_data: Option<Vec<u8>>,
    },
}

/// `requestHandler.ServeHTTP` (`websocket/hub.go`) and gorilla's `Upgrader.Upgrade` checks.
pub(super) fn ws_decide(config: &WsConfig, request: &RequestHead) -> WsDecision {
    let reply = |status, gorilla| WsDecision::Reply { status, gorilla };
    if !config.host.is_empty() && !is_valid_http_host(&request.host, &config.host) {
        log::debug!(
            "failed to validate host, request: {}, config: {}",
            request.host,
            config.host
        );
        return reply(http::StatusCode::NOT_FOUND, false);
    }
    if request.path.as_deref() != Some(config.path.as_bytes()) {
        log::debug!(
            "failed to validate path, request: {}, config: {}",
            String::from_utf8_lossy(request.path.as_deref().unwrap_or_default()),
            config.path
        );
        return reply(http::StatusCode::NOT_FOUND, false);
    }
    let mut protocol = None;
    let mut early = None;
    if let Some(value) = request
        .header("sec-websocket-protocol")
        .filter(|v| !v.is_empty())
        && let Some(data) = early_data(&value)
    {
        early = Some(data);
        protocol = Some(value);
    }
    if !request.has_token("connection", "upgrade") || !request.has_token("upgrade", "websocket") {
        return reply(http::StatusCode::BAD_REQUEST, true);
    }
    if request.method != "GET" {
        return reply(http::StatusCode::METHOD_NOT_ALLOWED, true);
    }
    if !request.has_token("sec-websocket-version", "13") {
        return reply(http::StatusCode::BAD_REQUEST, true);
    }
    let key = request.header("sec-websocket-key").unwrap_or_default();
    if !is_valid_challenge_key(&key) {
        return reply(http::StatusCode::BAD_REQUEST, true);
    }
    WsDecision::Upgrade {
        accept: crate::websocket::create_websocket_key_response(key),
        protocol,
        early_data: early,
    }
}

/// The WebSocket transport (`websocket/hub.go`, served by Go's HTTP/1.1 server).
pub(super) struct WsServer {
    config: WsConfig,
    trusted: Arc<[String]>,
    inner: Box<dyn TcpServerHandler>,
}

impl std::fmt::Debug for WsServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsServer")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl TcpServerHandler for WsServer {
    async fn setup_server_stream(
        &self,
        mut stream: Box<dyn AsyncStream>,
    ) -> io::Result<TcpServerSetupResult> {
        let peer = stream.peer_addr();
        let mut buffer = Vec::new();
        // Requests are served on the connection until one upgrades it (all within the node's
        // handshake allowance).
        loop {
            let request = match read_request(&mut stream, &mut buffer, WS_HEADER_LIMIT).await {
                Ok(request) => request,
                Err(ReadError::Io(error)) => return Err(error),
                Err(ReadError::Malformed) => {
                    let _ = stream
                        .write_all(&response(http::StatusCode::BAD_REQUEST, false, true))
                        .await;
                    return Err(closed("malformed HTTP request"));
                }
                Err(ReadError::TooLarge) => {
                    let _ = stream
                        .write_all(&response(
                            http::StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                            false,
                            true,
                        ))
                        .await;
                    return Err(closed("request header too large"));
                }
            };
            let hosts = request.headers.get_all(http::header::HOST).iter().count();
            if request.path.is_none()
                || hosts > 1
                || (request.minor_version == 1 && hosts == 0 && request.host.is_empty())
            {
                let _ = stream
                    .write_all(&response(http::StatusCode::BAD_REQUEST, false, true))
                    .await;
                return Err(closed("bad HTTP request"));
            }
            match ws_decide(&self.config, &request) {
                WsDecision::Reply { status, gorilla } => {
                    // A body is not read: the connection is closed after the reply instead.
                    let close = request.minor_version == 0
                        || request.has_body()
                        || request.has_token("connection", "close");
                    stream.write_all(&response(status, gorilla, close)).await?;
                    stream.flush().await?;
                    if close {
                        return Err(closed("request refused"));
                    }
                }
                WsDecision::Upgrade {
                    accept,
                    protocol,
                    early_data,
                } => {
                    if !buffer.is_empty() || request.has_body() {
                        return Err(closed(
                            "websocket: client sent data before handshake is complete",
                        ));
                    }
                    let mut reply = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n"
                    );
                    if let Some(protocol) = &protocol {
                        reply.push_str(&format!("Sec-WebSocket-Protocol: {protocol}\r\n"));
                    }
                    reply.push_str("\r\n");
                    stream.write_all(reply.as_bytes()).await?;
                    stream.flush().await?;
                    let source = apply_trusted_xff(&request.headers, &self.trusted, peer);
                    // Pings only on xray's heartbeat (WsConn), never on idle.
                    let websocket = crate::websocket::WebsocketStream::new(
                        stream,
                        false,
                        WebsocketPingType::Disabled,
                        &[],
                    );
                    let conn =
                        WsConn::new(websocket, early_data, source, self.config.heartbeat_period);
                    return self.inner.setup_server_stream(Box::new(conn)).await;
                }
            }
        }
    }
}

/// An accepted WebSocket connection (`websocket/connection.go`): early data first, pongs as
/// soon as a ping is read (gorilla's default handler), and a ping every `heartbeatPeriod`
/// seconds when it is set.
pub(super) struct WsConn {
    ws: crate::websocket::WebsocketStream,
    early: Vec<u8>,
    offset: usize,
    peer: Option<SocketAddr>,
    heartbeat: Option<tokio::time::Interval>,
    ping_due: bool,
    flushing: bool,
}

impl WsConn {
    pub(super) fn new(
        ws: crate::websocket::WebsocketStream,
        early: Option<Vec<u8>>,
        peer: Option<SocketAddr>,
        heartbeat_period: u32,
    ) -> Self {
        let heartbeat = (heartbeat_period > 0).then(|| {
            let period = Duration::from_secs(u64::from(heartbeat_period));
            let mut interval =
                tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval
        });
        Self {
            ws,
            early: early.unwrap_or_default(),
            offset: 0,
            peer,
            heartbeat,
            ping_due: false,
            flushing: false,
        }
    }

    /// Sends a due ping or an owed pong; a pending flush is retried on the next poll.
    fn drive_control(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if let Some(heartbeat) = &mut self.heartbeat {
            while heartbeat.poll_tick(cx).is_ready() {
                self.ping_due = true;
            }
        }
        if self.ping_due || self.flushing || self.ws.owes_pong() {
            match self.ws.poll_control(cx, &mut self.ping_due) {
                Poll::Ready(Ok(())) => self.flushing = false,
                Poll::Ready(Err(error)) => return Err(error),
                Poll::Pending => self.flushing = true,
            }
        }
        Ok(())
    }
}

impl AsyncRead for WsConn {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.drive_control(cx)?;
        if this.offset < this.early.len() {
            let count = (this.early.len() - this.offset).min(buf.remaining());
            buf.put_slice(&this.early[this.offset..this.offset + count]);
            this.offset += count;
            if this.offset == this.early.len() {
                this.early = Vec::new();
                this.offset = 0;
            }
            return Poll::Ready(Ok(()));
        }
        let result = Pin::new(&mut this.ws).poll_read(cx, buf);
        if this.ws.owes_pong() {
            this.drive_control(cx)?;
        }
        result
    }
}

impl AsyncWrite for WsConn {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().ws).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().ws).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().ws).poll_shutdown(cx)
    }
}

impl AsyncPing for WsConn {
    fn supports_ping(&self) -> bool {
        false
    }

    fn poll_write_ping(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        Poll::Ready(Ok(false))
    }
}

impl AsyncStream for WsConn {
    fn local_addr(&self) -> Option<SocketAddr> {
        self.ws.local_addr()
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer.or_else(|| self.ws.peer_addr())
    }

    fn flow(&self) -> Option<&Arc<crate::control::flows::FlowEntry>> {
        self.ws.flow()
    }
}

/// The HTTPUpgrade transport (`httpupgrade/hub.go`).
pub(super) struct UpgradeServer {
    config: UpgradeConfig,
    trusted: Arc<[String]>,
    inner: Box<dyn TcpServerHandler>,
}

impl std::fmt::Debug for UpgradeServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpgradeServer")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// `server.upgrade` checks; `Err` closes the connection without a reply.
pub(super) fn upgrade_check(config: &UpgradeConfig, request: &RequestHead) -> Result<(), String> {
    if !config.host.is_empty() && !is_valid_http_host(&request.host, &config.host) {
        return Err(format!("bad host: {}", request.host));
    }
    if request.path.as_deref() != Some(config.path.as_bytes()) {
        return Err(format!(
            "bad path: {}",
            String::from_utf8_lossy(request.path.as_deref().unwrap_or_default())
        ));
    }
    let connection = request.header("connection").unwrap_or_default();
    let upgrade = request.header("upgrade").unwrap_or_default();
    if !connection.eq_ignore_ascii_case("upgrade") || !upgrade.eq_ignore_ascii_case("websocket") {
        return Err("unrecognized request".into());
    }
    Ok(())
}

#[async_trait]
impl TcpServerHandler for UpgradeServer {
    async fn setup_server_stream(
        &self,
        mut stream: Box<dyn AsyncStream>,
    ) -> io::Result<TcpServerSetupResult> {
        let peer = stream.peer_addr();
        let mut buffer = Vec::new();
        let request = match read_request(&mut stream, &mut buffer, UPGRADE_REQUEST_LIMIT).await {
            Ok(request) => request,
            Err(ReadError::Io(error)) => return Err(error),
            Err(ReadError::Malformed | ReadError::TooLarge) => {
                return Err(closed("malformed HTTP request"));
            }
        };
        upgrade_check(&self.config, &request).map_err(|e| closed(&e))?;
        let mut reply = String::from("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n");
        if let Some(key) = request
            .header("sec-websocket-key")
            .filter(|key| !key.is_empty())
        {
            reply.push_str(&format!(
                "Sec-Websocket-Accept: {}\r\n",
                crate::websocket::create_websocket_key_response(key)
            ));
        }
        reply.push_str("Upgrade: websocket\r\n\r\n");
        stream.write_all(reply.as_bytes()).await?;
        stream.flush().await?;
        let source = apply_trusted_xff(&request.headers, &self.trusted, peer);
        // Bytes the client sent after the request are its first payload (xray's hub drops
        // what its reader buffered; a client with early data may send them at once).
        let prefix = (!buffer.is_empty()).then_some(buffer);
        let upgraded = Upgraded::new(stream, prefix, source);
        self.inner.setup_server_stream(Box::new(upgraded)).await
    }
}

/// An upgraded connection: bytes to deliver first and the client address the transport found.
pub(super) struct Upgraded {
    inner: Box<dyn AsyncStream>,
    prefix: Vec<u8>,
    offset: usize,
    peer: Option<SocketAddr>,
}

impl Upgraded {
    pub(super) fn new(
        inner: Box<dyn AsyncStream>,
        prefix: Option<Vec<u8>>,
        peer: Option<SocketAddr>,
    ) -> Self {
        Self {
            inner,
            prefix: prefix.unwrap_or_default(),
            offset: 0,
            peer,
        }
    }
}

impl AsyncRead for Upgraded {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.offset < this.prefix.len() {
            let count = (this.prefix.len() - this.offset).min(buf.remaining());
            buf.put_slice(&this.prefix[this.offset..this.offset + count]);
            this.offset += count;
            if this.offset == this.prefix.len() {
                this.prefix = Vec::new();
                this.offset = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Upgraded {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

impl AsyncPing for Upgraded {
    fn supports_ping(&self) -> bool {
        self.inner.supports_ping()
    }

    fn poll_write_ping(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        Pin::new(&mut self.get_mut().inner).poll_write_ping(cx)
    }
}

impl AsyncStream for Upgraded {
    fn local_addr(&self) -> Option<SocketAddr> {
        self.inner.local_addr()
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer.or_else(|| self.inner.peer_addr())
    }

    fn flow(&self) -> Option<&Arc<crate::control::flows::FlowEntry>> {
        self.inner.flow()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2node::panel::NodeRaw;

    fn info(body: &str) -> NodeInfo {
        NodeInfo::build(&NodeRaw {
            body: base64::engine::general_purpose::STANDARD.encode(body),
            api_host: "http://panel".into(),
            node_id: 1,
            disable_sniffing: true,
        })
        .unwrap()
    }

    fn head(text: &str) -> RequestHead {
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut request = httparse::Request::new(&mut headers);
        assert!(request.parse(text.as_bytes()).unwrap().is_complete());
        head_of(&request).unwrap()
    }

    const KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";

    fn ws_request(path: &str, host: &str, extra: &str) -> String {
        format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\n{extra}\r\n"
        )
    }

    #[test]
    fn networks_follow_the_go_builders() {
        // VLESS/VMess take the network only with settings.
        assert!(
            Transport::of(&info(r#"{"protocol":"vless","network":"ws"}"#))
                .unwrap()
                .is_tcp()
        );
        assert_eq!(
            Transport::of(&info(
                r#"{"protocol":"vless","network":"ws","network_settings":null}"#
            ))
            .unwrap()
            .name(),
            "ws"
        );
        for (body, error) in [
            (
                r#"{"protocol":"vless","network":"quic","network_settings":{}}"#,
                "the network type is not vail",
            ),
            (
                r#"{"protocol":"vless","network":"","network_settings":{"path":"/"}}"#,
                "the network type is not vail",
            ),
            (
                r#"{"protocol":"trojan","network":"httpupgrade","network_settings":{"path":"/"}}"#,
                "the network type is not vail",
            ),
            (
                r#"{"protocol":"vless","network":"tcp","trusted_x_forwarded_for":["X-Real-IP"]}"#,
                "stream settings must be configured",
            ),
            (
                r#"{"protocol":"vless","tls":2,"network":"ws","network_settings":{"path":"/"}}"#,
                "REALITY only supports RAW, XHTTP and gRPC",
            ),
            (
                r#"{"protocol":"vless","network":"ws","network_settings":{"path":7}}"#,
                "unmarshal ws settings error",
            ),
            (
                r#"{"protocol":"vless","network":"httpupgrade","network_settings":{"headers":{"Host":"a"}}}"#,
                "\"headers\" can't contain \"host\"",
            ),
            (
                r#"{"protocol":"vless","network":"xhttp","network_settings":{"mode":"bogus"}}"#,
                "unsupported mode: bogus",
            ),
            (
                r#"{"protocol":"vless","network":"xhttp","network_settings":{"sessionIDPlacement":"body"}}"#,
                "unsupported session placement: body",
            ),
            (
                r#"{"protocol":"vless","network":"xhttp","network_settings":{"h2Params":{"MaxConcurrentStreams":"x"}}}"#,
                "failed to parse HTTP2Config",
            ),
            (
                r#"{"protocol":"vless","network":"tcp","network_settings":{"header":{"type":"srtp"}}}"#,
                "network setting header",
            ),
        ] {
            let result = Transport::of(&info(body));
            assert!(
                result.as_ref().is_err_and(|e| e.contains(error)),
                "{body}: {result:?}"
            );
        }
        // Trojan and AnyTLS take the network without settings too.
        for (body, name) in [
            (r#"{"protocol":"trojan","network":"ws"}"#, "ws"),
            (r#"{"protocol":"trojan","network":""}"#, "tcp"),
            (r#"{"protocol":"anytls","network":"grpc"}"#, "grpc"),
            (
                r#"{"protocol":"anytls","network":"httpupgrade"}"#,
                "httpupgrade",
            ),
            (
                r#"{"protocol":"vless","tls":2,"network":"grpc","network_settings":{}}"#,
                "grpc",
            ),
            (
                r#"{"protocol":"vless","tls":2,"network":"xhttp","network_settings":{}}"#,
                "xhttp",
            ),
            (
                r#"{"protocol":"vless","network":"splithttp","network_settings":[]}"#,
                "xhttp",
            ),
            (
                r#"{"protocol":"vless","network":"ws","network_settings":{"path":"/"},"trusted_x_forwarded_for":["X-Real-IP"]}"#,
                "ws",
            ),
            (
                r#"{"protocol":"vless","network":"tcp","network_settings":{"acceptProxyProtocol":true,"path":"/ignored"}}"#,
                "tcp",
            ),
        ] {
            assert_eq!(Transport::of(&info(body)).unwrap().name(), name, "{body}");
        }
    }

    #[test]
    fn ws_settings_are_built_as_xray_builds_them() {
        let config = |settings: &str| ws_config(&serde_json::from_str(settings).unwrap()).unwrap();
        let ws = config(r#"{"path":"ws?ed=2048","headers":{"Host":"a.example"}}"#);
        assert_eq!(ws.path, "/ws");
        assert_eq!(ws.host, "a.example");
        let ws = config(r#"{"path":"/ws?ed=2048&b=2&a=1","host":"h","headers":{"host":"x"}}"#);
        assert_eq!(ws.path, "/ws?a=1&b=2");
        assert_eq!(ws.host, "h");
        // Without `ed` the query stays part of the path (and never matches a request path).
        assert_eq!(config(r#"{"path":"/ws?x=1"}"#).path, "/ws?x=1");
        assert_eq!(config(r#"{}"#).path, "/");
        assert_eq!(config(r#"{"heartbeatPeriod":30}"#).heartbeat_period, 30);
        let upgrade = upgrade_config(&serde_json::json!({"path": "up?ed=99"})).unwrap();
        assert_eq!(upgrade.path, "/up");
    }

    #[test]
    fn http_host_rule_is_internets() {
        for (request, config, valid) in [
            ("a.example", "a.example", true),
            ("A.Example:443", "a.example", true),
            ("a.example:443", "a.example:443", false),
            ("b.example", "a.example", false),
            ("[::1]:80", "::1", true),
            ("[::1]", "::1", false),
            ("::1", "::1", false),
            ("", "a.example", false),
        ] {
            assert_eq!(
                is_valid_http_host(request, config),
                valid,
                "{request} {config}"
            );
        }
    }

    #[test]
    fn ws_handshake_rules() {
        let config = WsConfig {
            host: "a.example".into(),
            path: "/ws".into(),
            heartbeat_period: 0,
        };
        let upgrade = ws_decide(&config, &head(&ws_request("/ws", "a.example:80", "")));
        assert_eq!(
            upgrade,
            WsDecision::Upgrade {
                accept: "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=".into(),
                protocol: None,
                early_data: None
            }
        );
        let reply = |status: u16, gorilla| WsDecision::Reply {
            status: http::StatusCode::from_u16(status).unwrap(),
            gorilla,
        };
        // Host and path are checked first and answered 404.
        assert_eq!(
            ws_decide(&config, &head(&ws_request("/ws", "b.example", ""))),
            reply(404, false)
        );
        assert_eq!(
            ws_decide(&config, &head(&ws_request("/other", "a.example", ""))),
            reply(404, false)
        );
        assert_eq!(
            ws_decide(&config, &head(&ws_request("/ws/", "a.example", ""))),
            reply(404, false)
        );
        // An escaped path is compared unescaped; the query is not part of the path.
        assert!(matches!(
            ws_decide(
                &config,
                &head(&ws_request("/%77s?ed=2048", "a.example", ""))
            ),
            WsDecision::Upgrade { .. }
        ));
        // An absolute target carries the host.
        assert!(matches!(
            ws_decide(
                &config,
                &head(&ws_request("http://a.example/ws", "b.example", ""))
            ),
            WsDecision::Upgrade { .. }
        ));
        // gorilla's checks.
        let plain = "GET /ws HTTP/1.1\r\nHost: a.example\r\n\r\n";
        assert_eq!(ws_decide(&config, &head(plain)), reply(400, true));
        let post = ws_request("/ws", "a.example", "").replacen("GET", "POST", 1);
        assert_eq!(ws_decide(&config, &head(&post)), reply(405, true));
        let version = ws_request("/ws", "a.example", "").replace("Version: 13", "Version: 8");
        assert_eq!(ws_decide(&config, &head(&version)), reply(400, true));
        let key = ws_request("/ws", "a.example", "").replace(KEY, "c2hvcnQ=");
        assert_eq!(ws_decide(&config, &head(&key)), reply(400, true));
    }

    #[test]
    fn ws_early_data_is_decoded_and_echoed() {
        let config = WsConfig {
            host: String::new(),
            path: "/".into(),
            heartbeat_period: 0,
        };
        // Standard and URL-safe alphabets, padded or not.
        for encoded in ["_-8AAQ", "/+8AAQ==", "/+8AAQ"] {
            let decision = ws_decide(
                &config,
                &head(&ws_request(
                    "/",
                    "x",
                    &format!("Sec-WebSocket-Protocol: {encoded}\r\n"),
                )),
            );
            assert_eq!(
                decision,
                WsDecision::Upgrade {
                    accept: "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=".into(),
                    protocol: Some(encoded.into()),
                    early_data: Some(vec![0xff, 0xef, 0, 1]),
                },
                "{encoded}"
            );
        }
        // Not base64: no early data and no echo.
        let decision = ws_decide(
            &config,
            &head(&ws_request(
                "/",
                "x",
                "Sec-WebSocket-Protocol: chat, v2\r\n",
            )),
        );
        assert!(matches!(
            decision,
            WsDecision::Upgrade {
                protocol: None,
                early_data: None,
                ..
            }
        ));
    }

    #[test]
    fn httpupgrade_rules() {
        let config = UpgradeConfig {
            host: "a.example".into(),
            path: "/up".into(),
        };
        let request = |path: &str, host: &str, connection: &str, upgrade: &str| {
            head(&format!(
                "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: {connection}\r\nUpgrade: {upgrade}\r\n\r\n"
            ))
        };
        assert!(
            upgrade_check(
                &config,
                &request("/up", "a.example", "Upgrade", "WebSocket")
            )
            .is_ok()
        );
        assert!(
            upgrade_check(
                &config,
                &request("/up", "b.example", "upgrade", "websocket")
            )
            .is_err()
        );
        assert!(
            upgrade_check(
                &config,
                &request("/up/", "a.example", "upgrade", "websocket")
            )
            .is_err()
        );
        // Connection must be exactly "upgrade", not a token list.
        assert!(
            upgrade_check(
                &config,
                &request("/up", "a.example", "keep-alive, Upgrade", "websocket")
            )
            .is_err()
        );
        assert!(upgrade_check(&config, &request("/up", "a.example", "upgrade", "h2c")).is_err());
    }

    #[test]
    fn x_forwarded_for_only_from_a_trusted_front() {
        let peer = Some("10.0.0.1:5000".parse().unwrap());
        let headers = |pairs: &[(&str, &str)]| {
            let mut map = http::HeaderMap::new();
            for (name, value) in pairs {
                map.append(
                    http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    value.parse().unwrap(),
                );
            }
            map
        };
        let trusted = ["CF-Connecting-IP".to_string()];
        let forwarded = headers(&[
            ("X-Forwarded-For", "203.0.113.9, 10.1.1.1"),
            ("cf-connecting-ip", ""),
        ]);
        assert_eq!(
            apply_trusted_xff(&forwarded, &trusted, peer),
            Some("203.0.113.9:0".parse().unwrap())
        );
        // No trusted header in the request, or nothing trusted configured.
        let untrusted = headers(&[("X-Forwarded-For", "203.0.113.9")]);
        assert_eq!(apply_trusted_xff(&untrusted, &trusted, peer), peer);
        assert_eq!(apply_trusted_xff(&forwarded, &[], peer), peer);
        // Not an IP: the real address.
        let name = headers(&[
            ("X-Forwarded-For", "evil.example"),
            ("CF-Connecting-IP", "1"),
        ]);
        assert_eq!(apply_trusted_xff(&name, &trusted, peer), peer);
        for (value, ip) in [
            ("[2001:db8::1]", "2001:db8::1"),
            (" 198.51.100.7 ", "198.51.100.7"),
            ("::ffff:198.51.100.7", "198.51.100.7"),
        ] {
            let map = headers(&[("X-Forwarded-For", value), ("CF-Connecting-IP", "1")]);
            assert_eq!(
                apply_trusted_xff(&map, &trusted, peer).unwrap().ip(),
                ip.parse::<IpAddr>().unwrap(),
                "{value}"
            );
        }
    }

    #[test]
    fn grpc_service_names() {
        for (name, expected) in [
            ("", ("", "Tun", "TunMulti")),
            ("my service", ("my%20service", "Tun", "TunMulti")),
            ("/a/b/c|d", ("a/b", "c", "d")),
            ("/a/b/c", ("a/b", "c", "c")),
            ("/svc|multi", ("", "svc", "multi")),
            ("/x y/t", ("x%20y", "t", "t")),
        ] {
            let (service, tun, multi) = grpc_names(name);
            assert_eq!(
                (service.as_str(), tun.as_str(), multi.as_str()),
                expected,
                "{name}"
            );
        }
    }
}
