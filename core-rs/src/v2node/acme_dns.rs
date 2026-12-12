//! lego's DNS-01 support (v4.35.2): `challenge/dns01` and the DNS providers the original
//! offers most (`cloudflare`, `alidns`, `dnspod`, `tencentcloud`, `httpreq`, `exec`).
//!
//! As in lego, every provider setting comes from the environment ([`super::acme_env`], with
//! lego's `<NAME>_FILE` indirection), the zone of a name is found by walking its labels up
//! with SOA queries to the system's recursive resolvers (`/etc/resolv.conf`, else Google's
//! public resolvers), and the record is checked on every authoritative nameserver of that
//! zone before the CA is told to validate.
//!
//! `V2NODE_DNS_RESOLVERS` (comma-separated `ip:port`, port 53 when left out) is our
//! addition, not lego's: it replaces the recursive resolvers, and the propagation check
//! queries those servers instead of the zone's NS set, so a local DNS server (such as
//! pebble-challtestsrv) can stand in for the internet in tests.

// The ACME orchestrator that calls this is not wired in yet.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use base64::Engine as _;
use bytes::Bytes;
use futures::future::BoxFuture;
use hickory_resolver::proto::op::{Edns, Message, Query, ResponseCode};
use hickory_resolver::proto::rr::{Name, RData, RecordType};
use parking_lot::Mutex;
use serde_json::{Value, json};

/// `dns01.DefaultPropagationTimeout`.
const DEFAULT_PROPAGATION_TIMEOUT: Duration = Duration::from_secs(60);
/// `dns01.DefaultPollingInterval`.
const DEFAULT_POLLING_INTERVAL: Duration = Duration::from_secs(2);
/// lego's `dnsTimeout` (one DNS exchange).
const DNS_TIMEOUT: Duration = Duration::from_secs(10);
/// `useragent.ourUserAgent`.
const LEGO_VERSION: &str = "4.35.2";

/// The provider names [`new_provider`] knows, as lego spells them.
pub const SUPPORTED: &[&str] = &[
    "alidns",
    "cloudflare",
    "dnspod",
    "exec",
    "httpreq",
    "tencentcloud",
];

/// How long to wait for the record to show up, and how often to look (`Timeout()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    pub propagation_timeout: Duration,
    pub polling_interval: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            propagation_timeout: DEFAULT_PROPAGATION_TIMEOUT,
            polling_interval: DEFAULT_POLLING_INTERVAL,
        }
    }
}

/// `dns01.ChallengeInfo`, plus the key authorization it came from (the `RAW` modes of
/// `httpreq` and `exec` hand that, and the token in front of it, to the user's program).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChallengeInfo {
    /// `_acme-challenge.<domain>.`
    pub fqdn: String,
    /// `fqdn` after following CNAMEs (unless `LEGO_DISABLE_CNAME_SUPPORT`).
    pub effective_fqdn: String,
    /// The TXT value: base64url(sha256(key authorization)), unpadded.
    pub value: String,
    /// The key authorization (`<token>.<thumbprint>`).
    pub key_auth: String,
}

impl ChallengeInfo {
    /// The challenge token: the key authorization up to its first dot.
    pub fn token(&self) -> &str {
        self.key_auth.split('.').next().unwrap_or_default()
    }
}

/// A DNS provider: lego's `challenge.Provider` + `challenge.ProviderTimeout`.
pub trait Provider: Send + Sync {
    fn timing(&self) -> Timing;
    fn present<'a>(
        &'a self,
        domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn cleanup<'a>(
        &'a self,
        domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>>;
    /// lego's optional `Sequential()`: when set, the challenges of this provider are solved
    /// one at a time, this long apart (only `exec` has it).
    fn sequential(&self) -> Option<Duration> {
        None
    }
}

/// lego `dns.NewDNSChallengeProviderByName` for the providers in [`SUPPORTED`].
pub fn new_provider(name: &str) -> Result<Box<dyn Provider>, String> {
    provider_with_env(name, &|name: &str| super::acme_env::get(name))
}

fn provider_with_env(name: &str, env: Env) -> Result<Box<dyn Provider>, String> {
    Ok(match name {
        "alidns" => Box::new(AliDns::from_env(env)?),
        "cloudflare" => Box::new(Cloudflare::from_env(env)?),
        "dnspod" => Box::new(DnsPod::from_env(env)?),
        "exec" => Box::new(Exec::from_env(env)?),
        "httpreq" => Box::new(HttpReq::from_env(env)?),
        "tencentcloud" => Box::new(TencentCloud::from_env(env)?),
        _ => return Err(format!("unrecognized DNS provider: {name}")),
    })
}

// ---------------------------------------------------------------------------------------
// platform/config/env

/// Where provider settings are read from (the lego environment, or a map in tests).
type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// `env.GetOrFile`: the variable, else the content of the file `<name>_FILE` names
/// (without one trailing newline).
fn get_or_file(env: Env, name: &str) -> String {
    let value = env(name).unwrap_or_default();
    if !value.is_empty() {
        return value;
    }
    let file_var = format!("{name}_FILE");
    let file = env(&file_var).unwrap_or_default();
    if file.is_empty() {
        return value;
    }
    match std::fs::read(&file) {
        Ok(content) => {
            let content = String::from_utf8_lossy(&content).into_owned();
            match content.strip_suffix('\n') {
                Some(stripped) => stripped.to_string(),
                None => content,
            }
        }
        Err(e) => {
            log::warn!("Failed to read the file {file} (defined by env var {file_var}): {e}");
            String::new()
        }
    }
}

fn missing(names: &[String]) -> String {
    format!(
        "some credentials information are missing: {}",
        names.join(",")
    )
}

/// `env.Get`.
fn env_get(env: Env, names: &[&str]) -> Result<HashMap<String, String>, String> {
    let mut values = HashMap::new();
    let mut missing_vars = Vec::new();
    for name in names {
        let value = get_or_file(env, name);
        if value.is_empty() {
            missing_vars.push(name.to_string());
        }
        values.insert(name.to_string(), value);
    }
    if missing_vars.is_empty() {
        Ok(values)
    } else {
        Err(missing(&missing_vars))
    }
}

/// `env.GetWithFallback`: the first name of each group is the key.
fn env_get_with_fallback(env: Env, groups: &[&[&str]]) -> Result<HashMap<String, String>, String> {
    let mut values = HashMap::new();
    let mut missing_vars = Vec::new();
    for names in groups {
        let (value, main) = one_with_fallback(env, names[0], &names[1..]);
        if value.is_empty() {
            missing_vars.push(main);
            continue;
        }
        values.insert(main, value);
    }
    if missing_vars.is_empty() {
        Ok(values)
    } else {
        Err(missing(&missing_vars))
    }
}

fn one_with_fallback(env: Env, main: &str, names: &[&str]) -> (String, String) {
    let value = get_or_file(env, main);
    if !value.is_empty() {
        return (value, main.to_string());
    }
    for name in names {
        let value = get_or_file(env, name);
        if !value.is_empty() {
            return (value, main.to_string());
        }
    }
    (String::new(), main.to_string())
}

/// `env.GetOneWithFallback`: the first non-empty of the names, parsed; the default when
/// that does not parse.
fn get_one_with_fallback<T>(
    env: Env,
    main: &str,
    default: T,
    parse: fn(&str) -> Option<T>,
    names: &[&str],
) -> T {
    let (value, _) = one_with_fallback(env, main, names);
    parse(&value).unwrap_or(default)
}

/// `strconv.Atoi`.
fn parse_int(value: &str) -> Option<i64> {
    value.parse().ok()
}

/// `env.ParseSecond`.
fn parse_second(value: &str) -> Option<Duration> {
    let seconds = parse_int(value)?;
    u64::try_from(seconds).ok().map(Duration::from_secs)
}

/// `env.GetOrDefaultInt`.
fn get_or_default_int(env: Env, name: &str, default: i64) -> i64 {
    parse_int(&get_or_file(env, name)).unwrap_or(default)
}

/// `env.GetOrDefaultSecond`.
fn get_or_default_second(env: Env, name: &str, default: Duration) -> Duration {
    parse_second(&get_or_file(env, name)).unwrap_or(default)
}

/// `strconv.ParseBool`.
fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

fn lego_env_bool(name: &str) -> bool {
    parse_bool(&super::acme_env::get(name).unwrap_or_default()).unwrap_or(false)
}

fn timing_from(env: Env, prefix: &str) -> Timing {
    Timing {
        propagation_timeout: get_or_default_second(
            env,
            &format!("{prefix}PROPAGATION_TIMEOUT"),
            DEFAULT_PROPAGATION_TIMEOUT,
        ),
        polling_interval: get_or_default_second(
            env,
            &format!("{prefix}POLLING_INTERVAL"),
            DEFAULT_POLLING_INTERVAL,
        ),
    }
}

// ---------------------------------------------------------------------------------------
// challenge/dns01: names

/// `dns.Fqdn`.
fn to_fqdn(name: &str) -> String {
    if name.ends_with('.') && !name.ends_with("\\.") {
        name.to_string()
    } else {
        format!("{name}.")
    }
}

/// `dns01.UnFqdn`.
fn un_fqdn(name: &str) -> &str {
    name.strip_suffix('.').unwrap_or(name)
}

