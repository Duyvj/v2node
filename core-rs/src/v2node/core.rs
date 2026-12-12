//! The operations of the control channel: what `call` does in the Go core's `main.go`.

use std::collections::HashMap;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};

use super::limiter;
use super::node::Node;
use super::panel::{NodeInfo, NodeRaw, UserInfo};
use super::routing::{self, Routing};
use crate::resolver::Resolver;

/// One request of the control channel (`Req` in the Go core).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Request {
    pub op: String,
    pub level: String,
    pub output: String,
    pub access: String,
    pub first: bool,
    pub pprof: i64,
    pub nodes: Vec<Option<NodeRaw>>,
    pub node: Option<NodeRaw>,
    pub tag: String,
    #[serde(rename = "type")]
    pub node_type: String,
    pub users: Vec<UserInfo>,
    pub added: Vec<UserInfo>,
    pub deleted: Vec<UserInfo>,
    pub modified: Vec<UserInfo>,
    pub alive: HashMap<i64, i64>,
    pub min: i64,
}

impl Request {
    /// Decodes as Go's `encoding/json` does where it matters: `null` is the zero value.
    pub fn parse(message: &[u8]) -> Result<Self, String> {
        let mut value: Value = serde_json::from_slice(message).map_err(|e| e.to_string())?;
        if let Some(fields) = value.as_object_mut() {
            fields.retain(|_, field| !field.is_null());
        }
        serde_json::from_value(value).map_err(|e| e.to_string())
    }
}

/// `hasPublicIPv6` in `core/custom.go`.
#[cfg(unix)]
fn has_public_ipv6() -> bool {
    let mut found = false;
    // SAFETY: `getifaddrs` fills a list that is only read here and freed before returning;
    // `ifa_addr` is checked for null and for its family before being read as `sockaddr_in6`.
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return false;
        }
        let mut entry = list;
        while !entry.is_null() {
            let address = (*entry).ifa_addr;
            if !address.is_null() && i32::from((*address).sa_family) == libc::AF_INET6 {
                let address = &*(address as *const libc::sockaddr_in6);
                let ip = std::net::Ipv6Addr::from(address.sin6_addr.s6_addr);
                let link_local = ip.segments()[0] & 0xffc0 == 0xfe80;
                let unique_local = ip.segments()[0] & 0xfe00 == 0xfc00;
                if !ip.is_loopback() && !link_local && !unique_local {
                    found = true;
                    break;
                }
            }
            entry = (*entry).ifa_next;
        }
        libc::freeifaddrs(list);
    }
    found
}

#[cfg(not(unix))]
fn has_public_ipv6() -> bool {
    true
}

/// xray's DNS, outbounds and router as v2node configures them (`GetCustomConfig`): IPv4 only
/// on a machine without a public IPv6 address.
fn make_routing(
    nodes: &[Option<NodeRaw>],
    rejected: &mut HashMap<String, String>,
) -> Result<Arc<Routing>, String> {
    let nodes: Vec<_> = nodes
        .iter()
        .flatten()
        .filter_map(|raw| {
            let info = NodeInfo::build(raw).ok()?;
            Some((info.tag, routing::routes_of(raw)))
        })
        .collect();
    let ipv4_only = !has_public_ipv6();
    rejected.clear();
    if let Ok(routing) = Routing::build(&nodes, ipv4_only) {
        return Ok(Arc::new(routing));
    }
    // Only pay for diagnosis on failure. Never serve a rejected tag without
    // its rules. Preserve panel order and shared DNS/outbounds for valid tags.
    let mut routing = Routing::build(&[], ipv4_only)?;
    let mut accepted = Vec::new();
    for (tag, routes) in nodes {
        if routes.is_empty() {
            continue;
        }
        accepted.push((tag.clone(), routes));
        match Routing::build(&accepted, ipv4_only) {
            Ok(next) => routing = next,
            Err(e) => {
                accepted.pop();
                rejected.insert(tag, e);
            }
        }
    }
    Ok(Arc::new(routing))
}

fn failure(error: impl std::fmt::Display) -> Value {
    json!({ "err": error.to_string() })
}

fn outcome(result: Result<(), String>) -> Value {
    match result {
        Ok(()) => json!({}),
        Err(error) => failure(error),
    }
}

