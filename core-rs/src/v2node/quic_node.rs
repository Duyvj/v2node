//! Hysteria2 and TUIC nodes: a QUIC endpoint serving the node's user table, configured as the
//! Go core's `buildHysteria2` and `buildTuic` configure xray.
//!
//! - TLS from `cert_file`/`key_file` with ALPN `h3`, reloaded when the files change, with
//!   `reject_unknown_sni`; no PROXY protocol (it does not apply to QUIC).
//! - Hysteria2: auth = the user's UUID string; Brutal at `up_mbps` (xray `force-brutal`) unless
//!   `ignore_client_bandwidth` or both rates are 0 (then BBR); `obfs` salamander with
//!   `obfs_password` wraps the UDP socket.
//! - TUIC: UUID = UUID, password = UUID string; `congestion_control` cubic (default), new_reno
//!   or bbr; `zero_rtt_handshake`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use futures::FutureExt;
use quinn::Runtime as _;
use tokio::task::JoinHandle;

use super::brutal::BrutalConfig;
use super::node::{ReloadingCert, normalize_key_pem, selector, unsupported};
use super::panel::{NodeInfo, QuicSettings, SECURITY_TLS};
use super::user::{UserKey, UserTable};
use crate::hysteria2_server::{Hysteria2Auth, Hysteria2Settings};
use crate::listener_tasks::QuicListener;
use crate::resolver::Resolver;
use crate::tuic_server::{TuicAuth, TuicSettings};