/// The start offsets of the labels of `name` (`dns.Split`).
fn label_starts(name: &str) -> Vec<usize> {
    if name.is_empty() || name == "." {
        return Vec::new();
    }
    let bytes = name.as_bytes();
    let mut starts = vec![0];
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'.' => {
                if i + 1 < bytes.len() {
                    starts.push(i + 1);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    starts
}

/// `dns01.DomainsSeq`: `a.b.c.`, `b.c.`, `c.`.
fn domains_seq(fqdn: &str) -> Vec<&str> {
    label_starts(fqdn).into_iter().map(|i| &fqdn[i..]).collect()
}

fn lower_labels(name: &str) -> Vec<String> {
    domains_seq(&to_fqdn(name))
        .windows(2)
        .map(|w| w[0][..w[0].len() - w[1].len() - 1].to_ascii_lowercase())
        .chain(
            domains_seq(&to_fqdn(name))
                .last()
                .map(|last| un_fqdn(last).to_ascii_lowercase()),
        )
        .collect()
}

/// `dns.IsSubDomain(parent, child)`.
fn is_sub_domain(parent: &str, child: &str) -> bool {
    let parent = lower_labels(parent);
    let child = lower_labels(child);
    parent.len() <= child.len() && child[child.len() - parent.len()..] == parent[..]
}

/// `dns01.ExtractSubDomain`.
fn extract_sub_domain(domain: &str, zone: &str) -> Result<String, String> {
    let domain = to_fqdn(domain);
    let zone = to_fqdn(zone);
    if domain == zone {
        return Err(format!(
            "no subdomain because the domain and the zone are identical: {domain}"
        ));
    }
    if !is_sub_domain(&zone, &domain) {
        return Err(format!("{domain} is not a subdomain of {zone}"));
    }
    let suffix = format!(".{zone}");
    Ok(domain.strip_suffix(&suffix).unwrap_or(&domain).to_string())
}

/// `idna.ToASCII` (lego's punycode conversion of zone names): ASCII is kept as it is.
fn idna_to_ascii(name: &str) -> Result<String, String> {
    if name.is_ascii() {
        return Ok(name.to_string());
    }
    match url::Host::parse(name) {
        Ok(url::Host::Domain(ascii)) => Ok(ascii),
        Ok(other) => Ok(other.to_string()),
        Err(e) => Err(format!("fail to convert punycode: {e}")),
    }
}

/// The record name relative to the zone, the zone made ASCII first (alidns, tencentcloud).
fn extract_record_name(fqdn: &str, zone: &str) -> Result<String, String> {
    extract_sub_domain(fqdn, &idna_to_ascii(zone)?)
}

// ---------------------------------------------------------------------------------------
// challenge/dns01: nameservers and queries

/// `net.SplitHostPort` succeeds.
fn has_port(server: &str) -> bool {
    if let Some(rest) = server.strip_prefix('[') {
        return rest
            .split_once(']')
            .is_some_and(|(_, tail)| tail.starts_with(':'));
    }
    server.matches(':').count() == 1
}

/// `net.JoinHostPort`.
fn join_host_port(host: &str, port: &str) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// `dns01.ParseNameservers`.
fn parse_nameservers<'a>(servers: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    servers
        .into_iter()
        .map(|server| {
            if has_port(server) {
                server.to_string()
            } else {
                join_host_port(server, "53")
            }
        })
        .collect()
}

/// lego's `recursiveNameservers`: `/etc/resolv.conf`, else Google's resolvers.
fn system_nameservers() -> &'static [String] {
    static SERVERS: OnceLock<Vec<String>> = OnceLock::new();
    SERVERS.get_or_init(|| {
        let servers: Vec<String> = std::fs::read_to_string("/etc/resolv.conf")
            .map(|conf| {
                conf.lines()
                    .filter_map(|line| {
                        let mut fields = line.split_whitespace();
                        (fields.next() == Some("nameserver"))
                            .then(|| fields.next())
                            .flatten()
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        if servers.is_empty() {
            vec![
                "google-public-dns-a.google.com:53".to_string(),
                "google-public-dns-b.google.com:53".to_string(),
            ]
        } else {
            parse_nameservers(servers.iter().map(String::as_str))
        }
    })
}

/// `V2NODE_DNS_RESOLVERS`, when set.
fn override_nameservers() -> Option<Vec<String>> {
    let value = super::acme_env::non_empty("V2NODE_DNS_RESOLVERS")?;
    let servers = parse_nameservers(value.split(',').map(str::trim).filter(|s| !s.is_empty()));
    (!servers.is_empty()).then_some(servers)
}

fn recursive_nameservers() -> Vec<String> {
    override_nameservers().unwrap_or_else(|| system_nameservers().to_vec())
}

/// miekg's `RcodeToString`.
fn rcode_name(code: ResponseCode) -> String {
    let code = u16::from(code);
    match code {
        0 => "NOERROR",
        1 => "FORMERR",
        2 => "SERVFAIL",
        3 => "NXDOMAIN",
        4 => "NOTIMP",
        5 => "REFUSED",
        6 => "YXDOMAIN",
        7 => "YXRRSET",
        8 => "NXRRSET",
        9 => "NOTAUTH",
        10 => "NOTZONE",
        16 => "BADSIG",
        17 => "BADKEY",
        18 => "BADTIME",
        19 => "BADMODE",
        20 => "BADNAME",
        21 => "BADALG",
        22 => "BADTRUNC",
        23 => "BADCOOKIE",
        _ => return code.to_string(),
    }
    .to_string()
}

/// A question as lego's `DNSError` prints it (`name. IN  TXT`).
fn question_text(message: &Message) -> String {
    message
        .queries
        .iter()
        .map(|q| format!("{} IN  {}", q.name().to_ascii(), q.query_type()))
        .collect::<Vec<_>>()
        .join(";")
}

/// lego's `DNSError`.
#[derive(Default)]
struct DnsError<'a> {
    message: &'a str,
    ns: &'a str,
    msg_in: Option<&'a Message>,
    msg_out: Option<&'a Message>,
    err: Option<&'a str>,
}

impl DnsError<'_> {
    fn text(&self) -> String {
        let mut details = Vec::new();
        if !self.ns.is_empty() {
            details.push(format!("ns={}", self.ns));
        }
        let msg_in = self.msg_in.filter(|m| !m.queries.is_empty());
        if let Some(msg_in) = msg_in {
            details.push(format!("question='{}'", question_text(msg_in)));
        }
        if let Some(out) = self.msg_out {
            if msg_in.is_none() {
                details.push(format!("question='{}'", question_text(out)));
            }
            details.push(format!("code={}", rcode_name(out.metadata.response_code)));
        }
        let mut text = if self.message.is_empty() {
            "DNS error".to_string()
        } else {
            self.message.to_string()
        };
        if let Some(err) = self.err {
            let _ = write!(text, ": {err}");
        }
        if !details.is_empty() {
            let _ = write!(text, " [{}]", details.join(", "));
        }
        text
    }
}

/// `createDNSMsg`.
fn create_dns_msg(fqdn: &str, rtype: RecordType, recursive: bool) -> Result<Message, String> {
    let name = Name::from_ascii(fqdn).map_err(|e| format!("{fqdn}: {e}"))?;
    let mut message = Message::query();
    message.metadata.id = rand::random();
    message.metadata.recursion_desired = recursive;
    message.add_query(Query::query(name, rtype));
    let mut edns = Edns::new();
    edns.set_max_payload(4096);
    edns.set_version(0);
    message.set_edns(edns);
    Ok(message)
}

async fn exchange(query: &[u8], id: u16, ns: &str, tcp: bool) -> Result<Message, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let net = if tcp { "tcp" } else { "udp" };
    let attempt = async {
        let address = tokio::net::lookup_host(ns)
            .await
            .map_err(|e| format!("dial {net}: lookup {ns}: {e}"))?
            .next()
            .ok_or_else(|| format!("dial {net}: lookup {ns}: no such host"))?;
        if tcp {
            let mut stream = tokio::net::TcpStream::connect(address)
                .await
                .map_err(|e| format!("dial tcp {address}: {e}"))?;
            let mut framed = (query.len() as u16).to_be_bytes().to_vec();
            framed.extend_from_slice(query);
            stream
                .write_all(&framed)
                .await
                .map_err(|e| format!("write tcp {address}: {e}"))?;
            loop {
                let mut length = [0u8; 2];
                stream
                    .read_exact(&mut length)
                    .await
                    .map_err(|e| format!("read tcp {address}: {e}"))?;
                let mut response = vec![0u8; usize::from(u16::from_be_bytes(length))];
                stream
                    .read_exact(&mut response)
                    .await
                    .map_err(|e| format!("read tcp {address}: {e}"))?;
                let message =
                    Message::from_vec(&response).map_err(|e| format!("read tcp {address}: {e}"))?;
                if message.metadata.id == id {
                    return Ok(message);
                }
            }
        } else {
            let bind = if address.is_ipv4() {
                "0.0.0.0:0"
            } else {
                "[::]:0"
            };
            let socket = tokio::net::UdpSocket::bind(bind)
                .await
                .map_err(|e| format!("dial udp {address}: {e}"))?;
            socket
                .connect(address)
                .await
                .map_err(|e| format!("dial udp {address}: {e}"))?;
            socket
                .send(query)
                .await
                .map_err(|e| format!("write udp {address}: {e}"))?;
            let mut buffer = vec![0u8; 65535];
            loop {
                let n = socket
                    .recv(&mut buffer)
                    .await
                    .map_err(|e| format!("read udp {address}: {e}"))?;
                let packet = &buffer[..n];
                if n < 4 || u16::from_be_bytes([packet[0], packet[1]]) != id {
                    continue;
                }
                match Message::from_vec(packet) {
                    Ok(message) => return Ok(message),
                    // A truncated answer that does not even parse: retried over TCP.
                    Err(_) if packet[2] & 0x02 != 0 => {
                        let mut message = Message::query();
                        message.metadata.id = id;
                        message.metadata.truncation = true;
                        return Ok(message);
                    }
                    Err(e) => return Err(format!("read udp {address}: {e}")),
                }
            }
        }
    };
    tokio::time::timeout(DNS_TIMEOUT, attempt)
        .await
        .unwrap_or_else(|_| Err(format!("read {net} {ns}: i/o timeout")))
}

/// `sendDNSQuery`: UDP, retried over TCP when truncated (TCP only with
/// `LEGO_EXPERIMENTAL_DNS_TCP_ONLY`).
async fn send_dns_query(message: &Message, ns: &str) -> Result<Message, String> {
    let bytes = message.to_vec().map_err(|e| e.to_string())?;
    let id = message.metadata.id;
    let call_error = |e: String| {
        DnsError {
            message: "DNS call error",
            ns,
            msg_in: Some(message),
            err: Some(&e),
            ..Default::default()
        }
        .text()
    };
    if lego_env_bool("LEGO_EXPERIMENTAL_DNS_TCP_ONLY") {
        return exchange(&bytes, id, ns, true).await.map_err(call_error);
    }
    match exchange(&bytes, id, ns, false).await {
        Ok(response) if response.metadata.truncation => {
            exchange(&bytes, id, ns, true).await.map_err(call_error)
        }
        other => other.map_err(call_error),
    }
}

/// `dnsQuery`: the first server with answers, else the last reply; the errors of the
/// servers that failed when the last one did.
async fn dns_query(
    fqdn: &str,
    rtype: RecordType,
    nameservers: &[String],
    recursive: bool,
) -> Result<Message, String> {
    let message = create_dns_msg(fqdn, rtype, recursive)?;
    if nameservers.is_empty() {
        return Err(DnsError {
            message: "empty list of nameservers",
            ..Default::default()
        }
        .text());
    }
    let mut errors = Vec::new();
    let mut last = Err(String::new());
    for ns in nameservers {
        match send_dns_query(&message, ns).await {
            Ok(response) => {
                let answered = !response.answers.is_empty();
                last = Ok(response);
                if answered {
                    break;
                }
            }
            Err(e) => {
                errors.push(e);
                last = Err(String::new());
            }
        }
    }
    last.map_err(|_| errors.join("\n"))
}

/// `updateDomainWithCName`.
fn update_domain_with_cname(response: &Message, fqdn: &str) -> String {
    for record in &response.answers {
        if let RData::CNAME(cname) = &record.data
            && record.name.to_ascii().eq_ignore_ascii_case(fqdn)
        {
            return cname.0.to_ascii();
        }
    }
    fqdn.to_string()
}

struct SoaEntry {
    zone: String,
    expires: Instant,
}

fn soa_cache() -> &'static Mutex<HashMap<String, SoaEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, SoaEntry>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// `fetchSoaByFqdn`.
async fn fetch_soa_by_fqdn(fqdn: &str, nameservers: &[String]) -> Result<SoaEntry, String> {
    let mut last: Result<Message, String> = Err(String::new());
    for domain in domains_seq(fqdn) {
        last = dns_query(domain, RecordType::SOA, nameservers, true).await;
        let Ok(response) = &last else { continue };
        match response.metadata.response_code {
            ResponseCode::NoError => {
                if response.answers.is_empty()
                    || response
                        .answers
                        .iter()
                        .any(|r| matches!(&r.data, RData::CNAME(_)))
                {
                    continue;
                }
                for answer in &response.answers {
                    if let RData::SOA(soa) = &answer.data {
                        let refresh = u64::try_from(soa.refresh).unwrap_or(0);
                        return Ok(SoaEntry {
                            zone: answer.name.to_ascii(),
                            expires: Instant::now() + Duration::from_secs(refresh),
                        });
                    }
                }
            }
            ResponseCode::NXDomain => {}
            _ => {
                return Err(DnsError {
                    message: &format!("unexpected response for '{domain}'"),
                    msg_out: Some(response),
                    ..Default::default()
                }
                .text());
            }
        }
    }
    let (msg_out, err) = match &last {
        Ok(response) => (Some(response), None),
        Err(e) if e.is_empty() => (None, None),
        Err(e) => (None, Some(e.as_str())),
    };
    Err(DnsError {
        message: &format!("could not find the start of authority for '{fqdn}'"),
        msg_out,
        err,
        ..Default::default()
    }
    .text())
}

/// `dns01.FindZoneByFqdn`: the zone apex of `fqdn` (with its trailing dot).
pub async fn find_zone_by_fqdn(fqdn: &str) -> Result<String, String> {
    if let Some(entry) = soa_cache().lock().get(fqdn)
        && entry.expires > Instant::now()
    {
        return Ok(entry.zone.clone());
    }
    let entry = fetch_soa_by_fqdn(fqdn, &recursive_nameservers())
        .await
        .map_err(|e| format!("[fqdn={fqdn}] {e}"))?;
    let zone = entry.zone.clone();
    soa_cache().lock().insert(fqdn.to_string(), entry);
    Ok(zone)
}

/// `lookupNameservers`: the zone's NS names (lowercase, with their trailing dot).
async fn lookup_nameservers(fqdn: &str) -> Result<Vec<String>, String> {
    let zone = find_zone_by_fqdn(fqdn)
        .await
        .map_err(|e| format!("could not find zone: {e}"))?;
    let response = dns_query(&zone, RecordType::NS, &recursive_nameservers(), true)
        .await
        .map_err(|e| format!("NS call failed: {e}"))?;
    let servers: Vec<String> = response
        .answers
        .iter()
        .filter_map(|r| match &r.data {
            RData::NS(ns) => Some(ns.0.to_ascii().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    if servers.is_empty() {
        return Err(format!(
            "[zone={zone}] could not determine authoritative nameservers"
        ));
    }
    Ok(servers)
}

/// `checkNameserversPropagation` (the servers already have their port).
async fn check_nameservers_propagation(
    fqdn: &str,
    value: &str,
    nameservers: &[String],
) -> Result<(), String> {
    for ns in nameservers {
        let response = dns_query(fqdn, RecordType::TXT, std::slice::from_ref(ns), false).await?;
        if response.metadata.response_code != ResponseCode::NoError {
            return Err(format!(
                "NS {ns} returned {} for {fqdn}",
                rcode_name(response.metadata.response_code)
            ));
        }
        let mut records = Vec::new();
        let mut found = false;
        for answer in &response.answers {
            if let RData::TXT(txt) = &answer.data {
                let record: String = txt
                    .txt_data
                    .iter()
                    .map(|part| String::from_utf8_lossy(part))
                    .collect();
                found = record == value;
                records.push(record);
                if found {
                    break;
                }
            }
        }
        if !found {
            return Err(format!(
                "NS {ns} did not return the expected TXT record [fqdn: {fqdn}, value: {value}]: {}",
                records.join(" ,")
            ));
        }
    }
    Ok(())
}

/// `checkDNSPropagation` with lego's default requirements (every authoritative nameserver).
async fn check_dns_propagation(fqdn: &str, value: &str) -> Result<(), String> {
    let response = dns_query(fqdn, RecordType::TXT, &recursive_nameservers(), true)
        .await
        .map_err(|e| format!("initial recursive nameserver: {e}"))?;
    let fqdn = if response.metadata.response_code == ResponseCode::NoError {
        update_domain_with_cname(&response, fqdn)
    } else {
        fqdn.to_string()
    };
    let authoritative = match override_nameservers() {
        Some(servers) => servers,
        None => lookup_nameservers(&fqdn)
            .await?
            .iter()
            .map(|ns| join_host_port(ns, "53"))
            .collect(),
    };
    check_nameservers_propagation(&fqdn, value, &authoritative)
        .await
        .map_err(|e| format!("authoritative nameservers: {e}"))
}

/// lego `dns01.GetChallengeInfo`.
pub async fn challenge_info(domain: &str, key_auth: &str) -> ChallengeInfo {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, key_auth.as_bytes());
    let value = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest.as_ref());
    let fqdn = format!("_acme-challenge.{domain}.");
    let effective_fqdn = if lego_env_bool("LEGO_DISABLE_CNAME_SUPPORT") {
        fqdn.clone()
    } else {
        follow_cname(&fqdn).await
    };
    ChallengeInfo {
        fqdn,
        effective_fqdn,
        value,
        key_auth: key_auth.to_string(),
    }
}

/// `getChallengeFQDN(domain, true)`.
async fn follow_cname(fqdn: &str) -> String {
    let nameservers = recursive_nameservers();
    let mut fqdn = fqdn.to_string();
    for _ in 0..50 {
        let Ok(response) = dns_query(&fqdn, RecordType::CNAME, &nameservers, true).await else {
            break;
        };
        if response.metadata.response_code != ResponseCode::NoError {
            break;
        }
        let cname = update_domain_with_cname(&response, &fqdn);
        if cname == fqdn {
            break;
        }
        log::info!("Found CNAME entry for {fqdn:?}: {cname:?}");
        fqdn = cname;
    }
    fqdn
}

/// lego's propagation wait in `Challenge.Solve`: one polling interval first, then
/// `checkDNSPropagation` every interval until the record is on every authoritative
/// nameserver, or `propagation: time limit exceeded: last error: ...` after the timeout.
pub async fn wait_for_propagation(info: &ChallengeInfo, timing: &Timing) -> Result<(), String> {
    log::info!(
        "[{}] acme: Checking DNS record propagation. [nameservers={}]",
        info.effective_fqdn,
        recursive_nameservers().join(",")
    );
    tokio::time::sleep(timing.polling_interval).await;
    log::info!(
        "Wait for propagation [timeout: {:?}, interval: {:?}]",
        timing.propagation_timeout,
        timing.polling_interval
    );
    let deadline = Instant::now() + timing.propagation_timeout;
    let mut last_error: Option<String> = None;
    loop {
        if Instant::now() >= deadline {
            return Err(match last_error {
                Some(e) => format!("propagation: time limit exceeded: last error: {e}"),
                None => "propagation: time limit exceeded".to_string(),
            });
        }
        match check_dns_propagation(&info.effective_fqdn, &info.value).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                log::info!(
                    "[{}] acme: Waiting for DNS record propagation.",
                    info.effective_fqdn
                );
                last_error = Some(e);
            }
        }
        tokio::time::sleep(timing.polling_interval).await;
    }
}

// ---------------------------------------------------------------------------------------
// HTTP helpers

fn go_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

fn go_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        "powerpc64" => "ppc64",
        "loongarch64" => "loong64",
        other => other,
    }
}

/// `useragent.Get()`.
fn lego_user_agent() -> String {
    format!(
        "goacme-lego/{LEGO_VERSION} (release; {}; {})",
        go_os(),
        go_arch()
    )
}

