//! The outbounds of v2node's routes: `action_value` is an xray outbound (`OutboundDetourConfig`
//! JSON, `infra/conf`). Proxy protocols become a shoes client chain.
//!
//! What xray's `Build()` refuses is [`BuildError::Invalid`]: the outbound does not exist and its
//! rules close their traffic, as in xray. What xray builds and this core cannot serve is
//! [`BuildError::Unsupported`]: the outbound exists and closes its traffic with a warning, and
//! the node and its other rules keep working. Options this core cannot apply but can do without
//! (Mux, sendThrough, http headers, freedom fragment/noise/proxyProtocol, ...) are ignored with
//! a warning naming them.

use std::net::IpAddr;
use std::sync::Arc;

use serde_json::{Map, Value, json};

use super::matcher::{IpMatcher, PortList, parse_ip_rules, parse_port_list};
use crate::address::{Address, NetLocation};
use crate::client_proxy_chain::ClientChainGroup;
use crate::resolver::Resolver;
use crate::rules::Network;

/// Why an outbound was not built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BuildError {
    /// xray's `Build()` fails too: the outbound does not exist and its rules close traffic.
    Invalid(String),
    /// xray builds it, this core cannot: the outbound closes its traffic with a warning.
    Unsupported(String),
}

fn invalid(message: impl Into<String>) -> BuildError {
    BuildError::Invalid(message.into())
}

fn unsupported(message: impl Into<String>) -> BuildError {
    BuildError::Unsupported(message.into())
}

/// An option this core does without: logged, then ignored.
fn ignored(tag: &str, what: &str, effect: &str) {
    log::warn!("route outbound {tag}: v2node-core-rs ignores {what}; {effect}");
}

/// Freedom's `domainStrategy` / sockopt `domainStrategy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Strategy {
    /// The system resolver.
    AsIs,
    /// xray's DNS, these families, IPv6 first or not.
    Ip { v4: bool, v6: bool, v6_first: bool },
}

impl Strategy {
    pub(crate) fn parse(text: &str) -> Result<Self, BuildError> {
        let (v4, v6, v6_first) = match text.to_ascii_lowercase().as_str() {
            "" | "asis" => return Ok(Self::AsIs),
            "useip" | "forceip" => (true, true, false),
            "useipv4" | "forceipv4" => (true, false, false),
            "useipv6" | "forceipv6" => (false, true, true),
            "useipv4v6" | "forceipv4v6" => (true, true, false),
            "useipv6v4" | "forceipv6v4" => (true, true, true),
            other => return Err(invalid(format!("unsupported domain strategy: {other}"))),
        };
        Ok(Self::Ip { v4, v6, v6_first })
    }
}

/// One of freedom's `finalRules` (`FinalRuleConfig`): allow or block a dialed address.
#[derive(Debug)]
pub(crate) struct FinalRule {
    pub block: bool,
    log_level: log::LevelFilter,
    pub tcp: bool,
    pub udp: bool,
    pub ports: Option<PortList>,
    pub ip: Option<IpMatcher>,
}

