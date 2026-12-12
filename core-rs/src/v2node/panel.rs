//! The panel types the control plane sends (`api/v2board`), reduced to what this core reads.

use base64::Engine as _;
use serde::Deserialize;
use serde_json::Value;

/// `panel.UserInfo`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct UserInfo {
    pub id: i64,
    pub uuid: String,
    pub speed_limit: i64,
    pub device_limit: i64,
}

/// A config response body with the node's local settings (`NodeRaw` in the Go core).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct NodeRaw {
    /// Go `[]byte`: standard base64.
    pub body: String,
    pub api_host: String,
    pub node_id: i64,
    pub disable_sniffing: bool,
}

pub const SECURITY_NONE: i64 = 0;
pub const SECURITY_TLS: i64 = 1;
pub const SECURITY_REALITY: i64 = 2;

#[derive(Debug, Clone, Default)]
pub struct TlsSettings {
    pub server_names: Vec<String>,
    pub dest: String,
    pub server_port: String,
    pub short_ids: Vec<String>,
    pub private_key: String,
    pub mldsa65_seed: String,
    pub xver: u64,
}

/// `panel.CertInfo`.
#[derive(Debug, Clone, Default)]
pub struct CertInfo {
    pub cert_mode: String,
    pub cert_file: String,
    pub key_file: String,
    pub tls_cert: String,
    pub tls_key: String,
    pub cert_domain: String,
    pub reject_unknown_sni: bool,
    /// Legacy ACME contact used for account and certificate paths.
    pub email: String,
    /// The lego DNS provider name (`provider`).
    pub provider: String,
    /// `dns_env` split into pairs, only for `cert_mode` dns.
    pub dns_env: std::collections::HashMap<String, String>,
}

/// `EncSettings`: the parts of a VLESS `decryption` value.
#[derive(Debug, Clone, Default)]
pub struct EncryptionSettings {
    pub mode: String,
    pub ticket: String,
    pub server_padding: String,
    pub private_key: String,
}

/// `panel.NodeInfo` with its `CommonNode`.
#[derive(Debug, Clone, Default)]
pub struct NodeInfo {
    pub node_type: String,
    pub security: i64,
    pub tag: String,
    pub disable_sniffing: bool,
    pub listen_ip: String,
    pub server_port: u16,
    pub routes: usize,
    pub tls: TlsSettings,
    pub cert: CertInfo,
    pub network: String,
    /// `network_settings`, when it is a non-empty JSON value.
    pub network_settings: Option<Value>,
    /// The body has a `network_settings` key, even `null` or empty (Go: a non-empty
    /// `json.RawMessage`).
    pub network_settings_given: bool,
    pub trusted_x_forwarded_for: Vec<String>,
    pub encryption: String,
    pub encryption_settings: EncryptionSettings,
    pub flow: String,
    pub padding_scheme: Vec<String>,
    /// Shadowsocks `cipher`.
    pub cipher: String,
    /// Shadowsocks `server_key`: set for a 2022 multi-user node (the iPSK).
    pub server_key: String,
    pub quic: QuicSettings,
}

/// The Hysteria2 and TUIC fields of `CommonNode`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuicSettings {
    pub up_mbps: i64,
    pub down_mbps: i64,
    pub obfs: String,
    pub obfs_password: String,
    pub ignore_client_bandwidth: bool,
    pub congestion_control: String,
    pub zero_rtt_handshake: bool,
}

impl QuicSettings {
    fn build(cm: &Value) -> Self {
        let flag = |key| cm.get(key).and_then(Value::as_bool).unwrap_or(false);
        Self {
            up_mbps: integer(cm, "up_mbps"),
            down_mbps: integer(cm, "down_mbps"),
            obfs: string(cm, "obfs"),
            obfs_password: string(cm, "obfs_password"),
            ignore_client_bandwidth: flag("ignore_client_bandwidth"),
            congestion_control: string(cm, "congestion_control"),
            zero_rtt_handshake: flag("zero_rtt_handshake"),
        }
    }
}