/// `url.QueryEscape`.
fn go_query_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// `url.Values.Encode` (sorted by key, stable for repeated keys).
fn go_values_encode(values: &[(&str, String)]) -> String {
    let mut sorted: Vec<&(&str, String)> = values.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    sorted
        .iter()
        .map(|(k, v)| format!("{}={}", go_query_escape(k), go_query_escape(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// A path segment as Go's `URL.JoinPath` + `String()` writes it.
fn path_segment(segment: &str) -> String {
    let mut out = String::new();
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b'!'
            | b'$'
            | b'&'
            | b'\''
            | b'('
            | b')'
            | b'*'
            | b'+'
            | b','
            | b';'
            | b'='
            | b':'
            | b'@' => out.push(byte as char),
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// `url.JoinPath` on a base URL: the segments appended to its path.
fn join_url(base: &str, segments: &[&str]) -> String {
    let (base, query) = match base.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (base, None),
    };
    let mut url = base.trim_end_matches('/').to_string();
    for segment in segments {
        for part in segment.split('/').filter(|p| !p.is_empty()) {
            url.push('/');
            url.push_str(&path_segment(part));
        }
    }
    if let Some(query) = query {
        url.push('?');
        url.push_str(query);
    }
    url
}

/// The verb Go's `url.Error` prints (`Post "https://...": ...`).
fn go_op(method: &http::Method) -> String {
    let lower = method.as_str().to_ascii_lowercase();
    let mut chars = lower.chars();
    chars
        .next()
        .map(|c| c.to_ascii_uppercase().to_string() + chars.as_str())
        .unwrap_or_default()
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn sha256_hex(data: &[u8]) -> String {
    hex(aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, data).as_ref())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, key);
    aws_lc_rs::hmac::sign(&key, data).as_ref().to_vec()
}

struct Sent {
    status: u16,
    body: Vec<u8>,
}

impl Sent {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn trimmed(&self) -> String {
        self.text().trim().to_string()
    }
}

/// Sends a request; a transport failure is Go's `url.Error` text.
async fn send(
    method: http::Method,
    url: &str,
    headers: &[(&str, String)],
    body: Vec<u8>,
    timeout: Duration,
) -> Result<Sent, String> {
    let mut builder = http::Request::builder().method(method.clone()).uri(url);
    for (name, value) in headers {
        builder = builder.header(*name, value.as_str());
    }
    let request = builder
        .body(Bytes::from(body))
        .map_err(|e| format!("unable to create request: {e}"))?;
    let response = super::https::request(request, timeout)
        .await
        .map_err(|e| format!("{} \"{url}\": {e}", go_op(&method)))?;
    Ok(Sent {
        status: response.status,
        body: response.body,
    })
}

/// `errutils.NewHTTPDoError`.
fn http_do_error(e: String) -> String {
    format!("unable to communicate with the API server: error: {e}")
}

/// `errutils.NewUnexpectedStatusCodeError`.
fn unexpected_status(sent: &Sent) -> String {
    format!(
        "unexpected status code: [status code: {}] body: {}",
        sent.status,
        sent.trimmed()
    )
}

/// `errutils.NewUnmarshalError`.
fn unmarshal_error(sent: &Sent, e: impl std::fmt::Display) -> String {
    format!(
        "unable to unmarshal response: [status code: {}] body: {} error: {e}",
        sent.status,
        sent.trimmed()
    )
}

/// A JSON string or number as text (Go `json.Number` / string fields).
fn json_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Go's `json.Marshal` of a decoded object: keys sorted, compact.
fn go_json(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let mut out = serde_json::Map::new();
                for key in keys {
                    out.insert(key.clone(), sorted(&map[key]));
                }
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    sorted(value).to_string()
}

// ---------------------------------------------------------------------------------------
// cloudflare

#[derive(Clone)]
enum CloudflareAuth {
    Token(String),
    Key { email: String, key: String },
}

#[derive(Clone)]
struct CloudflareClient {
    base_url: String,
    auth: CloudflareAuth,
    timeout: Duration,
}

impl CloudflareClient {
    /// `internal.NewClient`.
    fn new(
        base_url: &str,
        auth: CloudflareAuth,
        timeout: Duration,
    ) -> Result<CloudflareClient, String> {
        let base_url = if base_url.is_empty() {
            "https://api.cloudflare.com/client/v4".to_string()
        } else {
            url::Url::parse(base_url).map_err(|e| format!("parse {base_url:?}: {e}"))?;
            base_url.to_string()
        };
        if let CloudflareAuth::Key { email, key } = &auth {
            if email.is_empty() && key.is_empty() {
                return Err(
                    "invalid credentials: authEmail, authKey or authToken must be set".to_string(),
                );
            }
            if email.is_empty() || key.is_empty() {
                return Err(
                    "invalid credentials: authEmail and authKey must be set together".to_string(),
                );
            }
        }
        Ok(CloudflareClient {
            base_url,
            auth,
            timeout,
        })
    }

    async fn call(
        &self,
        method: http::Method,
        url: String,
        payload: Option<Value>,
    ) -> Result<Sent, String> {
        let mut headers = vec![("Accept", "application/json".to_string())];
        let body = match payload {
            Some(payload) => {
                headers.push(("Content-Type", "application/json".to_string()));
                // json.Encoder ends the document with a newline.
                format!("{payload}\n").into_bytes()
            }
            None => Vec::new(),
        };
        match &self.auth {
            CloudflareAuth::Token(token) => {
                headers.push(("Authorization", format!("Bearer {token}")))
            }
            CloudflareAuth::Key { email, key } => {
                headers.push(("X-Auth-Email", email.clone()));
                headers.push(("X-Auth-Key", key.clone()));
            }
        }
        headers.push(("User-Agent", lego_user_agent()));
        let sent = send(method, &url, &headers, body, self.timeout)
            .await
            .map_err(http_do_error)?;
        if sent.status / 100 != 2 {
            return Err(cloudflare_error(&sent));
        }
        Ok(sent)
    }

    async fn result(
        &self,
        method: http::Method,
        url: String,
        payload: Option<Value>,
    ) -> Result<Value, String> {
        let sent = self.call(method, url, payload).await?;
        let response: Value =
            serde_json::from_slice(&sent.body).map_err(|e| unmarshal_error(&sent, e))?;
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn zones_by_name(&self, name: &str) -> Result<Vec<Value>, String> {
        let url = format!(
            "{}?{}",
            join_url(&self.base_url, &["zones"]),
            go_values_encode(&[("name", name.to_string()), ("per_page", "50".to_string())])
        );
        match self.result(http::Method::GET, url, None).await? {
            Value::Array(zones) => Ok(zones),
            _ => Ok(Vec::new()),
        }
    }

    async fn create_dns_record(&self, zone_id: &str, record: Value) -> Result<String, String> {
        let url = join_url(&self.base_url, &["zones", zone_id, "dns_records"]);
        let result = self.result(http::Method::POST, url, Some(record)).await?;
        Ok(json_text(result.get("id")))
    }

    async fn delete_dns_record(&self, zone_id: &str, record_id: &str) -> Result<(), String> {
        let url = join_url(
            &self.base_url,
            &["zones", zone_id, "dns_records", record_id],
        );
        self.call(http::Method::DELETE, url, None).await.map(drop)
    }
}

/// `internal.parseError`.
fn cloudflare_error(sent: &Sent) -> String {
    let Ok(Value::Object(response)) = serde_json::from_slice::<Value>(&sent.body) else {
        return unexpected_status(sent);
    };
    let mut text = String::new();
    if let Some(Value::Array(errors)) = response.get("errors") {
        for item in errors {
            let _ = write!(
                text,
                "{}: {}",
                item.get("code").and_then(Value::as_i64).unwrap_or(0),
                item.get("message").and_then(Value::as_str).unwrap_or("")
            );
            if let Some(Value::Array(chain)) = item.get("error_chain") {
                for link in chain {
                    let _ = write!(
                        text,
                        "; {}: {}",
                        link.get("code").and_then(Value::as_i64).unwrap_or(0),
                        link.get("message").and_then(Value::as_str).unwrap_or("")
                    );
                }
            }
        }
    }
    format!("[status code {}] {text}", sent.status)
}

/// lego `providers/dns/cloudflare`.
struct Cloudflare {
    edit: CloudflareClient,
    read: CloudflareClient,
    ttl: i64,
    timing: Timing,
    zones: Mutex<HashMap<String, String>>,
    record_ids: Mutex<HashMap<String, String>>,
}

impl Cloudflare {
    fn from_env(env: Env) -> Result<Cloudflare, String> {
        fn alt(name: &str) -> String {
            name.replace("CLOUDFLARE_", "CF_")
        }
        let (email, key, token, zone_token) = match env_get_with_fallback(
            env,
            &[
                &["CLOUDFLARE_EMAIL", "CF_API_EMAIL"],
                &["CLOUDFLARE_API_KEY", "CF_API_KEY"],
            ],
        ) {
            Ok(values) => (
                values["CLOUDFLARE_EMAIL"].clone(),
                values["CLOUDFLARE_API_KEY"].clone(),
                String::new(),
                String::new(),
            ),
            Err(err) => match env_get_with_fallback(
                env,
                &[
                    &["CLOUDFLARE_DNS_API_TOKEN", "CF_DNS_API_TOKEN"],
                    &[
                        "CLOUDFLARE_ZONE_API_TOKEN",
                        "CF_ZONE_API_TOKEN",
                        "CLOUDFLARE_DNS_API_TOKEN",
                        "CF_DNS_API_TOKEN",
                    ],
                ],
            ) {
                Ok(values) => (
                    String::new(),
                    String::new(),
                    values["CLOUDFLARE_DNS_API_TOKEN"].clone(),
                    values["CLOUDFLARE_ZONE_API_TOKEN"].clone(),
                ),
                Err(err_token) => return Err(format!("cloudflare: {err} or {err_token}")),
            },
        };
        let one = |main: &str, default: Duration| {
            get_one_with_fallback(env, main, default, parse_second, &[&alt(main)])
        };
        let ttl = get_one_with_fallback(env, "CLOUDFLARE_TTL", 120, parse_int, &["CF_TTL"]);
        let timing = Timing {
            propagation_timeout: one("CLOUDFLARE_PROPAGATION_TIMEOUT", Duration::from_secs(120)),
            polling_interval: one("CLOUDFLARE_POLLING_INTERVAL", DEFAULT_POLLING_INTERVAL),
        };
        let http_timeout = one("CLOUDFLARE_HTTP_TIMEOUT", Duration::from_secs(30));
        let base_url = get_or_file(env, "CLOUDFLARE_BASE_URL");
        if ttl < 120 {
            return Err(format!(
                "cloudflare: invalid TTL, TTL ({ttl}) must be greater than 120"
            ));
        }
        let client = |auth| {
            CloudflareClient::new(&base_url, auth, http_timeout)
                .map_err(|e| format!("cloudflare: {e}"))
        };
        let (edit, read) = if token.is_empty() {
            let client = client(CloudflareAuth::Key { email, key })?;
            (client.clone(), client)
        } else if zone_token.is_empty() || zone_token == token {
            let client = client(CloudflareAuth::Token(token))?;
            (client.clone(), client)
        } else {
            (
                client(CloudflareAuth::Token(token))?,
                client(CloudflareAuth::Token(zone_token))?,
            )
        };
        Ok(Cloudflare {
            edit,
            read,
            ttl,
            timing,
            zones: Mutex::new(HashMap::new()),
            record_ids: Mutex::new(HashMap::new()),
        })
    }

    async fn zone_id_by_name(&self, fqdn: &str) -> Result<String, String> {
        if let Some(id) = self.zones.lock().get(fqdn).filter(|id| !id.is_empty()) {
            return Ok(id.clone());
        }
        let zones = self.read.zones_by_name(un_fqdn(fqdn)).await?;
        let id = match zones.as_slice() {
            [] => return Err("zone could not be found".to_string()),
            [zone] => json_text(zone.get("id")),
            _ => return Err("ambiguous zone name; an account ID might help".to_string()),
        };
        self.zones.lock().insert(fqdn.to_string(), id.clone());
        Ok(id)
    }

    async fn zone_of(&self, domain: &str, info: &ChallengeInfo) -> Result<String, String> {
        let zone = find_zone_by_fqdn(&info.effective_fqdn)
            .await
            .map_err(|e| format!("cloudflare: could not find zone for domain {domain:?}: {e}"))?;
        self.zone_id_by_name(&zone)
            .await
            .map_err(|e| format!("cloudflare: failed to find zone {zone}: {e}"))
    }
}

impl Provider for Cloudflare {
    fn timing(&self) -> Timing {
        self.timing
    }

    fn present<'a>(
        &'a self,
        domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let zone_id = self.zone_of(domain, info).await?;
            let record = json!({
                "name": un_fqdn(&info.effective_fqdn),
                "ttl": self.ttl,
                "type": "TXT",
                "content": format!("\"{}\"", info.value),
            });
            let id = self
                .edit
                .create_dns_record(&zone_id, record)
                .await
                .map_err(|e| format!("cloudflare: failed to create TXT record: {e}"))?;
            self.record_ids
                .lock()
                .insert(info.token().to_string(), id.clone());
            log::info!("cloudflare: new record for {domain}, ID {id}");
            Ok(())
        })
    }

    fn cleanup<'a>(
        &'a self,
        domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let zone_id = self.zone_of(domain, info).await?;
            let Some(record_id) = self.record_ids.lock().get(info.token()).cloned() else {
                return Err(format!(
                    "cloudflare: unknown record ID for '{}'",
                    info.effective_fqdn
                ));
            };
            if let Err(e) = self.edit.delete_dns_record(&zone_id, &record_id).await {
                log::warn!("cloudflare: failed to delete TXT record: {e}");
            }
            self.record_ids.lock().remove(info.token());
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------------------
// alidns (Alibaba Cloud DNS, OpenAPI with ACS3-HMAC-SHA256 signatures)

/// `openapiutil.getCanonicalQueryString`.
fn acs3_canonical_query(query: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = query.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut canonical = String::new();
    for (key, value) in sorted {
        if value.is_empty() {
            let _ = write!(canonical, "&{key}=");
        } else {
            let _ = write!(canonical, "&{key}={}", go_query_escape(value));
        }
    }
    canonical
        .replace('+', "%20")
        .replace('*', "%2A")
        .replace("%7E", "~")
        .trim_start_matches('&')
        .to_string()
}

/// `openapiutil.GetAuthorization` for ACS3-HMAC-SHA256.
fn acs3_authorization(
    method: &str,
    pathname: &str,
    query: &[(String, String)],
    headers: &[(String, String)],
    payload_hash: &str,
    access_key_id: &str,
    access_key_secret: &str,
) -> String {
    let uri = if pathname.is_empty() { "/" } else { pathname }
        .replace('+', "%20")
        .replace('*', "%2A")
        .replace("%7E", "~");
    let mut signed: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
        .filter(|(k, _)| k.starts_with("x-acs-") || k == "host" || k == "content-type")
        .collect();
    signed.sort();
    let canonical_headers: String = signed.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed_headers = signed
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_request = format!(
        "{method}\n{uri}\n{}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        acs3_canonical_query(query)
    );
    let string_to_sign = format!(
        "ACS3-HMAC-SHA256\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let signature = hex(&hmac_sha256(
        access_key_secret.as_bytes(),
        string_to_sign.as_bytes(),
    ));
    format!(
        "ACS3-HMAC-SHA256 Credential={access_key_id},SignedHeaders={signed_headers},Signature={signature}"
    )
}

struct AliCredentials {
    access_key_id: String,
    access_key_secret: String,
    security_token: String,
    provider_name: &'static str,
}

enum AliAuth {
    Static {
        access_key_id: String,
        access_key_secret: String,
        security_token: String,
    },
    /// credentials-go `ecs_ram_role`.
    RamRole {
        role: String,
        disable_imds_v1: bool,
        cached: Mutex<Option<(AliCredentials, i64)>>,
    },
}

/// lego `providers/dns/alidns`.
struct AliDns {
    auth: AliAuth,
    /// `alidns.aliyuncs.com` (the SDK's "central" endpoint, whatever the region).
    endpoint: String,
    scheme: &'static str,
    metadata_base: String,
    ttl: i64,
    line: String,
    timing: Timing,
    http_timeout: Duration,
}

const ALIDNS_ENDPOINT: &str = "alidns.aliyuncs.com";

impl AliDns {
    fn from_env(env: Env) -> Result<AliDns, String> {
        let ttl = get_or_default_int(env, "ALICLOUD_TTL", 600);
        let timing = timing_from(env, "ALICLOUD_");
        let http_timeout =
            get_or_default_second(env, "ALICLOUD_HTTP_TIMEOUT", Duration::from_secs(10));
        // ALICLOUD_REGION_ID only selects the endpoint, and alidns has one ("central").
        let _region = get_or_file(env, "ALICLOUD_REGION_ID");
        let line = get_or_file(env, "ALICLOUD_LINE");
        let auth = if let Ok(values) = env_get(env, &["ALICLOUD_RAM_ROLE"]) {
            let process = |name: &str| env(name).unwrap_or_default().to_ascii_lowercase();
            if process("ALIBABA_CLOUD_ECS_METADATA_DISABLED") == "true" {
                return Err("alicloud: new credential: IMDS credentials is disabled".to_string());
            }
            AliAuth::RamRole {
                role: values["ALICLOUD_RAM_ROLE"].clone(),
                disable_imds_v1: process("ALIBABA_CLOUD_IMDSV1_DISABLED") == "true",
                cached: Mutex::new(None),
            }
        } else {
            let values = env_get(env, &["ALICLOUD_ACCESS_KEY", "ALICLOUD_SECRET_KEY"])
                .map_err(|e| format!("alicloud: {e}"))?;
            AliAuth::Static {
                access_key_id: values["ALICLOUD_ACCESS_KEY"].clone(),
                access_key_secret: values["ALICLOUD_SECRET_KEY"].clone(),
                security_token: get_or_file(env, "ALICLOUD_SECURITY_TOKEN"),
            }
        };
        Ok(AliDns {
            auth,
            endpoint: ALIDNS_ENDPOINT.to_string(),
            scheme: "https",
            metadata_base: "http://100.100.100.200".to_string(),
            ttl,
            line,
            timing,
            http_timeout,
        })
    }

    async fn credentials(&self) -> Result<AliCredentials, String> {
        match &self.auth {
            AliAuth::Static {
                access_key_id,
                access_key_secret,
                security_token,
            } => Ok(AliCredentials {
                access_key_id: access_key_id.clone(),
                access_key_secret: access_key_secret.clone(),
                security_token: security_token.clone(),
                provider_name: if security_token.is_empty() {
                    "static_ak"
                } else {
                    "static_sts"
                },
            }),
            AliAuth::RamRole {
                role,
                disable_imds_v1,
                cached,
            } => {
                if let Some((credentials, expires)) = &*cached.lock()
                    && expires - chrono::Utc::now().timestamp() > 180
                {
                    return Ok(AliCredentials {
                        access_key_id: credentials.access_key_id.clone(),
                        access_key_secret: credentials.access_key_secret.clone(),
                        security_token: credentials.security_token.clone(),
                        provider_name: "ecs_ram_role",
                    });
                }
                let (credentials, expires) =
                    self.ram_role_credentials(role, *disable_imds_v1).await?;
                let copy = AliCredentials {
                    access_key_id: credentials.access_key_id.clone(),
                    access_key_secret: credentials.access_key_secret.clone(),
                    security_token: credentials.security_token.clone(),
                    provider_name: "ecs_ram_role",
                };
                *cached.lock() = Some((credentials, expires));
                Ok(copy)
            }
        }
    }

    /// credentials-go `ECSRAMRoleCredentialsProvider.getCredentials` (IMDSv2 token when
    /// the metadata service gives one).
    async fn ram_role_credentials(
        &self,
        role: &str,
        disable_imds_v1: bool,
    ) -> Result<(AliCredentials, i64), String> {
        let timeout = Duration::from_secs(2);
        let mut headers = Vec::new();
        let token_url = format!("{}/latest/api/token", self.metadata_base);
        match send(
            http::Method::PUT,
            &token_url,
            &[(
                "X-aliyun-ecs-metadata-token-ttl-seconds",
                "21600".to_string(),
            )],
            Vec::new(),
            timeout,
        )
        .await
        {
            Ok(sent) if sent.status == 200 => {
                headers.push(("x-aliyun-ecs-metadata-token", sent.text()));
            }
            Ok(sent) if disable_imds_v1 => {
                return Err(format!(
                    "refresh Ecs sts token err, httpStatus: {}, message = {}",
                    sent.status,
                    sent.text()
                ));
            }
            Err(e) if disable_imds_v1 => {
                return Err(format!("get metadata token failed: {e}"));
            }
            _ => {}
        }
        let url = format!(
            "{}/latest/meta-data/ram/security-credentials/{role}",
            self.metadata_base
        );
        let sent = send(http::Method::GET, &url, &headers, Vec::new(), timeout)
            .await
            .map_err(|e| format!("refresh Ecs sts token err: {e}"))?;
        if sent.status != 200 {
            return Err(format!(
                "refresh Ecs sts token err, httpStatus: {}, message = {}",
                sent.status,
                sent.text()
            ));
        }
        let data: Value = serde_json::from_slice(&sent.body)
            .map_err(|e| format!("refresh Ecs sts token err, json.Unmarshal fail: {e}"))?;
        let field = |name: &str| data.get(name).and_then(Value::as_str).map(str::to_string);
        let (Some(access_key_id), Some(access_key_secret), Some(security_token)) = (
            field("AccessKeyId"),
            field("AccessKeySecret"),
            field("SecurityToken"),
        ) else {
            return Err("refresh Ecs sts token err, fail to get credentials".to_string());
        };
        if field("Code").as_deref() != Some("Success") {
            return Err("refresh Ecs sts token err, Code is not Success".to_string());
        }
        let expiration = field("Expiration").unwrap_or_default();
        let expires = chrono::NaiveDateTime::parse_from_str(&expiration, "%Y-%m-%dT%H:%M:%SZ")
            .map_err(|e| format!("parsing time {expiration:?}: {e}"))?
            .and_utc()
            .timestamp();
        Ok((
            AliCredentials {
                access_key_id,
                access_key_secret,
                security_token,
                provider_name: "ecs_ram_role",
            },
            expires,
        ))
    }

    /// One OpenAPI call (`Client.DoRequest`, RPC style, POST with the parameters in the
    /// query and an empty body).
    async fn call(&self, action: &str, query: Vec<(String, String)>) -> Result<Value, String> {
        let credentials = self.credentials().await?;
        let date = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let nonce = hex(&rand::random::<[u8; 16]>());
        let mut user_agent = format!(
            "AlibabaCloud ({}; {}) Golang/1.25 Core/0.01 TeaDSL/2",
            go_os(),
            go_arch()
        );
        if let Some(extra) = super::acme_env::non_empty("ALIBABA_CLOUD_USER_AGENT") {
            user_agent = format!("{user_agent} {extra}");
        }
        let (headers, authorization) =
            alidns_signed_headers(&self.endpoint, action, &date, &nonce, &query, &credentials);
        let url = format!(
            "{}://{}/?{}",
            self.scheme,
            self.endpoint,
            acs3_canonical_query(&query)
        );
        let mut all: Vec<(&str, String)> = headers
            .iter()
            .filter(|(k, _)| k != "host")
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        all.push(("user-agent", user_agent));
        all.push(("Authorization", authorization));
        let sent = send(
            http::Method::POST,
            &url,
            &all,
            Vec::new(),
            self.http_timeout + Duration::from_secs(5),
        )
        .await?;
        let body: Result<Value, _> = serde_json::from_slice(&sent.body);
        if (400..600).contains(&sent.status) {
            let data = body.map_err(|e| e.to_string())?;
            let pick = |a: &str, b: &str| {
                json_text(data.get(a).filter(|v| !v.is_null()).or_else(|| data.get(b)))
            };
            return Err(format!(
                "SDKError:\n   StatusCode: {}\n   Code: {}\n   Message: code: {}, {} request id: {}\n   Data: {}\n",
                sent.status,
                pick("Code", "code"),
                sent.status,
                pick("Message", "message"),
                pick("RequestId", "requestId"),
                go_json(&data)
            ));
        }
        body.map_err(|e| e.to_string())
    }

    /// `getHostedZone`: the zone's name as AliDNS has it.
    async fn hosted_zone(&self, fqdn: &str) -> Result<String, String> {
        let mut domains = Vec::new();
        let mut page: i64 = 1;
        loop {
            let response = self
                .call(
                    "DescribeDomains",
                    vec![("PageNumber".into(), page.to_string())],
                )
                .await
                .map_err(|e| format!("API call failed: {e}"))?;
            if let Some(Value::Array(list)) = response.pointer("/Domains/Domain") {
                domains.extend(list.iter().cloned());
            }
            let number = |name: &str| response.get(name).and_then(Value::as_i64).unwrap_or(0);
            if number("PageNumber") * number("PageSize") >= number("TotalCount") {
                break;
            }
            page += 1;
        }
        let zone = find_zone_by_fqdn(fqdn)
            .await
            .map_err(|e| format!("could not find zone: {e}"))?;
        let wanted = un_fqdn(&zone);
        let hosted = domains.iter().rev().find(|d| {
            json_text(d.get("DomainName")) == wanted || json_text(d.get("PunyCode")) == wanted
        });
        match hosted {
            Some(d) if !json_text(d.get("DomainId")).is_empty() => {
                Ok(json_text(d.get("DomainName")))
            }
            _ => Err(format!("zone {zone} not found in AliDNS for domain {fqdn}")),
        }
    }

    /// `findTxtRecords`: the record IDs.
    async fn find_txt_records(&self, fqdn: &str) -> Result<Vec<String>, String> {
        let zone = self.hosted_zone(fqdn).await?;
        let response = self
            .call(
                "DescribeDomainRecords",
                vec![
                    ("DomainName".into(), zone.clone()),
                    ("PageSize".into(), "500".into()),
                ],
            )
            .await
            .map_err(|e| format!("API call has failed: {e}"))?;
        let name = extract_record_name(fqdn, &zone)?;
        let records = match response.pointer("/DomainRecords/Record") {
            Some(Value::Array(records)) => records.clone(),
            _ => Vec::new(),
        };
        Ok(records
            .iter()
            .filter(|r| json_text(r.get("RR")) == name && json_text(r.get("Type")) == "TXT")
            .map(|r| json_text(r.get("RecordId")))
            .collect())
    }
}

/// The headers `DoRequest` signs, and the Authorization header.
fn alidns_signed_headers(
    endpoint: &str,
    action: &str,
    date: &str,
    nonce: &str,
    query: &[(String, String)],
    credentials: &AliCredentials,
) -> (Vec<(String, String)>, String) {
    let empty_payload = sha256_hex(b"");
    let mut headers = vec![
        ("host".to_string(), endpoint.to_string()),
        ("x-acs-version".to_string(), "2015-01-09".to_string()),
        ("x-acs-action".to_string(), action.to_string()),
        ("x-acs-date".to_string(), date.to_string()),
        ("x-acs-signature-nonce".to_string(), nonce.to_string()),
        ("accept".to_string(), "application/json".to_string()),
        ("x-acs-content-sha256".to_string(), empty_payload.clone()),
        (
            "x-acs-credentials-provider".to_string(),
            credentials.provider_name.to_string(),
        ),
    ];
    if !credentials.security_token.is_empty() {
        headers.push((
            "x-acs-accesskey-id".to_string(),
            credentials.access_key_id.clone(),
        ));
        headers.push((
            "x-acs-security-token".to_string(),
            credentials.security_token.clone(),
        ));
    }
    let authorization = acs3_authorization(
        "POST",
        "/",
        query,
        &headers,
        &empty_payload,
        &credentials.access_key_id,
        &credentials.access_key_secret,
    );
    (headers, authorization)
}

impl Provider for AliDns {
    fn timing(&self) -> Timing {
        self.timing
    }

    fn present<'a>(
        &'a self,
        _domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let zone = self
                .hosted_zone(&info.effective_fqdn)
                .await
                .map_err(|e| format!("alicloud: {e}"))?;
            let rr = extract_record_name(&info.effective_fqdn, &zone)?;
            let mut query = vec![
                ("DomainName".to_string(), zone),
                ("RR".to_string(), rr),
                ("TTL".to_string(), self.ttl.to_string()),
                ("Type".to_string(), "TXT".to_string()),
                ("Value".to_string(), info.value.clone()),
            ];
            if !self.line.is_empty() {
                query.push(("Line".to_string(), self.line.clone()));
            }
            self.call("AddDomainRecord", query)
                .await
                .map_err(|e| format!("alicloud: API call failed: {e}"))?;
            Ok(())
        })
    }

    fn cleanup<'a>(
        &'a self,
        _domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let records = self
                .find_txt_records(&info.effective_fqdn)
                .await
                .map_err(|e| format!("alicloud: {e}"))?;
            self.hosted_zone(&info.effective_fqdn)
                .await
                .map_err(|e| format!("alicloud: {e}"))?;
            for record_id in records {
                self.call("DeleteDomainRecord", vec![("RecordId".into(), record_id)])
                    .await
                    .map_err(|e| format!("alicloud: {e}"))?;
            }
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------------------
// dnspod (legacy dnsapi.cn, nrdcg/dnspod-go)