impl FinalRule {
    /// `FinalRule.Apply`: an IP condition never matches a domain.
    pub(crate) fn applies(&self, network: Network, address: Option<IpAddr>, port: u16) -> bool {
        let network_ok = match network {
            Network::Tcp => self.tcp,
            Network::Udp => self.udp,
        };
        if !network_ok || self.ports.as_ref().is_some_and(|p| !p.matches(port)) {
            return false;
        }
        match &self.ip {
            None => true,
            Some(ip) => address.is_some_and(|address| ip.matches(address)),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Freedom {
    pub strategy: Strategy,
    /// `redirect`: an address (kept unless unspecified) and a port (kept unless 0).
    pub redirect: Option<(Option<Address>, u16)>,
    /// `finalRules`, before the inbound's default private-address rule.
    pub final_rules: Vec<FinalRule>,
}

impl Freedom {
    pub(crate) fn redirected(&self, destination: NetLocation) -> NetLocation {
        let Some((address, port)) = &self.redirect else {
            return destination;
        };
        let address = address
            .clone()
            .unwrap_or_else(|| destination.address().clone());
        let port = if *port == 0 {
            destination.port()
        } else {
            *port
        };
        NetLocation::new(address, port)
    }

    /// `matchFinalRule`: the first of `finalRules` that applies, else the default rule
    /// (`block_private`: block xray's private ranges). A block can be silent (`Off`).
    pub(crate) fn block_level(
        &self,
        network: Network,
        address: Option<IpAddr>,
        port: u16,
        block_private: bool,
    ) -> Option<log::LevelFilter> {
        if let Some(rule) = self
            .final_rules
            .iter()
            .find(|rule| rule.applies(network, address, port))
        {
            return rule.block.then_some(rule.log_level);
        }
        // The Go node is quiet at warning for its default private-address block.
        (block_private && address.is_some_and(|ip| super::matcher::private_ips().matches(ip)))
            .then_some(log::LevelFilter::Info)
    }
}

#[derive(Debug)]
pub(crate) enum Outbound {
    Freedom(Freedom),
    Blackhole,
    /// `dns`: answered by the core's DNS.
    Dns,
    Proxy(ClientChainGroup),
    /// `loopback`: routed again as a connection of this inbound tag.
    Loopback(String),
    /// Built by xray, not served here: its traffic is closed (the reason is logged).
    Unavailable(String),
}

impl Outbound {
    pub(crate) fn default_freedom() -> Self {
        Outbound::Freedom(Freedom {
            strategy: Strategy::Ip {
                v4: true,
                v6: true,
                v6_first: false,
            },
            redirect: None,
            final_rules: Vec::new(),
        })
    }
}

/// What [`build`] makes of an outbound: a finished one, or one client hop (a shoes
/// `ClientConfig`) that may dial through another outbound (`sockopt.dialerProxy`).
#[derive(Debug)]
pub(crate) enum Built {
    Ready(Outbound),
    Hop {
        config: Value,
        dialer_proxy: Option<String>,
    },
}

/// The part of `OutboundDetourConfig` decoding that makes `json.Unmarshal` fail (the route is
/// then skipped altogether): `tag`, `protocol` and `sendThrough` must be strings,
/// `streamSettings` and `mux` objects.
pub(crate) fn decode(action_value: &str) -> Option<Map<String, Value>> {
    let value: Value = serde_json::from_str(action_value).ok()?;
    let object = value.as_object()?;
    for key in ["tag", "protocol", "sendThrough"] {
        if !matches!(
            object.get(key),
            None | Some(Value::Null) | Some(Value::String(_))
        ) {
            return None;
        }
    }
    for key in ["streamSettings", "mux", "proxySettings"] {
        if !matches!(
            object.get(key),
            None | Some(Value::Null) | Some(Value::Object(_))
        ) {
            return None;
        }
    }
    Some(object.clone())
}

pub(crate) fn tag(config: &Map<String, Value>) -> String {
    config
        .get("tag")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn string(settings: &Value, key: &str) -> Result<String, BuildError> {
    match settings.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(invalid(format!("{key}: not a string"))),
    }
}

fn port(settings: &Value, key: &str) -> Result<u16, BuildError> {
    match settings.get(key) {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| invalid(format!("{key}: invalid port"))),
        Some(_) => Err(invalid(format!("{key}: not a number"))),
    }
}

/// One server of a `servers` / `vnext` list, or the flat form, with its single user.
struct Server {
    address: String,
    port: u16,
    user: Value,
}

fn server(settings: &Value, list: &str, user_fields: &[&str]) -> Result<Server, BuildError> {
    if let Some(address) = settings.get("address").filter(|v| !v.is_null()) {
        let address = address
            .as_str()
            .ok_or_else(|| invalid("address: not a string"))?
            .to_string();
        let mut user = Map::new();
        for key in user_fields {
            if let Some(value) = settings.get(*key) {
                user.insert((*key).to_string(), value.clone());
            }
        }
        return Ok(Server {
            address,
            port: port(settings, "port")?,
            user: Value::Object(user),
        });
    }
    let servers = settings
        .get(list)
        .and_then(Value::as_array)
        .filter(|s| s.len() == 1)
        .ok_or_else(|| invalid(format!("\"{list}\" should have one and only one member")))?;
    let entry = &servers[0];
    let address = string(entry, "address")?;
    if address.is_empty() {
        return Err(invalid("server address is not set"));
    }
    // Shadowsocks and Trojan servers carry the user's fields themselves.
    let user = match entry.get("users").and_then(Value::as_array) {
        Some(users) if users.len() > 1 => {
            return Err(invalid("\"users\" should have one member at most"));
        }
        Some(users) => users.first().cloned().unwrap_or(Value::Null),
        None => entry.clone(),
    };
    Ok(Server {
        address,
        port: port(entry, "port")?,
        user,
    })
}

fn host_port(host: &str, port: u16) -> String {
    let host = host
        .strip_prefix('[')
        .and_then(|a| a.strip_suffix(']'))
        .unwrap_or(host);
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V6(ip)) => format!("[{ip}]:{port}"),
        Ok(IpAddr::V4(ip)) => format!("{ip}:{port}"),
        Err(_) => format!("{host}:{port}"),
    }
}

