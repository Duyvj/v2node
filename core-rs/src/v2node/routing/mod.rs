//! v2node's panel routes on xray's terms (`core/custom.go` `GetCustomConfig`): DNS servers,
//! outbounds and router rules built once from every node at `core_start`, then applied per
//! node (inbound tag) to every connection, after sniffing.

mod dns;
mod geodata;
mod matcher;
mod outbound;

use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::Value;

use crate::address::{Address, NetLocation, ResolvedLocation};
use crate::client_proxy_chain::ClientChainGroup;
use crate::client_proxy_selector::{ExternalDecision, ExternalRouter, RouteRequest};
use crate::dns::DnsContext;
use crate::resolver::{CachingNativeResolver, Resolver};
use crate::rules::Network;

pub(crate) use dns::XrayDns;
use matcher::{DomainKind, DomainMatcher, IpMatcher, PortList};
use outbound::{BuildError, Built, Freedom, Outbound, Strategy};

/// `panel.Route`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Route {
    pub matches: Vec<String>,
    pub action: String,
    pub action_value: Option<String>,
}

/// The routes of a node sent by the control plane.
pub(crate) fn routes_of(raw: &super::panel::NodeRaw) -> Vec<Route> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(raw.body.as_bytes())
        .ok()
        .and_then(|body| serde_json::from_slice::<Value>(&body).ok())
        .map(|body| routes(&body))
        .unwrap_or_default()
}

/// The routes of a node config body (`routes`); entries Go would fail to decode are dropped.
pub(crate) fn routes(body: &Value) -> Vec<Route> {
    let Some(items) = body.get("routes").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let matches = match item.get("match") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(values)) => values
                    .iter()
                    .map(|v| v.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()?,
                Some(_) => return None,
            };
            let action = match item.get("action") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(_) => return None,
            };
            let action_value = match item.get("action_value") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return None,
            };
            Some(Route {
                matches,
                action,
                action_value,
            })
        })
        .collect()
}

/// One router rule (`router.RoutingRule`), its conditions ANDed.
#[derive(Debug, Default)]
pub(crate) struct Rule {
    networks: Option<(bool, bool)>,
    protocols: Option<Vec<String>>,
    ports: Option<PortList>,
    ip: Option<IpMatcher>,
    domain: Option<DomainMatcher>,
    outbound: String,
}

impl Rule {
    /// `domainStrategy` AsIs: IP rules see a literal IP destination only, domain rules a
    /// domain destination only.
    fn matches(&self, destination: &NetLocation, network: Network, protocol: Option<&str>) -> bool {
        if let Some((tcp, udp)) = self.networks {
            let ok = match network {
                Network::Tcp => tcp,
                Network::Udp => udp,
            };
            if !ok {
                return false;
            }
        }
        if let Some(protocols) = &self.protocols {
            let sniffed = protocol.unwrap_or_default();
            if sniffed.is_empty() || !protocols.iter().any(|p| sniffed.starts_with(p.as_str())) {
                return false;
            }
        }
        if let Some(ports) = &self.ports
            && !ports.matches(destination.port())
        {
            return false;
        }
        if let Some(ip) = &self.ip {
            let target = match destination.address() {
                Address::Ipv4(v4) => IpAddr::V4(*v4),
                Address::Ipv6(v6) => IpAddr::V6(*v6),
                Address::Hostname(_) => return false,
            };
            if !ip.matches(target) {
                return false;
            }
        }
        if let Some(domain) = &self.domain {
            let Address::Hostname(host) = destination.address() else {
                return false;
            };
            if host.is_empty() || !domain.matches(host) {
                return false;
            }
        }
        true
    }
}

fn rule_error(error: impl std::fmt::Display) -> String {
    format!("failed to build routing rule: {error}")
}

fn domain_rule(matches: &[String], outbound: &str) -> Result<Rule, String> {
    Ok(Rule {
        domain: matcher::parse_domain_rules(matches, DomainKind::Substr).map_err(rule_error)?,
        outbound: outbound.to_string(),
        ..Rule::default()
    })
}

fn ip_rule(matches: &[String], outbound: &str) -> Result<Rule, String> {
    Ok(Rule {
        ip: matcher::parse_ip_rules(matches).map_err(rule_error)?,
        outbound: outbound.to_string(),
        ..Rule::default()
    })
}