fn string(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn strings(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn integer(value: &Value, key: &str) -> i64 {
    match value.get(key) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    }
    .unwrap_or(0)
}

/// lego.go's `parseParams` for the ACME modes (`dns`, `http`): `{domain}` (the first server
/// name) and `{email}` replaced in a certificate or key path.
///
/// The original replaces them only in `writeCert`'s `os.WriteFile`; its existence check,
/// `checkPath`, `RenewCert`'s read and xray's inbound (`core/inbound.go`) all use the path as
/// the panel sent it. So with a placeholder the original orders a new certificate at every
/// start, writes it where nothing reads it, and its node fails to load the literal path.
/// Here the path is replaced once, when the node is read, and used by all of them.
pub fn acme_paths(path: &str, domain: &str, email: &str) -> String {
    path.replace("{domain}", domain).replace("{email}", email)
}

impl NodeInfo {
    /// `panel.BuildNodeInfo`. The control plane only sends bodies the original decoded, so
    /// fields are read leniently here.
    pub fn build(raw: &NodeRaw) -> Result<Self, String> {
        let body = base64::engine::general_purpose::STANDARD
            .decode(raw.body.as_bytes())
            .map_err(|e| format!("decode node params error: {e}"))?;
        let cm: Value =
            serde_json::from_slice(&body).map_err(|e| format!("decode node params error: {e}"))?;
        let protocol = string(&cm, "protocol");
        let security = match protocol.as_str() {
            "vmess" | "trojan" | "hysteria2" | "tuic" | "anytls" | "vless" => integer(&cm, "tls"),
            "shadowsocks" => 0,
            _ => return Err(format!("unsupport protocol: {protocol}")),
        };
        // `buildInbound` sets TLS for 1 and REALITY for 2 only; any other value is served
        // without either.
        let security = if matches!(security, 0..=2) {
            security
        } else {
            0
        };
        let null = Value::Null;
        let ts = cm.get("tls_settings").unwrap_or(&null);

        let mut server_names = strings(ts, "server_names");
        if server_names.is_empty() {
            let name = string(ts, "server_name");
            if !name.is_empty() {
                server_names.push(name);
            }
        }
        let mut short_ids = strings(ts, "short_ids");
        if short_ids.is_empty() {
            let id = string(ts, "short_id");
            if !id.is_empty() {
                short_ids.push(id);
            }
        }
        let cert_mode = string(ts, "cert_mode");
        let mut cert_file = string(ts, "cert_file");
        let mut key_file = string(ts, "key_file");
        if cert_file.is_empty() {
            cert_file = format!("/etc/v2node/{protocol}{}.cer", raw.node_id);
        }
        if key_file.is_empty() {
            key_file = format!("/etc/v2node/{protocol}{}.key", raw.node_id);
        }
        let remote = cert_mode == "remote";
        let mut dns_env = std::collections::HashMap::new();
        let dns_env_text = string(ts, "dns_env");
        if cert_mode == "dns" && !dns_env_text.is_empty() {
            for pair in dns_env_text.split(',') {
                if let Some((name, value)) = pair.split_once('=') {
                    dns_env.insert(name.to_string(), value.to_string());
                }
            }
        }
        let cert_domain = server_names.first().cloned().unwrap_or_default();
        let email = "node\x40v2board.com".to_string();
        if matches!(cert_mode.as_str(), "dns" | "http") {
            cert_file = acme_paths(&cert_file, &cert_domain, &email);
            key_file = acme_paths(&key_file, &cert_domain, &email);
        }
        let cert = CertInfo {
            cert_file,
            key_file,
            tls_cert: if remote {
                string(ts, "tls_cert")
            } else {
                String::new()
            },
            tls_key: if remote {
                string(ts, "tls_key")
            } else {
                String::new()
            },
            cert_domain,
            reject_unknown_sni: string(ts, "reject_unknown_sni") == "1",
            email,
            provider: string(ts, "provider"),
            dns_env,
            cert_mode,
        };
        let network_settings = cm.get("network_settings").filter(|v| match v {
            Value::Null => false,
            Value::Object(map) => !map.is_empty(),
            Value::Array(items) => !items.is_empty(),
            _ => true,
        });
        Ok(Self {
            tag: format!("[{}]-{}:{}", raw.api_host, protocol, raw.node_id),
            node_type: protocol,
            security,
            disable_sniffing: raw.disable_sniffing,
            listen_ip: string(&cm, "listen_ip"),
            server_port: u16::try_from(integer(&cm, "server_port")).unwrap_or(0),
            routes: cm
                .get("routes")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
            tls: TlsSettings {
                server_names,
                dest: string(ts, "dest"),
                server_port: match ts.get("server_port") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Number(n)) => n.to_string(),
                    _ => String::new(),
                },
                short_ids,
                private_key: string(ts, "private_key"),
                mldsa65_seed: string(ts, "mldsa65Seed"),
                xver: u64::try_from(integer(ts, "xver")).unwrap_or(0),
            },
            cert,
            network: string(&cm, "network"),
            network_settings: network_settings.cloned(),
            network_settings_given: cm.get("network_settings").is_some(),
            trusted_x_forwarded_for: strings(&cm, "trusted_x_forwarded_for"),
            encryption: string(&cm, "encryption"),
            encryption_settings: {
                let es = cm.get("encryption_settings").unwrap_or(&null);
                EncryptionSettings {
                    mode: string(es, "mode"),
                    ticket: string(es, "ticket"),
                    server_padding: string(es, "server_padding"),
                    private_key: string(es, "private_key"),
                }
            },
            flow: string(&cm, "flow"),
            padding_scheme: strings(&cm, "padding_scheme"),
            cipher: string(&cm, "cipher"),
            server_key: string(&cm, "server_key"),
            quic: QuicSettings::build(&cm),
        })
    }

    /// `NetworkSettingsProxyProtocol.AcceptProxyProtocol`.
    pub fn accept_proxy_protocol(&self) -> bool {
        self.network_settings
            .as_ref()
            .and_then(|v| v.get("acceptProxyProtocol"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(body: &str) -> NodeRaw {
        NodeRaw {
            body: base64::engine::general_purpose::STANDARD.encode(body),
            api_host: "http://127.0.0.1:18080".into(),
            node_id: 50,
            disable_sniffing: true,
        }
    }

    #[test]
    fn reality_node() {
        let info = NodeInfo::build(&raw(
            r#"{"protocol":"vless","listen_ip":"::","server_port":443,"routes":[],
            "base_config":{"push_interval":"60","pull_interval":60.0},"tls":2,
            "tls_settings":{"server_name":"www.microsoft.com","server_names":[],"dest":"",
            "server_port":"443","short_id":"abcd","short_ids":[],"private_key":"k","xver":"0"},
            "network":"tcp","network_settings":{"acceptProxyProtocol":true},"encryption":"",
            "flow":"xtls-rprx-vision"}"#,
        ))
        .unwrap();
        assert_eq!(info.tag, "[http://127.0.0.1:18080]-vless:50");
        assert_eq!(info.security, SECURITY_REALITY);
        assert_eq!(info.tls.server_names, ["www.microsoft.com"]);
        assert_eq!(info.tls.short_ids, ["abcd"]);
        assert_eq!(info.tls.server_port, "443");
        assert_eq!(info.server_port, 443);
        assert!(info.accept_proxy_protocol());
        assert_eq!(info.flow, "xtls-rprx-vision");
        assert!(info.disable_sniffing);
        assert_eq!(info.cert.cert_file, "/etc/v2node/vless50.cer");
    }

    #[test]
    fn anytls_remote_cert_node() {
        let info = NodeInfo::build(&raw(
            r#"{"protocol":"anytls","listen_ip":"0.0.0.0","server_port":20010,"routes":[{"id":1}],
            "tls":1,"tls_settings":{"server_name":"a.example","cert_mode":"remote",
            "tls_cert":"CERT","tls_key":"KEY","reject_unknown_sni":"1"},
            "network":"tcp","network_settings":[],"padding_scheme":["stop=8","0=30-30"]}"#,
        ))
        .unwrap();
        assert_eq!(info.node_type, "anytls");
        assert_eq!(info.security, SECURITY_TLS);
        assert_eq!(info.routes, 1);
        assert_eq!(info.cert.cert_mode, "remote");
        assert_eq!(info.cert.tls_cert, "CERT");
        assert_eq!(info.cert.key_file, "/etc/v2node/anytls50.key");
        assert!(info.cert.reject_unknown_sni);
        assert!(info.network_settings.is_none());
        assert!(!info.accept_proxy_protocol());
        assert_eq!(info.padding_scheme, ["stop=8", "0=30-30"]);
    }

    #[test]
    fn acme_placeholders_are_replaced_once_for_every_user_of_the_paths() {
        let body = |mode: &str| {
            format!(
                r#"{{"protocol":"trojan","server_port":443,"tls":1,"tls_settings":{{
                "server_name":"a.example","cert_mode":"{mode}",
                "cert_file":"/etc/v2node/{{domain}}/{{email}}.cer",
                "key_file":"/etc/v2node/{{domain}}.key"}}}}"#
            )
        };
        for mode in ["http", "dns"] {
            let info = NodeInfo::build(&raw(&body(mode))).unwrap();
            assert_eq!(
                info.cert.cert_file,
                "/etc/v2node/a.example/node\x40v2board.com.cer"
            );
            assert_eq!(info.cert.key_file, "/etc/v2node/a.example.key");
        }
        // Only lego.go substitutes: other modes keep the path as sent.
        let info = NodeInfo::build(&raw(&body("file"))).unwrap();
        assert_eq!(info.cert.cert_file, "/etc/v2node/{domain}/{email}.cer");
    }

    #[test]
    fn unknown_protocol_is_the_originals_error() {
        let error = NodeInfo::build(&raw(r#"{"protocol":"wireguard"}"#)).unwrap_err();
        assert_eq!(error, "unsupport protocol: wireguard");
    }
}