/// lego `providers/dns/dnspod`.
struct DnsPod {
    login_token: String,
    ttl: i64,
    timing: Timing,
    http_timeout: Duration,
    base_url: String,
}

impl DnsPod {
    fn from_env(env: Env) -> Result<DnsPod, String> {
        let values = env_get(env, &["DNSPOD_API_KEY"]).map_err(|e| format!("dnspod: {e}"))?;
        Ok(DnsPod {
            login_token: values["DNSPOD_API_KEY"].clone(),
            ttl: get_or_default_int(env, "DNSPOD_TTL", 600),
            timing: timing_from(env, "DNSPOD_"),
            http_timeout: get_or_default_second(
                env,
                "DNSPOD_HTTP_TIMEOUT",
                Duration::from_secs(30),
            ),
            base_url: "https://dnsapi.cn/".to_string(),
        })
    }

    /// `Client.post` + the `Status.Code != "1"` check every call lego uses makes.
    async fn post(&self, path: &str, params: &[(&str, String)]) -> Result<Value, String> {
        let mut payload = vec![
            ("login_token", self.login_token.clone()),
            ("format", "json".to_string()),
        ];
        payload.extend(params.iter().cloned());
        let url = format!("{}{path}", self.base_url);
        let headers = [
            (
                "Content-Type",
                "application/x-www-form-urlencoded".to_string(),
            ),
            ("Accept", "application/json".to_string()),
            ("User-Agent", "dnspod-go/0.4".to_string()),
        ];
        let sent = send(
            http::Method::POST,
            &url,
            &headers,
            go_values_encode(&payload).into_bytes(),
            self.http_timeout,
        )
        .await?;
        if !(200..=299).contains(&sent.status) {
            let error: Value = serde_json::from_slice(&sent.body).map_err(|e| e.to_string())?;
            return Err(format!(
                "POST {url}: {} {}",
                sent.status,
                json_text(error.get("message"))
            ));
        }
        let response: Value = serde_json::from_slice(&sent.body).map_err(|e| e.to_string())?;
        if json_text(response.pointer("/status/code")) != "1" {
            return Err(format!(
                "could not get domains: {}",
                json_text(response.pointer("/status/message"))
            ));
        }
        Ok(response)
    }

    /// `getHostedZone`: (ID, name).
    async fn hosted_zone(&self, fqdn: &str) -> Result<(String, String), String> {
        let response = self
            .post("Domain.List", &[])
            .await
            .map_err(|e| format!("API call failed: {e}"))?;
        let zone = find_zone_by_fqdn(fqdn)
            .await
            .map_err(|e| format!("could not find zone: {e}"))?;
        let domains = match response.get("domains") {
            Some(Value::Array(domains)) => domains.clone(),
            _ => Vec::new(),
        };
        let hosted = domains
            .iter()
            .rev()
            .find(|d| json_text(d.get("name")) == un_fqdn(&zone));
        let id = hosted.map(|d| json_text(d.get("id"))).unwrap_or_default();
        if id.is_empty() || id == "0" {
            return Err(format!("zone {zone} not found for domain {fqdn}"));
        }
        Ok((id, json_text(hosted.and_then(|d| d.get("name")))))
    }
}

impl Provider for DnsPod {
    fn timing(&self) -> Timing {
        self.timing
    }

    fn present<'a>(
        &'a self,
        _domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let (zone_id, zone_name) = self.hosted_zone(&info.effective_fqdn).await?;
            let sub_domain = extract_sub_domain(&info.effective_fqdn, &zone_name)?;
            self.post(
                "Record.Create",
                &[
                    ("domain_id", zone_id),
                    ("sub_domain", sub_domain),
                    ("record_type", "TXT".to_string()),
                    ("record_line", "默认".to_string()),
                    ("value", info.value.clone()),
                    ("ttl", self.ttl.to_string()),
                ],
            )
            .await
            .map_err(|e| format!("API call failed: {e}"))?;
            Ok(())
        })
    }

    fn cleanup<'a>(
        &'a self,
        _domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let (zone_id, zone_name) = self.hosted_zone(&info.effective_fqdn).await?;
            let sub_domain = extract_sub_domain(&info.effective_fqdn, &zone_name)?;
            let response = self
                .post(
                    "Record.List",
                    &[
                        ("domain_id", zone_id.clone()),
                        ("sub_domain", sub_domain.clone()),
                    ],
                )
                .await
                .map_err(|e| format!("API call has failed: {e}"))?;
            let records = match response.get("records") {
                Some(Value::Array(records)) => records.clone(),
                _ => Vec::new(),
            };
            for record in records
                .iter()
                .filter(|r| json_text(r.get("name")) == sub_domain)
            {
                self.post(
                    "Record.Remove",
                    &[
                        ("domain_id", zone_id.clone()),
                        ("record_id", json_text(record.get("id"))),
                    ],
                )
                .await?;
            }
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------------------
// tencentcloud (DNSPod API 2021-03-23, TC3-HMAC-SHA256 signatures)