/// Operations that may take minutes (ACME) and run beside the others, as the Go core runs
/// every call in its own goroutine: `request_cert` of a `dns`/`http` node and `renew_cert`.
/// `None` for every other operation.
pub async fn call_concurrent(request: &Request) -> Option<Value> {
    if !matches!(request.op.as_str(), "request_cert" | "renew_cert") {
        return None;
    }
    let info = match request.node.as_ref().map(NodeInfo::build) {
        Some(Ok(info)) => info,
        Some(Err(e)) if request.op == "request_cert" => return Some(failure(e)),
        _ if request.op == "request_cert" => return Some(failure("missing node")),
        _ => return Some(json!({})),
    };
    if request.op == "renew_cert" {
        if matches!(info.cert.cert_mode.as_str(), "dns" | "http") {
            super::acme::renew_cert(&info.cert, &request.tag).await;
        }
        return Some(json!({}));
    }
    if matches!(info.cert.cert_mode.as_str(), "dns" | "http") {
        return Some(outcome(super::acme::request_cert(&info.cert).await));
    }
    None
}

pub struct Core {
    nodes: HashMap<String, Node>,
    rejected_routes: HashMap<String, String>,
    resolver: Arc<dyn Resolver>,
    routing: Arc<Routing>,
}

impl Default for Core {
    fn default() -> Self {
        Self::new()
    }
}

impl Core {
    pub fn new() -> Self {
        let routing =
            Arc::new(Routing::build(&[], !has_public_ipv6()).expect("routing without routes"));
        Self {
            nodes: HashMap::new(),
            rejected_routes: HashMap::new(),
            resolver: routing.resolver(),
            routing,
        }
    }

    fn close(&mut self) {
        for (_, node) in self.nodes.drain() {
            node.stop();
        }
    }

    fn add_node(&mut self, tag: &str, raw: Option<&NodeRaw>) -> Result<(), String> {
        let raw = raw.ok_or("build inbound error: missing node")?;
        let info = NodeInfo::build(raw).map_err(|e| format!("build inbound error: {e}"))?;
        if self.nodes.contains_key(tag) {
            return Err(format!("add inbound error: existing tag found: {tag}"));
        }
        if let Some(error) = self.rejected_routes.get(tag) {
            return Err(format!("build routing error: {error}"));
        }
        // Routes were read at core_start, as GetCustomConfig does.
        log::debug!("{tag}: {} routes", info.routes);
        let router = self
            .routing
            .router(tag, &info.node_type, !info.disable_sniffing);
        let node = Node::start(tag, &info, &self.resolver, router)?;
        self.nodes.insert(tag.to_string(), node);
        Ok(())
    }

    fn node(&self, tag: &str) -> Result<&Node, String> {
        self.nodes.get(tag).ok_or_else(|| {
            format!("get user manager error: no such inbound tag: handler not found: {tag}")
        })
    }

