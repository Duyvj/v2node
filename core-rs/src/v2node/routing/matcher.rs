//! xray's rule conditions as v2node's routes use them: domain (`common/geodata` rule syntax and
//! `strmatcher`), IP (`ParseIPRules` + the heuristic IP set matcher), port list
//! (`infra/conf` `PortList`), network and sniffed protocol.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use aho_corasick::AhoCorasick;
use ipnetwork::IpNetwork;

use super::geodata;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// `geodata.Domain_Type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DomainKind {
    Substr,
    Regex,
    Domain,
    Full,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DomainPattern {
    pub kind: DomainKind,
    pub value: String,
}

/// Compiled domain patterns: one lookup per pattern kind.
#[derive(Debug, Default)]
pub(crate) struct DomainSet {
    full: HashSet<Box<str>>,
    domain: HashSet<Box<str>>,
    substr: Option<AhoCorasick>,
    regex: Option<regex::bytes::RegexSet>,
}

impl DomainSet {
    /// `parseDomain`: plain kinds are lowercased; regexes are kept (case-sensitive, matched
    /// against the lowercased domain).
    pub(crate) fn build<'a>(
        patterns: impl IntoIterator<Item = &'a DomainPattern>,
    ) -> io::Result<Self> {
        let mut set = Self::default();
        let mut substr = Vec::new();
        let mut regex = Vec::new();
        for pattern in patterns {
            match pattern.kind {
                DomainKind::Full => {
                    set.full.insert(pattern.value.to_lowercase().into());
                }
                DomainKind::Domain => {
                    set.domain.insert(pattern.value.to_lowercase().into());
                }
                DomainKind::Substr => substr.push(pattern.value.to_lowercase()),
                DomainKind::Regex => regex.push(pattern.value.clone()),
            }
        }
        set.full.shrink_to_fit();
        set.domain.shrink_to_fit();
        if !substr.is_empty() {
            set.substr = Some(AhoCorasick::new(&substr).map_err(|e| invalid(e.to_string()))?);
        }
        if !regex.is_empty() {
            set.regex = Some(
                regex::bytes::RegexSetBuilder::new(&regex)
                    .unicode(false)
                    .size_limit(64 << 20)
                    .build()
                    .map_err(|e| invalid(format!("invalid regexp: {e}")))?,
            );
        }
        Ok(set)
    }

    /// `domain` must be lowercase.
    pub(crate) fn matches(&self, domain: &str) -> bool {
        if self.full.contains(domain) {
            return true;
        }
        if !self.domain.is_empty() {
            // strmatcher.DomainMatcher: a suffix that is the whole name or follows a dot.
            let mut rest = domain;
            loop {
                if self.domain.contains(rest) {
                    return true;
                }
                match rest.find('.') {
                    Some(index) => rest = &rest[index + 1..],
                    None => break,
                }
            }
        }
        if let Some(substr) = &self.substr
            && substr.is_match(domain)
        {
            return true;
        }
        self.regex
            .as_ref()
            .is_some_and(|regex| regex.is_match(domain.as_bytes()))
    }

    pub(crate) fn len(&self) -> usize {
        self.full.len()
            + self.domain.len()
            + self.substr.as_ref().map_or(0, AhoCorasick::patterns_len)
            + self.regex.as_ref().map_or(0, regex::bytes::RegexSet::len)
    }
}

type SiteCache = Mutex<HashMap<(String, String, String), Weak<DomainSet>>>;

/// A geosite code, compiled once and shared by every rule naming it while one is alive (as
/// xray's weak matcher caches).
fn site(file: &str, code: &str, attrs: &str) -> io::Result<Arc<DomainSet>> {
    static CACHE: OnceLock<SiteCache> = OnceLock::new();
    let key = (file.to_string(), code.to_string(), attrs.to_string());
    let mut cache = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(found) = cache.get(&key).and_then(Weak::upgrade) {
        return Ok(found);
    }
    let patterns = geodata::load_site(file, code, attrs)?;
    let set = Arc::new(DomainSet::build(&patterns)?);
    drop(patterns);
    log::debug!(
        "loaded {file}:{code}{}{attrs}: {} domains",
        if attrs.is_empty() { "" } else { "@" },
        set.len()
    );
    cache.retain(|_, weak| weak.strong_count() > 0);
    cache.insert(key, Arc::downgrade(&set));
    Ok(set)
}

