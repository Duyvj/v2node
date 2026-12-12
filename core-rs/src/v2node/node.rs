//! One panel node: its inbound handler built from `NodeInfo` (the Go core's `buildInbound`),
//! its listener, and its users. Nodes start and stop independently; nothing is reloaded.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use rustc_hash::FxHashMap;
use tokio::task::JoinHandle;

use super::panel::{CertInfo, NodeInfo, SECURITY_NONE, SECURITY_REALITY, SECURITY_TLS};
use super::proxy_protocol::{self, ProxiedStream};
use super::user::{UserKey, UserTable};
use crate::address::NetLocation;
use crate::anytls::{AnyTlsServerHandler, PaddingFactory};
use crate::client_proxy_selector::{ClientProxySelector, ExternalRouter};
use crate::config::{ResolvedClientConfig, ResolvedClientHop, ResolvedRuleConfig};
use crate::option_util::OneOrSome;
use crate::reality::RealityServerTarget;
use crate::resolver::Resolver;
use crate::shadowsocks::{ShadowsocksCipher, ShadowsocksTcpHandler, SsTable};
use crate::tcp::chain_builder::try_build_client_proxy_chain;
use crate::tcp::tcp_client_handler_factory::create_tcp_client_proxy_selector;
use crate::tcp::tcp_handler::TcpServerHandler;
use crate::tls_server_handler::{
    InnerProtocol, TlsServerHandler, TlsServerTarget, VisionVlessConfig,
};
use crate::trojan_handler::TrojanTcpHandler;
use crate::vless::encryption::ServerEncryption;
use crate::vless::encryption::xray::{self, XrayDecryption, XrayError};
use crate::vless::vless_server_handler::{VlessAuth, VlessTcpServerHandler};
use crate::vmess::VmessTcpServerHandler;

/// xray policy `Handshake`: from accept to a complete request header. With REALITY the
/// handshake first mirrors the target's, which xray does before its own 4 s start.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(4);
const REALITY_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
/// Routing and outbound connection, each.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

const VISION_FLOW: &str = "xtls-rprx-vision";

pub(super) fn unsupported(what: impl std::fmt::Display) -> String {
    format!("v2node-core-rs does not support {what}")
}

/// A Shadowsocks node's cipher (`buildShadowsocks`, `buildSSUser`).
#[derive(Debug)]
enum SsSetup {
    /// No `server_key`: AEAD, one password (the UUID) per user.
    Aead(ShadowsocksCipher),
    /// `server_key` set: 2022 multi-user with this iPSK.
    Aead2022 {
        cipher: ShadowsocksCipher,
        ipsk: Box<[u8]>,
    },
}

/// What the original builds for the node's `cipher` and `server_key`. Everything it fails to
/// build or to add users to is refused, so the node stays on the Go core and fails there
/// exactly as before.
fn shadowsocks_setup(info: &NodeInfo) -> Result<SsSetup, String> {
    if info.server_key.is_empty() {
        // `getCipherFromString`; any other name is CipherType_UNKNOWN, with which the Go core
        // builds no inbound (or, for xchacha20, adds no user).
        let name = match info.cipher.to_ascii_lowercase().as_str() {
            "aes-128-gcm" | "aead_aes_128_gcm" => "aes-128-gcm",
            "aes-256-gcm" | "aead_aes_256_gcm" => "aes-256-gcm",
            "chacha20-poly1305" | "aead_chacha20_poly1305" | "chacha20-ietf-poly1305" => {
                "chacha20-ietf-poly1305"
            }
            _ => {
                return Err(unsupported(format_args!(
                    "shadowsocks cipher {:?} without server_key",
                    info.cipher
                )));
            }
        };
        return Ok(SsSetup::Aead(
            ShadowsocksCipher::try_from(name).map_err(io_text)?,
        ));
    }
    // xray's 2022 multi-user inbound is AES only; `buildSSUser` derives user keys from the
    // exact (lowercase) method name.
    let (name, key_len) = match info.cipher.as_str() {
        "2022-blake3-aes-128-gcm" => ("aes-128-gcm", 16),
        "2022-blake3-aes-256-gcm" => ("aes-256-gcm", 32),
        _ => {
            return Err(unsupported(format_args!(
                "shadowsocks cipher {:?} with server_key",
                info.cipher
            )));
        }
    };
    // `ParseKey`: base64, else the string itself.
    use base64::Engine as _;
    let ipsk = base64::engine::general_purpose::STANDARD
        .decode(info.server_key.as_bytes())
        .unwrap_or_else(|_| info.server_key.as_bytes().to_vec());
    if ipsk.len() != key_len {
        return Err(unsupported("a shadowsocks server_key of the wrong length"));
    }
    Ok(SsSetup::Aead2022 {
        cipher: ShadowsocksCipher::try_from(name).map_err(io_text)?,
        ipsk: ipsk.into_boxed_slice(),
    })
}

/// A key of `network_settings`, matched case-insensitively as Go's JSON decoder does.
fn setting<'a>(settings: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    settings
        .as_object()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

/// Reject unsupported inbounds individually. The control plane continues polling
/// the refused node without installing a listener or disturbing other tags.
fn check_supported(info: &NodeInfo) -> Result<(), String> {
    if matches!(info.node_type.as_str(), "hysteria2" | "tuic") {
        return super::quic_node::check_supported(info);
    }
    if !matches!(
        info.node_type.as_str(),
        "vless" | "anytls" | "trojan" | "vmess" | "shadowsocks"
    ) {
        return Err(unsupported(format_args!("node type {}", info.node_type)));
    }
    if info.node_type == "shadowsocks" {
        // `buildShadowsocks` never looks at `network`; its settings are PROXY protocol and
        // the HTTP header obfuscation (`path`, `Host`), other keys are ignored.
        shadowsocks_setup(info)?;
        return Ok(());
    }
    let transport = super::transport::Transport::of(info)?;
    if info.flow == VISION_FLOW && !transport.is_tcp() {
        // xray: "XTLS only supports TLS and REALITY directly for now."
        return Err(unsupported(format_args!(
            "vless vision over {}",
            transport.name()
        )));
    }
    // xray's Vision needs the TLS connection itself, not one behind a TCP header.
    if info.flow == VISION_FLOW && http_header(info)?.is_some() {
        return Err(unsupported("vless vision with a TCP http header"));
    }
    if !matches!(
        info.security,
        SECURITY_NONE | SECURITY_TLS | SECURITY_REALITY
    ) {
        return Err(unsupported(format_args!("tls mode {}", info.security)));
    }
    if info.node_type == "vless" {
        // `encryption` is checked when the inbound is built (`Encryption::build`).
        if !matches!(info.flow.as_str(), "" | VISION_FLOW) {
            return Err(unsupported(format_args!("vless flow {}", info.flow)));
        }
        // Vision over VLESS encryption needs no TLS, as in xray.
        if info.flow == VISION_FLOW && !secured(info) && info.encryption.is_empty() {
            return Err(unsupported("vless vision without TLS or REALITY"));
        }
    }
    if info.security == SECURITY_TLS && !crate::v2node::cert::serves_mode(&info.cert.cert_mode) {
        return Err(unsupported(format_args!(
            "cert_mode {}",
            info.cert.cert_mode
        )));
    }
    Ok(())
}