fn location(server: &Server) -> String {
    host_port(&server.address, server.port)
}

/// `uuid.ParseString`: a UUID with or without dashes, or any other text of 1 to 30 bytes
/// mapped to a name-based (SHA-1, version 5) UUID in the zero namespace.
pub(crate) fn xray_uuid(id: &str) -> Result<String, BuildError> {
    let text = id.as_bytes();
    let mut uuid = [0u8; 16];
    if !(32..=36).contains(&text.len()) {
        if text.is_empty() || text.len() > 30 {
            return Err(invalid(format!("invalid UUID: {id}")));
        }
        let mut input = vec![0u8; 16];
        input.extend_from_slice(text);
        let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY, &input);
        uuid.copy_from_slice(&hash.as_ref()[..16]);
        uuid[6] = (uuid[6] & 0x0f) | (5 << 4);
        uuid[8] = (uuid[8] & (0xff >> 2)) | (0x02 << 6);
    } else {
        let mut rest = text;
        let mut out = 0;
        for group in [8usize, 4, 4, 4, 12] {
            if rest.first() == Some(&b'-') {
                rest = &rest[1..];
            }
            if rest.len() < group {
                return Err(invalid(format!("invalid UUID: {id}")));
            }
            for pair in rest[..group].chunks(2) {
                let digits = std::str::from_utf8(pair)
                    .ok()
                    .and_then(|d| u8::from_str_radix(d, 16).ok())
                    .ok_or_else(|| invalid(format!("invalid UUID: {id}")))?;
                uuid[out] = digits;
                out += 1;
            }
            rest = &rest[group..];
        }
    }
    let hex: String = uuid.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// `VMessAccount.Build`: only these two are kept; anything else is `auto`, which xray turns
/// into AES-128-GCM on amd64/arm64/s390x and ChaCha20-Poly1305 elsewhere.
fn vmess_cipher(security: &str) -> &'static str {
    match security.to_ascii_lowercase().as_str() {
        "aes-128-gcm" => "aes-128-gcm",
        "chacha20-poly1305" => "chacha20-poly1305",
        _ if cfg!(any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "s390x"
        )) =>
        {
            "aes-128-gcm"
        }
        _ => "chacha20-poly1305",
    }
}

/// The check of `VLessOutboundConfig.Build` on `encryption`: `none`, or an
/// `mlkem768x25519plus.<mode>.<rtt>.<keys/paddings>` client setting.
fn vless_encryption(encryption: &str) -> Result<Option<String>, BuildError> {
    let parts: Vec<&str> = encryption.split('.').collect();
    let valid = parts.len() >= 4
        && parts[0] == "mlkem768x25519plus"
        && matches!(parts[1], "native" | "xorpub" | "random")
        && matches!(parts[2], "1rtt" | "0rtt")
        && parts[3..].iter().all(|part| {
            use base64::Engine as _;
            part.len() < 20
                || base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(part)
                    .is_ok_and(|b| b.len() == 32 || b.len() == 1184)
        });
    if valid {
        return Ok(Some(encryption.to_string()));
    }
    match encryption {
        "none" => Ok(None),
        "" => Err(invalid(
            "VLESS users: please add/set \"encryption\":\"none\" for every user",
        )),
        other => Err(invalid(format!(
            "VLESS users: unsupported \"encryption\": {other}"
        ))),
    }
}