/// The domain condition of one rule (or the domains of one DNS server).
#[derive(Debug, Default)]
pub(crate) struct DomainMatcher {
    custom: Vec<DomainSet>,
    sites: Vec<Arc<DomainSet>>,
}

impl DomainMatcher {
    pub(crate) fn matches(&self, domain: &str) -> bool {
        let domain = domain.to_lowercase();
        self.custom.iter().any(|set| set.matches(&domain))
            || self.sites.iter().any(|set| set.matches(&domain))
    }

    /// Matches what either matches.
    pub(crate) fn either(mut self, other: Self) -> Self {
        self.custom.extend(other.custom);
        self.sites.extend(other.sites);
        self
    }
}

/// `geodata.ParseDomainRules` followed by the matcher build: `None` for an empty list (no
/// condition).
pub(crate) fn parse_domain_rules(
    rules: &[String],
    default: DomainKind,
) -> io::Result<Option<DomainMatcher>> {
    if rules.is_empty() {
        return Ok(None);
    }
    let mut custom = Vec::new();
    let mut matcher = DomainMatcher::default();
    for original in rules {
        let rule = match original.strip_prefix("geosite:") {
            Some(rest) => format!("ext:geosite.dat:{rest}"),
            None => original.clone(),
        };
        let ext = ["ext:", "ext-domain:", "ext-site:"]
            .iter()
            .find_map(|prefix| rule.strip_prefix(prefix));
        let parsed = match ext {
            Some(rest) => parse_geosite(rest).map(|set| matcher.sites.push(set)),
            None => parse_custom_domain(&rule, default).map(|pattern| custom.push(pattern)),
        };
        parsed.map_err(|e| invalid(format!("illegal domain rule: {original}: {e}")))?;
    }
    if !custom.is_empty() {
        matcher.custom.push(DomainSet::build(&custom)?);
    }
    Ok(Some(matcher))
}

fn parse_geosite(rule: &str) -> io::Result<Arc<DomainSet>> {
    let (file, code_with_attrs) = rule
        .split_once(':')
        .ok_or_else(|| invalid("syntax error"))?;
    if file.is_empty() {
        return Err(invalid("empty file"));
    }
    if code_with_attrs.ends_with('@') || code_with_attrs.contains("@@") {
        return Err(invalid("empty attr"));
    }
    let (code, attrs) = code_with_attrs
        .split_once('@')
        .unwrap_or((code_with_attrs, ""));
    if code.is_empty() {
        return Err(invalid("empty code"));
    }
    site(file, &code.to_uppercase(), &attrs.to_lowercase())
}

pub(crate) fn parse_custom_domain(rule: &str, default: DomainKind) -> io::Result<DomainPattern> {
    let (kind, value) = if let Some(value) = rule.strip_prefix("regexp:") {
        (DomainKind::Regex, value.to_string())
    } else if let Some(value) = rule.strip_prefix("domain:") {
        (DomainKind::Domain, value.to_string())
    } else if let Some(value) = rule.strip_prefix("full:") {
        (DomainKind::Full, value.to_string())
    } else if let Some(value) = rule.strip_prefix("keyword:") {
        (DomainKind::Substr, value.to_string())
    } else if let Some(substr) = rule.strip_prefix("dotless:") {
        let value = if substr.is_empty() {
            "^[^.]*$".to_string()
        } else if !substr.contains('.') {
            format!("^[^.]*{substr}[^.]*$")
        } else {
            return Err(invalid("substr in dotless rule should not contain a dot"));
        };
        (DomainKind::Regex, value)
    } else {
        (default, rule.to_string())
    };
    if kind == DomainKind::Regex {
        // Go's RE2: ASCII classes (\w, \d, \s).
        regex::bytes::RegexBuilder::new(&value)
            .unicode(false)
            .build()
            .map_err(|e| invalid(e.to_string()))?;
    }
    Ok(DomainPattern { kind, value })
}