/// The node's TCP header obfuscation (`network_settings.header`), if it is `http`.
fn http_header(info: &NodeInfo) -> Result<Option<super::http_header::HttpHeaderConfig>, String> {
    if info.node_type == "shadowsocks" {
        let text = |key| {
            info.network_settings
                .as_ref()
                .and_then(|s| setting(s, key))
                .and_then(|v| v.as_str())
                .unwrap_or("")
        };
        return Ok(super::http_header::HttpHeaderConfig::for_shadowsocks(
            text("path"),
            text("Host"),
        ));
    }
    let header = info.network_settings.as_ref().and_then(|s| s.get("header"));
    super::http_header::HttpHeaderConfig::from_tcp_header(header)
}

/// Whether the inbound is wrapped in TLS or REALITY: `cert_mode` none leaves a TLS node plain.
fn secured(info: &NodeInfo) -> bool {
    match info.security {
        SECURITY_TLS => !matches!(info.cert.cert_mode.as_str(), "none" | ""),
        SECURITY_REALITY => true,
        _ => false,
    }
}

fn io_text(error: std::io::Error) -> String {
    error.to_string()
}

/// Routing, sniffing and the private-address block are the node's router's (`routing`).
pub(super) fn selector(
    resolver: &Arc<dyn Resolver>,
    router: Arc<dyn ExternalRouter>,
) -> std::io::Result<Arc<ClientProxySelector>> {
    let mut rule = ResolvedRuleConfig::default();
    rule.compile(&mut crate::rules::Compiler::default())?;
    Ok(Arc::new(
        create_tcp_client_proxy_selector(vec![rule], resolver.clone())?
            .with_external_router(router),
    ))
}

/// Builds the protocol handler behind the node's TLS layer. Called once per TLS target,
/// since targets own their handler; all of them share the user table.
struct Inner<'a> {
    info: &'a NodeInfo,
    table: &'a Arc<UserTable>,
    selector: &'a Arc<ClientProxySelector>,
    resolver: &'a Arc<dyn Resolver>,
    padding: Option<Arc<PaddingFactory>>,
    shadowsocks: Option<(ShadowsocksCipher, SsTable)>,
    /// VLESS `decryption`: one session store for every TLS target.
    decryption: Option<Arc<ServerEncryption>>,
}

impl Inner<'_> {
    fn handler(&self) -> std::io::Result<Box<dyn TcpServerHandler>> {
        let handler = self.protocol_handler()?;
        // Inside TLS/REALITY, as xray's TCP transport applies its header.
        Ok(
            match http_header(self.info).map_err(std::io::Error::other)? {
                Some(config) => {
                    Box::new(super::http_header::HttpHeaderHandler::new(config, handler))
                }
                None => handler,
            },
        )
    }

    fn protocol_handler(&self) -> std::io::Result<Box<dyn TcpServerHandler>> {
        Ok(match self.info.node_type.as_str() {
            // With decryption, Vision runs over the decrypted stream (xray's CommonConn).
            "vless" => Box::new(VlessTcpServerHandler::with_auth(
                VlessAuth::Table(self.table.clone()),
                true,
                self.selector.clone(),
                self.resolver.clone(),
                None,
                self.decryption.clone(),
                self.decryption.is_some() && self.info.flow == VISION_FLOW,
            )?),
            "trojan" => Box::new(TrojanTcpHandler::with_table(
                self.table.clone(),
                self.selector.clone(),
                self.resolver.clone(),
            )),
            "vmess" => Box::new(VmessTcpServerHandler::with_table(
                self.table.clone(),
                self.selector.clone(),
                self.resolver.clone(),
            )),
            "shadowsocks" => {
                let Some((cipher, table)) = self.shadowsocks.clone() else {
                    return Err(std::io::Error::other("shadowsocks node without a cipher"));
                };
                Box::new(ShadowsocksTcpHandler::with_table(
                    cipher,
                    table,
                    self.selector.clone(),
                    self.resolver.clone(),
                ))
            }
            _ => Box::new(AnyTlsServerHandler::with_table(
                self.table.clone(),
                self.padding
                    .clone()
                    .unwrap_or_else(PaddingFactory::default_factory),
                self.resolver.clone(),
                self.selector.clone(),
                true,
            )),
        })
    }

    fn protocol(&self) -> std::io::Result<InnerProtocol> {
        if self.info.node_type == "vless"
            && self.info.flow == VISION_FLOW
            && self.decryption.is_none()
        {
            return Ok(InnerProtocol::VisionVless(VisionVlessConfig {
                auth: VlessAuth::Table(self.table.clone()),
                udp_enabled: true,
                fallback: None,
            }));
        }
        Ok(InnerProtocol::Normal(self.transported()?))
    }

    /// The protocol handler behind the node's transport (ws, grpc, ...).
    fn transported(&self) -> std::io::Result<Box<dyn TcpServerHandler>> {
        // `buildShadowsocks` has no transport settings.
        if self.info.node_type == "shadowsocks" {
            return self.handler();
        }
        let transport = super::transport::Transport::of(self.info)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        transport.wrap(
            self.handler()?,
            &self.info.trusted_x_forwarded_for,
            self.resolver,
        )
    }
}

/// The Go core writes self-signed RSA keys as PKCS#1 under an `EC PRIVATE KEY` label
/// (`generateSelfSslCertificate`), which Go's loader accepts; it also accepts SEC1 EC keys
/// under an `RSA PRIVATE KEY` label (xray's test certificates). Relabel both.
pub(super) fn normalize_key_pem(key: Vec<u8>) -> Vec<u8> {
    const EC: &str = "EC PRIVATE KEY-----";
    const RSA: &str = "RSA PRIVATE KEY-----";
    let Ok(text) = std::str::from_utf8(&key) else {
        return key;
    };
    // An EC key is at most about 400 bytes of PEM (P-521); an RSA-1024 key is about 900 B.
    if text.contains(EC) && text.len() > 1000 {
        return text.replace(EC, RSA).into_bytes();
    }
    if text.contains(RSA) && text.len() < 450 {
        return text.replace(RSA, EC).into_bytes();
    }
    key
}