/// The hops of a proxy outbound, its `dialerProxy` outbounds first. A dialer that is freedom
/// adds nothing (it dials directly); any other kind of dialer cannot carry a hop here.
fn hop_chain(
    tag: &str,
    hops: &HashMap<String, (serde_json::Value, Option<String>)>,
    outbounds: &HashMap<String, Outbound>,
) -> Result<Vec<serde_json::Value>, String> {
    let mut chain = Vec::new();
    let mut current = tag.to_string();
    loop {
        if chain.len() > 8 {
            return Err(format!("dialerProxy loop at {tag}"));
        }
        let Some((config, dialer)) = hops.get(&current) else {
            return match outbounds.get(&current) {
                Some(Outbound::Freedom(_)) => {
                    chain.reverse();
                    Ok(chain)
                }
                Some(_) => Err(format!(
                    "dialerProxy {current} is not a proxy or freedom outbound"
                )),
                None => Err(format!("dialerProxy {current} does not exist")),
            };
        };
        chain.push(config.clone());
        match dialer {
            Some(next) => current = next.clone(),
            None => {
                chain.reverse();
                return Ok(chain);
            }
        }
    }
}

/// Everything `GetCustomConfig` builds, shared by every node of the core.
#[derive(Debug)]
pub(crate) struct Routing {
    dns: XrayDns,
    dns_context: Arc<DnsContext>,
    system: Arc<dyn Resolver>,
    direct: Arc<ClientChainGroup>,
    outbounds: HashMap<String, Outbound>,
    /// `udp port 53 -> dns_out`, for every inbound.
    dns_rule: Rule,
    rules: HashMap<String, Arc<Vec<Rule>>>,
}

fn direct_chain(resolver: Arc<dyn Resolver>) -> io::Result<ClientChainGroup> {
    let chain = crate::tcp::chain_builder::try_build_client_proxy_chain(
        crate::option_util::OneOrSome::One(crate::config::ResolvedClientHop::Single(
            crate::config::ResolvedClientConfig::default(),
        )),
        resolver,
    )?;
    Ok(ClientChainGroup::new(vec![chain]))
}