/// Sorted, merged address ranges of one family.
#[derive(Debug, Default)]
struct Ranges<T> {
    ranges: Vec<(T, T)>,
}

impl<T: Ord + Copy + num_like::Step> Ranges<T> {
    fn from(mut ranges: Vec<(T, T)>) -> Self {
        ranges.sort_unstable();
        let mut merged: Vec<(T, T)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut()
                && (start <= last.1 || last.1.next() == Some(start))
            {
                if end > last.1 {
                    last.1 = end;
                }
                continue;
            }
            merged.push((start, end));
        }
        merged.shrink_to_fit();
        Self { ranges: merged }
    }

    fn contains(&self, value: T) -> bool {
        let index = self.ranges.partition_point(|(start, _)| *start <= value);
        index > 0 && self.ranges[index - 1].1 >= value
    }
}

mod num_like {
    pub(crate) trait Step: Sized {
        fn next(self) -> Option<Self>;
    }
    impl Step for u32 {
        fn next(self) -> Option<Self> {
            self.checked_add(1)
        }
    }
    impl Step for u128 {
        fn next(self) -> Option<Self> {
            self.checked_add(1)
        }
    }
}

/// xray's IP set: a family without entries never matches (`max4 == 0xff`), reversed or not.
#[derive(Debug, Default)]
pub(crate) struct IpSet {
    v4: Option<Ranges<u32>>,
    v6: Option<Ranges<u128>>,
}

impl IpSet {
    pub(crate) fn build<'a>(networks: impl IntoIterator<Item = &'a IpNetwork>) -> Self {
        let mut v4 = Vec::new();
        let mut v6 = Vec::new();
        for network in networks {
            match network {
                IpNetwork::V4(n) => v4.push((u32::from(n.network()), u32::from(n.broadcast()))),
                IpNetwork::V6(n) => {
                    let start = u128::from(n.network());
                    let bits = 128 - u32::from(n.prefix());
                    let end = if bits == 128 {
                        u128::MAX
                    } else {
                        start | ((1u128 << bits) - 1)
                    };
                    v6.push((start, end));
                }
            }
        }
        Self {
            v4: (!v4.is_empty()).then(|| Ranges::from(v4)),
            v6: (!v6.is_empty()).then(|| Ranges::from(v6)),
        }
    }

    /// `HeuristicIPMatcher.Match` (IPv4-mapped addresses count as IPv4, as `netipx.FromStdIP`).
    fn matches(&self, ip: IpAddr, reverse: bool) -> bool {
        match ip.to_canonical() {
            IpAddr::V4(ip) => self
                .v4
                .as_ref()
                .is_some_and(|set| set.contains(u32::from(ip)) != reverse),
            IpAddr::V6(ip) => self
                .v6
                .as_ref()
                .is_some_and(|set| set.contains(u128::from(ip)) != reverse),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.v4.as_ref().map_or(0, |r| r.ranges.len())
            + self.v6.as_ref().map_or(0, |r| r.ranges.len())
    }
}

type IpCache = Mutex<HashMap<(String, String), Weak<Vec<IpNetwork>>>>;

fn geoip(file: &str, code: &str) -> io::Result<Arc<Vec<IpNetwork>>> {
    static CACHE: OnceLock<IpCache> = OnceLock::new();
    let key = (file.to_string(), code.to_string());
    let mut cache = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(found) = cache.get(&key).and_then(Weak::upgrade) {
        return Ok(found);
    }
    let loaded = Arc::new(geodata::load_ip(file, code)?);
    log::debug!("loaded {file}:{code}: {} networks", loaded.len());
    cache.retain(|_, weak| weak.strong_count() > 0);
    cache.insert(key, Arc::downgrade(&loaded));
    Ok(loaded)
}

/// `buildOptimizedIPMatcher`: positive and reversed custom CIDRs, positive and reversed geoip
/// codes; any of them matching matches.
#[derive(Debug, Default)]
pub(crate) struct IpMatcher {
    sets: Vec<(IpSet, bool)>,
}