/// DNS names of the certificate, for `reject_unknown_sni`. `None` when the certificate
/// cannot be matched by exact names (wildcards, or no names).
pub(super) fn exact_certificate_names(cert_pem: &[u8]) -> Option<Vec<String>> {
    use rustls::pki_types::pem::PemObject;
    let der = rustls::pki_types::CertificateDer::from_pem_slice(cert_pem).ok()?;
    let (_, cert) = x509_parser::parse_x509_certificate(der.as_ref()).ok()?;
    let mut names = Vec::new();
    if let Ok(Some(san)) = cert.subject_alternative_name() {
        for name in &san.value.general_names {
            if let x509_parser::extensions::GeneralName::DNSName(name) = name {
                names.push(name.to_ascii_lowercase());
            }
        }
    }
    if names.is_empty() {
        for name in cert.subject().iter_common_name() {
            names.push(name.as_str().ok()?.to_ascii_lowercase());
        }
    }
    if names.is_empty() || names.iter().any(|name| name.contains('*')) {
        return None;
    }
    Some(names)
}

/// How often a TLS node's certificate files are checked for a new certificate. The Go core
/// reloads them every hour (`OcspStapling: 3600`); this core checks more often and reloads
/// only when their content changed.
const CERT_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// Changed certificate files are taken only once they are the same at two checks this far
/// apart (content and modification times): a chain file caught while it is being written,
/// even one cut exactly between two certificates, is not used.
const CERT_SETTLE: Duration = Duration::from_secs(10);

/// The certificate and key files: their contents and modification times.
type CertFiles = ((Vec<u8>, Vec<u8>), [Option<std::time::SystemTime>; 2]);

/// A TLS node's certificate, taken from its files again when they change. New handshakes use
/// the current certificate; established connections keep theirs.
#[derive(Debug)]
pub(crate) struct ReloadingCert {
    cert_file: String,
    key_file: String,
    current: parking_lot::RwLock<Arc<rustls::sign::CertifiedKey>>,
    /// `reject_unknown_sni`, and the exact names of the current certificate it is checked
    /// against (`None`: a wildcard certificate, the check is not applied).
    reject_unknown_sni: bool,
    names: parking_lot::RwLock<Option<Vec<String>>>,
    /// The file contents `current` was made from.
    loaded: parking_lot::Mutex<(Vec<u8>, Vec<u8>)>,
    /// Changed files seen at the last check and not taken yet: they must not change before
    /// the next one.
    settling: parking_lot::Mutex<Option<CertFiles>>,
}

impl rustls::server::ResolvesServerCert for ReloadingCert {
    fn resolve(
        &self,
        _: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(self.current.read().clone())
    }
}

fn certified_key(
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<Arc<rustls::sign::CertifiedKey>, String> {
    use rustls::pki_types::pem::PemObject;
    let certs = rustls::pki_types::CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let key =
        rustls::pki_types::PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| e.to_string())?;
    rustls::sign::CertifiedKey::from_der(certs, key, &rustls::crypto::aws_lc_rs::default_provider())
        .map(Arc::new)
        .map_err(|e| e.to_string())
}

impl ReloadingCert {
    fn read(cert: &str, key: &str) -> Result<(Vec<u8>, Vec<u8>), String> {
        let cert_pem = std::fs::read(cert).map_err(|e| format!("read cert file {cert}: {e}"))?;
        let key_pem = std::fs::read(key).map_err(|e| format!("read key file {key}: {e}"))?;
        Ok((cert_pem, key_pem))
    }

    fn modified(file: &str) -> Option<std::time::SystemTime> {
        std::fs::metadata(file).and_then(|m| m.modified()).ok()
    }

    #[cfg(test)]
    pub(crate) fn new(
        cert_file: &str,
        key_file: &str,
        cert_pem: Vec<u8>,
        key_pem: Vec<u8>,
    ) -> Result<Arc<Self>, String> {
        Self::with_sni_check(cert_file, key_file, cert_pem, key_pem, false)
    }

    /// As [`Self::new`], for a node with `reject_unknown_sni`.
    pub(crate) fn with_sni_check(
        cert_file: &str,
        key_file: &str,
        cert_pem: Vec<u8>,
        key_pem: Vec<u8>,
        reject_unknown_sni: bool,
    ) -> Result<Arc<Self>, String> {
        let current = certified_key(&cert_pem, &normalize_key_pem(key_pem.clone()))?;
        let names = exact_certificate_names(&cert_pem);
        Ok(Arc::new(Self {
            cert_file: cert_file.to_string(),
            key_file: key_file.to_string(),
            current: parking_lot::RwLock::new(current),
            reject_unknown_sni,
            names: parking_lot::RwLock::new(names),
            loaded: parking_lot::Mutex::new((cert_pem, key_pem)),
            settling: parking_lot::Mutex::new(None),
        }))
    }

    /// `reject_unknown_sni`: whether a client hello with this server name may go on, by the
    /// names of the certificate in use now (always, for a wildcard certificate).
    pub(crate) fn allows_server_name(&self, name: Option<&str>) -> bool {
        if !self.reject_unknown_sni {
            return true;
        }
        match &*self.names.read() {
            Some(names) => name.is_some_and(|name| names.iter().any(|known| known == name)),
            None => true,
        }
    }

    /// Whether the certificate in use has wildcard names (`reject_unknown_sni` not applied).
    pub(crate) fn is_wildcard(&self) -> bool {
        self.names.read().is_none()
    }

    /// Whether changed files were seen and are waiting for the next check.
    fn is_settling(&self) -> bool {
        self.settling.lock().is_some()
    }

    /// Takes the certificate from the files again if they changed, once they are the same at
    /// two checks in a row. An unreadable or invalid pair keeps the current certificate
    /// (logged once per change).
    pub(crate) fn reload_if_changed(&self) -> bool {
        let files = match Self::read(&self.cert_file, &self.key_file) {
            Ok(files) => files,
            Err(e) => {
                log::debug!("certificate not reloaded: {e}");
                *self.settling.lock() = None;
                return false;
            }
        };
        let mut loaded = self.loaded.lock();
        if *loaded == files {
            *self.settling.lock() = None;
            return false;
        }
        let seen = (
            files,
            [
                Self::modified(&self.cert_file),
                Self::modified(&self.key_file),
            ],
        );
        {
            let mut settling = self.settling.lock();
            if settling.as_ref() != Some(&seen) {
                log::debug!(
                    "certificate {} changed, waiting for the files to settle",
                    self.cert_file
                );
                *settling = Some(seen);
                return false;
            }
            *settling = None;
        }
        let (files, _) = seen;
        let result = certified_key(&files.0, &normalize_key_pem(files.1.clone()));
        let names = exact_certificate_names(&files.0);
        *loaded = files;
        match result {
            Ok(key) => {
                if self.reject_unknown_sni && names.is_none() {
                    log::warn!(
                        "certificate {}: reject_unknown_sni is not applied to a wildcard certificate",
                        self.cert_file
                    );
                }
                *self.current.write() = key;
                *self.names.write() = names;
                log::info!("certificate {} reloaded", self.cert_file);
                true
            }
            Err(e) => {
                log::warn!(
                    "certificate {} changed but cannot be used: {e}",
                    self.cert_file
                );
                false
            }
        }
    }