/// The Authorization header of `sendWithSignatureV3` (POST, JSON body).
fn tc3_authorization(
    secret_id: &str,
    secret_key: &str,
    service: &str,
    host: &str,
    timestamp: i64,
    payload: &str,
) -> String {
    let canonical_request = format!(
        "POST\n/\n\ncontent-type:application/json\nhost:{host}\n\ncontent-type;host\n{}",
        sha256_hex(payload.as_bytes())
    );
    let date = chrono::DateTime::from_timestamp(timestamp, 0)
        .unwrap_or_default()
        .format("%Y-%m-%d")
        .to_string();
    let scope = format!("{date}/{service}/tc3_request");
    let string_to_sign = format!(
        "TC3-HMAC-SHA256\n{timestamp}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let secret_date = hmac_sha256(format!("TC3{secret_key}").as_bytes(), date.as_bytes());
    let secret_service = hmac_sha256(&secret_date, service.as_bytes());
    let secret_signing = hmac_sha256(&secret_service, b"tc3_request");
    let signature = hex(&hmac_sha256(&secret_signing, string_to_sign.as_bytes()));
    format!(
        "TC3-HMAC-SHA256 Credential={secret_id}/{scope}, SignedHeaders=content-type;host, Signature={signature}"
    )
}

/// The headers of one `sendWithSignatureV3` request (Host excluded: the URL carries it).
#[allow(clippy::too_many_arguments)]
fn tencent_headers(
    host: &str,
    action: &str,
    timestamp: i64,
    region: &str,
    secret_id: &str,
    secret_key: &str,
    token: &str,
    payload: &str,
) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("X-TC-Action", action.to_string()),
        ("X-TC-Version", "2021-03-23".to_string()),
        ("X-TC-Timestamp", timestamp.to_string()),
        ("X-TC-RequestClient", "SDK_GO_1.3.83".to_string()),
        ("X-TC-Language", "zh-CN".to_string()),
    ];
    if !region.is_empty() {
        headers.push(("X-TC-Region", region.to_string()));
    }
    if !token.is_empty() {
        headers.push(("X-TC-Token", token.to_string()));
    }
    headers.push(("Content-Type", "application/json".to_string()));
    headers.push((
        "Authorization",
        tc3_authorization(secret_id, secret_key, "dnspod", host, timestamp, payload),
    ));
    headers
}

/// `errors.TencentCloudSDKError`.
fn tencent_error(code: &str, message: &str, request_id: &str) -> String {
    if request_id.is_empty() {
        format!("[TencentCloudSDKError] Code={code}, Message={message}")
    } else {
        format!("[TencentCloudSDKError] Code={code}, Message={message}, RequestId={request_id}")
    }
}

/// lego `providers/dns/tencentcloud`.
struct TencentCloud {
    secret_id: String,
    secret_key: String,
    session_token: String,
    region: String,
    ttl: i64,
    timing: Timing,
    http_timeout: Duration,
    endpoint: String,
    scheme: &'static str,
}

/// A failed call: the SDK error code (for `ResourceNotFound.NoDataOfRecord`) and its text.
struct TencentFailure {
    code: String,
    text: String,
}

impl TencentCloud {
    fn from_env(env: Env) -> Result<TencentCloud, String> {
        let values = env_get(env, &["TENCENTCLOUD_SECRET_ID", "TENCENTCLOUD_SECRET_KEY"])
            .map_err(|e| format!("tencentcloud: {e}"))?;
        let http_timeout =
            get_or_default_second(env, "TENCENTCLOUD_HTTP_TIMEOUT", Duration::from_secs(30));
        Ok(TencentCloud {
            secret_id: values["TENCENTCLOUD_SECRET_ID"].clone(),
            secret_key: values["TENCENTCLOUD_SECRET_KEY"].clone(),
            session_token: get_or_file(env, "TENCENTCLOUD_SESSION_TOKEN"),
            region: get_or_file(env, "TENCENTCLOUD_REGION"),
            ttl: get_or_default_int(env, "TENCENTCLOUD_TTL", 600),
            timing: timing_from(env, "TENCENTCLOUD_"),
            // ReqTimeout is whole seconds (rounded).
            http_timeout: Duration::from_secs(http_timeout.as_secs_f64().round() as u64),
            endpoint: "dnspod.tencentcloudapi.com".to_string(),
            scheme: "https",
        })
    }

    async fn call(&self, action: &str, payload: Value) -> Result<Value, TencentFailure> {
        let failure = |code: &str, text: String| TencentFailure {
            code: code.to_string(),
            text,
        };
        let payload = payload.to_string();
        let timestamp = chrono::Utc::now().timestamp();
        let headers = tencent_headers(
            &self.endpoint,
            action,
            timestamp,
            &self.region,
            &self.secret_id,
            &self.secret_key,
            &self.session_token,
            &payload,
        );
        let url = format!("{}://{}/", self.scheme, self.endpoint);
        let sent = send(
            http::Method::POST,
            &url,
            &headers,
            payload.into_bytes(),
            self.http_timeout,
        )
        .await
        .map_err(|e| failure("", e))?;
        let parse_error = |e: serde_json::Error| {
            let code = "ClientError.ParseJsonError";
            let message = format!("Fail to parse json content: {}, because: {e}", sent.text());
            failure(code, tencent_error(code, &message, ""))
        };
        let body: Value = serde_json::from_slice(&sent.body).map_err(parse_error)?;
        let code = json_text(body.pointer("/Response/Error/Code"));
        if !code.is_empty() {
            let message = json_text(body.pointer("/Response/Error/Message"));
            let request_id = json_text(body.pointer("/Response/RequestId"));
            return Err(failure(&code, tencent_error(&code, &message, &request_id)));
        }
        if body.get("code").and_then(Value::as_i64).unwrap_or(0) != 0 {
            let code = json_text(body.get("codeDesc"));
            let message = json_text(body.get("message"));
            return Err(failure(&code, tencent_error(&code, &message, "")));
        }
        if sent.status != 200 {
            let code = "ClientError.HttpStatusCodeError";
            let reason = http::StatusCode::from_u16(sent.status)
                .ok()
                .and_then(|s| s.canonical_reason())
                .unwrap_or("");
            let message = format!(
                "Request fail with http status code: {} {reason}, with body: {}",
                sent.status,
                sent.text()
            );
            return Err(failure(code, tencent_error(code, &message, "")));
        }
        Ok(body.get("Response").cloned().unwrap_or(Value::Null))
    }

    /// `getHostedZone`: the `DomainListItem`.
    async fn hosted_zone(&self, fqdn: &str) -> Result<Value, String> {
        let mut domains: Vec<Value> = Vec::new();
        let mut request = serde_json::Map::new();
        loop {
            let response = self
                .call("DescribeDomainList", Value::Object(request.clone()))
                .await
                .map_err(|e| format!("API call failed: {}", e.text))?;
            if let Some(Value::Array(list)) = response.get("DomainList") {
                domains.extend(list.iter().cloned());
            }
            let total = response
                .pointer("/DomainCountInfo/AllTotal")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if domains.len() as u64 >= total {
                break;
            }
            request.insert("Offset".to_string(), json!(domains.len()));
        }
        let zone = find_zone_by_fqdn(fqdn)
            .await
            .map_err(|e| format!("could not find zone: {e}"))?;
        let wanted = un_fqdn(&zone);
        domains
            .iter()
            .rev()
            .find(|d| json_text(d.get("Name")) == wanted || json_text(d.get("Punycode")) == wanted)
            .cloned()
            .ok_or_else(|| format!("zone {zone} not found in dnspod for domain {fqdn}"))
    }
}

/// `Domain` and `DomainId` of a request, as the zone item has them.
fn zone_fields(zone: &Value) -> serde_json::Map<String, Value> {
    let mut fields = serde_json::Map::new();
    if let Some(name) = zone.get("Name").filter(|v| !v.is_null()) {
        fields.insert("Domain".to_string(), name.clone());
    }
    fields
}

impl Provider for TencentCloud {
    fn timing(&self) -> Timing {
        self.timing
    }

    fn present<'a>(
        &'a self,
        _domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let zone = self
                .hosted_zone(&info.effective_fqdn)
                .await
                .map_err(|e| format!("tencentcloud: failed to get hosted zone: {e}"))?;
            let record_name =
                extract_record_name(&info.effective_fqdn, &json_text(zone.get("Name")))
                    .map_err(|e| format!("tencentcloud: failed to extract record name: {e}"))?;
            // CreateRecordRequest field order: Domain, RecordType, RecordLine, Value,
            // DomainId, SubDomain, ..., TTL.
            let mut request = zone_fields(&zone);
            request.insert("RecordType".to_string(), json!("TXT"));
            request.insert("RecordLine".to_string(), json!("默认"));
            request.insert("Value".to_string(), json!(info.value));
            if let Some(id) = zone.get("DomainId").filter(|v| !v.is_null()) {
                request.insert("DomainId".to_string(), id.clone());
            }
            request.insert("SubDomain".to_string(), json!(record_name));
            request.insert("TTL".to_string(), json!(self.ttl));
            self.call("CreateRecord", Value::Object(request))
                .await
                .map_err(|e| format!("dnspod: API call failed: {}", e.text))?;
            Ok(())
        })
    }

    fn cleanup<'a>(
        &'a self,
        _domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let zone = self
                .hosted_zone(&info.effective_fqdn)
                .await
                .map_err(|e| format!("tencentcloud: failed to get hosted zone: {e}"))?;
            let find = async {
                let record_name =
                    extract_record_name(&info.effective_fqdn, &json_text(zone.get("Name")))?;
                // DescribeRecordListRequest: Domain, DomainId, Subdomain, RecordType,
                // RecordLine.
                let mut request = zone_fields(&zone);
                if let Some(id) = zone.get("DomainId").filter(|v| !v.is_null()) {
                    request.insert("DomainId".to_string(), id.clone());
                }
                request.insert("Subdomain".to_string(), json!(record_name));
                request.insert("RecordType".to_string(), json!("TXT"));
                request.insert("RecordLine".to_string(), json!("默认"));
                match self
                    .call("DescribeRecordList", Value::Object(request))
                    .await
                {
                    Ok(response) => Ok(match response.get("RecordList") {
                        Some(Value::Array(records)) => records.clone(),
                        _ => Vec::new(),
                    }),
                    Err(e) if e.code == "ResourceNotFound.NoDataOfRecord" => Ok(Vec::new()),
                    Err(e) => Err(e.text),
                }
            };
            let records = find
                .await
                .map_err(|e| format!("tencentcloud: failed to find TXT records: {e}"))?;
            for record in records {
                // DeleteRecordRequest: Domain, RecordId, DomainId.
                let mut request = zone_fields(&zone);
                if let Some(id) = record.get("RecordId").filter(|v| !v.is_null()) {
                    request.insert("RecordId".to_string(), id.clone());
                }
                if let Some(id) = zone.get("DomainId").filter(|v| !v.is_null()) {
                    request.insert("DomainId".to_string(), id.clone());
                }
                self.call("DeleteRecord", Value::Object(request))
                    .await
                    .map_err(|e| format!("tencentcloud: delete record failed: {}", e.text))?;
            }
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------------------
// httpreq

/// lego `providers/dns/httpreq`.
struct HttpReq {
    endpoint: String,
    raw: bool,
    username: String,
    password: String,
    timing: Timing,
    http_timeout: Duration,
}

impl HttpReq {
    fn from_env(env: Env) -> Result<HttpReq, String> {
        let values = env_get(env, &["HTTPREQ_ENDPOINT"]).map_err(|e| format!("httpreq: {e}"))?;
        let endpoint = values["HTTPREQ_ENDPOINT"].clone();
        url::Url::parse(&endpoint).map_err(|e| format!("httpreq: parse {endpoint:?}: {e}"))?;
        Ok(HttpReq {
            endpoint,
            raw: get_or_file(env, "HTTPREQ_MODE") == "RAW",
            username: get_or_file(env, "HTTPREQ_USERNAME"),
            password: get_or_file(env, "HTTPREQ_PASSWORD"),
            timing: timing_from(env, "HTTPREQ_"),
            http_timeout: get_or_default_second(
                env,
                "HTTPREQ_HTTP_TIMEOUT",
                Duration::from_secs(30),
            ),
        })
    }

    async fn post(&self, uri: &str, domain: &str, info: &ChallengeInfo) -> Result<(), String> {
        let message = if self.raw {
            json!({"domain": domain, "token": info.token(), "keyAuth": info.key_auth})
        } else {
            json!({"fqdn": info.effective_fqdn, "value": info.value})
        };
        let mut headers = vec![
            ("Accept", "application/json".to_string()),
            ("Content-Type", "application/json".to_string()),
        ];
        if !self.username.is_empty() && !self.password.is_empty() {
            let credentials = base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", self.username, self.password));
            headers.push(("Authorization", format!("Basic {credentials}")));
        }
        headers.push(("User-Agent", "Go-http-client/1.1".to_string()));
        let url = join_url(&self.endpoint, &[uri]);
        let sent = send(
            http::Method::POST,
            &url,
            &headers,
            format!("{message}\n").into_bytes(),
            self.http_timeout,
        )
        .await
        .map_err(|e| format!("httpreq: {}", http_do_error(e)))?;
        if sent.status / 100 != 2 {
            return Err(format!("httpreq: {}", unexpected_status(&sent)));
        }
        Ok(())
    }
}

impl Provider for HttpReq {
    fn timing(&self) -> Timing {
        self.timing
    }

    fn present<'a>(
        &'a self,
        domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(self.post("/present", domain, info))
    }

    fn cleanup<'a>(
        &'a self,
        domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(self.post("/cleanup", domain, info))
    }
}

// ---------------------------------------------------------------------------------------
// exec

/// lego `providers/dns/exec`.
struct Exec {
    program: String,
    raw: bool,
    timing: Timing,
    sequence_interval: Duration,
}

impl Exec {
    fn from_env(env: Env) -> Result<Exec, String> {
        let values = env_get(env, &["EXEC_PATH"]).map_err(|e| format!("exec: {e}"))?;
        Ok(Exec {
            program: values["EXEC_PATH"].clone(),
            // Read with os.Getenv: no _FILE variant.
            raw: env("EXEC_MODE").unwrap_or_default() == "RAW",
            timing: timing_from(env, "EXEC_"),
            sequence_interval: get_or_default_second(
                env,
                "EXEC_SEQUENCE_INTERVAL",
                DEFAULT_PROPAGATION_TIMEOUT,
            ),
        })
    }

    async fn run(&self, command: &str, domain: &str, info: &ChallengeInfo) -> Result<(), String> {
        use tokio::io::AsyncBufReadExt;
        let args: Vec<&str> = if self.raw {
            vec![command, "--", domain, info.token(), &info.key_auth]
        } else {
            vec![command, &info.effective_fqdn, &info.value]
        };
        let mut child = tokio::process::Command::new(&self.program)
            .args(&args)
            .envs(super::acme_env::overlay_pairs())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("start command: {e}"))?;
        let log_lines = |stream: Option<Box<dyn tokio::io::AsyncRead + Send + Unpin>>| async move {
            if let Some(stream) = stream {
                let mut lines = tokio::io::BufReader::new(stream).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    log::info!("{line}");
                }
            }
        };
        let stdout = child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>);
        let stderr = child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>);
        tokio::join!(log_lines(stdout), log_lines(stderr));
        let status = child
            .wait()
            .await
            .map_err(|e| format!("wait command: {e}"))?;
        if status.success() {
            return Ok(());
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(signal) = status.signal() {
                return Err(format!("wait command: signal: {signal}"));
            }
        }
        Err(format!(
            "wait command: exit status {}",
            status.code().unwrap_or(-1)
        ))
    }
}