/// `streamSettings` around a proxy protocol: raw TCP, WebSocket or XHTTP, with none, TLS or
/// REALITY. Returns the shoes protocol and the `sockopt.dialerProxy` tag.
fn wrap_stream(
    tag: &str,
    stream: Option<&Value>,
    protocol: Value,
    address: &str,
    vision: bool,
) -> Result<(Value, Option<String>), BuildError> {
    let empty = json!({});
    let stream = stream.filter(|s| !s.is_null()).unwrap_or(&empty);
    let network = string(stream, "network")?.to_ascii_lowercase();
    let security = string(stream, "security")?.to_ascii_lowercase();
    let mut dialer_proxy = None;
    if let Some(sockopt) = stream.get("sockopt").and_then(Value::as_object) {
        let proxy = sockopt
            .get("dialerProxy")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !proxy.is_empty() {
            dialer_proxy = Some(proxy.to_string());
        }
        let others: Vec<&str> = sockopt
            .keys()
            .map(String::as_str)
            .filter(|k| !matches!(*k, "dialerProxy" | "domainStrategy"))
            .collect();
        if !others.is_empty() {
            ignored(
                tag,
                &format!("streamSettings.sockopt {}", others.join(", ")),
                "the socket keeps its defaults",
            );
        }
    }
    let mut protocol = match network.as_str() {
        "" | "tcp" | "raw" => {
            let header = stream
                .get("tcpSettings")
                .or_else(|| stream.get("rawSettings"))
                .and_then(|s| s.get("header"))
                .and_then(|h| h.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("none");
            if header != "none" {
                return Err(unsupported(format!("tcp header {header}")));
            }
            protocol
        }
        "ws" | "websocket" => {
            let ws = stream.get("wsSettings").cloned().unwrap_or(json!({}));
            let path = string(&ws, "path")?;
            let mut headers = ws
                .get("headers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let host = string(&ws, "host")?;
            if !host.is_empty() {
                headers.insert("Host".into(), Value::String(host));
            }
            let mut record = json!({ "type": "websocket", "protocol": protocol });
            if !path.is_empty() {
                record["matching_path"] = Value::String(path);
            }
            if !headers.is_empty() {
                record["matching_headers"] = Value::Object(headers);
            }
            record
        }
        "xhttp" | "splithttp" => {
            let settings = stream
                .get("xhttpSettings")
                .or_else(|| stream.get("splithttpSettings"))
                .cloned()
                .unwrap_or(json!({}));
            let mut path = string(&settings, "path")?;
            if !path.starts_with('/') {
                path.insert(0, '/');
            }
            let mode = string(&settings, "mode")?;
            let mode = match mode.as_str() {
                "" | "auto" => "auto",
                mode @ ("packet-up" | "stream-up" | "stream-one") => mode,
                other => return Err(invalid(format!("unsupported mode: {other}"))),
            };
            let mut record = json!({
                "type": "xhttp",
                "path": path,
                "mode": mode,
                "protocol": protocol,
            });
            let host = string(&settings, "host")?;
            if !host.is_empty() {
                record["host"] = Value::String(host);
            }
            if let Some(headers) = settings.get("headers").and_then(Value::as_object) {
                record["headers"] = Value::Object(headers.clone());
            }
            if settings.get("extra").is_some_and(|e| !e.is_null()) {
                ignored(tag, "xhttpSettings.extra", "xhttp defaults are used");
            }
            record
        }
        other => return Err(unsupported(format!("streamSettings.network {other}"))),
    };
    match security.as_str() {
        "" | "none" => {
            if vision {
                return Err(invalid("flow xtls-rprx-vision needs tls or reality"));
            }
        }
        "tls" => {
            let tls = stream.get("tlsSettings").cloned().unwrap_or(json!({}));
            let mut record = json!({
                "type": "tls",
                "verify": !tls.get("allowInsecure").and_then(Value::as_bool).unwrap_or(false),
                "protocol": protocol,
            });
            let server_name = string(&tls, "serverName")?;
            let host = address.rsplit_once(':').map_or(address, |(h, _)| h);
            if !server_name.is_empty() {
                record["sni_hostname"] = Value::String(server_name);
            } else if host.trim_matches(['[', ']']).parse::<IpAddr>().is_err() {
                record["sni_hostname"] = Value::String(host.to_string());
            }
            if let Some(alpn) = tls.get("alpn").and_then(Value::as_array) {
                record["alpn_protocols"] = Value::Array(alpn.clone());
            }
            if vision {
                record["vision"] = Value::Bool(true);
            }
            if !string(&tls, "fingerprint")?.is_empty() {
                ignored(
                    tag,
                    "tlsSettings.fingerprint",
                    "rustls' own ClientHello is sent",
                );
            }
            protocol = record;
        }
        "reality" => {
            let reality = stream.get("realitySettings").cloned().unwrap_or(json!({}));
            let mut public_key = string(&reality, "publicKey")?;
            if public_key.is_empty() {
                public_key = string(&reality, "password")?;
            }
            if public_key.is_empty() {
                return Err(invalid("REALITY: empty \"password\""));
            }
            let mut record = json!({
                "type": "reality",
                "public_key": public_key,
                "short_id": string(&reality, "shortId")?,
                "vision": vision,
                "protocol": protocol,
            });
            let server_name = string(&reality, "serverName")?;
            if !server_name.is_empty() {
                record["sni_hostname"] = Value::String(server_name);
            }
            let verify = string(&reality, "mldsa65Verify")?;
            if !verify.is_empty() {
                record["mldsa65_verify"] = Value::String(verify);
            }
            if !string(&reality, "fingerprint")?.is_empty() {
                ignored(
                    tag,
                    "realitySettings.fingerprint",
                    "the REALITY client's own ClientHello is sent",
                );
            }
            protocol = record;
        }
        other => return Err(unsupported(format!("streamSettings.security {other}"))),
    }
    Ok((protocol, dialer_proxy))
}

/// A WireGuard key as xray reads it: base64 or hex, given to shoes as base64.
fn wireguard_key(text: &str) -> Result<String, BuildError> {
    use base64::Engine as _;
    let engine = base64::engine::general_purpose::STANDARD;
    if text.len() == 64 && text.chars().all(|c| c.is_ascii_hexdigit()) {
        let bytes: Vec<u8> = (0..32)
            .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap_or(0))
            .collect();
        return Ok(engine.encode(bytes));
    }
    match engine.decode(text) {
        Ok(bytes) if bytes.len() == 32 => Ok(text.to_string()),
        _ => Err(invalid(format!("invalid WireGuard key {text:?}"))),
    }
}

/// `WireGuardConfig.Build` (client): one peer.
fn wireguard(tag: &str, settings: &Value) -> Result<Built, BuildError> {
    let peers = settings
        .get("peers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let [peer] = peers.as_slice() else {
        return Err(unsupported(format!(
            "wireguard outbound with {} peers",
            peers.len()
        )));
    };
    let endpoint = string(peer, "endpoint")?;
    if endpoint.is_empty() {
        return Err(invalid("wireguard peer without endpoint"));
    }
    let addresses: Vec<Value> = settings
        .get("address")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut protocol = json!({
        "type": "wireguard",
        "private_key": wireguard_key(&string(settings, "secretKey")?)?,
        "public_key": wireguard_key(&string(peer, "publicKey")?)?,
        "addresses": addresses,
    });
    let psk = string(peer, "preSharedKey")?;
    if !psk.is_empty() {
        protocol["pre_shared_key"] = Value::String(wireguard_key(&psk)?);
    }
    if let Some(allowed) = peer.get("allowedIPs").and_then(Value::as_array) {
        protocol["allowed_ips"] = Value::Array(allowed.clone());
    }
    if let Some(keepalive) = peer.get("keepAlive").and_then(Value::as_u64) {
        protocol["persistent_keepalive"] = json!(keepalive.min(u16::MAX as u64));
    }
    if let Some(mtu) = settings
        .get("mtu")
        .and_then(Value::as_u64)
        .filter(|m| *m > 0)
    {
        protocol["mtu"] = json!(mtu.min(u16::MAX as u64));
    }
    for key in ["reserved", "remoteDNS", "noKernelTun", "domainStrategy"] {
        if settings.get(key).is_some_and(|v| !v.is_null()) {
            ignored(tag, &format!("wireguard {key}"), "shoes' defaults are used");
        }
    }
    Ok(Built::Hop {
        config: json!({ "address": endpoint, "protocol": protocol }),
        dialer_proxy: None,
    })
}

/// `HysteriaClientConfig.Build` with `streamSettings.network: hysteria` (version 2) over TLS.
fn hysteria(settings: &Value, stream: Option<&Value>) -> Result<Built, BuildError> {
    let version = settings.get("version").and_then(Value::as_i64).unwrap_or(0);
    if version != 2 {
        return Err(invalid("version != 2"));
    }
    let address = string(settings, "address")?;
    let address = host_port(&address, port(settings, "port")?);
    let empty = json!({});
    let stream = stream.filter(|s| !s.is_null()).unwrap_or(&empty);
    let network = string(stream, "network")?.to_ascii_lowercase();
    if network != "hysteria" {
        return Err(unsupported(format!(
            "hysteria outbound over streamSettings.network {network:?}"
        )));
    }
    if !string(stream, "security")?.eq_ignore_ascii_case("tls") {
        return Err(unsupported("hysteria outbound without tls"));
    }
    if stream.get("finalmask").is_some_and(|v| !v.is_null()) {
        return Err(unsupported("hysteria finalmask (obfuscation)"));
    }
    let hy = stream.get("hysteriaSettings").cloned().unwrap_or(json!({}));
    let tls = stream.get("tlsSettings").cloned().unwrap_or(json!({}));
    let mut quic = json!({
        "verify": !tls.get("allowInsecure").and_then(Value::as_bool).unwrap_or(false),
        "alpn_protocols": tls.get("alpn").cloned().unwrap_or(json!(["h3"])),
    });
    let server_name = string(&tls, "serverName")?;
    if !server_name.is_empty() {
        quic["sni_hostname"] = Value::String(server_name);
    }
    Ok(Built::Hop {
        config: json!({
            "address": address,
            "transport": "quic",
            "quic_settings": quic,
            "protocol": { "type": "hysteria2", "password": string(&hy, "auth")? },
        }),
        dialer_proxy: None,
    })
}

/// `OutboundDetourConfig.Build`.
pub(crate) fn build(tag: &str, config: &Map<String, Value>) -> Result<Built, BuildError> {
    let protocol = config
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let settings = config.get("settings").cloned().unwrap_or(Value::Null);
    let settings = if settings.is_null() {
        json!({})
    } else {
        settings
    };
    if !settings.is_object() {
        return Err(invalid("settings: not an object"));
    }
    // xray: `PrintRemovedFeatureError(outbound "proxySettings", ...)`.
    if config.get("proxySettings").is_some_and(|p| !p.is_null()) {
        return Err(invalid(
            "The feature outbound \"proxySettings\" has been removed, use \
             \"streamSettings.sockopt.dialerProxy\" instead",
        ));
    }
    if config
        .get("mux")
        .and_then(|m| m.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        ignored(tag, "mux", "each connection is dialed on its own");
    }
    if config
        .get("sendThrough")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        ignored(tag, "sendThrough", "the system picks the source address");
    }
    let stream = config.get("streamSettings");
    let (address, protocol_value, vision) = match protocol.as_str() {
        "freedom" => return freedom(tag, &settings, stream).map(Built::Ready),
        "blackhole" => {
            if let Some(kind) = settings
                .get("response")
                .and_then(|r| r.get("type"))
                .and_then(Value::as_str)
                && kind != "none"
            {
                ignored(tag, "blackhole response", "the connection is just closed");
            }
            return Ok(Built::Ready(Outbound::Blackhole));
        }
        "dns" => {
            if settings.as_object().is_some_and(|s| !s.is_empty()) {
                ignored(
                    tag,
                    "dns outbound settings",
                    "queries are answered by the core's DNS",
                );
            }
            return Ok(Built::Ready(Outbound::Dns));
        }
        "loopback" => {
            return Ok(Built::Ready(Outbound::Loopback(string(
                &settings,
                "inboundTag",
            )?)));
        }
        "wireguard" => return wireguard(tag, &settings),
        "hysteria" => return hysteria(&settings, stream),
        "socks" | "http" => {
            let server = server(&settings, "servers", &["user", "pass"])?;
            let user = string(&server.user, "user")?;
            let pass = string(&server.user, "pass")?;
            if settings
                .get("headers")
                .and_then(Value::as_object)
                .is_some_and(|h| !h.is_empty())
            {
                ignored(tag, "http headers", "CONNECT is sent without them");
            }
            let mut p = json!({ "type": protocol });
            if !user.is_empty() {
                p["username"] = Value::String(user);
                p["password"] = Value::String(pass);
            }
            (location(&server), p, false)
        }
        "shadowsocks" => {
            let server = server(&settings, "servers", &["method", "password"])?;
            if server.port == 0 {
                return Err(invalid("Invalid Shadowsocks port."));
            }
            let password = string(&server.user, "password")?;
            if password.is_empty() {
                return Err(invalid("Shadowsocks password is not specified."));
            }
            let method = string(&server.user, "method")?.to_ascii_lowercase();
            // `cipherFromString` and the 2022 methods: anything else fails to build.
            if !matches!(
                method.as_str(),
                "aes-128-gcm"
                    | "aead_aes_128_gcm"
                    | "aes-256-gcm"
                    | "aead_aes_256_gcm"
                    | "chacha20-poly1305"
                    | "aead_chacha20_poly1305"
                    | "chacha20-ietf-poly1305"
                    | "xchacha20-poly1305"
                    | "aead_xchacha20_poly1305"
                    | "xchacha20-ietf-poly1305"
                    | "none"
                    | "plain"
                    | "2022-blake3-aes-128-gcm"
                    | "2022-blake3-aes-256-gcm"
                    | "2022-blake3-chacha20-poly1305"
            ) {
                return Err(invalid(format!("unknown cipher method: {method}")));
            }
            let p = json!({ "type": "shadowsocks", "cipher": method, "password": password });
            (location(&server), p, false)
        }
        "vmess" => {
            let server = server(&settings, "vnext", &["id", "security"])?;
            let id = xray_uuid(&string(&server.user, "id")?)?;
            let cipher = vmess_cipher(&string(&server.user, "security")?);
            let p = json!({ "type": "vmess", "cipher": cipher, "user_id": id });
            (location(&server), p, false)
        }
        "vless" => {
            let server = server(&settings, "vnext", &["id", "flow", "encryption"])?;
            let id = xray_uuid(&string(&server.user, "id")?)?;
            let encryption = vless_encryption(&string(&server.user, "encryption")?)?;
            let vision = match string(&server.user, "flow")?.as_str() {
                "" => false,
                // `-udp443` also lets UDP to port 443 through; shoes' Vision does not block it.
                "xtls-rprx-vision" | "xtls-rprx-vision-udp443" => true,
                other => {
                    return Err(invalid(format!(
                        "VLESS users: \"flow\" doesn't support \"{other}\" in this version"
                    )));
                }
            };
            let mut p = json!({ "type": "vless", "user_id": id });
            if let Some(encryption) = encryption {
                p["encryption"] = Value::String(encryption);
            }
            (location(&server), p, vision)
        }
        "trojan" => {
            let server = server(&settings, "servers", &["password", "flow"])?;
            if server.port == 0 {
                return Err(invalid("Invalid Trojan port."));
            }
            let password = string(&server.user, "password")?;
            if password.is_empty() {
                return Err(invalid("Trojan password is not specified."));
            }
            if !string(&server.user, "flow")?.is_empty() {
                return Err(invalid("The feature Flow for Trojan has been removed"));
            }
            let p = json!({ "type": "trojan", "password": password });
            (location(&server), p, false)
        }
        "tuic" | "anytls" | "mtproto" | "hysteria2" => {
            return Err(unsupported(format!("{protocol} outbound")));
        }
        other => return Err(invalid(format!("unknown outbound protocol: {other}"))),
    };
    let (protocol_value, dialer_proxy) =
        wrap_stream(tag, stream, protocol_value, &address, vision)?;
    Ok(Built::Hop {
        config: json!({ "address": address, "protocol": protocol_value }),
        dialer_proxy,
    })
}

