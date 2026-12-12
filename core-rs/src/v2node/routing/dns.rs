//! xray's DNS module (`app/dns`) as v2node configures it: the system resolver (`localhost`)
//! first, then one name server per `dns` route. Servers are chosen per domain as `sortClients`
//! does and queried one after the other (`serialQuery`), 4 s each.
//!
//! It is the core's resolver (freedom's `UseIPv4v6` resolves destination domains through it)
//! and answers the queries routed to `dns_out` (`proxy/dns`).

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use hickory_resolver::proto::op::{Header, Message, OpCode, Query, ResponseCode};
use hickory_resolver::proto::rr::{Name, RData, Record, RecordType, rdata};
use hickory_resolver::proto::serialize::binary::{BinDecodable, BinDecoder};
use lru::LruCache;
use parking_lot::Mutex;
use tokio::sync::OnceCell;
use tokio::time::Instant;

use super::matcher::{DomainKind, DomainMatcher, parse_domain_rules};
use crate::address::{Address, NetLocation};
use crate::client_proxy_chain::ClientChainGroup;
use crate::dns::{IpStrategy, ParsedDnsServer, ParsedDnsServerEntry, build_resolver};
use crate::resolver::{CachingNativeResolver, DnsExchangeFuture, ResolveFuture, Resolver};

const QUERY_TIMEOUT: Duration = Duration::from_secs(4);
/// xray features/dns.DefaultTTL, used by the system resolver.
const DEFAULT_TTL: u32 = 300;

/// One name server form of `NameServerConfig.Address` (`app/dns` `NewServer`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServerForm {
    Local,
    Udp {
        host: String,
        port: u16,
    },
    Tcp {
        host: String,
        port: u16,
    },
    Https {
        host: String,
        port: u16,
        path: String,
    },
    /// A form xray serves and this core does not: every query to it fails at once, so the
    /// next servers answer (xray's fallback after a failing server).
    Unavailable(String),
}

/// The host and port of a URL authority, with a default port.
fn authority(url: &url::Url, default_port: u16) -> io::Result<(String, u16)> {
    let host = match url.host() {
        Some(url::Host::Domain(d)) => d.to_string(),
        Some(url::Host::Ipv4(ip)) => ip.to_string(),
        Some(url::Host::Ipv6(ip)) => ip.to_string(),
        None => return Err(io::Error::new(io::ErrorKind::InvalidInput, "no host")),
    };
    Ok((host, url.port().unwrap_or(default_port)))
}

/// `NewServer`. Forms xray accepts that this core cannot serve are `Unavailable`.
pub(crate) fn parse_server(address: &str) -> io::Result<ServerForm> {
    // xnet.ParseAddress: an IP stays an IP (classic UDP on port 53).
    let trimmed = address
        .strip_prefix('[')
        .and_then(|a| a.strip_suffix(']'))
        .unwrap_or(address);
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok(ServerForm::Udp {
            host: ip.to_string(),
            port: 53,
        });
    }
    if address.eq_ignore_ascii_case("localhost") {
        return Ok(ServerForm::Local);
    }
    if address.eq_ignore_ascii_case("fakedns") {
        // xray refuses it without a fakedns pool (v2node configures none).
        return Ok(ServerForm::Unavailable("fakedns name server".into()));
    }
    let scheme = address
        .split_once("://")
        .map(|(scheme, _)| scheme.to_ascii_lowercase());
    match scheme.as_deref() {
        Some("https") | Some("https+local") => {
            let url = url::Url::parse(address)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            let (host, port) = authority(&url, 443)?;
            let path = if url.path().is_empty() {
                "/dns-query".to_string()
            } else {
                url.path().to_string()
            };
            Ok(ServerForm::Https { host, port, path })
        }
        Some("tcp") | Some("tcp+local") => {
            let url = url::Url::parse(address)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            let (host, port) = authority(&url, 53)?;
            Ok(ServerForm::Tcp { host, port })
        }
        Some(other @ ("h2c" | "h2c+local" | "quic+local")) => {
            Ok(ServerForm::Unavailable(format!("{other}:// name server")))
        }
        // Any other text is a domain name: classic UDP to it on port 53.
        _ => Ok(ServerForm::Udp {
            host: address.to_string(),
            port: 53,
        }),
    }
}