    /// Checks the files every [`CERT_CHECK_INTERVAL`] (every [`CERT_SETTLE`] while changed
    /// files settle) for as long as the node uses them.
    pub(super) fn watch(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        {
            let mut watched = WATCHED.lock();
            watched.retain(|cert| cert.strong_count() > 0);
            watched.push(weak.clone());
        }
        tokio::spawn(async move {
            let mut wait = CERT_CHECK_INTERVAL;
            loop {
                tokio::time::sleep(wait).await;
                let Some(cert) = weak.upgrade() else { return };
                let checked = cert.clone();
                let _ = tokio::task::spawn_blocking(move || checked.reload_if_changed()).await;
                wait = if cert.is_settling() {
                    CERT_SETTLE
                } else {
                    CERT_CHECK_INTERVAL
                };
            }
        });
    }
}

/// Every certificate a node serves from files, for [`reload_certificates`].
static WATCHED: parking_lot::Mutex<Vec<std::sync::Weak<ReloadingCert>>> =
    parking_lot::Mutex::new(Vec::new());

/// Takes a certificate pair just written (ACME issue or renewal) into use at once for the
/// nodes serving those files, instead of at their next periodic check. Connections already
/// established keep their certificate.
pub(crate) fn reload_certificates(cert_file: &str, key_file: &str) {
    let certs: Vec<_> = WATCHED
        .lock()
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .collect();
    for cert in certs {
        if cert.cert_file == cert_file && cert.key_file == key_file {
            // The pair was written completely before this call, so there is nothing to wait
            // for: the first check records the change, the second (same files) takes it.
            if !cert.reload_if_changed() {
                cert.reload_if_changed();
            }
        }
    }
}

fn tls_handler(cert: &CertInfo, inner: &Inner<'_>) -> Result<Box<dyn TcpServerHandler>, String> {
    let cert_pem = std::fs::read(&cert.cert_file)
        .map_err(|e| format!("read cert file {}: {e}", cert.cert_file))?;
    let raw_key = std::fs::read(&cert.key_file)
        .map_err(|e| format!("read key file {}: {e}", cert.key_file))?;
    let key_pem = normalize_key_pem(raw_key.clone());
    // xray's ALPN: h2 and http/1.1 (only h2 for gRPC).
    let mut config = crate::rustls_config_util::try_create_server_config(
        &cert_pem,
        &key_pem,
        Vec::new(),
        &super::transport::tls_alpn(inner.info),
        &[],
        &Default::default(),
    )
    .map_err(|e| format!("load certificate {}: {e}", cert.cert_file))?;
    // The files are re-read when they change, as the Go core does (file and remote modes).
    let reloading = ReloadingCert::with_sni_check(
        &cert.cert_file,
        &cert.key_file,
        cert_pem,
        raw_key,
        cert.reject_unknown_sni,
    )
    .map_err(|e| format!("load certificate {}: {e}", cert.cert_file))?;
    reloading.watch();
    config.cert_resolver = reloading.clone();
    let server_config = Arc::new(config);
    let target = TlsServerTarget::Tls {
        certificate_source: None,
        server_config,
        effective_selector: inner.selector.clone(),
        inner_protocol: inner.protocol().map_err(io_text)?,
    };
    let handler = TlsServerHandler::new(
        FxHashMap::default(),
        Some(target),
        None,
        inner.resolver.clone(),
    );
    if !cert.reject_unknown_sni {
        return Ok(Box::new(handler));
    }
    // Checked against the names of the certificate in use, which may be reloaded.
    if reloading.names.read().is_none() {
        log::warn!(
            "{}: reject_unknown_sni is not applied to a wildcard certificate",
            inner.info.tag
        );
    }
    Ok(Box::new(handler.with_server_name_check(
        crate::tls_server_handler::ServerNameCheck::new(move |name| {
            reloading.allows_server_name(name)
        }),
    )))
}

fn reality_handler(inner: &Inner<'_>) -> Result<Box<dyn TcpServerHandler>, String> {
    let tls = &inner.info.tls;
    let private_key = crate::reality::decode_private_key(&tls.private_key)
        .map_err(|e| format!("reality private key: {e}"))?;
    let mut short_ids = tls
        .short_ids
        .iter()
        .map(|id| crate::reality::decode_short_id(id))
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| format!("reality short id: {e}"))?;
    if short_ids.is_empty() {
        short_ids.push([0; 8]);
    }
    let primary = tls.server_names.first().cloned().unwrap_or_default();
    let dest_host = if tls.dest.is_empty() {
        &primary
    } else {
        &tls.dest
    };
    let dest = NetLocation::from_str(&format!("{dest_host}:{}", tls.server_port), None)
        .map_err(|e| format!("reality dest {dest_host}:{}: {e}", tls.server_port))?;
    let mldsa65_key = if tls.mldsa65_seed.is_empty() {
        None
    } else {
        Some(
            crate::reality::mldsa65_signing_key(&tls.mldsa65_seed)
                .map_err(|e| format!("reality mldsa65 seed: {e}"))?,
        )
    };
    let target = || -> std::io::Result<TlsServerTarget> {
        Ok(TlsServerTarget::Reality(RealityServerTarget {
            mldsa65_key: mldsa65_key.clone(),
            private_key,
            short_ids: short_ids.clone(),
            dest: dest.clone(),
            max_time_diff: None,
            min_client_version: None,
            max_client_version: None,
            cipher_suites: crate::reality::DEFAULT_CIPHER_SUITES.to_vec(),
            effective_selector: inner.selector.clone(),
            inner_protocol: inner.protocol()?,
            dest_client_chain: try_build_client_proxy_chain(
                OneOrSome::One(ResolvedClientHop::Single(ResolvedClientConfig::default())),
                inner.resolver.clone(),
            )?,
            xver: u8::try_from(tls.xver).unwrap_or(0),
        }))
    };
    let mut sni_targets = FxHashMap::default();
    for name in &tls.server_names {
        sni_targets.insert(name.clone(), target().map_err(io_text)?);
    }
    // Any other SNI also gets the REALITY treatment, so an unauthenticated probe is relayed
    // to the target whatever name it sends, as xray relays it.
    let default_target = Some(target().map_err(io_text)?);
    Ok(Box::new(TlsServerHandler::new(
        sni_targets,
        default_target,
        None,
        inner.resolver.clone(),
    )))
}