/// A shoes client chain from hops (the first dialed first).
pub(crate) fn chain(
    hops: &[Value],
    resolver: &Arc<dyn Resolver>,
) -> Result<ClientChainGroup, String> {
    let mut resolved = Vec::new();
    for hop in hops {
        let source: crate::config::ClientConfig =
            serde_json::from_value(hop.clone()).map_err(|e| e.to_string())?;
        resolved.push(crate::config::ResolvedClientHop::Single(
            crate::config::lower_client(source),
        ));
    }
    let hops = if resolved.len() == 1 {
        crate::option_util::OneOrSome::One(resolved.pop().unwrap())
    } else {
        crate::option_util::OneOrSome::Some(resolved)
    };
    let chain = crate::tcp::chain_builder::try_build_client_proxy_chain(hops, resolver.clone())
        .map_err(|e| e.to_string())?;
    Ok(ClientChainGroup::new(vec![chain]))
}

/// `FreedomFinalRuleConfig.Build`.
fn final_rule(rule: &Value) -> Result<FinalRule, BuildError> {
    let block = match string(rule, "action")?.to_ascii_lowercase().as_str() {
        "allow" => false,
        "block" => true,
        other => return Err(invalid(format!("unknown action: {other}"))),
    };
    let (mut tcp, mut udp) = (true, true);
    if let Some(network) = rule.get("network").filter(|n| !n.is_null()) {
        let list: Vec<String> = match network {
            Value::String(s) => s
                .split(',')
                .map(|n| n.trim().to_ascii_lowercase())
                .collect(),
            Value::Array(items) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_ascii_lowercase)
                .collect(),
            _ => return Err(invalid("network: invalid")),
        };
        if !list.is_empty() {
            tcp = list.iter().any(|n| n == "tcp");
            udp = list.iter().any(|n| n == "udp");
        }
    }
    let ports = match rule.get("port") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            Some(parse_port_list(&n.to_string()).map_err(|e| invalid(e.to_string()))?)
        }
        Some(Value::String(s)) => Some(parse_port_list(s).map_err(|e| invalid(e.to_string()))?),
        Some(_) => return Err(invalid("port: invalid")),
    };
    let ip = match rule.get("ip") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let rules: Vec<String> = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            parse_ip_rules(&rules).map_err(|e| invalid(e.to_string()))?
        }
        Some(Value::String(s)) => {
            parse_ip_rules(std::slice::from_ref(s)).map_err(|e| invalid(e.to_string()))?
        }
        Some(_) => return Err(invalid("ip: invalid")),
    };
    if !block
        && (rule.get("delay").is_some_and(|v| !v.is_null())
            || !string(rule, "logLevel")?.is_empty())
    {
        return Err(invalid(
            "delay and logLevel are only supported for block finalRules",
        ));
    }
    let log_level = match string(rule, "logLevel")?.to_ascii_lowercase().as_str() {
        "" | "info" => log::LevelFilter::Info,
        "none" => log::LevelFilter::Off,
        "debug" => log::LevelFilter::Debug,
        "warning" => log::LevelFilter::Warn,
        "error" => log::LevelFilter::Error,
        other => return Err(invalid(format!("unknown finalRules.logLevel: {other}"))),
    };
    Ok(FinalRule {
        block,
        log_level,
        tcp,
        udp,
        ports,
        ip,
    })
}