impl Provider for Exec {
    fn timing(&self) -> Timing {
        self.timing
    }

    fn present<'a>(
        &'a self,
        domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.run("present", domain, info)
                .await
                .map_err(|e| format!("exec: {e}"))
        })
    }

    fn cleanup<'a>(
        &'a self,
        domain: &'a str,
        info: &'a ChallengeInfo,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.run("cleanup", domain, info)
                .await
                .map_err(|e| format!("exec: {e}"))
        })
    }

    fn sequential(&self) -> Option<Duration> {
        Some(self.sequence_interval)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_resolver::proto::op::OpCode;
    use hickory_resolver::proto::rr::Record;
    use hickory_resolver::proto::rr::rdata::{CNAME, NS, SOA, TXT};
    use std::io::{Read, Write};
    use std::net::SocketAddr;
    use std::sync::Arc;

    // ----- a DNS server standing in for the internet (V2NODE_DNS_RESOLVERS) -----

    const ZONES: &[&str] = &["example.test.", "example.org."];

    struct MockDns {
        address: SocketAddr,
        txt: Mutex<HashMap<String, Vec<String>>>,
        cname: Mutex<HashMap<String, String>>,
    }

    fn name(text: &str) -> Name {
        Name::from_ascii(text).unwrap()
    }

    impl MockDns {
        fn answer(&self, request: &Message) -> Message {
            let mut response = Message::response(request.metadata.id, OpCode::Query);
            response.metadata.recursion_desired = request.metadata.recursion_desired;
            response.metadata.recursion_available = true;
            let Some(query) = request.queries.first() else {
                response.metadata.response_code = ResponseCode::FormErr;
                return response;
            };
            response.add_query(query.clone());
            let q = query.name().to_ascii().to_ascii_lowercase();
            let rtype = query.query_type();
            let txt_records = |owner: &str| -> Vec<Record> {
                self.txt
                    .lock()
                    .get(owner)
                    .map(|values| {
                        values
                            .iter()
                            .map(|v| {
                                Record::from_rdata(
                                    name(owner),
                                    60,
                                    RData::TXT(TXT::new(vec![v.clone()])),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };
            if let Some(target) = self.cname.lock().get(&q).cloned() {
                response.add_answer(Record::from_rdata(
                    name(&q),
                    60,
                    RData::CNAME(CNAME(name(&target))),
                ));
                if rtype == RecordType::TXT {
                    response.add_answers(txt_records(&target));
                }
                return response;
            }
            let Some(zone) = ZONES
                .iter()
                .find(|z| q == **z || q.ends_with(&format!(".{z}")))
            else {
                response.metadata.response_code = ResponseCode::NXDomain;
                return response;
            };
            match rtype {
                RecordType::SOA if q == *zone => {
                    response.add_answer(Record::from_rdata(
                        name(zone),
                        60,
                        RData::SOA(SOA::new(
                            name(&format!("ns1.{zone}")),
                            name(&format!("hostmaster.{zone}")),
                            1,
                            3600,
                            600,
                            86400,
                            60,
                        )),
                    ));
                }
                RecordType::NS if q == *zone => {
                    response.add_answer(Record::from_rdata(
                        name(zone),
                        60,
                        RData::NS(NS(name(&format!("ns1.{zone}")))),
                    ));
                }
                RecordType::TXT => {
                    response.add_answers(txt_records(&q));
                }
                _ => {}
            }
            response
        }
    }

    /// The shared DNS server, set as `V2NODE_DNS_RESOLVERS` for every test.
    fn dns() -> &'static MockDns {
        static DNS: OnceLock<Arc<MockDns>> = OnceLock::new();
        DNS.get_or_init(|| {
            let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let server = Arc::new(MockDns {
                address: socket.local_addr().unwrap(),
                txt: Mutex::new(HashMap::new()),
                cname: Mutex::new(HashMap::new()),
            });
            let serving = server.clone();
            std::thread::spawn(move || {
                let mut buffer = [0u8; 4096];
                loop {
                    let Ok((n, peer)) = socket.recv_from(&mut buffer) else {
                        continue;
                    };
                    let Ok(request) = Message::from_vec(&buffer[..n]) else {
                        continue;
                    };
                    let response = serving.answer(&request);
                    let _ = socket.send_to(&response.to_vec().unwrap(), peer);
                }
            });
            super::super::acme_env::set_all(&HashMap::from([(
                "V2NODE_DNS_RESOLVERS".to_string(),
                server.address.to_string(),
            )]));
            server
        })
    }

    // ----- an HTTP server standing in for the provider APIs -----

    #[derive(Clone, Debug)]
    struct Req {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: String,
    }

    impl Req {
        fn header(&self, name: &str) -> &str {
            self.headers.get(name).map(String::as_str).unwrap_or("")
        }

        /// The decoded query parameters.
        fn query(&self) -> HashMap<String, String> {
            let url = url::Url::parse(&format!("http://x{}", self.target)).unwrap();
            url.query_pairs().into_owned().collect()
        }
    }

    type Handler = Arc<dyn Fn(&Req) -> (u16, String) + Send + Sync>;

    struct MockHttp {
        base: String,
        requests: Arc<Mutex<Vec<Req>>>,
    }

    impl MockHttp {
        fn requests(&self) -> Vec<Req> {
            self.requests.lock().clone()
        }

        fn lines(&self) -> Vec<String> {
            self.requests()
                .iter()
                .map(|r| format!("{} {} {}", r.method, r.target, r.body.trim_end()))
                .collect()
        }
    }

    fn read_request(stream: &mut std::net::TcpStream) -> Option<Req> {
        let mut data = Vec::new();
        let mut buffer = [0u8; 4096];
        let head_end = loop {
            let n = stream.read(&mut buffer).ok()?;
            if n == 0 {
                return None;
            }
            data.extend_from_slice(&buffer[..n]);
            if let Some(i) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                break i;
            }
        };
        let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let mut first = lines.next()?.split(' ');
        let method = first.next()?.to_string();
        let target = first.next()?.to_string();
        let headers: HashMap<String, String> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        let length: usize = headers
            .get("content-length")
            .and_then(|l| l.parse().ok())
            .unwrap_or(0);
        let mut body = data[head_end + 4..].to_vec();
        while body.len() < length {
            let n = stream.read(&mut buffer).ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buffer[..n]);
        }
        Some(Req {
            method,
            target,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }

    fn mock_http(handler: impl Fn(&Req) -> (u16, String) + Send + Sync + 'static) -> MockHttp {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let handler: Handler = Arc::new(handler);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Some(request) = read_request(&mut stream) else {
                    continue;
                };
                let (status, body) = handler(&request);
                recorded.lock().push(request);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        MockHttp { base, requests }
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    // ----- configuration (vectors from lego v4.35.2: go/vectors in the scratch harness) -----

    type Case<'a> = (
        &'a str,
        &'a [(&'a str, &'a str)],
        Result<(u64, u64), &'a str>,
    );

    #[test]
    fn config_errors_and_timing_match_lego() {
        let file = std::env::temp_dir().join(format!("lego-file-{}", rand::random::<u32>()));
        std::fs::write(&file, "from-file\n").unwrap();
        let file = file.to_string_lossy().into_owned();
        #[rustfmt::skip]
        let cases: &[Case] = &[
            ("cloudflare", &[], Err("cloudflare: some credentials information are missing: CLOUDFLARE_EMAIL,CLOUDFLARE_API_KEY or some credentials information are missing: CLOUDFLARE_DNS_API_TOKEN,CLOUDFLARE_ZONE_API_TOKEN")),
            ("cloudflare", &[("CLOUDFLARE_EMAIL", "a@b.c")], Err("cloudflare: some credentials information are missing: CLOUDFLARE_API_KEY or some credentials information are missing: CLOUDFLARE_DNS_API_TOKEN,CLOUDFLARE_ZONE_API_TOKEN")),
            ("cloudflare", &[("CF_DNS_API_TOKEN", "t"), ("CLOUDFLARE_TTL", "60")], Err("cloudflare: invalid TTL, TTL (60) must be greater than 120")),
            ("cloudflare", &[("CF_API_EMAIL", "a@b.c"), ("CF_API_KEY", "k"), ("CF_PROPAGATION_TIMEOUT", "33"), ("CLOUDFLARE_POLLING_INTERVAL", "x"), ("CF_POLLING_INTERVAL", "7")], Ok((33, 2))),
            ("cloudflare", &[("CLOUDFLARE_DNS_API_TOKEN_FILE", &file), ("CLOUDFLARE_PROPAGATION_TIMEOUT", "-5")], Ok((120, 2))),
            ("cloudflare", &[("CLOUDFLARE_DNS_API_TOKEN_FILE", "/nonexistent/x")], Err("cloudflare: some credentials information are missing: CLOUDFLARE_EMAIL,CLOUDFLARE_API_KEY or some credentials information are missing: CLOUDFLARE_DNS_API_TOKEN,CLOUDFLARE_ZONE_API_TOKEN")),
            ("alidns", &[], Err("alicloud: some credentials information are missing: ALICLOUD_ACCESS_KEY,ALICLOUD_SECRET_KEY")),
            ("alidns", &[("ALICLOUD_SECRET_KEY", "s")], Err("alicloud: some credentials information are missing: ALICLOUD_ACCESS_KEY")),
            ("alidns", &[("ALICLOUD_RAM_ROLE", "r"), ("ALIBABA_CLOUD_ECS_METADATA_DISABLED", "TRUE")], Err("alicloud: new credential: IMDS credentials is disabled")),
            ("alidns", &[("ALICLOUD_ACCESS_KEY", "a"), ("ALICLOUD_SECRET_KEY", "s"), ("ALICLOUD_PROPAGATION_TIMEOUT", "90")], Ok((90, 2))),
            ("dnspod", &[], Err("dnspod: some credentials information are missing: DNSPOD_API_KEY")),
            ("dnspod", &[("DNSPOD_API_KEY", "1,t"), ("DNSPOD_POLLING_INTERVAL", "5")], Ok((60, 5))),
            ("tencentcloud", &[], Err("tencentcloud: some credentials information are missing: TENCENTCLOUD_SECRET_ID,TENCENTCLOUD_SECRET_KEY")),
            ("tencentcloud", &[("TENCENTCLOUD_SECRET_KEY", "k")], Err("tencentcloud: some credentials information are missing: TENCENTCLOUD_SECRET_ID")),
            ("tencentcloud", &[("TENCENTCLOUD_SECRET_ID", "i"), ("TENCENTCLOUD_SECRET_KEY", "k")], Ok((60, 2))),
            ("httpreq", &[], Err("httpreq: some credentials information are missing: HTTPREQ_ENDPOINT")),
            ("httpreq", &[("HTTPREQ_ENDPOINT", "http://127.0.0.1:1/x"), ("HTTPREQ_PROPAGATION_TIMEOUT", "11")], Ok((11, 2))),
            ("exec", &[], Err("exec: some credentials information are missing: EXEC_PATH")),
            ("exec", &[("EXEC_PATH", "/bin/true"), ("EXEC_POLLING_INTERVAL", "3")], Ok((60, 3))),
            ("route53x", &[], Err("unrecognized DNS provider: route53x")),
        ];
        for (provider, pairs, expected) in cases {
            let env = env_of(pairs);
            let got = provider_with_env(provider, &env).map(|p| {
                let t = p.timing();
                (
                    t.propagation_timeout.as_secs(),
                    t.polling_interval.as_secs(),
                )
            });
            assert_eq!(
                got,
                expected.map_err(str::to_string),
                "{provider} {pairs:?}"
            );
        }
        let _ = std::fs::remove_file(&file);
        assert!(new_provider("manual").is_err());
        let mut sorted = SUPPORTED.to_vec();
        sorted.sort();
        assert_eq!(sorted, SUPPORTED);
    }

    #[test]
    fn exec_is_sequential() {
        let env = env_of(&[("EXEC_PATH", "/bin/true"), ("EXEC_SEQUENCE_INTERVAL", "9")]);
        let p = provider_with_env("exec", &env).unwrap();
        assert_eq!(p.sequential(), Some(Duration::from_secs(9)));
        let env = env_of(&[("EXEC_PATH", "/bin/true")]);
        let p = provider_with_env("exec", &env).unwrap();
        assert_eq!(p.sequential(), Some(Duration::from_secs(60)));
        let env = env_of(&[("HTTPREQ_ENDPOINT", "http://h/")]);
        assert_eq!(
            provider_with_env("httpreq", &env).unwrap().sequential(),
            None
        );
    }

    #[test]
    fn name_helpers() {
        assert_eq!(domains_seq("a.b.c."), vec!["a.b.c.", "b.c.", "c."]);
        assert_eq!(domains_seq("a\\.b.c."), vec!["a\\.b.c.", "c."]);
        assert!(domains_seq(".").is_empty());
        assert_eq!(
            extract_sub_domain("_acme-challenge.www.Example.com.", "example.com"),
            Ok("_acme-challenge.www.Example.com.".to_string())
        );
        assert_eq!(
            extract_sub_domain("_acme-challenge.www.example.com.", "example.com"),
            Ok("_acme-challenge.www".to_string())
        );
        assert_eq!(
            extract_sub_domain("example.com.", "example.com"),
            Err(
                "no subdomain because the domain and the zone are identical: example.com."
                    .to_string()
            )
        );
        assert_eq!(
            extract_sub_domain("a.example.org", "example.com"),
            Err("a.example.org. is not a subdomain of example.com.".to_string())
        );
        assert_eq!(
            extract_record_name("_acme-challenge.xn--fiqs8s.", "中国").unwrap(),
            "_acme-challenge"
        );
        assert_eq!(
            parse_nameservers(["1.2.3.4", "1.2.3.4:5353", "::1", "[::1]:53", "dns.google"]),
            vec![
                "1.2.3.4:53",
                "1.2.3.4:5353",
                "[::1]:53",
                "[::1]:53",
                "dns.google:53"
            ]
        );
        assert_eq!(go_query_escape("a b*c~d/é+"), "a+b%2Ac~d%2F%C3%A9%2B");
        assert_eq!(
            join_url("https://api.cloudflare.com/client/v4/", &["zones", "a b"]),
            "https://api.cloudflare.com/client/v4/zones/a%20b"
        );
        assert_eq!(join_url("http://h:1", &["/present"]), "http://h:1/present");
        assert_eq!(
            join_url("http://h:1/x?y=1", &["/present"]),
            "http://h:1/x/present?y=1"
        );
        assert_eq!(parse_bool("True"), Some(true));
        assert_eq!(parse_bool("yes"), None);
    }

    #[test]
    fn user_agent_is_legos() {
        assert_eq!(
            lego_user_agent(),
            format!("goacme-lego/4.35.2 (release; {}; {})", go_os(), go_arch())
        );
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            assert_eq!(
                lego_user_agent(),
                "goacme-lego/4.35.2 (release; linux; amd64)"
            );
        }
    }

    // ----- request signing (vectors captured from the vendor SDKs) -----

    #[test]
    fn alidns_acs3_signature_matches_sdk() {
        let query: Vec<(String, String)> = [
            ("DomainName", "example.com"),
            ("RR", "_acme-challenge.a b*c~d/é+"),
            ("TTL", "600"),
            ("Type", "TXT"),
            ("Value", "LHDhK3oGRvkiefQnx7OOczTY5Tic_xZ6HcMOc_gmtoM"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let static_ak = AliCredentials {
            access_key_id: "LTAIexampleKeyId".into(),
            access_key_secret: "exampleKeySecret".into(),
            security_token: String::new(),
            provider_name: "static_ak",
        };
        let (headers, authorization) = alidns_signed_headers(
            "127.0.0.1:38481",
            "AddDomainRecord",
            "2026-12-11T17:31:51Z",
            "c5c6be73a0b8cb43e89b1fba0812b76f",
            &query,
            &static_ak,
        );
        assert_eq!(
            authorization,
            "ACS3-HMAC-SHA256 Credential=LTAIexampleKeyId,SignedHeaders=host;x-acs-action;x-acs-content-sha256;x-acs-credentials-provider;x-acs-date;x-acs-signature-nonce;x-acs-version,Signature=dfa51bfefe175bf42d246bd41b0d828c79717bf6497f8564a5f4be757a61c8d1"
        );
        let header = |n: &str| headers.iter().find(|(k, _)| k == n).unwrap().1.clone();
        assert_eq!(
            header("x-acs-content-sha256"),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(header("accept"), "application/json");
        let sts = AliCredentials {
            security_token: "exampleSecurityToken".into(),
            provider_name: "static_sts",
            ..static_ak
        };
        let (headers, authorization) = alidns_signed_headers(
            "127.0.0.1:38481",
            "AddDomainRecord",
            "2026-12-11T17:31:51Z",
            "4efd0a389d9db6eb377dcaac109c2936",
            &query,
            &sts,
        );
        assert_eq!(
            authorization,
            "ACS3-HMAC-SHA256 Credential=LTAIexampleKeyId,SignedHeaders=host;x-acs-accesskey-id;x-acs-action;x-acs-content-sha256;x-acs-credentials-provider;x-acs-date;x-acs-security-token;x-acs-signature-nonce;x-acs-version,Signature=9ab409175340c35b80981a8f5d36768a29b13540b94ac70b8fa041cbffaa686f"
        );
        assert!(headers.contains(&("x-acs-security-token".into(), "exampleSecurityToken".into())));
        assert!(headers.contains(&("x-acs-accesskey-id".into(), "LTAIexampleKeyId".into())));
    }

    #[test]
    fn tencent_tc3_headers_match_sdk() {
        let body = json!({
            "Domain": "example.com",
            "RecordType": "TXT",
            "RecordLine": "默认",
            "Value": "LHDhK3oGRvkiefQnx7OOczTY5Tic_xZ6HcMOc_gmtoM",
            "DomainId": 123,
            "SubDomain": "_acme-challenge.www",
            "TTL": 600,
        })
        .to_string();
        assert_eq!(
            body,
            "{\"Domain\":\"example.com\",\"RecordType\":\"TXT\",\"RecordLine\":\"默认\",\"Value\":\"LHDhK3oGRvkiefQnx7OOczTY5Tic_xZ6HcMOc_gmtoM\",\"DomainId\":123,\"SubDomain\":\"_acme-challenge.www\",\"TTL\":600}"
        );
        let expected_auth = "TC3-HMAC-SHA256 Credential=AKIDexampleID/2026-12-11/dnspod/tc3_request, SignedHeaders=content-type;host, Signature=0f61a4da91872c15f54886813fa03d00e752fd7a593584e4970d205c2ff30b7f";
        let headers = tencent_headers(
            "dnspod.tencentcloudapi.com",
            "CreateRecord",
            1797010311,
            "ap-guangzhou",
            "AKIDexampleID",
            "exampleSecretKey",
            "exampleSessionToken",
            &body,
        );
        let expected: Vec<(&str, String)> = vec![
            ("X-TC-Action", "CreateRecord".into()),
            ("X-TC-Version", "2021-03-23".into()),
            ("X-TC-Timestamp", "1797010311".into()),
            ("X-TC-RequestClient", "SDK_GO_1.3.83".into()),
            ("X-TC-Language", "zh-CN".into()),
            ("X-TC-Region", "ap-guangzhou".into()),
            ("X-TC-Token", "exampleSessionToken".into()),
            ("Content-Type", "application/json".into()),
            ("Authorization", expected_auth.into()),
        ];
        assert_eq!(headers, expected);
        let headers = tencent_headers(
            "dnspod.tencentcloudapi.com",
            "CreateRecord",
            1797010311,
            "",
            "AKIDexampleID",
            "exampleSecretKey",
            "",
            &body,
        );
        assert!(
            !headers
                .iter()
                .any(|(k, _)| *k == "X-TC-Region" || *k == "X-TC-Token")
        );
        assert_eq!(headers.last().unwrap().1, expected_auth);
    }

    // ----- dns01 -----

    fn key_auth(tag: &str) -> String {
        format!("tok-{tag}.thumbprint")
    }

    #[tokio::test]
    async fn challenge_info_matches_lego() {
        dns();
        let info = challenge_info("example.com", "token123.thumbprint456").await;
        assert_eq!(info.fqdn, "_acme-challenge.example.com.");
        assert_eq!(info.value, "vZ7PNG2Zs61pgLmvfkOZmn4K1Be5pOwqauhdQBNWUSk");
        assert_eq!(info.effective_fqdn, info.fqdn);
        assert_eq!(info.token(), "token123");
    }

    #[tokio::test]
    async fn cname_is_followed_and_propagation_seen() {
        let dns = dns();
        dns.cname.lock().insert(
            "_acme-challenge.alias.example.test.".into(),
            "_acme-challenge.target.example.org.".into(),
        );
        let info = challenge_info("alias.example.test", &key_auth("cname")).await;
        assert_eq!(info.fqdn, "_acme-challenge.alias.example.test.");
        assert_eq!(info.effective_fqdn, "_acme-challenge.target.example.org.");
        dns.txt.lock().insert(
            "_acme-challenge.target.example.org.".into(),
            vec!["unrelated".into(), info.value.clone()],
        );
        let timing = Timing {
            propagation_timeout: Duration::from_secs(5),
            polling_interval: Duration::from_millis(10),
        };
        wait_for_propagation(&info, &timing).await.unwrap();
        assert_eq!(
            find_zone_by_fqdn(&info.effective_fqdn).await.unwrap(),
            "example.org."
        );
    }

    #[tokio::test]
    async fn propagation_times_out_with_lego_error() {
        let dns = dns();
        let info = challenge_info("slow.example.test", &key_auth("slow")).await;
        dns.txt
            .lock()
            .insert(info.effective_fqdn.clone(), vec!["old".into()]);
        let timing = Timing {
            propagation_timeout: Duration::from_millis(50),
            polling_interval: Duration::from_millis(10),
        };
        let err = wait_for_propagation(&info, &timing).await.unwrap_err();
        assert_eq!(
            err,
            format!(
                "propagation: time limit exceeded: last error: authoritative nameservers: NS {} did not return the expected TXT record [fqdn: _acme-challenge.slow.example.test., value: {}]: old",
                dns.address, info.value
            )
        );
    }

    #[tokio::test]
    async fn zone_lookup_errors_like_lego() {
        dns();
        assert_eq!(
            find_zone_by_fqdn("_acme-challenge.www.example.test.").await,
            Ok("example.test.".to_string())
        );
        assert_eq!(
            find_zone_by_fqdn("_acme-challenge.nope.invalid.").await,
            Err("[fqdn=_acme-challenge.nope.invalid.] could not find the start of authority for '_acme-challenge.nope.invalid.' [question='invalid. IN  SOA', code=NXDOMAIN]".to_string())
        );
        let err = dns_query("x.example.test.", RecordType::TXT, &[], true)
            .await
            .unwrap_err();
        assert_eq!(err, "empty list of nameservers");
    }

    #[tokio::test]
    async fn unreachable_server_is_a_dns_call_error() {
        let message = create_dns_msg("x.example.test.", RecordType::TXT, true).unwrap();
        // A port nothing answers on: connection refused (ICMP) or the timeout.
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let ns = socket.local_addr().unwrap().to_string();
        drop(socket);
        let err = send_dns_query(&message, &ns).await.unwrap_err();
        assert!(
            err.starts_with("DNS call error: ")
                && err.ends_with(&format!(" [ns={ns}, question='x.example.test. IN  TXT']")),
            "{err}"
        );
    }

    // ----- providers against mock APIs -----

    fn challenge_for(dns: &MockDns, host: &str, tag: &str) -> ChallengeInfo {
        let _ = dns;
        let key_auth = key_auth(tag);
        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, key_auth.as_bytes());
        ChallengeInfo {
            fqdn: format!("_acme-challenge.{host}."),
            effective_fqdn: format!("_acme-challenge.{host}."),
            value: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest.as_ref()),
            key_auth,
        }
    }

    #[tokio::test]
    async fn cloudflare_present_and_cleanup() {
        let dns = dns();
        let api = mock_http(|r| {
            match (r.method.as_str(), r.target.as_str()) {
            ("GET", "/client/v4/zones?name=example.test&per_page=50") => (
                200,
                r#"{"success":true,"result":[{"id":"zone1","name":"example.test"}]}"#.into(),
            ),
            ("POST", "/client/v4/zones/zone1/dns_records") => {
                (200, r#"{"success":true,"result":{"id":"rec1"}}"#.into())
            }
            ("DELETE", "/client/v4/zones/zone1/dns_records/rec1") => {
                (200, r#"{"success":true,"result":{"id":"rec1"}}"#.into())
            }
            _ => (
                404,
                r#"{"success":false,"errors":[{"code":7003,"message":"No route","error_chain":[{"code":1,"message":"x"}]}]}"#
                    .into(),
            ),
        }
        });
        let base = format!("{}/client/v4", api.base);
        let env = env_of(&[
            ("CLOUDFLARE_DNS_API_TOKEN", "dns-token"),
            ("CF_ZONE_API_TOKEN", "zone-token"),
            ("CLOUDFLARE_BASE_URL", &base),
        ]);
        let provider = Cloudflare::from_env(&env).unwrap();
        let info = challenge_for(dns, "www.example.test", "cf");
        provider.present("www.example.test", &info).await.unwrap();
        provider.cleanup("www.example.test", &info).await.unwrap();
        // The record ID is gone: a second cleanup fails as lego's does.
        assert_eq!(
            provider.cleanup("www.example.test", &info).await,
            Err("cloudflare: unknown record ID for '_acme-challenge.www.example.test.'".into())
        );
        let requests = api.requests();
        assert_eq!(
            api.lines(),
            vec![
                "GET /client/v4/zones?name=example.test&per_page=50 ".to_string(),
                format!(
                    "POST /client/v4/zones/zone1/dns_records {{\"name\":\"_acme-challenge.www.example.test\",\"ttl\":120,\"type\":\"TXT\",\"content\":\"\\\"{}\\\"\"}}",
                    info.value
                ),
                "DELETE /client/v4/zones/zone1/dns_records/rec1 ".to_string(),
            ]
        );
        assert_eq!(requests[0].header("authorization"), "Bearer zone-token");
        assert_eq!(requests[1].header("authorization"), "Bearer dns-token");
        assert_eq!(requests[1].header("content-type"), "application/json");
        assert_eq!(requests[1].header("accept"), "application/json");
        assert!(requests[1].body.ends_with("}\n"));
        assert_eq!(requests[2].header("content-type"), "");
        assert_eq!(requests[2].header("user-agent"), lego_user_agent());

        // Errors as lego words them.
        let env = env_of(&[
            ("CLOUDFLARE_EMAIL", "a@b.c"),
            ("CLOUDFLARE_API_KEY", "key"),
            ("CLOUDFLARE_BASE_URL", &format!("{}/other", api.base)),
        ]);
        let provider = Cloudflare::from_env(&env).unwrap();
        assert_eq!(
            provider.present("www.example.test", &info).await,
            Err("cloudflare: failed to find zone example.test.: [status code 404] 7003: No route; 1: x".into())
        );
        let last = api.requests().pop().unwrap();
        assert_eq!(last.header("x-auth-email"), "a@b.c");
        assert_eq!(last.header("x-auth-key"), "key");
        assert_eq!(
            provider.present("nozone.invalid", &challenge_for(dns, "nozone.invalid", "x")).await,
            Err("cloudflare: could not find zone for domain \"nozone.invalid\": [fqdn=_acme-challenge.nozone.invalid.] could not find the start of authority for '_acme-challenge.nozone.invalid.' [question='invalid. IN  SOA', code=NXDOMAIN]".into())
        );
    }

    #[tokio::test]
    async fn alidns_present_and_cleanup() {
        let dns = dns();
        let api = mock_http(|r| {
            let body = match r.header("x-acs-action") {
                "DescribeDomains" => {
                    r#"{"PageNumber":1,"PageSize":20,"TotalCount":2,"Domains":{"Domain":[{"DomainName":"other.test","DomainId":"d0"},{"DomainName":"example.test","DomainId":"d1","PunyCode":"example.test"}]}}"#
                }
                "AddDomainRecord" => r#"{"RequestId":"q","RecordId":"r1"}"#,
                "DescribeDomainRecords" => {
                    r#"{"DomainRecords":{"Record":[{"RR":"_acme-challenge.www","Type":"TXT","RecordId":"r1"},{"RR":"_acme-challenge.www","Type":"A","RecordId":"r2"},{"RR":"x","Type":"TXT","RecordId":"r3"}]}}"#
                }
                "DeleteDomainRecord" => r#"{"RequestId":"q"}"#,
                _ => {
                    return (
                        400,
                        r#"{"Code":"Bad","Message":"no","RequestId":"q"}"#.into(),
                    );
                }
            };
            (200, body.into())
        });
        let env = env_of(&[
            ("ALICLOUD_ACCESS_KEY", "ak"),
            ("ALICLOUD_SECRET_KEY", "sk"),
            ("ALICLOUD_LINE", "telecom"),
        ]);
        let mut provider = AliDns::from_env(&env).unwrap();
        provider.endpoint = api.base.trim_start_matches("http://").to_string();
        provider.scheme = "http";
        let info = challenge_for(dns, "www.example.test", "ali");
        provider.present("www.example.test", &info).await.unwrap();
        provider.cleanup("www.example.test", &info).await.unwrap();
        let requests = api.requests();
        let actions: Vec<(&str, HashMap<String, String>)> = requests
            .iter()
            .map(|r| (r.header("x-acs-action"), r.query()))
            .collect();
        let q = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        assert_eq!(
            actions,
            vec![
                ("DescribeDomains", q(&[("PageNumber", "1")])),
                (
                    "AddDomainRecord",
                    q(&[
                        ("DomainName", "example.test"),
                        ("RR", "_acme-challenge.www"),
                        ("TTL", "600"),
                        ("Type", "TXT"),
                        ("Value", &info.value),
                        ("Line", "telecom"),
                    ])
                ),
                ("DescribeDomains", q(&[("PageNumber", "1")])),
                (
                    "DescribeDomainRecords",
                    q(&[("DomainName", "example.test"), ("PageSize", "500")])
                ),
                ("DescribeDomains", q(&[("PageNumber", "1")])),
                ("DeleteDomainRecord", q(&[("RecordId", "r1")])),
            ]
        );
        for r in &requests {
            assert_eq!(r.method, "POST");
            assert_eq!(r.header("x-acs-credentials-provider"), "static_ak");
            // The signature verifies against what was sent.
            let query: Vec<(String, String)> = r.query().into_iter().collect();
            let credentials = AliCredentials {
                access_key_id: "ak".into(),
                access_key_secret: "sk".into(),
                security_token: String::new(),
                provider_name: "static_ak",
            };
            let (_, authorization) = alidns_signed_headers(
                r.header("host"),
                r.header("x-acs-action"),
                r.header("x-acs-date"),
                r.header("x-acs-signature-nonce"),
                &query,
                &credentials,
            );
            assert_eq!(r.header("authorization"), authorization);
        }
        // An API error, as the SDK prints it.
        let failing = mock_http(|_| {
            (
                403,
                r#"{"RequestId":"rid","Message":"Specified access key is not found.","Code":"InvalidAccessKeyId.NotFound"}"#.into(),
            )
        });
        provider.endpoint = failing.base.trim_start_matches("http://").to_string();
        assert_eq!(
            provider.present("www.example.test", &info).await,
            Err("alicloud: API call failed: SDKError:\n   StatusCode: 403\n   Code: InvalidAccessKeyId.NotFound\n   Message: code: 403, Specified access key is not found. request id: rid\n   Data: {\"Code\":\"InvalidAccessKeyId.NotFound\",\"Message\":\"Specified access key is not found.\",\"RequestId\":\"rid\"}\n".into())
        );
    }

    #[tokio::test]
    async fn alidns_ram_role_uses_instance_metadata() {
        let dns = dns();
        let metadata = mock_http(|r| {
            match (r.method.as_str(), r.target.as_str()) {
            ("PUT", "/latest/api/token") => (200, "imds-token".into()),
            ("GET", "/latest/meta-data/ram/security-credentials/role1") => (
                200,
                r#"{"Code":"Success","AccessKeyId":"STS.ak","AccessKeySecret":"sts-sk","SecurityToken":"sts-token","Expiration":"2099-01-01T00:00:00Z"}"#.into(),
            ),
            _ => (404, "{}".into()),
        }
        });
        let api = mock_http(|_| {
            (
                200,
                r#"{"PageNumber":1,"PageSize":20,"TotalCount":0,"Domains":{"Domain":[]}}"#.into(),
            )
        });
        let env = env_of(&[("ALICLOUD_RAM_ROLE", "role1")]);
        let mut provider = AliDns::from_env(&env).unwrap();
        provider.endpoint = api.base.trim_start_matches("http://").to_string();
        provider.scheme = "http";
        provider.metadata_base = metadata.base.clone();
        let info = challenge_for(dns, "www.example.test", "ram");
        assert_eq!(
            provider.present("www.example.test", &info).await,
            Err("alicloud: zone example.test. not found in AliDNS for domain _acme-challenge.www.example.test.".into())
        );
        provider
            .present("www.example.test", &info)
            .await
            .unwrap_err();
        // The credentials are fetched once and cached.
        assert_eq!(
            metadata.lines(),
            vec![
                "PUT /latest/api/token ",
                "GET /latest/meta-data/ram/security-credentials/role1 "
            ]
        );
        let meta = metadata.requests();
        assert_eq!(
            meta[0].header("x-aliyun-ecs-metadata-token-ttl-seconds"),
            "21600"
        );
        assert_eq!(meta[1].header("x-aliyun-ecs-metadata-token"), "imds-token");
        for r in api.requests() {
            assert_eq!(r.header("x-acs-credentials-provider"), "ecs_ram_role");
            assert_eq!(r.header("x-acs-security-token"), "sts-token");
            assert_eq!(r.header("x-acs-accesskey-id"), "STS.ak");
            assert!(r.header("authorization").contains("Credential=STS.ak,"));
        }
    }

    #[tokio::test]
    async fn dnspod_present_and_cleanup() {
        let dns = dns();
        let api = mock_http(|r| {
            let body = match r.target.as_str() {
                "/Domain.List" => {
                    r#"{"status":{"code":"1"},"domains":[{"id":7,"name":"example.test"},{"id":"8","name":"other.test"}]}"#
                }
                "/Record.Create" => r#"{"status":{"code":"1"},"record":{"id":"55"}}"#,
                "/Record.List" => {
                    r#"{"status":{"code":"1"},"records":[{"id":"55","name":"_acme-challenge.www"},{"id":"56","name":"_acme-challenge.www.x"}]}"#
                }
                "/Record.Remove" => r#"{"status":{"code":"1"}}"#,
                _ => return (500, r#"{"message":"boom"}"#.into()),
            };
            (200, body.into())
        });
        let env = env_of(&[("DNSPOD_API_KEY", "1234,secret token")]);
        let mut provider = DnsPod::from_env(&env).unwrap();
        provider.base_url = format!("{}/", api.base);
        let info = challenge_for(dns, "www.example.test", "pod");
        provider.present("www.example.test", &info).await.unwrap();
        provider.cleanup("www.example.test", &info).await.unwrap();
        let login = "format=json&login_token=1234%2Csecret+token";
        assert_eq!(
            api.lines(),
            vec![
                format!("POST /Domain.List {login}"),
                format!(
                    "POST /Record.Create domain_id=7&{login}&record_line=%E9%BB%98%E8%AE%A4&record_type=TXT&sub_domain=_acme-challenge.www&ttl=600&value={}",
                    info.value
                ),
                format!("POST /Domain.List {login}"),
                format!("POST /Record.List domain_id=7&{login}&sub_domain=_acme-challenge.www"),
                format!("POST /Record.Remove domain_id=7&{login}&record_id=55"),
            ]
        );
        let r = &api.requests()[0];
        assert_eq!(
            r.header("content-type"),
            "application/x-www-form-urlencoded"
        );
        assert_eq!(r.header("user-agent"), "dnspod-go/0.4");
        // An API status error and an HTTP error.
        let failing = mock_http(|r| match r.target.as_str() {
            "/Domain.List" => (
                200,
                r#"{"status":{"code":"-1","message":"Login failed"}}"#.into(),
            ),
            _ => (500, r#"{"message":"boom"}"#.into()),
        });
        provider.base_url = format!("{}/", failing.base);
        assert_eq!(
            provider.present("www.example.test", &info).await,
            Err("API call failed: could not get domains: Login failed".into())
        );
        provider.base_url = format!("{}/x/", failing.base);
        assert_eq!(
            provider.present("www.example.test", &info).await,
            Err(format!(
                "API call failed: POST {}/x/Domain.List: 500 boom",
                failing.base
            ))
        );
    }

    #[tokio::test]
    async fn tencentcloud_present_and_cleanup() {
        let dns = dns();
        let api = mock_http(|r| {
            let body = match r.header("x-tc-action") {
                "DescribeDomainList" if !r.body.contains("Offset") => {
                    r#"{"Response":{"DomainCountInfo":{"AllTotal":2},"DomainList":[{"DomainId":1,"Name":"other.test","Punycode":"other.test"}],"RequestId":"a"}}"#
                }
                "DescribeDomainList" => {
                    r#"{"Response":{"DomainCountInfo":{"AllTotal":2},"DomainList":[{"DomainId":2,"Name":"example.test","Punycode":"example.test"}],"RequestId":"b"}}"#
                }
                "CreateRecord" => r#"{"Response":{"RecordId":9,"RequestId":"c"}}"#,
                "DescribeRecordList" => {
                    r#"{"Response":{"RecordList":[{"RecordId":9},{"RecordId":10}],"RequestId":"d"}}"#
                }
                "DeleteRecord" => r#"{"Response":{"RequestId":"e"}}"#,
                _ => {
                    r#"{"Response":{"Error":{"Code":"InvalidAction","Message":"no"},"RequestId":"f"}}"#
                }
            };
            (200, body.into())
        });
        let env = env_of(&[
            ("TENCENTCLOUD_SECRET_ID", "AKIDid"),
            ("TENCENTCLOUD_SECRET_KEY", "key"),
            ("TENCENTCLOUD_REGION", "ap-shanghai"),
        ]);
        let mut provider = TencentCloud::from_env(&env).unwrap();
        provider.endpoint = api.base.trim_start_matches("http://").to_string();
        provider.scheme = "http";
        let info = challenge_for(dns, "www.example.test", "tc");
        provider.present("www.example.test", &info).await.unwrap();
        provider.cleanup("www.example.test", &info).await.unwrap();
        let sent: Vec<String> = api
            .requests()
            .iter()
            .map(|r| format!("{} {}", r.header("x-tc-action"), r.body))
            .collect();
        assert_eq!(
            sent,
            vec![
                "DescribeDomainList {}".to_string(),
                "DescribeDomainList {\"Offset\":1}".to_string(),
                format!(
                    "CreateRecord {{\"Domain\":\"example.test\",\"RecordType\":\"TXT\",\"RecordLine\":\"默认\",\"Value\":\"{}\",\"DomainId\":2,\"SubDomain\":\"_acme-challenge.www\",\"TTL\":600}}",
                    info.value
                ),
                "DescribeDomainList {}".to_string(),
                "DescribeDomainList {\"Offset\":1}".to_string(),
                "DescribeRecordList {\"Domain\":\"example.test\",\"DomainId\":2,\"Subdomain\":\"_acme-challenge.www\",\"RecordType\":\"TXT\",\"RecordLine\":\"默认\"}".to_string(),
                "DeleteRecord {\"Domain\":\"example.test\",\"RecordId\":9,\"DomainId\":2}".to_string(),
                "DeleteRecord {\"Domain\":\"example.test\",\"RecordId\":10,\"DomainId\":2}".to_string(),
            ]
        );
        for r in api.requests() {
            assert_eq!(r.header("x-tc-region"), "ap-shanghai");
            assert_eq!(r.header("x-tc-version"), "2021-03-23");
            let timestamp: i64 = r.header("x-tc-timestamp").parse().unwrap();
            assert_eq!(
                r.header("authorization"),
                tc3_authorization(
                    "AKIDid",
                    "key",
                    "dnspod",
                    r.header("host"),
                    timestamp,
                    &r.body
                )
            );
        }
        // No records is not an error; other API errors are.
        let empty = mock_http(|r| {
            let body = match r.header("x-tc-action") {
                "DescribeDomainList" => {
                    r#"{"Response":{"DomainCountInfo":{"AllTotal":1},"DomainList":[{"DomainId":2,"Name":"example.test","Punycode":"example.test"}],"RequestId":"b"}}"#
                }
                "DescribeRecordList" => {
                    r#"{"Response":{"Error":{"Code":"ResourceNotFound.NoDataOfRecord","Message":"none"},"RequestId":"d"}}"#
                }
                _ => {
                    r#"{"Response":{"Error":{"Code":"AuthFailure.SignatureFailure","Message":"bad sig"},"RequestId":"x"}}"#
                }
            };
            (200, body.into())
        });
        provider.endpoint = empty.base.trim_start_matches("http://").to_string();
        provider.cleanup("www.example.test", &info).await.unwrap();
        assert_eq!(
            provider.present("www.example.test", &info).await,
            Err("dnspod: API call failed: [TencentCloudSDKError] Code=AuthFailure.SignatureFailure, Message=bad sig, RequestId=x".into())
        );
        let broken = mock_http(|_| (502, "<html>bad gateway</html>".into()));
        provider.endpoint = broken.base.trim_start_matches("http://").to_string();
        let err = provider
            .present("www.example.test", &info)
            .await
            .unwrap_err();
        assert!(
            err.starts_with("tencentcloud: failed to get hosted zone: API call failed: [TencentCloudSDKError] Code=ClientError.ParseJsonError, Message=Fail to parse json content: <html>bad gateway</html>, because: "),
            "{err}"
        );
    }

    #[tokio::test]
    async fn httpreq_default_and_raw() {
        let dns = dns();
        let api = mock_http(|r| match r.target.as_str() {
            "/api/present" | "/api/cleanup" => (200, String::new()),
            _ => (418, " teapot \n".into()),
        });
        let endpoint = format!("{}/api", api.base);
        let env = env_of(&[
            ("HTTPREQ_ENDPOINT", &endpoint),
            ("HTTPREQ_USERNAME", "user"),
            ("HTTPREQ_PASSWORD", "pass"),
        ]);
        let provider = HttpReq::from_env(&env).unwrap();
        let info = challenge_for(dns, "www.example.test", "hr");
        provider.present("www.example.test", &info).await.unwrap();
        provider.cleanup("www.example.test", &info).await.unwrap();
        let env = env_of(&[("HTTPREQ_ENDPOINT", &endpoint), ("HTTPREQ_MODE", "RAW")]);
        let raw = HttpReq::from_env(&env).unwrap();
        raw.present("www.example.test", &info).await.unwrap();
        assert_eq!(
            api.lines(),
            vec![
                format!(
                    "POST /api/present {{\"fqdn\":\"_acme-challenge.www.example.test.\",\"value\":\"{}\"}}",
                    info.value
                ),
                format!(
                    "POST /api/cleanup {{\"fqdn\":\"_acme-challenge.www.example.test.\",\"value\":\"{}\"}}",
                    info.value
                ),
                "POST /api/present {\"domain\":\"www.example.test\",\"token\":\"tok-hr\",\"keyAuth\":\"tok-hr.thumbprint\"}".to_string(),
            ]
        );
        let requests = api.requests();
        assert_eq!(requests[0].header("authorization"), "Basic dXNlcjpwYXNz");
        assert_eq!(requests[2].header("authorization"), "");
        assert!(requests[0].body.ends_with("}\n"));
        let env = env_of(&[("HTTPREQ_ENDPOINT", &api.base)]);
        let wrong = HttpReq::from_env(&env).unwrap();
        assert_eq!(
            wrong.present("www.example.test", &info).await,
            Err("httpreq: unexpected status code: [status code: 418] body: teapot".into())
        );
    }

    #[tokio::test]
    async fn exec_default_and_raw() {
        let dns = dns();
        let dir = std::env::temp_dir().join(format!("acme-dns-exec-{}", rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("calls");
        let script = dir.join("hook.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$@\" >> {}\necho out; echo err >&2\n[ \"$1\" != fail ]\n",
                log.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let script = script.to_string_lossy().into_owned();
        let info = challenge_for(dns, "www.example.test", "ex");
        let provider = Exec::from_env(&env_of(&[("EXEC_PATH", &script)])).unwrap();
        provider.present("www.example.test", &info).await.unwrap();
        provider.cleanup("www.example.test", &info).await.unwrap();
        let raw = Exec::from_env(&env_of(&[("EXEC_PATH", &script), ("EXEC_MODE", "RAW")])).unwrap();
        raw.present("www.example.test", &info).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!(
                "present _acme-challenge.www.example.test. {v}\ncleanup _acme-challenge.www.example.test. {v}\npresent -- www.example.test tok-ex tok-ex.thumbprint\n",
                v = info.value
            )
        );
        assert_eq!(
            provider.run("fail", "d", &info).await,
            Err("wait command: exit status 1".into())
        );
        let missing = Exec::from_env(&env_of(&[("EXEC_PATH", "/nonexistent/hook")])).unwrap();
        assert!(
            missing
                .present("www.example.test", &info)
                .await
                .unwrap_err()
                .starts_with("exec: start command: ")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Runs one provider from the real environment against the APIs at `V2NODE_CMP_API`
    /// (`present` then `cleanup` for `V2NODE_CMP_DOMAIN` with `V2NODE_CMP_KEYAUTH`), for
    /// comparing its requests with lego's in the scratch harness. Not part of the suite.
    #[tokio::test]
    #[ignore]
    async fn external_comparison_run() {
        let var = |n: &str| std::env::var(n).unwrap_or_default();
        let name = var("V2NODE_CMP_PROVIDER");
        let api = var("V2NODE_CMP_API");
        let host = api.trim_start_matches("http://").to_string();
        let env: Env = &|n: &str| std::env::var(n).ok();
        let provider: Box<dyn Provider> = match name.as_str() {
            "alidns" => {
                let mut p = AliDns::from_env(env).unwrap();
                p.endpoint = host;
                p.scheme = "http";
                Box::new(p)
            }
            "dnspod" => {
                let mut p = DnsPod::from_env(env).unwrap();
                p.base_url = format!("{api}/");
                Box::new(p)
            }
            "tencentcloud" => {
                let mut p = TencentCloud::from_env(env).unwrap();
                p.endpoint = host;
                p.scheme = "http";
                Box::new(p)
            }
            other => provider_with_env(other, env).unwrap(),
        };
        let domain = var("V2NODE_CMP_DOMAIN");
        let info = challenge_info(&domain, &var("V2NODE_CMP_KEYAUTH")).await;
        println!("present: {:?}", provider.present(&domain, &info).await);
        println!("cleanup: {:?}", provider.cleanup(&domain, &info).await);
    }
}