impl IpMatcher {
    pub(crate) fn matches(&self, ip: IpAddr) -> bool {
        self.sets
            .iter()
            .any(|(set, reverse)| set.matches(ip, *reverse))
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.sets.iter().map(|(set, _)| set.len()).sum()
    }
}

fn cut_reverse(mut rule: &str) -> (&str, bool) {
    let mut reverse = false;
    while let Some(rest) = rule.strip_prefix('!') {
        rule = rest;
        reverse = !reverse;
    }
    (rule, reverse)
}

/// `net.ParseAddress` for an IP: brackets stripped, IPv4-mapped IPv6 as IPv4.
fn parse_ip(text: &str) -> Option<IpAddr> {
    let text = text
        .strip_prefix('[')
        .and_then(|t| t.strip_suffix(']'))
        .unwrap_or(text);
    let ip: IpAddr = text.parse().ok()?;
    Some(match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    })
}

/// `parseCIDR`.
pub(crate) fn parse_cidr(text: &str) -> io::Result<IpNetwork> {
    let (ip, prefix) = text.split_once('/').unwrap_or((text, ""));
    let ip = parse_ip(ip).ok_or_else(|| invalid("unsupported address family"))?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let prefix = if prefix.is_empty() {
        max
    } else {
        prefix
            .parse::<u32>()
            .map_err(|_| invalid(format!("invalid CIDR prefix length: {prefix}")))?
    };
    if prefix > max {
        return Err(invalid(format!(
            "CIDR prefix length {prefix} exceeds max {max}"
        )));
    }
    IpNetwork::new(ip, prefix as u8).map_err(|e| invalid(e.to_string()))
}

/// `geodata.ParseIPRules` + `BuildIPMatcher`: `None` for an empty list (no condition).
pub(crate) fn parse_ip_rules(rules: &[String]) -> io::Result<Option<IpMatcher>> {
    if rules.is_empty() {
        return Ok(None);
    }
    let mut pos_custom = Vec::new();
    let mut neg_custom = Vec::new();
    let mut pos_geo: Vec<Arc<Vec<IpNetwork>>> = Vec::new();
    let mut neg_geo: Vec<Arc<Vec<IpNetwork>>> = Vec::new();
    for original in rules {
        let parsed = (|| {
            let (rule, reverse) = cut_reverse(original);
            let rule = match rule.strip_prefix("geoip:") {
                Some(rest) => format!("ext:geoip.dat:{rest}"),
                None => rule.to_string(),
            };
            let ext = ["ext:", "ext-ip:"]
                .iter()
                .find_map(|prefix| rule.strip_prefix(prefix));
            match ext {
                Some(rest) => {
                    let (file, code) = rest
                        .split_once(':')
                        .ok_or_else(|| invalid("syntax error"))?;
                    if file.is_empty() {
                        return Err(invalid("empty file"));
                    }
                    let (code, code_reverse) = cut_reverse(code);
                    if code.is_empty() {
                        return Err(invalid("empty code"));
                    }
                    let networks = geoip(file, &code.to_uppercase())?;
                    if reverse != code_reverse {
                        neg_geo.push(networks);
                    } else {
                        pos_geo.push(networks);
                    }
                }
                None => {
                    let cidr = parse_cidr(&rule)?;
                    if reverse {
                        neg_custom.push(cidr);
                    } else {
                        pos_custom.push(cidr);
                    }
                }
            }
            Ok(())
        })();
        parsed.map_err(|e: io::Error| invalid(format!("illegal ip rule: {original}: {e}")))?;
    }
    let mut matcher = IpMatcher::default();
    if !pos_custom.is_empty() {
        matcher.sets.push((IpSet::build(&pos_custom), false));
    }
    if !neg_custom.is_empty() {
        matcher.sets.push((IpSet::build(&neg_custom), true));
    }
    if !pos_geo.is_empty() {
        matcher
            .sets
            .push((IpSet::build(pos_geo.iter().flat_map(|n| n.iter())), false));
    }
    if !neg_geo.is_empty() {
        matcher
            .sets
            .push((IpSet::build(neg_geo.iter().flat_map(|n| n.iter())), true));
    }
    Ok(Some(matcher))
}