/// `FreedomConfig.Build`.
fn freedom(tag: &str, settings: &Value, stream: Option<&Value>) -> Result<Outbound, BuildError> {
    for (key, effect) in [
        ("fragment", "TLS ClientHellos are sent whole"),
        ("noise", "no noise packets are sent"),
        ("noises", "no noise packets are sent"),
    ] {
        if settings.get(key).is_some_and(|v| !v.is_null()) {
            ignored(tag, &format!("freedom {key}"), effect);
        }
    }
    if settings.get("ipsBlocked").is_some_and(|v| !v.is_null()) {
        // xray only warns too: the feature moved to finalRules.
        log::warn!(
            "route outbound {tag}: The feature \"ipsBlocked\" has been removed and migrated to \
             \"finalRules\""
        );
    }
    let proxy_protocol = settings
        .get("proxyProtocol")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if (1..=2).contains(&proxy_protocol) {
        ignored(
            tag,
            "freedom proxyProtocol",
            "no PROXY header is sent to the destination",
        );
    }
    let mut text = string(settings, "targetStrategy")?;
    if text.is_empty() {
        text = string(settings, "domainStrategy")?;
    }
    let mut strategy = Strategy::parse(&text)?;
    if strategy == Strategy::AsIs
        && let Some(sockopt) = stream.and_then(|s| s.get("sockopt"))
    {
        strategy = Strategy::parse(&string(sockopt, "domainStrategy")?)?;
    }
    let redirect = string(settings, "redirect")?;
    let redirect = if redirect.is_empty() {
        None
    } else {
        let (host, port_text) = redirect
            .rsplit_once(':')
            .ok_or_else(|| invalid(format!("invalid redirect address: {redirect}")))?;
        let port = port_text
            .parse::<u16>()
            .map_err(|_| invalid(format!("invalid redirect port: {redirect}")))?;
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        let address = if host.is_empty() {
            None
        } else {
            let address = Address::from(host).map_err(|e| invalid(e.to_string()))?;
            // isValidAddress: 0.0.0.0 and :: keep the destination's address.
            match &address {
                Address::Ipv4(ip) if ip.is_unspecified() => None,
                Address::Ipv6(ip) if ip.is_unspecified() => None,
                _ => Some(address),
            }
        };
        Some((address, port))
    };
    let final_rules = match settings.get("finalRules") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(rules)) => rules.iter().map(final_rule).collect::<Result<_, _>>()?,
        Some(_) => return Err(invalid("finalRules: not a list")),
    };
    if stream
        .and_then(|s| s.get("sockopt"))
        .and_then(|s| s.get("dialerProxy"))
        .and_then(Value::as_str)
        .is_some_and(|p| !p.is_empty())
    {
        ignored(tag, "freedom sockopt.dialerProxy", "freedom dials directly");
    }
    Ok(Outbound::Freedom(Freedom {
        strategy,
        redirect,
        final_rules,
    }))
}