impl Routing {
    /// `GetCustomConfig` for the nodes given as `(inbound tag, routes)`. An error is what makes
    /// the xray core fail to start (router or DNS build) or what this core cannot serve.
    pub(crate) fn build(nodes: &[(String, Vec<Route>)], ipv4_only: bool) -> Result<Self, String> {
        let system: Arc<dyn Resolver> = Arc::new(CachingNativeResolver::new());
        let direct = Arc::new(direct_chain(system.clone()).map_err(|e| e.to_string())?);
        let mut servers = Vec::new();
        let mut outbound_configs: Vec<(String, serde_json::Map<String, Value>)> = Vec::new();
        let mut rules: HashMap<String, Vec<Rule>> = HashMap::new();
        for (tag, routes) in nodes {
            for route in routes {
                let node_rules = rules.entry(tag.clone()).or_default();
                match route.action.as_str() {
                    "dns" => {
                        let Some(address) = &route.action_value else {
                            continue;
                        };
                        servers.push(dns::ServerConfig {
                            address: address.clone(),
                            domains: route.matches.clone(),
                        });
                    }
                    "block" => node_rules.push(domain_rule(&route.matches, "block")?),
                    "block_ip" => node_rules.push(ip_rule(&route.matches, "block")?),
                    "block_port" => node_rules.push(Rule {
                        ports: Some(
                            matcher::parse_port_list(&route.matches.join(","))
                                .map_err(rule_error)?,
                        ),
                        outbound: "block".into(),
                        ..Rule::default()
                    }),
                    "protocol" => node_rules.push(Rule {
                        protocols: (!route.matches.is_empty()).then(|| {
                            route
                                .matches
                                .iter()
                                .filter(|p| !p.is_empty())
                                .cloned()
                                .collect()
                        }),
                        outbound: "block".into(),
                        ..Rule::default()
                    }),
                    action @ ("route" | "route_ip" | "default_out") => {
                        let Some(value) = &route.action_value else {
                            continue;
                        };
                        let Some(config) = outbound::decode(value) else {
                            continue;
                        };
                        let out_tag = outbound::tag(&config);
                        if out_tag.is_empty() {
                            return Err(rule_error(
                                "neither outboundTag nor balancerTag is specified in routing rule",
                            ));
                        }
                        node_rules.push(match action {
                            "route" => domain_rule(&route.matches, &out_tag)?,
                            "route_ip" => ip_rule(&route.matches, &out_tag)?,
                            _ => Rule {
                                networks: Some((true, true)),
                                outbound: out_tag.clone(),
                                ..Rule::default()
                            },
                        });
                        outbound_configs.push((out_tag, config));
                    }
                    _ => {}
                }
            }
        }

        let dns = XrayDns::new(&servers, ipv4_only, direct.clone())
            .map_err(|e| format!("failed to build DNS: {e}"))?;
        let resolver: Arc<dyn Resolver> = Arc::new(dns.clone());
        let mut outbounds = HashMap::new();
        outbounds.insert("Default".to_string(), Outbound::default_freedom());
        outbounds.insert("block".to_string(), Outbound::Blackhole);
        outbounds.insert("dns_out".to_string(), Outbound::Dns);
        // Proxy hops, chained through their dialerProxy once every outbound is known.
        let mut hops: HashMap<String, (serde_json::Value, Option<String>)> = HashMap::new();
        for (tag, config) in outbound_configs {
            if outbounds.contains_key(&tag) || hops.contains_key(&tag) {
                continue;
            }
            match outbound::build(&tag, &config) {
                Ok(Built::Ready(built)) => {
                    outbounds.insert(tag, built);
                }
                Ok(Built::Hop {
                    config,
                    dialer_proxy,
                }) => {
                    hops.insert(tag, (config, dialer_proxy));
                }
                Err(BuildError::Invalid(e)) => {
                    log::warn!("route outbound {tag} not built ({e}): its traffic is closed");
                }
                Err(BuildError::Unsupported(e)) => {
                    log::warn!(
                        "route outbound {tag}: v2node-core-rs does not serve {e}; its traffic \
                         is closed"
                    );
                    outbounds.insert(tag, Outbound::Unavailable(e));
                }
            }
        }
        let mut chains = Vec::new();
        for tag in hops.keys() {
            let built = hop_chain(tag, &hops, &outbounds)
                .and_then(|chain| outbound::chain(&chain, &resolver));
            chains.push((tag.clone(), built));
        }
        for (tag, built) in chains {
            match built {
                Ok(group) => {
                    outbounds.insert(tag, Outbound::Proxy(group));
                }
                Err(e) => {
                    log::warn!(
                        "route outbound {tag}: v2node-core-rs cannot serve it ({e}); its traffic \
                         is closed"
                    );
                    outbounds.insert(tag, Outbound::Unavailable(e));
                }
            }
        }
        Ok(Self {
            dns_context: Arc::new(dns.outbound_context()),
            dns,
            system,
            direct,
            outbounds,
            dns_rule: Rule {
                networks: Some((false, true)),
                ports: Some(PortList {
                    ranges: vec![(53, 53)],
                }),
                outbound: "dns_out".into(),
                ..Rule::default()
            },
            rules: rules
                .into_iter()
                .map(|(tag, rules)| (tag, Arc::new(rules)))
                .collect(),
        })
    }

    /// The core's resolver: xray's DNS.
    pub(crate) fn resolver(&self) -> Arc<dyn Resolver> {
        Arc::new(self.dns.clone())
    }

    /// The router of one inbound. Freedom blocks private destinations for the inbounds xray
    /// does (`getDefaultFinalRule`).
    pub(crate) fn router(
        self: &Arc<Self>,
        tag: &str,
        node_type: &str,
        sniffing: bool,
    ) -> Arc<dyn ExternalRouter> {
        Arc::new(NodeRouter {
            routing: self.clone(),
            tag: Arc::from(tag),
            rules: self.rules.get(tag).cloned().unwrap_or_default(),
            sniffing,
            block_private: matches!(
                node_type,
                "vless" | "vmess" | "trojan" | "shadowsocks" | "hysteria2" | "hysteria"
            ),
        })
    }