/// xray's private ranges (`geodata.GetPrivateIPMatcher`), which freedom blocks for VLESS,
/// VMess, Trojan, Shadowsocks and Hysteria inbounds.
pub(crate) const PRIVATE_IPS: &[&str] = &[
    "0.0.0.0/8",
    "0.0.0.0/32",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.0.0.0/29",
    "192.0.0.8/32",
    "192.0.0.9/32",
    "192.0.0.10/32",
    "192.0.0.170/32",
    "192.0.0.171/32",
    "192.0.2.0/24",
    "192.52.193.0/24",
    "192.88.99.2/32",
    "192.168.0.0/16",
    "198.18.0.0/15",
    "198.51.100.0/24",
    "203.0.113.0/24",
    "240.0.0.0/4",
    "255.255.255.255/32",
    "224.0.0.0/4",
    "::1/128",
    "::/128",
    "64:ff9b::/96",
    "64:ff9b:1::/48",
    "100::/64",
    "100:0:0:1::/64",
    "2001::/32",
    "2001:1::1/128",
    "2001:1::2/128",
    "2001:1::3/128",
    "2001:2::/48",
    "2001:3::/32",
    "2001:20::/28",
    "2001:30::/28",
    "2001:db8::/32",
    "2002::/16",
    "3fff::/20",
    "5f00::/16",
    "fc00::/7",
    "fe80::/10",
    "ff00::/8",
];

pub(crate) fn private_ips() -> &'static IpMatcher {
    static PRIVATE: OnceLock<IpMatcher> = OnceLock::new();
    PRIVATE.get_or_init(|| {
        let rules: Vec<String> = PRIVATE_IPS.iter().map(|s| s.to_string()).collect();
        parse_ip_rules(&rules).ok().flatten().unwrap_or_default()
    })
}

/// `net.PortList`: inclusive ranges; a reversed range never matches.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PortList {
    pub ranges: Vec<(u32, u32)>,
}

impl PortList {
    pub(crate) fn matches(&self, port: u16) -> bool {
        let port = u32::from(port);
        self.ranges
            .iter()
            .any(|(from, to)| *from <= port && port <= *to)
    }
}

/// `net.PortFromString`: `strconv.ParseUint(s, 10, 32)` then at most 65535.
fn port_from_string(text: &str) -> io::Result<u32> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid(format!("invalid port range: {text}")));
    }
    match text.parse::<u32>() {
        Ok(port) if port <= 65535 => Ok(port),
        _ => Err(invalid(format!("invalid port range: {text}"))),
    }
}

/// `infra/conf` `PortList.UnmarshalJSON` of a string: comma-separated ports and `a-b` ranges.
pub(crate) fn parse_port_list(text: &str) -> io::Result<PortList> {
    let mut list = PortList::default();
    for entry in text.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry.contains('-') || entry.contains("env:") {
            let value = match entry.strip_prefix("env:") {
                Some(name) => std::env::var(name).unwrap_or_default(),
                None => entry.to_string(),
            };
            let range = match value.split_once('-') {
                None => port_from_string(&value).map(|p| (p, p)),
                Some((from, to)) => port_from_string(from)
                    .and_then(|from| port_from_string(to).map(|to| (from, to))),
            };
            list.ranges
                .push(range.map_err(|e| invalid(format!("invalid port range: {entry}: {e}")))?);
        } else {
            // parseIntPort: a JSON number decoded into uint32.
            let json_integer = entry == "0"
                || (entry.as_bytes()[0] != b'0' && entry.bytes().all(|b| b.is_ascii_digit()));
            let port = entry
                .parse::<u32>()
                .ok()
                .filter(|_| json_integer)
                .ok_or_else(|| invalid(format!("invalid port: {entry}")))?;
            if port > 65535 {
                return Err(invalid(format!("invalid port: {entry}")));
            }
            list.ranges.push((port, port));
        }
    }
    Ok(list)
}