    /// Runs one operation and returns its response (`Resp` in the Go core). Must be called
    /// inside the runtime: nodes spawn their listeners.
    pub fn call(&mut self, request: &Request) -> Value {
        match request.op.as_str() {
            "log" => {
                super::logger::setup(&request.level, &request.output, request.first);
                if request.first {
                    if request.pprof != 0 {
                        log::warn!("pprof is not available in v2node-core-rs");
                    }
                    limiter::init();
                }
                json!({})
            }
            "core_start" => {
                // xray reads its log settings here as well. An error log file it cannot open
                // fails `core.New`, and the original panics ("failed to create instance"):
                // the process exits with status 2.
                if let Err(e) = super::logger::open_output(&request.output) {
                    let text = format!(
                        "failed to create instance err=\"failed to set ErrorLogger > open {}: {e}\"",
                        request.output
                    );
                    log::error!("{text}");
                    eprintln!("panic: {text}");
                    std::process::exit(2);
                }
                super::logger::setup(&request.level, &request.output, false);
                // Log.Access; level "none" turns the access log off too (LogConfig.Build).
                if request.level.eq_ignore_ascii_case("none") {
                    super::access_log::setup("none");
                } else {
                    super::access_log::setup(&request.access);
                }
                self.close();
                match make_routing(&request.nodes, &mut self.rejected_routes) {
                    Ok(routing) => {
                        self.resolver = routing.resolver();
                        self.routing = routing;
                        json!({})
                    }
                    Err(error) => failure(error),
                }
            }
            "core_close" => {
                self.close();
                json!({})
            }
            "close_exit" => {
                self.close();
                std::process::exit(0);
            }
            "add_node" => outcome(self.add_node(&request.tag, request.node.as_ref())),
            "del_node" => outcome(match self.nodes.remove(&request.tag) {
                Some(node) => {
                    node.stop();
                    Ok(())
                }
                None => Err(format!(
                    "remove in error: handler not found: {}",
                    request.tag
                )),
            }),
            "add_users" => match self.node(&request.tag) {
                Ok(node) => json!({ "added": node.users().add(&request.users) }),
                Err(error) => failure(error),
            },
            "del_users" => match self.node(&request.tag) {
                Ok(node) => {
                    node.users().remove(&request.users);
                    json!({})
                }
                Err(error) => failure(error),
            },
            "traffic" => {
                let traffic: Vec<Value> = self
                    .nodes
                    .get(&request.tag)
                    .map(|node| node.users().traffic(request.min))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|t| json!({ "UID": t.uid, "Upload": t.upload, "Download": t.download }))
                    .collect();
                if traffic.is_empty() {
                    json!({})
                } else {
                    json!({ "traffic": traffic })
                }
            }
            "limiter_add" => {
                limiter::add(
                    &request.node_type,
                    &request.tag,
                    &request.users,
                    request.alive.clone(),
                );
                json!({})
            }
            "limiter_del" => {
                limiter::delete(&request.tag);
                json!({})
            }
            "limiter_alive" => {
                if let Some(limiter) = limiter::get(&request.tag) {
                    limiter.set_alive(request.alive.clone());
                }
                json!({})
            }
            "limiter_update" => {
                if let Some(limiter) = limiter::get(&request.tag) {
                    limiter.update_user(
                        &request.tag,
                        &request.added,
                        &request.deleted,
                        &request.modified,
                    );
                }
                json!({})
            }
            "online" => match limiter::get(&request.tag) {
                None => failure("not found"),
                Some(limiter) => {
                    let online: Vec<Value> = limiter
                        .get_online_device()
                        .into_iter()
                        .map(|o| json!({ "UID": o.uid, "IP": o.ip }))
                        .collect();
                    if online.is_empty() {
                        json!({})
                    } else {
                        json!({ "online": online })
                    }
                }
            },
            "request_cert" => outcome(
                request
                    .node
                    .as_ref()
                    .ok_or_else(|| "missing node".to_string())
                    .and_then(NodeInfo::build)
                    .and_then(|info| super::cert::request_cert(&info.cert)),
            ),
            "renew_cert" => json!({}),
            other => failure(format!("unknown op {other:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_decode_like_the_go_core() {
        let request = Request::parse(
            br#"{"op":"limiter_add","type":"vless","tag":"t","users":[{"id":1,"uuid":"u",
            "speed_limit":10,"device_limit":2}],"alive":{"1":3},"node":null,"nodes":[null]}"#,
        )
        .unwrap();
        assert_eq!(request.op, "limiter_add");
        assert_eq!(request.node_type, "vless");
        assert_eq!(request.users[0].speed_limit, 10);
        assert_eq!(request.alive[&1], 3);
        assert!(request.node.is_none());
        assert_eq!(request.nodes.len(), 1);
    }

    #[tokio::test]
    async fn limiter_and_user_operations_answer_in_the_go_shapes() {
        let mut core = Core::new();
        let call =
            |core: &mut Core, text: &str| core.call(&Request::parse(text.as_bytes()).unwrap());
        assert_eq!(
            call(&mut core, r#"{"op":"nope"}"#),
            json!({"err": "unknown op \"nope\""})
        );
        assert_eq!(
            call(&mut core, r#"{"op":"online","tag":"core-test"}"#),
            json!({"err": "not found"})
        );
        call(
            &mut core,
            r#"{"op":"limiter_add","type":"vless","tag":"core-test","users":[{"id":1,"uuid":"u"}],"alive":{}}"#,
        );
        assert_eq!(
            call(&mut core, r#"{"op":"online","tag":"core-test"}"#),
            json!({})
        );
        limiter::get("core-test")
            .unwrap()
            .check_limit("core-test|u", "9.9.9.9", true)
            .unwrap();
        assert_eq!(
            call(&mut core, r#"{"op":"online","tag":"core-test"}"#),
            json!({"online": [{"UID": 1, "IP": "9.9.9.9"}]})
        );
        assert_eq!(
            call(&mut core, r#"{"op":"traffic","tag":"core-test","min":0}"#),
            json!({})
        );
        assert!(
            call(
                &mut core,
                r#"{"op":"add_users","tag":"core-test","users":[]}"#
            )["err"]
                .as_str()
                .unwrap()
                .starts_with("get user manager error")
        );
        call(&mut core, r#"{"op":"limiter_del","tag":"core-test"}"#);
        assert_eq!(
            call(&mut core, r#"{"op":"online","tag":"core-test"}"#),
            json!({"err": "not found"})
        );
    }

    #[tokio::test]
    async fn bad_routes_refuse_only_their_own_inbound() {
        use base64::Engine as _;
        let raw = |id, routes: Value| {
            let body = json!({"protocol":"vless", "network":"tcp", "listen_ip":"127.0.0.1",
                "server_port":0, "routes":routes});
            NodeRaw {
                api_host: "http://panel".into(),
                node_id: id,
                body: base64::engine::general_purpose::STANDARD.encode(body.to_string()),
                disable_sniffing: false,
            }
        };
        let mut core = Core::new();
        let request = Request {
            op: "core_start".into(),
            nodes: vec![
                Some(raw(1, json!([{"action":"block_port","match":["badport"]}]))),
                Some(raw(2, json!([{"action":"block_port","match":["80"]}]))),
            ],
            ..Default::default()
        };
        assert_eq!(core.call(&request), json!({}));
        let first = request.nodes[0].as_ref().unwrap();
        let second = request.nodes[1].as_ref().unwrap();
        let tag = NodeInfo::build(first).unwrap().tag;
        let error = core.add_node(&tag, Some(first)).unwrap_err();
        assert!(error.contains("invalid port: badport"), "{error}");
        core.add_node(&NodeInfo::build(second).unwrap().tag, Some(second))
            .unwrap();
        core.close();
        assert_eq!(
            core.call(&Request {
                op: "core_start".into(),
                ..Default::default()
            }),
            json!({})
        );
        core.add_node(&tag, Some(&raw(1, json!([])))).unwrap();
        core.close();
    }

    #[tokio::test]
    async fn nodes_start_and_stop_independently() {
        use base64::Engine as _;
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpStream;
        use tokio::time::{sleep, timeout};

        fn free_port() -> u16 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        }
        fn node(core: &mut Core, op: &str, tag: &str, port: u16) -> Value {
            let body = format!(
                r#"{{"protocol":"vless","listen_ip":"127.0.0.1","server_port":{port},"tls":0,"network":"tcp"}}"#
            );
            let body = base64::engine::general_purpose::STANDARD.encode(body);
            let request = json!({"op": op, "tag": tag,
                "node": {"body": body, "api_host": "http://panel", "node_id": 1}});
            core.call(&Request::parse(request.to_string().as_bytes()).unwrap())
        }
        let ms = std::time::Duration::from_millis;

        let mut core = Core::new();
        let (first, second) = (free_port(), free_port());
        assert_eq!(node(&mut core, "add_node", "lifecycle-1", first), json!({}));
        assert_eq!(
            node(&mut core, "add_node", "lifecycle-2", second),
            json!({})
        );
        assert_eq!(
            node(&mut core, "add_node", "lifecycle-1", first),
            json!({"err": "add inbound error: existing tag found: lifecycle-1"})
        );
        let mut on_first = TcpStream::connect(("127.0.0.1", first)).await.unwrap();
        let mut on_second = TcpStream::connect(("127.0.0.1", second)).await.unwrap();
        sleep(ms(50)).await;

        assert_eq!(node(&mut core, "del_node", "lifecycle-1", first), json!({}));
        // The deleted node drops its connections and its listener...
        let mut byte = [0u8; 1];
        let read = timeout(ms(1000), on_first.read(&mut byte)).await.unwrap();
        assert_eq!(read.unwrap_or(0), 0);
        sleep(ms(50)).await;
        assert!(TcpStream::connect(("127.0.0.1", first)).await.is_err());
        // ...the other node keeps both.
        assert!(
            timeout(ms(200), on_second.read(&mut byte)).await.is_err(),
            "the other node's connection was closed"
        );
        TcpStream::connect(("127.0.0.1", second)).await.unwrap();

        // The port can be taken again at once, and a missing node is an error.
        assert_eq!(node(&mut core, "add_node", "lifecycle-1", first), json!({}));
        TcpStream::connect(("127.0.0.1", first)).await.unwrap();
        assert_eq!(
            node(&mut core, "del_node", "lifecycle-3", first),
            json!({"err": "remove in error: handler not found: lifecycle-3"})
        );
        core.close();
    }
}