    /// The outbound tag a destination goes to: the first matching rule (`true`), else
    /// `Default` (`false`).
    fn pick<'a>(
        &'a self,
        rules: &'a [Rule],
        destination: &NetLocation,
        network: Network,
        protocol: Option<&str>,
    ) -> (&'a str, bool) {
        std::iter::once(&self.dns_rule)
            .chain(rules.iter())
            .find(|rule| rule.matches(destination, network, protocol))
            .map_or(("Default", false), |rule| (rule.outbound.as_str(), true))
    }

    async fn freedom<'a>(
        &'a self,
        freedom: &Freedom,
        destination: NetLocation,
        network: Network,
        block_private: bool,
    ) -> io::Result<ExternalDecision<'a>> {
        let destination = freedom.redirected(destination);
        let port = destination.port();
        let blocked = |ip: IpAddr| {
            let Some(level) = freedom.block_level(network, Some(ip), port, block_private) else {
                return false;
            };
            if let Some(level) = level.to_level() {
                log::log!(
                    level,
                    "target blocked by a finalrule: {}",
                    super::access_log::destination(network, &NetLocation::from_ip_addr(ip, port))
                );
            }
            true
        };
        let ip = match destination.address() {
            Address::Ipv4(v4) => Some(IpAddr::V4(*v4)),
            Address::Ipv6(v6) => Some(IpAddr::V6(*v6)),
            Address::Hostname(_) => None,
        };
        if let Some(ip) = ip {
            if blocked(ip) {
                return Ok(ExternalDecision::Block);
            }
            return Ok(ExternalDecision::Forward {
                chain_group: &self.direct,
                target: ResolvedLocation::new(destination),
            });
        }
        let addresses = match freedom.strategy {
            Strategy::AsIs => self.system.resolve_location(&destination).await?,
            Strategy::Ip { v4, v6, v6_first } => {
                let mut addresses: Vec<_> = self
                    .dns
                    .resolve_location(&destination)
                    .await?
                    .into_iter()
                    .filter(|a| if a.is_ipv4() { v4 } else { v6 })
                    .collect();
                addresses.sort_by_key(|a| a.is_ipv4() == v6_first);
                addresses
            }
        };
        if addresses
            .iter()
            .any(|address| blocked(address.ip().to_canonical()))
        {
            return Ok(ExternalDecision::Block);
        }
        let Some(first) = addresses.first() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no address for {destination}"),
            ));
        };
        Ok(ExternalDecision::Forward {
            chain_group: &self.direct,
            target: ResolvedLocation::with_resolved(destination, *first),
        })
    }
}

/// The router of one node (inbound).
#[derive(Debug)]
struct NodeRouter {
    routing: Arc<Routing>,
    /// The inbound tag.
    tag: Arc<str>,
    rules: Arc<Vec<Rule>>,
    sniffing: bool,
    block_private: bool,
}

/// How many times a connection may go through `loopback` outbounds.
const MAX_LOOPBACKS: usize = 8;

impl NodeRouter {
    async fn route_as<'a>(&'a self, request: &RouteRequest) -> io::Result<ExternalDecision<'a>> {
        let routing = &self.routing;
        let destination = &request.destination;
        let network = request.network;
        let mut in_tag: &str = &self.tag;
        let mut rules: &[Rule] = &self.rules;
        for _ in 0..=MAX_LOOPBACKS {
            let (tag, by_rule) = routing.pick(rules, destination, network, request.protocol);
            let Some(outbound) = routing.outbounds.get(tag) else {
                log::warn!("non existing outTag: {tag}");
                return Ok(ExternalDecision::Block);
            };
            log::debug!("{destination} ({network:?}) -> {tag}");
            if super::access_log::enabled()
                && let Some(access) = crate::client_proxy_selector::current_access()
            {
                super::access_log::accepted(
                    &access.from,
                    &super::access_log::destination(network, &request.requested),
                    in_tag,
                    tag,
                    by_rule,
                    &access.email,
                );
            }
            return match outbound {
                Outbound::Blackhole => Ok(ExternalDecision::Block),
                Outbound::Unavailable(reason) => {
                    log::warn!("{destination} -> {tag}: closed, {reason} is not served");
                    Ok(ExternalDecision::Block)
                }
                Outbound::Dns => Ok(ExternalDecision::LocalDns(routing.dns_context.clone())),
                Outbound::Proxy(group) => Ok(ExternalDecision::Forward {
                    chain_group: group,
                    target: ResolvedLocation::new(destination.clone()),
                }),
                Outbound::Freedom(freedom) => {
                    routing
                        .freedom(freedom, destination.clone(), network, self.block_private)
                        .await
                }
                Outbound::Loopback(next) => {
                    // Routed again as a connection of that inbound (its rules; an unknown
                    // inbound has none and goes to Default).
                    in_tag = next;
                    rules = routing.rules.get(next).map_or(&[][..], |r| r.as_slice());
                    continue;
                }
            };
        }
        log::warn!("{destination}: too many loopback outbounds, closed");
        Ok(ExternalDecision::Block)
    }
}

impl ExternalRouter for NodeRouter {
    fn sniffing(&self) -> bool {
        self.sniffing
    }

    fn route<'a>(
        &'a self,
        request: RouteRequest,
    ) -> BoxFuture<'a, io::Result<ExternalDecision<'a>>> {
        Box::pin(async move { self.route_as(&request).await })
    }
}

#[cfg(test)]
mod tests;