#[derive(Debug)]
struct Client {
    name: String,
    form: ServerForm,
    domains: Option<DomainMatcher>,
    skip_fallback: bool,
    /// Built on first use: the server's own host name is resolved then.
    remote: OnceCell<Arc<dyn Resolver>>,
    tcp_retry: OnceCell<Arc<dyn Resolver>>,
}

#[derive(Debug)]
struct CachedAnswer {
    ips: Vec<IpAddr>,
    expires: Instant,
}

type AnswerCache = LruCache<(String, String, RecordType), CachedAnswer>;

#[derive(Debug)]
struct Inner {
    answers: Mutex<AnswerCache>,
    clients: Vec<Client>,
    system: CachingNativeResolver,
    ipv4_only: bool,
    direct: Arc<ClientChainGroup>,
}

/// xray's DNS. Cheap to clone.
#[derive(Debug, Clone)]
pub(crate) struct XrayDns {
    inner: Arc<Inner>,
}

/// `localTLDsAndDotlessDomains`: the system resolver goes first for these.
fn local_priority() -> DomainMatcher {
    let rules: Vec<String> = [
        "regexp:^[^.]+$",
        "domain:local",
        "domain:localdomain",
        "domain:localhost",
        "domain:lan",
        "domain:home.arpa",
        "domain:example",
        "domain:invalid",
        "domain:test",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    parse_domain_rules(&rules, DomainKind::Substr)
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// One `dns` route: the server address and its domains (empty: a global server).
#[derive(Debug, Clone)]
pub(crate) struct ServerConfig {
    pub address: String,
    pub domains: Vec<String>,
}

impl XrayDns {
    pub(super) fn outbound_context(&self) -> crate::dns::DnsContext {
        crate::dns::DnsContext::local_outbound(Arc::new(self.clone()))
    }

    pub(crate) fn new(
        servers: &[ServerConfig],
        ipv4_only: bool,
        direct: Arc<ClientChainGroup>,
    ) -> io::Result<Self> {
        let mut clients = vec![Client {
            name: "localhost".into(),
            form: ServerForm::Local,
            domains: Some(local_priority()),
            skip_fallback: false,
            remote: OnceCell::new(),
            tcp_retry: OnceCell::new(),
        }];
        for server in servers {
            let form = parse_server(&server.address)?;
            if let ServerForm::Unavailable(what) = &form {
                log::warn!(
                    "DNS: v2node-core-rs does not serve the {what} {}: its queries fail and go \
                     to the next servers",
                    server.address
                );
            }
            let mut domains = parse_domain_rules(&server.domains, DomainKind::Substr)?;
            if form == ServerForm::Local {
                // updateRules(isLocalDNS): a localhost server gets the local names too.
                let priority = local_priority();
                domains = Some(match domains {
                    Some(own) => own.either(priority),
                    None => priority,
                });
            }
            clients.push(Client {
                name: server.address.clone(),
                form,
                domains,
                skip_fallback: !server.domains.is_empty(),
                remote: OnceCell::new(),
                tcp_retry: OnceCell::new(),
            });
        }
        Ok(Self {
            inner: Arc::new(Inner {
                clients,
                answers: Mutex::new(AnswerCache::new(NonZeroUsize::new(1024).unwrap())),
                system: CachingNativeResolver::new(),
                ipv4_only,
                direct,
            }),
        })
    }

    /// `sortClients`: clients whose domains match, in order, then every other client that
    /// does not skip fallback; the first client if none.
    fn sort_clients(&self, domain: &str) -> Vec<usize> {
        let clients = &self.inner.clients;
        let mut order: Vec<usize> = (0..clients.len())
            .filter(|&i| {
                clients[i]
                    .domains
                    .as_ref()
                    .is_some_and(|domains| domains.matches(domain))
            })
            .collect();
        for (index, client) in clients.iter().enumerate() {
            if !order.contains(&index) && !client.skip_fallback {
                order.push(index);
            }
        }
        if order.is_empty() && !clients.is_empty() {
            order.push(0);
        }
        order
    }

    #[cfg(test)]
    pub(crate) fn server_order(&self, domain: &str) -> Vec<String> {
        self.sort_clients(&domain.to_lowercase())
            .into_iter()
            .map(|i| self.inner.clients[i].name.clone())
            .collect()
    }

    async fn remote(&self, client: &Client) -> io::Result<Arc<dyn Resolver>> {
        client
            .remote
            .get_or_try_init(|| async {
                let resolve = |host: String, port: u16| async move {
                    if let Ok(ip) = host.parse::<IpAddr>() {
                        return Ok(SocketAddr::new(ip, port));
                    }
                    tokio::net::lookup_host((host.as_str(), port))
                        .await?
                        .next()
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::NotFound, "name server not resolved")
                        })
                };
                let server = match &client.form {
                    ServerForm::Udp { host, port } => ParsedDnsServer::Udp {
                        addr: resolve(host.clone(), *port).await?,
                    },
                    ServerForm::Tcp { host, port } => ParsedDnsServer::Tcp {
                        addr: resolve(host.clone(), *port).await?,
                    },
                    ServerForm::Https { host, port, path } => ParsedDnsServer::Https {
                        addr: resolve(host.clone(), *port).await?,
                        server_name: host.as_str().into(),
                        path: path.as_str().into(),
                    },
                    ServerForm::Local => return Err(io::Error::other("local server")),
                    ServerForm::Unavailable(what) => {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!("{what} not served by v2node-core-rs"),
                        ));
                    }
                };
                let primary = self.build_remote(server.clone())?;
                if let ParsedDnsServer::Udp { addr } = server {
                    // Pin the retry to the same resolved endpoint and direct chain.
                    let retry = self.build_remote(ParsedDnsServer::Tcp { addr })?;
                    let _ = client.tcp_retry.set(retry);
                }
                Ok::<_, io::Error>(primary)
            })
            .await
            .cloned()
    }

    fn build_remote(&self, server: ParsedDnsServer) -> io::Result<Arc<dyn Resolver>> {
        let strategy = if self.inner.ipv4_only {
            IpStrategy::Ipv4Only
        } else {
            IpStrategy::Ipv4AndIpv6
        };
        build_resolver(vec![ParsedDnsServerEntry::new(
            server,
            self.inner.direct.clone(),
            Arc::new(CachingNativeResolver::new()),
            strategy,
            4,
            4,
            1,
        )])
    }

    // The address-only resolver used for dialing loses both the TTL and the question
    // type. For dns_out, ask a remote server for just the requested family.
    async fn remote_answer(
        &self,
        client: &Client,
        domain: &str,
        kind: RecordType,
    ) -> io::Result<(Vec<IpAddr>, u32)> {
        let key = (client.name.clone(), domain.to_owned(), kind);
        if let Some(cached) = self.inner.answers.lock().get(&key) {
            // xray rounds the remaining lifetime up to the next second.
            let remaining = cached.expires.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                let ttl = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
                return Ok((cached.ips.clone(), ttl as u32));
            }
        }
        let mut request = Message::query();
        request.metadata.recursion_desired = true;
        request.add_query(Query::query(
            Name::from_ascii(format!("{domain}.")).map_err(io::Error::other)?,
            kind,
        ));
        if matches!(client.form, ServerForm::Udp { .. }) {
            let mut edns = hickory_resolver::proto::op::Edns::new();
            edns.set_max_payload(1232);
            request.edns = Some(edns);
        }
        let wire = request.to_vec().map_err(io::Error::other)?;
        let bytes = self.remote(client).await?.exchange(wire.clone()).await?;
        let mut reply = Message::from_vec(&bytes).map_err(io::Error::other)?;
        if reply.metadata.truncation
            && let Some(tcp) = client.tcp_retry.get()
        {
            let full = tcp.exchange(wire).await?;
            reply = Message::from_vec(&full).map_err(io::Error::other)?;
        }
        if reply.metadata.response_code != ResponseCode::NoError || reply.metadata.truncation {
            return Err(io::Error::other(format!(
                "DNS reply: {}",
                reply.metadata.response_code
            )));
        }
        // app/dns.parseResponse takes the shortest TTL, including CNAMEs, with a 1 s floor.
        let ttl = reply
            .answers
            .iter()
            .map(|r| r.ttl.max(1))
            .min()
            .unwrap_or(DEFAULT_TTL);
        let ips: Vec<IpAddr> = reply
            .answers
            .iter()
            .filter_map(|r| match r.data {
                RData::A(ip) if kind == RecordType::A => Some(IpAddr::V4(ip.0)),
                RData::AAAA(ip) if kind == RecordType::AAAA => Some(IpAddr::V6(ip.0)),
                _ => None,
            })
            .collect();
        self.inner.answers.lock().put(
            key,
            CachedAnswer {
                ips: ips.clone(),
                expires: Instant::now() + Duration::from_secs(ttl.into()),
            },
        );
        Ok((ips, ttl))
    }

    async fn query(
        &self,
        client: &Client,
        domain: &str,
        kind: Option<RecordType>,
    ) -> io::Result<(Vec<IpAddr>, u32)> {
        if let Some(kind) = kind
            && client.form != ServerForm::Local
        {
            return self.remote_answer(client, domain, kind).await;
        }
        let location = NetLocation::new(Address::Hostname(domain.to_string()), 0);
        let addresses = match client.form {
            ServerForm::Local => self.inner.system.resolve_location(&location).await?,
            _ => {
                self.remote(client)
                    .await?
                    .resolve_location(&location)
                    .await?
            }
        };
        let mut ips: Vec<IpAddr> = Vec::new();
        for address in addresses {
            let ip = address.ip().to_canonical();
            if (!self.inner.ipv4_only || ip.is_ipv4())
                && kind.is_none_or(|q| (q == RecordType::A) == ip.is_ipv4())
                && !ips.contains(&ip)
            {
                ips.push(ip);
            }
        }
        Ok((ips, DEFAULT_TTL))
    }

    /// `DNS.LookupIP` (serial query). IPv4 first, as the `UseIPv4v6` dialer prefers.
    pub(crate) async fn lookup(&self, domain: &str) -> io::Result<Vec<IpAddr>> {
        self.lookup_family(domain, None).await.map(|(ips, _)| ips)
    }

    async fn lookup_family(
        &self,
        domain: &str,
        kind: Option<RecordType>,
    ) -> io::Result<(Vec<IpAddr>, u32)> {
        let domain = domain.trim_end_matches('.').to_lowercase();
        if domain.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty domain name",
            ));
        }
        let mut errors = Vec::new();
        let mut all_empty = true;
        for index in self.sort_clients(&domain) {
            let client = &self.inner.clients[index];
            match tokio::time::timeout(QUERY_TIMEOUT, self.query(client, &domain, kind)).await {
                Ok(Ok((mut ips, ttl))) if !ips.is_empty() => {
                    ips.sort_by_key(|ip| !ip.is_ipv4());
                    log::debug!("{domain} resolved by {}: {ips:?}", client.name);
                    return Ok((ips, ttl));
                }
                Ok(Ok(_)) => errors.push(format!("{}: empty response", client.name)),
                Ok(Err(e)) => {
                    all_empty = false;
                    errors.push(format!("{}: {e}", client.name));
                }
                Err(_) => {
                    all_empty = false;
                    errors.push(format!("{}: timeout", client.name));
                }
            }
        }
        // mergeQueryErrors: only empty answers make an empty response (ErrEmptyResponse).
        let kind = if all_empty {
            io::ErrorKind::NotFound
        } else {
            io::ErrorKind::Other
        };
        Err(io::Error::new(
            kind,
            format!("failed to lookup {domain}: {}", errors.join("; ")),
        ))
    }

    /// proxy/dns.parseQuery reads only the first question. Both handleIPQuery and
    /// rejectNonIPQuery build a new IN response, independent of request flags and EDNS.
    async fn answer(&self, request: Vec<u8>) -> io::Result<Vec<u8>> {
        let mut decoder = BinDecoder::new(&request);
        let header = Header::read(&mut decoder).map_err(io::Error::other)?;
        if header.counts.queries == 0 {
            return Err(io::Error::other("missing DNS question"));
        }
        let query = Query::read(&mut decoder).map_err(io::Error::other)?;
        if query.name().is_root() {
            return Err(io::Error::other("empty domain name"));
        }
        let kind = query.query_type();
        let mut response = Message::response(header.id, OpCode::Query);
        response.metadata.authoritative = true;
        response.metadata.recursion_desired = true;
        response.metadata.recursion_available = true;
        response.add_query(Query::query(query.name().clone(), kind));

        if kind == RecordType::A || (kind == RecordType::AAAA && !self.inner.ipv4_only) {
            match self
                .lookup_family(&query.name().to_ascii(), Some(kind))
                .await
            {
                Ok((ips, ttl)) => {
                    for ip in ips {
                        let data = match ip {
                            IpAddr::V4(v4) => RData::A(rdata::A(v4)),
                            IpAddr::V6(v6) => RData::AAAA(rdata::AAAA(v6)),
                        };
                        response.add_answer(Record::from_rdata(query.name().clone(), ttl, data));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {} // ErrEmptyResponse
                Err(e) => {
                    log::info!("dns_out: {e}");
                    return Err(e);
                }
            }
        }
        let bytes = response.to_vec().map_err(io::Error::other)?;
        if bytes.len() > 8192 {
            // xray common/buf.Size
            return Err(io::Error::other("DNS response message too large"));
        }
        Ok(bytes)
    }
}

impl Resolver for XrayDns {
    fn resolve_location(&self, location: &NetLocation) -> ResolveFuture {
        let this = self.clone();
        let location = location.clone();
        Box::pin(async move {
            let port = location.port();
            match location.address() {
                Address::Ipv4(ip) => Ok(vec![SocketAddr::new((*ip).into(), port)]),
                Address::Ipv6(ip) => Ok(vec![SocketAddr::new((*ip).into(), port)]),
                Address::Hostname(host) => Ok(this
                    .lookup(host)
                    .await?
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip, port))
                    .collect()),
            }
        })
    }

    fn exchange(&self, request: Vec<u8>) -> DnsExchangeFuture {
        let this = self.clone();
        Box::pin(async move { this.answer(request).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_resolver::proto::op::{Message, Query};
    use hickory_resolver::proto::rr::{Name, RecordType};

    #[derive(Debug)]
    struct Local;

    impl Resolver for Local {
        fn resolve_location(&self, location: &NetLocation) -> ResolveFuture {
            let host = location.address().hostname().unwrap().to_owned();
            Box::pin(async move {
                match host.as_str() {
                    "localhost" => Ok(vec!["127.0.0.1:0".parse().unwrap()]),
                    "missing.invalid" => {
                        Err(io::Error::new(io::ErrorKind::NotFound, "no such host"))
                    }
                    _ => panic!("unexpected lookup of {host}"),
                }
            })
        }
    }

    fn dns() -> XrayDns {
        let direct = Arc::new(super::super::direct_chain(Arc::new(Local)).unwrap());
        let mut dns = XrayDns::new(&[], true, direct).unwrap();
        Arc::get_mut(&mut dns.inner).unwrap().system =
            CachingNativeResolver::with_lookup(Arc::new(Local), 0);
        dns
    }

    fn query(name: &str, kind: RecordType) -> Message {
        let mut request = Message::query();
        request.metadata.id = 0x1234;
        request.metadata.recursion_desired = false;
        request.add_query(Query::query(Name::from_ascii(name).unwrap(), kind));
        request
    }

    // Wire replies recorded from xray 0061c59f331a, localhost, UseIPv4, RD clear.
    #[tokio::test]
    async fn dns_out_matches_xray_wire_replies() {
        let context = dns().outbound_context();
        for kind in [
            RecordType::A,
            RecordType::AAAA,
            RecordType::TXT,
            RecordType::HTTPS,
        ] {
            let request = query("LoCaLhOsT.", kind).to_vec().unwrap();
            let mut expected = b"\x12\x34\x85\x80\0\x01\0\0\0\0\0\0\x09LoCaLhOsT\0".to_vec();
            expected.extend(u16::from(kind).to_be_bytes());
            expected.extend([0, 1]);
            if kind == RecordType::A {
                expected[7] = 1;
                expected.extend(b"\xc0\x0c\0\x01\0\x01\0\0\x01\x2c\0\x04\x7f\0\0\x01");
            }
            assert_eq!(
                context.exchange(request, false).await.unwrap(),
                Some(expected),
                "{kind}"
            );
        }
    }

    #[tokio::test]
    async fn dns_out_system_nxdomain_is_silent() {
        let context = dns().outbound_context();
        let request = query("missing.invalid.", RecordType::A).to_vec().unwrap();
        assert_eq!(context.exchange(request, false).await.unwrap(), None);
    }

    #[tokio::test]
    async fn dns_out_uses_only_the_first_question_and_rebuilds_flags() {
        let context = dns().outbound_context();
        let mut request = query("LoCaLhOsT.", RecordType::TXT);
        request.metadata.checking_disabled = true;
        request.set_edns(Default::default());
        request.add_query(Query::query(
            Name::from_ascii("ignored.").unwrap(),
            RecordType::A,
        ));
        let reply = context
            .exchange(request.to_vec().unwrap(), false)
            .await
            .unwrap()
            .unwrap();
        let reply = Message::from_vec(&reply).unwrap();
        assert_eq!(reply.queries, request.queries[..1]);
        assert!(reply.edns.is_none() && !reply.metadata.checking_disabled);
        assert_eq!(context.exchange(vec![0; 12], false).await.unwrap(), None);
    }

    #[tokio::test]
    async fn review_udp_advertises_edns_and_retries_truncation_on_tcp() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = udp.local_addr().unwrap();
        let tcp = tokio::net::TcpListener::bind(addr).await.unwrap();
        let server = tokio::spawn(async move {
            let mut buf = [0; 2048];
            let (n, peer) = udp.recv_from(&mut buf).await.unwrap();
            let request = Message::from_vec(&buf[..n]).unwrap();
            let payload = request.edns.as_ref().map(|e| e.max_payload());
            let mut partial = request.into_response();
            partial.metadata.truncation = true;
            udp.send_to(&partial.to_vec().unwrap(), peer).await.unwrap();
            let (mut stream, _) = tcp.accept().await.unwrap();
            let n = stream.read_u16().await.unwrap() as usize;
            stream.read_exact(&mut buf[..n]).await.unwrap();
            let mut full = Message::from_vec(&buf[..n]).unwrap().into_response();
            assert_eq!(full.queries, partial.queries);
            for i in 1..=80 {
                full.add_answer(Record::from_rdata(
                    full.queries[0].name().clone(),
                    73,
                    RData::A(rdata::A(std::net::Ipv4Addr::new(192, 0, 2, i))),
                ));
            }
            let bytes = full.to_vec().unwrap();
            assert!(bytes.len() > 1232);
            stream.write_u16(bytes.len() as u16).await.unwrap();
            stream.write_all(&bytes).await.unwrap();
            payload
        });
        let mut resolver = dns();
        let client = &mut Arc::get_mut(&mut resolver.inner).unwrap().clients[0];
        client.form = ServerForm::Udp {
            host: addr.ip().to_string(),
            port: addr.port(),
        };
        let (ips, ttl) = tokio::time::timeout(
            QUERY_TIMEOUT,
            resolver.remote_answer(&resolver.inner.clients[0], "big.example.org", RecordType::A),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(server.await.unwrap(), Some(1232));
        assert_eq!((ips.len(), ttl), (80, 73));
    }

    #[tokio::test(start_paused = true)]
    async fn dns_out_remote_aaaa_uses_shortest_ttl() {
        use hickory_resolver::proto::rr::{RData, Record, rdata};
        #[derive(Debug)]
        struct Remote;
        impl Resolver for Remote {
            fn resolve_location(&self, _: &NetLocation) -> ResolveFuture {
                Box::pin(async { Ok(vec!["[2001:db8::1]:0".parse().unwrap()]) })
            }
            fn exchange(&self, bytes: Vec<u8>) -> DnsExchangeFuture {
                Box::pin(async move {
                    let mut reply = Message::from_vec(&bytes).unwrap().into_response();
                    assert_eq!(reply.queries.len(), 1);
                    assert_eq!(reply.queries[0].query_type(), RecordType::AAAA);
                    for (ip, ttl) in [("2001:db8::1", 90), ("2001:db8::2", 42)] {
                        reply.add_answer(Record::from_rdata(
                            reply.queries[0].name().clone(),
                            ttl,
                            RData::AAAA(rdata::AAAA(ip.parse().unwrap())),
                        ));
                    }
                    Ok(reply.to_vec().unwrap())
                })
            }
        }
        let server = ServerConfig {
            address: "192.0.2.1".into(),
            domains: vec!["full:remote.example.org".into()],
        };
        let dns = XrayDns::new(&[server], false, dns().inner.direct.clone()).unwrap();
        dns.inner.clients[1].remote.set(Arc::new(Remote)).unwrap();
        let bytes = query("remote.example.org.", RecordType::AAAA)
            .to_vec()
            .unwrap();
        let context = dns.outbound_context();
        for (elapsed_ms, ttl) in [(0, 42), (1500, 41), (40500, 42)] {
            tokio::time::advance(Duration::from_millis(elapsed_ms)).await;
            let reply = context
                .exchange(bytes.clone(), false)
                .await
                .unwrap()
                .unwrap();
            let reply = Message::from_vec(&reply).unwrap();
            assert_eq!(
                reply.answers.iter().map(|r| r.ttl).collect::<Vec<_>>(),
                [ttl, ttl]
            );
        }
    }

    #[tokio::test]
    async fn dns_out_udp_accepts_another_query_after_nxdomain() {
        use crate::async_stream::{AsyncReadMessage, AsyncWriteMessage};
        use std::future::poll_fn;
        use std::pin::Pin;
        use tokio::io::ReadBuf;
        let mut stream = Arc::new(dns().outbound_context()).udp_stream();
        let mut buf = [0; 512];
        let mut reply = ReadBuf::new(&mut buf);
        for name in ["missing.invalid.", "localhost."] {
            let bytes = query(name, RecordType::A).to_vec().unwrap();
            poll_fn(|cx| Pin::new(&mut stream).poll_write_message(cx, &bytes))
                .await
                .unwrap();
            let read = poll_fn(|cx| Pin::new(&mut stream).poll_read_message(cx, &mut reply));
            if name == "missing.invalid." {
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), read)
                        .await
                        .is_err()
                );
            } else {
                read.await.unwrap();
            }
        }
        assert_eq!(Message::from_vec(reply.filled()).unwrap().answers.len(), 1);
    }

    #[tokio::test]
    async fn dns_out_tcp_skips_failed_query_without_closing_the_stream() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut stream = Arc::new(dns().outbound_context()).tcp_stream();
        for name in ["missing.invalid.", "localhost."] {
            let bytes = query(name, RecordType::A).to_vec().unwrap();
            stream.write_u16(bytes.len() as u16).await.unwrap();
            stream.write_all(&bytes).await.unwrap();
        }
        let len = tokio::time::timeout(Duration::from_secs(2), stream.read_u16())
            .await
            .unwrap()
            .unwrap();
        let mut bytes = vec![0; usize::from(len)];
        stream.read_exact(&mut bytes).await.unwrap();
        let reply = Message::from_vec(&bytes).unwrap();
        assert_eq!(reply.queries[0].name().to_ascii(), "localhost.");
        assert_eq!(reply.answers.len(), 1);
    }
}