/// The node's VLESS `decryption` (v2node `buildVLess`, xray's config and `Init`), with the
/// Go core's error texts.
fn vless_decryption(info: &NodeInfo) -> Result<Option<XrayDecryption>, String> {
    let es = &info.encryption_settings;
    let settings = xray::V2nodeSettings {
        mode: &es.mode,
        ticket: &es.ticket,
        server_padding: &es.server_padding,
        private_key: &es.private_key,
    };
    let text = |error| match error {
        XrayError::Build(text) => format!("build inbound error: {text}"),
        XrayError::Add(text) => format!("add inbound error: {text}"),
    };
    let Some(decryption) = xray::v2node_decryption(&info.encryption, &settings).map_err(text)?
    else {
        return Ok(None);
    };
    xray::server_from_xray(&decryption, xray::V2NODE_LIMITS)
        .map(Some)
        .map_err(text)
}

fn build_handler(
    info: &NodeInfo,
    table: &Arc<UserTable>,
    resolver: &Arc<dyn Resolver>,
    shadowsocks: Option<&SsSetup>,
    decryption: Option<Arc<ServerEncryption>>,
    router: Arc<dyn ExternalRouter>,
) -> Result<Arc<dyn TcpServerHandler>, String> {
    let shadowsocks = shadowsocks.map(|setup| match setup {
        SsSetup::Aead(cipher) => (*cipher, SsTable::Aead(table.clone())),
        SsSetup::Aead2022 { cipher, ipsk } => (
            *cipher,
            SsTable::Aead2022 {
                table: table.clone(),
                ipsk: ipsk.clone(),
            },
        ),
    });
    let padding = if info.node_type == "anytls" && !info.padding_scheme.is_empty() {
        let scheme = info.padding_scheme.join("\n");
        Some(Arc::new(
            PaddingFactory::new(scheme.as_bytes())
                .map_err(|e| format!("anytls padding scheme: {e}"))?,
        ))
    } else {
        None
    };
    let selector = selector(resolver, router).map_err(io_text)?;
    let inner = Inner {
        info,
        table,
        selector: &selector,
        resolver,
        padding,
        shadowsocks,
        decryption,
    };
    let handler = match info.security {
        SECURITY_REALITY => reality_handler(&inner)?,
        SECURITY_TLS if secured(info) => tls_handler(&info.cert, &inner)?,
        _ => inner.transported().map_err(io_text)?,
    };
    Ok(handler.into())
}

/// A running node.
pub struct Node {
    table: Arc<UserTable>,
    accept: JoinHandle<()>,
    /// Shadowsocks UDP on the same port.
    udp: Option<JoinHandle<()>>,
}

impl Node {
    /// The Go core's `AddNode`: builds the inbound and starts listening.
    pub fn start(
        tag: &str,
        info: &NodeInfo,
        resolver: &Arc<dyn Resolver>,
        router: Arc<dyn ExternalRouter>,
    ) -> Result<Self, String> {
        check_supported(info).map_err(|e| format!("build inbound error: {e}"))?;
        if matches!(info.node_type.as_str(), "hysteria2" | "tuic") {
            let (table, accept) = super::quic_node::start(tag, info, resolver, router)?;
            return Ok(Self {
                table,
                accept,
                udp: None,
            });
        }
        let shadowsocks = if info.node_type == "shadowsocks" {
            Some(shadowsocks_setup(info).map_err(|e| format!("build inbound error: {e}"))?)
        } else {
            None
        };
        let key = match (info.node_type.as_str(), &shadowsocks) {
            ("anytls", _) => UserKey::Sha256,
            ("trojan", _) => UserKey::TrojanSha224,
            ("vmess", _) => UserKey::Vmess,
            (_, Some(SsSetup::Aead(cipher))) => UserKey::Shadowsocks {
                key_len: cipher.key_len(),
            },
            (_, Some(SsSetup::Aead2022 { ipsk, .. })) => UserKey::Shadowsocks2022 {
                key_len: ipsk.len(),
            },
            _ => UserKey::Uuid,
        };
        let decryption = if info.node_type == "vless" {
            vless_decryption(info)?
        } else {
            None
        };
        let table = UserTable::new(tag, key);
        let handler = build_handler(
            info,
            &table,
            resolver,
            shadowsocks.as_ref(),
            decryption.as_ref().map(|d| d.server.clone()),
            router.clone(),
        )
        .map_err(|e| format!("build inbound error: {e}"))?;
        let ip: IpAddr = if info.listen_ip.is_empty() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            info.listen_ip
                .parse()
                .map_err(|e| format!("build inbound error: listen ip {}: {e}", info.listen_ip))?
        };
        let address = SocketAddr::new(ip, info.server_port);
        let listener = crate::socket_util::new_tcp_listener(address, 4096, None)
            .map_err(|e| format!("add inbound error: failed to listen TCP on {address}: {e}"))?;
        // buildShadowsocks restricts HTTP obfuscation to TCP. PROXY alone keeps UDP.
        let udp = match &shadowsocks {
            Some(_) if http_header(info)?.is_some() => None,
            Some(setup) => {
                let socket = std::net::UdpSocket::bind(address)
                    .and_then(|socket| {
                        socket.set_nonblocking(true)?;
                        tokio::net::UdpSocket::from_std(socket)
                    })
                    .map_err(|e| {
                        format!("add inbound error: failed to listen UDP on {address}: {e}")
                    })?;
                let mode = match setup {
                    SsSetup::Aead(cipher) => super::ss_udp::Mode::Aead {
                        algorithm: cipher.algorithm(),
                        salt_len: cipher.salt_len(),
                    },
                    SsSetup::Aead2022 { ipsk, .. } => super::ss_udp::Mode::Aead2022 {
                        ipsk: Arc::from(&ipsk[..]),
                    },
                };
                let server = super::ss_udp::Server {
                    tag: Arc::from(tag),
                    mode,
                    table: table.clone(),
                    resolver: resolver.clone(),
                    selector: selector(resolver, router.clone())
                        .map_err(|e| format!("build inbound error: {e}"))?,
                };
                Some(tokio::spawn(server.serve(socket)))
            }
            None => None,
        };
        let settings = Accept {
            tag: Arc::from(tag),
            handler,
            resolver: resolver.clone(),
            proxy_protocol: info.accept_proxy_protocol(),
            handshake_timeout: (if info.security == SECURITY_REALITY {
                REALITY_HANDSHAKE_TIMEOUT
            } else {
                HANDSHAKE_TIMEOUT
            }) + decryption.as_ref().map_or(Duration::ZERO, |d| {
                // xray starts its 4 s only after the ML-KEM-768 handshake, whose
                // server flight waits out the configured padding gaps.
                HANDSHAKE_TIMEOUT + d.max_gaps
            }),
        };
        if settings.proxy_protocol {
            log::info!("{tag}: accepting PROXY protocol on {address}");
        }
        let accept = tokio::spawn(accept_loop(listener, settings));
        Ok(Self { table, accept, udp })
    }

    pub fn users(&self) -> &Arc<UserTable> {
        &self.table
    }

    /// The Go core's `DelNode`. Unlike xray, which only stops accepting, this also closes
    /// the node's connections.
    pub fn stop(self) {
        self.accept.abort();
        if let Some(udp) = self.udp {
            udp.abort();
        }
        self.table.close();
    }
}