/// xray's `Bandwidth("<n>mbps").Bps()`: binary megabits, in bytes per second.
fn mbps_to_bytes(mbps: i64) -> u64 {
    (mbps.max(0) as u64) * 1024 * 1024 / 8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Congestion {
    Cubic,
    NewReno,
    Bbr,
    /// Bytes per second.
    Brutal(u64),
}

impl Congestion {
    fn factory(self) -> Arc<dyn quinn::congestion::ControllerFactory + Send + Sync> {
        match self {
            Self::Cubic => Arc::new(quinn::congestion::CubicConfig::default()),
            Self::NewReno => Arc::new(quinn::congestion::NewRenoConfig::default()),
            Self::Bbr => Arc::new(quinn::congestion::BbrConfig::default()),
            Self::Brutal(bytes_per_second) => Arc::new(BrutalConfig { bytes_per_second }),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Hysteria2Plan {
    pub congestion: Congestion,
    /// `Hysteria-CC-RX` of the auth response: xray's `BrutalDown`, 0 without Brutal.
    pub cc_rx: u64,
    /// The salamander password.
    pub obfs: Option<String>,
}

/// `buildHysteria2` and what xray makes of it (`QuicParamsConfig.Build`, `hub.go`).
pub(super) fn hysteria2_plan(settings: &QuicSettings) -> Result<Hysteria2Plan, String> {
    let brutal =
        !settings.ignore_client_bandwidth && (settings.up_mbps > 0 || settings.down_mbps > 0);
    let (congestion, cc_rx) = if brutal {
        let up = mbps_to_bytes(settings.up_mbps);
        if up == 0 {
            return Err("force-brutal requires up".to_string());
        }
        (Congestion::Brutal(up), mbps_to_bytes(settings.down_mbps))
    } else {
        // No quicParams: congestion "" with BrutalUp 0 is BBR, whatever the client asks.
        (Congestion::Bbr, 0)
    };
    let obfs = if !settings.obfs.is_empty() && !settings.obfs_password.is_empty() {
        if settings.obfs != "salamander" {
            return Err(unsupported(format_args!(
                "hysteria2 obfs {}",
                settings.obfs
            )));
        }
        if settings.obfs_password.len() < 4 {
            return Err("salamander: PSK must be at least 4 bytes".to_string());
        }
        Some(settings.obfs_password.clone())
    } else {
        None
    };
    Ok(Hysteria2Plan {
        congestion,
        cc_rx,
        obfs,
    })
}

/// xray's TUIC `congestionControl`.
pub(super) fn tuic_congestion(name: &str) -> Result<Congestion, String> {
    match name {
        "" | "cubic" => Ok(Congestion::Cubic),
        "new_reno" => Ok(Congestion::NewReno),
        "bbr" => Ok(Congestion::Bbr),
        other => Err(format!("unknown congestion control algorithm: {other}")),
    }
}

/// What `node::check_supported` asks of a Hysteria2 or TUIC node. Routes are applied by the
/// node's router (`selector`); `trusted_x_forwarded_for` has no meaning over QUIC and is
/// ignored, as xray ignores it there.
pub(super) fn check_supported(info: &NodeInfo) -> Result<(), String> {
    if info.security != SECURITY_TLS || matches!(info.cert.cert_mode.as_str(), "none" | "") {
        return Err(unsupported(format_args!("{} without TLS", info.node_type)));
    }
    if !super::cert::serves_mode(&info.cert.cert_mode) {
        return Err(unsupported(format_args!(
            "cert_mode {}",
            info.cert.cert_mode
        )));
    }
    if info.node_type == "hysteria2"
        && !info.quic.obfs.is_empty()
        && !info.quic.obfs_password.is_empty()
        && info.quic.obfs != "salamander"
    {
        return Err(unsupported(format_args!(
            "hysteria2 obfs {}",
            info.quic.obfs
        )));
    }
    Ok(())
}

/// The node's certificate, refused to a client whose SNI is not one of its names when
/// `reject_unknown_sni` is set (the handshake then fails, as in xray).
#[derive(Debug)]
struct SniCert {
    cert: Arc<ReloadingCert>,
}

/// `reject_unknown_sni` against the names of the certificate in use, which may be reloaded
/// (as for TCP nodes).
impl rustls::server::ResolvesServerCert for SniCert {
    fn resolve(
        &self,
        hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        let name = hello.server_name().map(str::to_ascii_lowercase);
        if !self.cert.allows_server_name(name.as_deref()) {
            return None;
        }
        self.cert.resolve(hello)
    }
}

fn tls_config(
    info: &NodeInfo,
    zero_rtt: bool,
) -> Result<Arc<dyn quinn::crypto::ServerConfig>, String> {
    let cert = &info.cert;
    let cert_pem = std::fs::read(&cert.cert_file)
        .map_err(|e| format!("read cert file {}: {e}", cert.cert_file))?;
    let raw_key = std::fs::read(&cert.key_file)
        .map_err(|e| format!("read key file {}: {e}", cert.key_file))?;
    let mut config = crate::rustls_config_util::try_create_server_config(
        &cert_pem,
        &normalize_key_pem(raw_key.clone()),
        Vec::new(),
        &["h3".to_string()],
        &[],
        &Default::default(),
    )
    .map_err(|e| format!("load certificate {}: {e}", cert.cert_file))?;
    let reloading = ReloadingCert::with_sni_check(
        &cert.cert_file,
        &cert.key_file,
        cert_pem,
        raw_key,
        cert.reject_unknown_sni,
    )
    .map_err(|e| format!("load certificate {}: {e}", cert.cert_file))?;
    reloading.watch();
    if cert.reject_unknown_sni && reloading.is_wildcard() {
        log::warn!(
            "{}: reject_unknown_sni is not applied to a wildcard certificate",
            info.tag
        );
    }
    config.cert_resolver = Arc::new(SniCert { cert: reloading });
    // QUIC takes 0 or u32::MAX here; 0-RTT is only offered by TUIC with zero_rtt_handshake.
    config.max_early_data_size = if zero_rtt { u32::MAX } else { 0 };
    let config = quinn::crypto::rustls::QuicServerConfig::try_from(Arc::new(config))
        .map_err(|e| format!("QUIC TLS: {e}"))?;
    Ok(Arc::new(config))
}

/// One UDP endpoint on the node's address, salamander-wrapped when `obfs` is set.
fn bind(
    address: SocketAddr,
    config: quinn::ServerConfig,
    memory_bytes: usize,
    obfs: Option<&str>,
) -> std::io::Result<QuicListener> {
    // Port reuse lets a node re-added at once bind while the old socket drains.
    let socket = crate::socket_util::new_socket2_udp_socket_with_buffer_size(
        address.is_ipv6(),
        None,
        Some(address),
        cfg!(unix),
        Some(crate::resources::limits().quic_socket_buffer),
    )?;
    let socket: std::net::UdpSocket = socket.into();
    let endpoint = match obfs {
        None => crate::quic_endpoint::QuicEndpoint::listen(config, socket, memory_bytes)?.0,
        Some(password) => {
            let inner = quinn::TokioRuntime.wrap_udp_socket(socket)?;
            let socket = crate::quic_client::salamander::Salamander::wrap(
                inner,
                crate::config::quic_client::Secret(password.to_string()),
            );
            let (release, _released) = tokio::sync::oneshot::channel();
            crate::quic_endpoint::QuicEndpoint::with_abstract_socket(
                Some(config),
                socket,
                memory_bytes,
                Some(release),
            )?
        }
    };
    Ok(QuicListener(endpoint))
}

fn listen_address(info: &NodeInfo) -> Result<SocketAddr, String> {
    let ip: IpAddr = if info.listen_ip.is_empty() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        info.listen_ip
            .parse()
            .map_err(|e| format!("build inbound error: listen ip {}: {e}", info.listen_ip))?
    };
    Ok(SocketAddr::new(ip, info.server_port))
}

/// Starts a Hysteria2 or TUIC node: its user table and the task serving its endpoint.
pub(super) fn start(
    tag: &str,
    info: &NodeInfo,
    resolver: &Arc<dyn Resolver>,
    router: Arc<dyn crate::client_proxy_selector::ExternalRouter>,
) -> Result<(Arc<UserTable>, JoinHandle<()>), String> {
    let build = |e: String| format!("build inbound error: {e}");
    let table = UserTable::new(tag, UserKey::Uuid);
    let selector = selector(resolver, router).map_err(|e| build(e.to_string()))?;
    let address = listen_address(info)?;
    let listen_error =
        |e: std::io::Error| format!("add inbound error: failed to listen UDP on {address}: {e}");
    let serve = if info.node_type == "hysteria2" {
        let plan = hysteria2_plan(&info.quic).map_err(build)?;
        let mut config = quinn::ServerConfig::with_crypto(tls_config(info, false).map_err(build)?);
        let memory_bytes = crate::hysteria2_server::configure_transport(&mut config);
        let transport = Arc::get_mut(&mut config.transport).unwrap();
        transport.congestion_controller_factory(plan.congestion.factory());
        if plan.obfs.is_some() {
            let mut mtu = quinn::MtuDiscoveryConfig::default();
            mtu.upper_bound(1452 - crate::quic_client::salamander::OVERHEAD);
            transport.mtu_discovery_config(Some(mtu));
        }
        let endpoint =
            bind(address, config, memory_bytes, plan.obfs.as_deref()).map_err(listen_error)?;
        log::info!(
            "{tag}: hysteria2 on UDP {address}, congestion {:?}, obfs {}",
            plan.congestion,
            if plan.obfs.is_some() {
                "salamander"
            } else {
                "none"
            }
        );
        let settings = Arc::new(Hysteria2Settings {
            auth: Hysteria2Auth::Table(table.clone()),
            udp_enabled: true,
            cc_rx: plan.cc_rx.to_string(),
            // xray writes OK before dispatching: a blocked or failed target closes the stream.
            respond_before_connect: true,
        });
        crate::hysteria2_server::serve_endpoint(endpoint, selector, resolver.clone(), settings)
            .boxed()
    } else {
        let congestion = tuic_congestion(&info.quic.congestion_control).map_err(build)?;
        let zero_rtt = info.quic.zero_rtt_handshake;
        let mut config =
            quinn::ServerConfig::with_crypto(tls_config(info, zero_rtt).map_err(build)?);
        let (settings, memory_bytes) =
            TuicSettings::configure(&mut config, TuicAuth::Table(table.clone()), zero_rtt);
        Arc::get_mut(&mut config.transport)
            .unwrap()
            .congestion_controller_factory(congestion.factory());
        let endpoint = bind(address, config, memory_bytes, None).map_err(listen_error)?;
        log::info!("{tag}: tuic on UDP {address}, congestion {congestion:?}, 0-RTT {zero_rtt}");
        crate::tuic_server::serve_endpoint(endpoint, selector, resolver.clone(), settings).boxed()
    };
    if !info.trusted_x_forwarded_for.is_empty() {
        log::debug!("{tag}: trusted_x_forwarded_for does not apply to QUIC, ignored");
    }
    // Aborting this task drops the endpoint, which closes every connection of the node.
    Ok((table, tokio::spawn(serve)))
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

    const MB: u64 = 131_072;

    #[test]
    fn hysteria2_bandwidth_maps_to_force_brutal_or_bbr() {
        // The mock panel's fixture.
        let fixture = info(
            r#"{"protocol":"hysteria2","server_port":20008,"tls":1,
            "tls_settings":{"server_name":"test.example.com","cert_mode":"file"},
            "up_mbps":100,"down_mbps":200,"obfs":"salamander","obfs_password":"p4ss",
            "ignore_client_bandwidth":false}"#,
        );
        assert_eq!(
            hysteria2_plan(&fixture.quic).unwrap(),
            Hysteria2Plan {
                congestion: Congestion::Brutal(100 * MB),
                cc_rx: 200 * MB,
                obfs: Some("p4ss".into()),
            }
        );
        check_supported(&fixture).unwrap();

        let plan = |up, down, ignore| {
            hysteria2_plan(&QuicSettings {
                up_mbps: up,
                down_mbps: down,
                ignore_client_bandwidth: ignore,
                ..Default::default()
            })
        };
        assert_eq!(plan(100, 200, true).unwrap().congestion, Congestion::Bbr);
        assert_eq!(plan(100, 200, true).unwrap().cc_rx, 0);
        assert_eq!(plan(0, 0, false).unwrap().congestion, Congestion::Bbr);
        assert_eq!(
            plan(10, 0, false).unwrap(),
            Hysteria2Plan {
                congestion: Congestion::Brutal(10 * MB),
                cc_rx: 0,
                obfs: None
            }
        );
        // xray refuses force-brutal without an up rate.
        assert!(plan(0, 50, false).unwrap_err().contains("requires up"));
    }

    #[test]
    fn hysteria2_obfs_needs_type_and_password() {
        let plan = |obfs: &str, password: &str| {
            hysteria2_plan(&QuicSettings {
                obfs: obfs.into(),
                obfs_password: password.into(),
                ..Default::default()
            })
        };
        assert_eq!(plan("salamander", "").unwrap().obfs, None);
        assert_eq!(plan("", "secret").unwrap().obfs, None);
        assert_eq!(
            plan("salamander", "secret").unwrap().obfs.as_deref(),
            Some("secret")
        );
        assert!(plan("salamander", "abc").unwrap_err().contains("4 bytes"));
        assert!(
            plan("mkcp-original", "secret")
                .unwrap_err()
                .starts_with("v2node-core-rs does not support")
        );
    }

    #[test]
    fn tuic_congestion_names_are_xrays() {
        let fixture = info(
            r#"{"protocol":"tuic","server_port":20009,"tls":1,
            "tls_settings":{"cert_mode":"file"},"congestion_control":"bbr",
            "zero_rtt_handshake":true}"#,
        );
        assert!(fixture.quic.zero_rtt_handshake);
        assert_eq!(
            tuic_congestion(&fixture.quic.congestion_control),
            Ok(Congestion::Bbr)
        );
        assert_eq!(tuic_congestion(""), Ok(Congestion::Cubic));
        assert_eq!(tuic_congestion("cubic"), Ok(Congestion::Cubic));
        assert_eq!(tuic_congestion("new_reno"), Ok(Congestion::NewReno));
        assert!(tuic_congestion("brutal").is_err());
        check_supported(&fixture).unwrap();
    }

    #[test]
    fn quic_nodes_accept_routes_and_forwarded_for() {
        // Routes go to the node's router; X-Forwarded-For has no meaning over QUIC.
        for protocol in ["hysteria2", "tuic"] {
            let node = info(&format!(
                r#"{{"protocol":"{protocol}","tls":1,"tls_settings":{{"cert_mode":"file"}},
                "routes":[{{"id":1,"match":["domain:blocked.test"],"action":"block"}},
                {{"id":2,"match":["udp"],"action":"protocol"}}],
                "trusted_x_forwarded_for":["127.0.0.1"]}}"#
            ));
            assert_eq!(node.routes, 2);
            assert!(!node.trusted_x_forwarded_for.is_empty());
            check_supported(&node).unwrap();
        }
    }

    #[tokio::test]
    async fn quic_node_with_routes_starts_with_its_router() {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = crate::v2node::cert::generate_self_signed("q.example").unwrap();
        let cert_file = dir.path().join("q.cer");
        let key_file = dir.path().join("q.key");
        std::fs::write(&cert_file, cert).unwrap();
        std::fs::write(&key_file, key).unwrap();
        let resolver: Arc<dyn Resolver> = Arc::new(crate::resolver::NativeResolver::new());
        let body = format!(
            r#"{{"protocol":"tuic","listen_ip":"127.0.0.1","server_port":0,"tls":1,
            "tls_settings":{{"cert_mode":"file","cert_file":"{}","key_file":"{}"}},
            "routes":[{{"id":1,"match":["domain:blocked.test"],"action":"block"}}],
            "trusted_x_forwarded_for":["127.0.0.1"]}}"#,
            cert_file.display(),
            key_file.display()
        );
        let node = info(&body);
        let routes = crate::v2node::routing::routes(&serde_json::from_str(&body).unwrap());
        let routing = Arc::new(
            crate::v2node::routing::Routing::build(&[("quic-routes".into(), routes)], false)
                .unwrap(),
        );
        let router = routing.router("quic-routes", "tuic", true);
        let (_table, task) = start("quic-routes", &node, &resolver, router).unwrap();
        task.abort();
    }

    #[test]
    fn quic_nodes_need_tls() {
        for (body, reason) in [
            (
                r#"{"protocol":"hysteria2","tls":0}"#,
                "hysteria2 without TLS",
            ),
            (
                r#"{"protocol":"tuic","tls":1,"tls_settings":{"cert_mode":"none"}}"#,
                "tuic without TLS",
            ),
            (
                r#"{"protocol":"tuic","tls":2,"tls_settings":{"cert_mode":"file"}}"#,
                "tuic without TLS",
            ),
            (
                r#"{"protocol":"hysteria2","tls":1,"tls_settings":{"cert_mode":"file"},"obfs":"xdns","obfs_password":"secret"}"#,
                "hysteria2 obfs xdns",
            ),
        ] {
            let error = check_supported(&info(body)).unwrap_err();
            assert!(error.contains(reason), "{body}: {error}");
        }
    }

    #[tokio::test]
    async fn nodes_serve_and_stop_on_their_udp_port() {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = crate::v2node::cert::generate_self_signed("q.example").unwrap();
        let cert_file = dir.path().join("q.cer");
        let key_file = dir.path().join("q.key");
        std::fs::write(&cert_file, cert).unwrap();
        std::fs::write(&key_file, key).unwrap();
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let resolver: Arc<dyn Resolver> = Arc::new(crate::resolver::NativeResolver::new());
        for protocol in ["hysteria2", "tuic"] {
            let node = info(&format!(
                r#"{{"protocol":"{protocol}","listen_ip":"127.0.0.1","server_port":{port},"tls":1,
                "tls_settings":{{"cert_mode":"file","cert_file":"{}","key_file":"{}"}},
                "up_mbps":10,"obfs":"salamander","obfs_password":"secret"}}"#,
                cert_file.display(),
                key_file.display()
            ));
            let routing = Arc::new(crate::v2node::routing::Routing::build(&[], false).unwrap());
            let router = routing.router("quic-test", protocol, false);
            let (table, task) = start("quic-test", &node, &resolver, router).unwrap();
            assert!(table.is_empty());
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        }
    }
}