struct Accept {
    tag: Arc<str>,
    handler: Arc<dyn TcpServerHandler>,
    resolver: Arc<dyn Resolver>,
    proxy_protocol: bool,
    handshake_timeout: Duration,
}

async fn accept_loop(listener: tokio::net::TcpListener, settings: Accept) {
    // Dropped with this task: every connection of the node ends with its listener.
    let mut tasks = crate::listener_tasks::ListenerTasks::immediate();
    loop {
        let accepted = tokio::select! {
            result = listener.accept() => result,
            () = tasks.join_next(), if !tasks.is_empty() => continue,
        };
        let (stream, address) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                log::error!("{}: accept failed: {error}", settings.tag);
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Some(connection) = crate::resources::try_connection(Some(address.ip())) else {
            continue;
        };
        let Some(permit) = crate::resources::try_stream() else {
            continue;
        };
        let _ = crate::socket_util::set_tcp_keepalive(
            &stream,
            Duration::from_secs(300),
            Duration::from_secs(60),
        );
        let _ = stream.set_nodelay(true);
        let handler = settings.handler.clone();
        let resolver = settings.resolver.clone();
        let tag = settings.tag.clone();
        let proxy_protocol = settings.proxy_protocol;
        let handshake_timeout = settings.handshake_timeout;
        tasks.spawn(async move {
            let _connection = connection;
            let result = if proxy_protocol {
                let mut stream = stream;
                match tokio::time::timeout(
                    HANDSHAKE_TIMEOUT,
                    Box::pin(proxy_protocol::read_header_addresses(&mut stream)),
                )
                .await
                {
                    Ok(Ok(header)) => {
                        let stream = ProxiedStream::from_header(stream, header, address);
                        crate::tcp::tcp_server::process_stream_with_timeouts(
                            stream,
                            handler,
                            resolver,
                            permit,
                            handshake_timeout,
                            CONNECT_TIMEOUT,
                        )
                        .await
                    }
                    Ok(Err(error)) => Err(std::io::Error::new(
                        error.kind(),
                        format!("PROXY protocol: {error}"),
                    )),
                    Err(_) => Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "PROXY protocol header timed out",
                    )),
                }
            } else {
                crate::tcp::tcp_server::process_stream_with_timeouts(
                    stream,
                    handler,
                    resolver,
                    permit,
                    handshake_timeout,
                    CONNECT_TIMEOUT,
                )
                .await
            };
            if let Err(error) = result {
                log::info!("{tag}: {address} ended: {error}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2node::panel::NodeRaw;
    use base64::Engine as _;

    fn info(body: &str) -> NodeInfo {
        NodeInfo::build(&NodeRaw {
            body: base64::engine::general_purpose::STANDARD.encode(body),
            api_host: "http://panel".into(),
            node_id: 1,
            disable_sniffing: true,
        })
        .unwrap()
    }

    #[test]
    fn certificate_files_are_reloaded_when_they_change() {
        let dir = tempfile::tempdir().unwrap();
        let cert_file = dir.path().join("node.cer");
        let key_file = dir.path().join("node.key");
        let (cert_a, key_a) = crate::v2node::cert::generate_self_signed("a.example").unwrap();
        std::fs::write(&cert_file, &cert_a).unwrap();
        std::fs::write(&key_file, &key_a).unwrap();
        let cert = ReloadingCert::new(
            cert_file.to_str().unwrap(),
            key_file.to_str().unwrap(),
            cert_a.clone().into_bytes(),
            key_a.clone().into_bytes(),
        )
        .unwrap();
        let der = |cert: &ReloadingCert| cert.current.read().cert[0].as_ref().to_vec();
        let first = der(&cert);
        assert!(
            !cert.reload_if_changed(),
            "unchanged files are not reloaded"
        );

        // A renewed pair is used from now on, once it is the same at the next check.
        let (cert_b, key_b) = crate::v2node::cert::generate_self_signed("a.example").unwrap();
        std::fs::write(&cert_file, &cert_b).unwrap();
        std::fs::write(&key_file, &key_b).unwrap();
        assert!(!cert.reload_if_changed(), "changed files settle first");
        assert_eq!(der(&cert), first);
        assert!(cert.reload_if_changed());
        let second = der(&cert);
        assert_ne!(first, second);

        // A half-written or mismatched pair keeps the working certificate.
        std::fs::write(&key_file, &key_a).unwrap();
        assert!(!cert.reload_if_changed());
        assert!(!cert.reload_if_changed());
        assert_eq!(der(&cert), second);
        std::fs::remove_file(&cert_file).unwrap();
        assert!(!cert.reload_if_changed());
        assert!(!cert.reload_if_changed());
        assert_eq!(der(&cert), second);
    }

    /// A chain file caught while it is written, cut exactly between two certificates, is a
    /// valid leaf-only chain: it must not be taken unless it is still the same at the next
    /// check.
    #[test]
    fn a_chain_cut_at_a_certificate_boundary_is_not_taken() {
        let dir = tempfile::tempdir().unwrap();
        let cert_file = dir.path().join("node.cer");
        let key_file = dir.path().join("node.key");
        let (cert_a, key_a) = crate::v2node::cert::generate_self_signed("a.example").unwrap();
        std::fs::write(&cert_file, &cert_a).unwrap();
        std::fs::write(&key_file, &key_a).unwrap();
        let cert = ReloadingCert::new(
            cert_file.to_str().unwrap(),
            key_file.to_str().unwrap(),
            cert_a.clone().into_bytes(),
            key_a.clone().into_bytes(),
        )
        .unwrap();
        // The new leaf and its key are written; the issuer that follows the leaf in the
        // chain file is not there yet.
        let (leaf, key_b) = crate::v2node::cert::generate_self_signed("a.example").unwrap();
        let (issuer, _) = crate::v2node::cert::generate_self_signed("ca.example").unwrap();
        std::fs::write(&key_file, &key_b).unwrap();
        std::fs::write(&cert_file, &leaf).unwrap();
        assert!(!cert.reload_if_changed(), "a chain being written was taken");
        assert_eq!(cert.current.read().cert.len(), 1);
        // The writer finishes: the full chain is taken once it is stable.
        std::fs::write(&cert_file, format!("{leaf}{issuer}")).unwrap();
        assert!(!cert.reload_if_changed());
        assert!(cert.reload_if_changed());
        assert_eq!(cert.current.read().cert.len(), 2);
    }

    /// `reject_unknown_sni` follows the certificate in use: after a reload to a certificate
    /// for other names, those names are accepted and the old ones refused.
    #[test]
    fn unknown_sni_is_judged_by_the_reloaded_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let cert_file = dir.path().join("node.cer");
        let key_file = dir.path().join("node.key");
        let (cert_a, key_a) = crate::v2node::cert::generate_self_signed("a.example").unwrap();
        std::fs::write(&cert_file, &cert_a).unwrap();
        std::fs::write(&key_file, &key_a).unwrap();
        let cert = ReloadingCert::with_sni_check(
            cert_file.to_str().unwrap(),
            key_file.to_str().unwrap(),
            cert_a.into_bytes(),
            key_a.into_bytes(),
            true,
        )
        .unwrap();
        assert!(cert.allows_server_name(Some("a.example")));
        assert!(!cert.allows_server_name(Some("b.example")));
        assert!(!cert.allows_server_name(None));
        let (cert_b, key_b) = crate::v2node::cert::generate_self_signed("b.example").unwrap();
        std::fs::write(&cert_file, &cert_b).unwrap();
        std::fs::write(&key_file, &key_b).unwrap();
        assert!(!cert.reload_if_changed());
        assert!(cert.reload_if_changed());
        assert!(cert.allows_server_name(Some("b.example")));
        assert!(!cert.allows_server_name(Some("a.example")));
    }

    #[test]
    fn nodes_outside_this_milestone_are_refused_with_a_reason() {
        for (body, reason) in [
            (
                r#"{"protocol":"shadowsocks","cipher":"xchacha20-poly1305"}"#,
                "shadowsocks cipher",
            ),
            (
                r#"{"protocol":"shadowsocks","cipher":"rc4-md5"}"#,
                "shadowsocks cipher",
            ),
            (
                r#"{"protocol":"shadowsocks","cipher":"2022-blake3-aes-128-gcm"}"#,
                "without server_key",
            ),
            (
                r#"{"protocol":"shadowsocks","cipher":"2022-blake3-chacha20-poly1305","server_key":"MTIzNDU2Nzg5MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTI="}"#,
                "with server_key",
            ),
            (
                r#"{"protocol":"shadowsocks","cipher":"aes-128-gcm","server_key":"MTIzNDU2Nzg5MDEyMzQ1Ng=="}"#,
                "with server_key",
            ),
            (
                r#"{"protocol":"shadowsocks","cipher":"2022-blake3-aes-256-gcm","server_key":"MTIzNDU2Nzg5MDEyMzQ1Ng=="}"#,
                "wrong length",
            ),
            (
                r#"{"protocol":"vless","tls":1,"tls_settings":{"cert_mode":"self"},"network":"ws","network_settings":{"path":"/"},"flow":"xtls-rprx-vision"}"#,
                "vless vision over ws",
            ),
            (
                r#"{"protocol":"vless","network":"tcp","network_settings":{"header":{"type":"srtp"}}}"#,
                "network setting header",
            ),
            (
                r#"{"protocol":"vless","tls":2,"flow":"xtls-rprx-vision","network":"tcp","network_settings":{"header":{"type":"http"}}}"#,
                "vision with a TCP http header",
            ),
            (
                r#"{"protocol":"vless","network":"tcp","flow":"xtls-rprx-vision"}"#,
                "vision without",
            ),
            (
                r#"{"protocol":"anytls","tls":1,"tls_settings":{"cert_mode":"acme"}}"#,
                "cert_mode acme",
            ),
        ] {
            let error = check_supported(&info(body)).expect_err(body);
            assert!(error.contains(reason), "{body}: {error}");
            assert!(
                error.starts_with("v2node-core-rs does not support"),
                "{error}"
            );
        }
        for body in [
            r#"{"protocol":"vless","tls":2,"network":"tcp","network_settings":{"acceptProxyProtocol":true},"flow":"xtls-rprx-vision"}"#,
            r#"{"protocol":"anytls","tls":1,"tls_settings":{"cert_mode":"remote"},"network":"tcp","network_settings":{"acceptProxyProtocol":true,"header":{"type":"none"}}}"#,
            r#"{"protocol":"vless","tls":0,"network":"tcp","network_settings":[]}"#,
            r#"{"protocol":"anytls","tls":1,"tls_settings":{"cert_mode":"dns"}}"#,
            r#"{"protocol":"vless","tls":1,"tls_settings":{"cert_mode":"http"}}"#,
            r#"{"protocol":"trojan","tls":1,"tls_settings":{"cert_mode":"file"},"network":"","network_settings":null}"#,
            r#"{"protocol":"trojan","tls":2,"network":"tcp","network_settings":{"acceptProxyProtocol":true}}"#,
            r#"{"protocol":"vmess","tls":0,"network":"tcp","network_settings":{"header":{"type":"none"}}}"#,
            r#"{"protocol":"vmess","tls":1,"tls_settings":{"cert_mode":"self"},"network":""}"#,
            r#"{"protocol":"shadowsocks","tls":1,"cipher":"AEAD_AES_128_GCM","server_key":""}"#,
            r#"{"protocol":"shadowsocks","cipher":"chacha20-ietf-poly1305","network":"ws"}"#,
            r#"{"protocol":"shadowsocks","cipher":"2022-blake3-aes-128-gcm","server_key":"MTIzNDU2Nzg5MDEyMzQ1Ng==","network_settings":{"acceptProxyProtocol":true,"path":"","Host":""}}"#,
            r#"{"protocol":"shadowsocks","cipher":"2022-blake3-aes-256-gcm","server_key":"MTIzNDU2Nzg5MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTI="}"#,
            r#"{"protocol":"vless","network":"tcp","encryption":"mlkem768x25519plus","flow":"xtls-rprx-vision"}"#,
            r#"{"protocol":"vless","network":"tcp","encryption":"other"}"#,
            r#"{"protocol":"vless","network":"ws","network_settings":{"path":"/ws"},"trusted_x_forwarded_for":["X-Real-IP"]}"#,
            r#"{"protocol":"trojan","tls":1,"network":"grpc","network_settings":{"serviceName":"x"}}"#,
            r#"{"protocol":"vless","tls":2,"network":"grpc","network_settings":{"serviceName":"g"}}"#,
            r#"{"protocol":"vless","network":"xhttp","network_settings":{"mode":"packet-up"}}"#,
            r#"{"protocol":"anytls","tls":1,"tls_settings":{"cert_mode":"self"},"network":"httpupgrade","network_settings":{}}"#,
            r#"{"protocol":"vless","tls":2,"tls_settings":{"xver":"2"}}"#,
            r#"{"protocol":"vless","network":"tcp","network_settings":{"header":{"type":"http","request":{"path":["/x"]}}}}"#,
            r#"{"protocol":"anytls","tls":1,"tls_settings":{"cert_mode":"remote"},"network":"tcp","network_settings":{"header":{"type":"http"}}}"#,
            r#"{"protocol":"shadowsocks","cipher":"aes-128-gcm","network_settings":{"path":"/x"}}"#,
            r#"{"protocol":"shadowsocks","cipher":"2022-blake3-aes-128-gcm","server_key":"MTIzNDU2Nzg5MDEyMzQ1Ng==","network_settings":{"acceptProxyProtocol":true,"path":"","Host":"cdn.example.com"}}"#,
            r#"{"protocol":"vless","routes":[{"id":1,"action":"block","match":["x"]}]}"#,
        ] {
            check_supported(&info(body)).unwrap();
        }
    }

    #[tokio::test]
    async fn shadowsocks_http_obfuscation_is_tcp_only() {
        let routing = Arc::new(crate::v2node::routing::Routing::build(&[], false).unwrap());
        for (settings, udp) in [
            (r#"{"path":"/x"}"#, false),
            (
                r#"{"host":"cdn.example","acceptProxyProtocol":true}"#,
                false,
            ),
            (r#"{"Host":"","path":"","acceptProxyProtocol":true}"#, true),
            ("{}", true),
        ] {
            let mut config = info(&format!(
                r#"{{"protocol":"shadowsocks","cipher":"aes-128-gcm","network_settings":{settings}}}"#
            ));
            config.listen_ip = "127.0.0.1".into();
            config.server_port = 0;
            let node = Node::start(
                "ss-networks",
                &config,
                &routing.resolver(),
                routing.router("ss-networks", "shadowsocks", true),
            )
            .unwrap();
            let bound_udp = node.udp.is_some();
            node.stop();
            assert_eq!(bound_udp, udp, "{settings}");
        }
    }

    #[test]
    fn shadowsocks_keys_follow_the_original() {
        let aes = info(r#"{"protocol":"shadowsocks","cipher":"aead_aes_256_gcm"}"#);
        let Ok(SsSetup::Aead(cipher)) = shadowsocks_setup(&aes) else {
            panic!("AEAD expected");
        };
        assert_eq!(cipher.name(), "aes-256-gcm");
        // `ParseKey`: base64 first, else the raw string.
        for (key, expected) in [
            ("MTIzNDU2Nzg5MDEyMzQ1Ng==", "1234567890123456"),
            ("12345678901234!?", "12345678901234!?"),
        ] {
            let body = format!(
                r#"{{"protocol":"shadowsocks","cipher":"2022-blake3-aes-128-gcm","server_key":"{key}"}}"#
            );
            let Ok(SsSetup::Aead2022 { cipher, ipsk }) = shadowsocks_setup(&info(&body)) else {
                panic!("2022 expected");
            };
            assert_eq!(cipher.name(), "aes-128-gcm");
            assert_eq!(&*ipsk, expected.as_bytes());
        }
        // Valid base64 of the wrong length is not taken raw (`ErrBadKey`).
        let body = r#"{"protocol":"shadowsocks","cipher":"2022-blake3-aes-128-gcm","server_key":"1234567890123456"}"#;
        assert!(shadowsocks_setup(&info(body)).is_err());
    }

    #[test]
    fn vless_decryption_is_built_from_encryption_settings() {
        let key = "AEwDsXJpUlW98yauwUQU4l9GbGduZ1Xycv1-TlUag3E";
        let body = |encryption: &str, padding: &str| {
            format!(
                r#"{{"protocol":"vless","encryption":"{encryption}","encryption_settings":{{"mode":"random","ticket":"600s","server_padding":"{padding}","private_key":"{key}"}}}}"#
            )
        };
        assert!(
            vless_decryption(&info(r#"{"protocol":"vless"}"#))
                .unwrap()
                .is_none()
        );
        let built = vless_decryption(&info(&body("mlkem768x25519plus", "100-35-35.100-50-70")))
            .unwrap()
            .unwrap();
        assert_eq!(built.max_gaps, Duration::from_millis(70));
        assert_eq!(
            vless_decryption(&info(&body("foo", ""))).err().unwrap(),
            "build inbound error: vless decryption method foo is not support"
        );
        assert_eq!(
            vless_decryption(&info(&body("mlkem768x25519plus", "99-35-35")))
                .err()
                .unwrap(),
            "add inbound error: proxy/vless/inbound: failed to use decryption > proxy/vless/encryption: first padding length must not be smaller than 35"
        );
    }

    #[test]
    fn go_core_self_signed_rsa_keys_are_relabelled() {
        let rsa = format!(
            "-----BEGIN EC PRIVATE KEY-----\n{}\n-----END EC PRIVATE KEY-----\n",
            "A".repeat(1600)
        );
        let fixed = String::from_utf8(normalize_key_pem(rsa.into_bytes())).unwrap();
        assert!(fixed.starts_with("-----BEGIN RSA PRIVATE KEY-----"));
        assert!(fixed.trim_end().ends_with("-----END RSA PRIVATE KEY-----"));
        let ec = "-----BEGIN EC PRIVATE KEY-----\nAAAA\n-----END EC PRIVATE KEY-----\n";
        assert_eq!(normalize_key_pem(ec.as_bytes().to_vec()), ec.as_bytes());
        // xray's test key (fixtures-nodes/certs/test.key): SEC1 P-256 under an RSA label.
        let mislabelled = "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----\n";
        assert_eq!(
            normalize_key_pem(mislabelled.as_bytes().to_vec()),
            ec.as_bytes()
        );
    }
}
