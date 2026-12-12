//! `GET /api/v2/server/config` body -> `NodeInfo` (`api/v2board/node.go`), decoded the way Go's
//! `encoding/json` v1 API does into `panel.CommonNode`: field names match exactly, else ASCII
//! case-insensitively; the last duplicate wins and merges into what earlier ones filled; `null`
//! leaves a value alone (and empties slices and pointers); the first type error is reported.

use std::collections::BTreeMap;

use crate::gofmt;
use crate::gojson::{self, Node, Raw};

pub struct Ctx {
    path: Vec<String>,
    err: Option<String>,
}

impl Ctx {
    fn fail(&mut self, what: &str, go_type: &str) {
        if self.err.is_none() {
            self.err = Some(gojson::type_error(what, "CommonNode", &self.path, go_type));
        }
    }
}

pub trait Dec: Default {
    fn go_type() -> String;
    fn dec(&mut self, n: &Node, src: &[u8], c: &mut Ctx);
    #[cfg(test)]
    fn json(&self) -> serde_json::Value;
}

impl Dec for String {
    fn go_type() -> String {
        "string".into()
    }
    fn dec(&mut self, n: &Node, _: &[u8], c: &mut Ctx) {
        match &n.v {
            Raw::Null => {}
            Raw::Str(s) => s.clone_into(self),
            _ => c.fail(n.kind(), "string"),
        }
    }
    #[cfg(test)]
    fn json(&self) -> serde_json::Value {
        self.as_str().into()
    }
}

/// A JSON integer literal that fits an int64 (Go `int` on 64-bit targets).
fn go_int(lit: &str) -> Option<i64> {
    if lit.contains(['.', 'e', 'E']) {
        return None;
    }
    lit.parse().ok()
}

impl Dec for i64 {
    fn go_type() -> String {
        "int".into()
    }
    fn dec(&mut self, n: &Node, _: &[u8], c: &mut Ctx) {
        match &n.v {
            Raw::Null => {}
            Raw::Num(lit) => match go_int(lit) {
                Some(v) => *self = v,
                None => c.fail(&format!("number {lit}"), "int"),
            },
            _ => c.fail(n.kind(), "int"),
        }
    }
    #[cfg(test)]
    fn json(&self) -> serde_json::Value {
        (*self).into()
    }
}

impl Dec for bool {
    fn go_type() -> String {
        "bool".into()
    }
    fn dec(&mut self, n: &Node, _: &[u8], c: &mut Ctx) {
        match &n.v {
            Raw::Null => {}
            Raw::Bool(b) => *self = *b,
            _ => c.fail(n.kind(), "bool"),
        }
    }
    #[cfg(test)]
    fn json(&self) -> serde_json::Value {
        (*self).into()
    }
}

/// `uint64` with the `,string` option: a JSON string holding a base-10 number (`"null"` = null).
#[derive(Default, Clone, Copy)]
pub struct Xver(pub u64);

impl Dec for Xver {
    fn go_type() -> String {
        "uint64".into()
    }
    fn dec(&mut self, n: &Node, _: &[u8], c: &mut Ctx) {
        match &n.v {
            Raw::Null => {}
            Raw::Str(s) if s == "null" => {}
            Raw::Str(s) => match (!s.starts_with('+'))
                .then(|| s.parse::<u64>().ok())
                .flatten()
            {
                Some(v) => self.0 = v,
                None => c.fail(&format!("number {s}"), "uint64"),
            },
            _ => c.fail(n.kind(), "uint64"),
        }
    }
    #[cfg(test)]
    fn json(&self) -> serde_json::Value {
        self.0.to_string().into()
    }
}

/// `*string`.
impl Dec for Option<String> {
    fn go_type() -> String {
        "string".into()
    }
    fn dec(&mut self, n: &Node, _: &[u8], c: &mut Ctx) {
        match &n.v {
            Raw::Null => *self = None,
            Raw::Str(s) => *self = Some(s.clone()),
            _ => c.fail(n.kind(), "string"),
        }
    }
    #[cfg(test)]
    fn json(&self) -> serde_json::Value {
        self.as_deref().map_or(serde_json::Value::Null, Into::into)
    }
}

/// `[]T`: `null` empties it; elements decode into the ones already there.
impl<T: Dec> Dec for Option<Vec<T>> {
    fn go_type() -> String {
        format!("[]{}", T::go_type())
    }
    fn dec(&mut self, n: &Node, src: &[u8], c: &mut Ctx) {
        match &n.v {
            Raw::Null => *self = None,
            Raw::Arr(items) => {
                let mut v = self.take().unwrap_or_default();
                v.truncate(items.len());
                while v.len() < items.len() {
                    v.push(T::default());
                }
                for (i, (slot, item)) in v.iter_mut().zip(items).enumerate() {
                    c.path.push(i.to_string());
                    slot.dec(item, src, c);
                    c.path.pop();
                    if c.err.is_some() {
                        return;
                    }
                }
                *self = Some(v);
            }
            _ => c.fail(n.kind(), &Self::go_type()),
        }
    }
    #[cfg(test)]
    fn json(&self) -> serde_json::Value {
        self.as_ref().map_or(serde_json::Value::Null, |v| {
            serde_json::Value::Array(v.iter().map(Dec::json).collect())
        })
    }
}

/// `*T` for a struct T: `null` clears it, an object fills it (allocating it first).
impl<T: Dec> Dec for Option<Box<T>> {
    fn go_type() -> String {
        T::go_type()
    }
    fn dec(&mut self, n: &Node, src: &[u8], c: &mut Ctx) {
        match &n.v {
            Raw::Null => *self = None,
            Raw::Obj(_) => self.get_or_insert_with(Box::default).dec(n, src, c),
            _ => c.fail(n.kind(), &T::go_type()),
        }
    }
    #[cfg(test)]
    fn json(&self) -> serde_json::Value {
        self.as_ref().map_or(serde_json::Value::Null, |v| v.json())
    }
}

/// `map[string]string`.
impl Dec for Option<BTreeMap<String, String>> {
    fn go_type() -> String {
        "map[string]string".into()
    }
    fn dec(&mut self, n: &Node, src: &[u8], c: &mut Ctx) {
        match &n.v {
            Raw::Null => *self = None,
            Raw::Obj(members) => {
                let m = self.get_or_insert_with(BTreeMap::new);
                for (k, v) in members {
                    let mut s = m.get(k).cloned().unwrap_or_default();
                    c.path.push(k.clone());
                    s.dec(v, src, c);
                    c.path.pop();
                    if c.err.is_some() {
                        return;
                    }
                    m.insert(k.clone(), s);
                }
            }
            _ => c.fail(n.kind(), "map[string]string"),
        }
    }
    #[cfg(test)]
    fn json(&self) -> serde_json::Value {
        self.as_ref().map_or(serde_json::Value::Null, |m| {
            m.iter()
                .map(|(k, v)| (k.clone(), serde_json::Value::from(v.as_str())))
                .collect::<serde_json::Map<_, _>>()
                .into()
        })
    }
}

/// An `any` field: what `reflect.TypeOf(v).Kind()` sees.
#[derive(Default, Clone, Debug, PartialEq)]
pub enum Any {
    #[default]
    Nil,
    Float(f64),
    Str(String),
    Bool(bool),
    Map,
    Slice,
}

/// Every number inside an `any` must fit a float64.
fn any_numbers(n: &Node, c: &mut Ctx) {
    match &n.v {
        Raw::Num(lit) if lit.parse::<f64>().map_or(true, f64::is_infinite) => {
            c.fail(&format!("number {lit}"), "float64");
        }
        Raw::Arr(items) => {
            for (i, item) in items.iter().enumerate() {
                c.path.push(i.to_string());
                any_numbers(item, c);
                c.path.pop();
            }
        }
        Raw::Obj(members) => {
            for (k, v) in members {
                c.path.push(k.clone());
                any_numbers(v, c);
                c.path.pop();
            }
        }
        _ => {}
    }
}

impl Dec for Any {
    fn go_type() -> String {
        "interface {}".into()
    }
    fn dec(&mut self, n: &Node, _: &[u8], c: &mut Ctx) {
        any_numbers(n, c);
        *self = match &n.v {
            Raw::Null => Any::Nil,
            Raw::Num(lit) => Any::Float(lit.parse().unwrap_or(0.0)),
            Raw::Str(s) => Any::Str(s.clone()),
            Raw::Bool(b) => Any::Bool(*b),
            Raw::Obj(_) => Any::Map,
            Raw::Arr(_) => Any::Slice,
        };
    }
    #[cfg(test)]
    fn json(&self) -> serde_json::Value {
        match self {
            Any::Nil => serde_json::Value::Null,
            Any::Float(f) => {
                serde_json::Number::from_f64(*f).map_or(serde_json::Value::Null, Into::into)
            }
            Any::Str(s) => s.as_str().into(),
            Any::Bool(b) => (*b).into(),
            Any::Map => serde_json::json!({}),
            Any::Slice => serde_json::json!([]),
        }
    }
}

/// `json.RawMessage`: the value's bytes as written (`null` included).
#[derive(Default, Clone)]
pub struct RawMessage(pub Option<Vec<u8>>);

impl Dec for RawMessage {
    fn go_type() -> String {
        "json.RawMessage".into()
    }
    fn dec(&mut self, n: &Node, src: &[u8], _: &mut Ctx) {
        self.0 = Some(src[n.start..n.end].to_vec());
    }
    #[cfg(test)]
    fn json(&self) -> serde_json::Value {
        // paneldump prints the raw bytes apart (NodeInfo.NetworkSettings).
        serde_json::Value::Null
    }
}

/// Field lookup: the exact JSON name, else an ASCII case-insensitive match.
fn field_index(names: &[&str], key: &str) -> Option<usize> {
    names
        .iter()
        .position(|n| *n == key)
        .or_else(|| names.iter().position(|n| n.eq_ignore_ascii_case(key)))
}

macro_rules! go_struct {
    ($name:ident, $go:literal, { $($field:ident : $ty:ty = $json:literal),* $(,)? }) => {
        #[derive(Default, Clone)]
        pub struct $name {
            $(pub $field: $ty,)*
        }

        impl Dec for $name {
            fn go_type() -> String {
                $go.into()
            }
            fn dec(&mut self, n: &Node, src: &[u8], c: &mut Ctx) {
                const NAMES: &[&str] = &[$($json),*];
                let members = match &n.v {
                    Raw::Null => return,
                    Raw::Obj(members) => members,
                    _ => return c.fail(n.kind(), $go),
                };
                for (key, v) in members {
                    let Some(idx) = field_index(NAMES, key) else {
                        continue;
                    };
                    c.path.push(key.clone());
                    let mut i = 0;
                    $(
                        if i == idx {
                            self.$field.dec(v, src, c);
                        }
                        i += 1;
                    )*
                    let _ = i;
                    c.path.pop();
                    if c.err.is_some() {
                        return;
                    }
                }
            }
            #[cfg(test)]
            fn json(&self) -> serde_json::Value {
                let mut m = serde_json::Map::new();
                $(m.insert($json.to_string(), self.$field.json());)*
                m.into()
            }
        }
    };
}

go_struct!(Route, "panel.Route", {
    id: i64 = "id",
    matches: Option<Vec<String>> = "match",
    action: String = "action",
    action_value: Option<String> = "action_value",
});

go_struct!(BaseConfig, "panel.BaseConfig", {
    push_interval: Any = "push_interval",
    pull_interval: Any = "pull_interval",
    device_online_min_traffic: i64 = "device_online_min_traffic",
    node_report_min_traffic: i64 = "node_report_min_traffic",
});

go_struct!(TlsSettings, "panel.TlsSettings", {
    server_name: String = "server_name",
    server_names: Option<Vec<String>> = "server_names",
    dest: String = "dest",
    server_port: String = "server_port",
    short_id: String = "short_id",
    short_ids: Option<Vec<String>> = "short_ids",
    private_key: String = "private_key",
    mldsa65_seed: String = "mldsa65Seed",
    xver: Xver = "xver",
    cert_mode: String = "cert_mode",
    cert_file: String = "cert_file",
    key_file: String = "key_file",
    tls_cert: String = "tls_cert",
    tls_key: String = "tls_key",
    provider: String = "provider",
    dns_env: String = "dns_env",
    reject_unknown_sni: String = "reject_unknown_sni",
});

go_struct!(CertInfo, "panel.CertInfo", {
    cert_mode: String = "CertMode",
    cert_file: String = "CertFile",
    key_file: String = "KeyFile",
    tls_cert: String = "TlsCert",
    tls_key: String = "TlsKey",
    email: String = "Email",
    cert_domain: String = "CertDomain",
    dns_env: Option<BTreeMap<String, String>> = "DNSEnv",
    provider: String = "Provider",
    reject_unknown_sni: bool = "RejectUnknownSni",
});

go_struct!(EncSettings, "panel.EncSettings", {
    mode: String = "mode",
    ticket: String = "ticket",
    server_padding: String = "server_padding",
    private_key: String = "private_key",
});

go_struct!(CommonNode, "panel.CommonNode", {
    protocol: String = "protocol",
    listen_ip: String = "listen_ip",
    server_port: i64 = "server_port",
    routes: Option<Vec<Route>> = "routes",
    base_config: Option<Box<BaseConfig>> = "base_config",
    tls: i64 = "tls",
    tls_settings: TlsSettings = "tls_settings",
    cert_info: Option<Box<CertInfo>> = "CertInfo",
    network: String = "network",
    network_settings: RawMessage = "network_settings",
    trusted_x_forwarded_for: Option<Vec<String>> = "trusted_x_forwarded_for",
    encryption: String = "encryption",
    encryption_settings: EncSettings = "encryption_settings",
    server_name: String = "server_name",
    flow: String = "flow",
    cipher: String = "cipher",
    server_key: String = "server_key",
    congestion_control: String = "congestion_control",
    zero_rtt_handshake: bool = "zero_rtt_handshake",
    padding_scheme: Option<Vec<String>> = "padding_scheme",
    up_mbps: i64 = "up_mbps",
    down_mbps: i64 = "down_mbps",
    obfs: String = "obfs",
    obfs_password: String = "obfs_password",
    ignore_client_bandwidth: bool = "ignore_client_bandwidth",
});

impl TlsSettings {
    pub fn effective_server_names(&self) -> Vec<String> {
        match &self.server_names {
            Some(v) if !v.is_empty() => v.clone(),
            _ if self.server_name.is_empty() => Vec::new(),
            _ => vec![self.server_name.clone()],
        }
    }

    pub fn primary_server_name(&self) -> String {
        self.effective_server_names()
            .into_iter()
            .next()
            .unwrap_or_default()
    }
}

/// Security types.
pub const NONE: i64 = 0;

pub struct NodeInfo {
    pub id: i64,
    pub typ: String,
    pub security: i64,
    /// `time.Duration`, nanoseconds.
    pub push_interval: i64,
    pub pull_interval: i64,
    pub tag: String,
    pub common: CommonNode,
    /// The response body: v2node-core-rs rebuilds the original's NodeInfo from it.
    pub raw: Vec<u8>,
}

/// How `GetNodeInfo` ends when it does not return a node.
#[derive(Debug, PartialEq)]
pub enum Failure {
    /// The returned error's text.
    Err(String),
    /// The Go runtime panic message: the original process dies here.
    Panic(String),
}

const NIL_DEREF: &str = "runtime error: invalid memory address or nil pointer dereference";

/// Go `strconv.Atoi` with its error ignored: syntax errors give 0, range errors saturate.
fn atoi(s: &str) -> i64 {
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return 0;
    }
    let mut v: i128 = 0;
    for c in digits.bytes() {
        v = v * 10 + i128::from(c - b'0');
        if v > i128::from(i64::MAX) + 1 {
            break;
        }
    }
    let v = if neg { -v } else { v };
    i64::try_from(v).unwrap_or(if neg { i64::MIN } else { i64::MAX })
}

/// `intervalToTime`.
fn interval_to_time(i: &Any) -> Result<i64, Failure> {
    let secs = match i {
        Any::Nil => return Err(Failure::Panic(NIL_DEREF.into())),
        Any::Str(s) => atoi(s),
        Any::Float(f) => gofmt::f64_to_i64(*f),
        Any::Bool(_) => {
            return Err(Failure::Panic(
                "reflect: call of reflect.Value.Int on bool Value".into(),
            ));
        }
        Any::Map => {
            return Err(Failure::Panic(
                "reflect: call of reflect.Value.Int on map Value".into(),
            ));
        }
        Any::Slice => {
            return Err(Failure::Panic(
                "reflect: call of reflect.Value.Int on slice Value".into(),
            ));
        }
    };
    Ok(secs.wrapping_mul(1_000_000_000))
}

/// Go `filepath.Join("/etc/v2node/", name)` for a name without separators or dots to clean.
fn etc_path(name: &str) -> String {
    format!("/etc/v2node/{name}")
}

/// Everything `GetNodeInfo` does after it decided the body is new.
pub fn build(body: &[u8], api_host: &str, node_id: i64) -> Result<NodeInfo, Failure> {
    let tree =
        gojson::parse(body).map_err(|e| Failure::Err(format!("decode node params error: {e}")))?;
    let mut cm = CommonNode::default();
    match &tree.v {
        Raw::Obj(_) | Raw::Null => {
            let mut c = Ctx {
                path: Vec::new(),
                err: None,
            };
            cm.dec(&tree, body, &mut c);
            if let Some(e) = c.err {
                return Err(Failure::Err(format!("decode node params error: {e}")));
            }
        }
        _ => {
            return Err(Failure::Err(format!(
                "decode node params error: json: cannot unmarshal {} into Go value of type panel.CommonNode",
                tree.kind()
            )));
        }
    }
    let security = match cm.protocol.as_str() {
        "vmess" | "trojan" | "hysteria2" | "tuic" | "anytls" | "vless" => cm.tls,
        "shadowsocks" => NONE,
        p => return Err(Failure::Err(format!("unsupport protocol: {p}"))),
    };
    let typ = cm.protocol.clone();
    let tag = format!("[{api_host}]-{typ}:{node_id}");
    let ts = &cm.tls_settings;
    let cert_file = if ts.cert_file.is_empty() {
        etc_path(&format!("{}{node_id}.cer", cm.protocol))
    } else {
        ts.cert_file.clone()
    };
    let key_file = if ts.key_file.is_empty() {
        etc_path(&format!("{}{node_id}.key", cm.protocol))
    } else {
        ts.key_file.clone()
    };
    let mut ci = CertInfo {
        cert_mode: ts.cert_mode.clone(),
        cert_file,
        key_file,
        email: "node\x40v2board.com".into(),
        cert_domain: ts.primary_server_name(),
        dns_env: Some(BTreeMap::new()),
        provider: ts.provider.clone(),
        reject_unknown_sni: ts.reject_unknown_sni == "1",
        ..CertInfo::default()
    };
    if ci.cert_mode == "dns" && !ts.dns_env.is_empty() {
        let env = ci.dns_env.get_or_insert_with(BTreeMap::new);
        for item in ts.dns_env.split(',') {
            if let Some((k, v)) = item.split_once('=') {
                env.insert(k.to_string(), v.to_string());
            }
        }
    }
    if ci.cert_mode == "remote" {
        ci.tls_cert = ts.tls_cert.clone();
        ci.tls_key = ts.tls_key.clone();
    }
    cm.cert_info = Some(Box::new(ci));
    let Some(base) = cm.base_config.as_deref() else {
        return Err(Failure::Panic(NIL_DEREF.into()));
    };
    let push_interval = interval_to_time(&base.push_interval)?;
    let pull_interval = interval_to_time(&base.pull_interval)?;
    Ok(NodeInfo {
        id: node_id,
        typ,
        security,
        push_interval,
        pull_interval,
        tag,
        common: cm,
        raw: body.to_vec(),
    })
}

#[cfg(test)]
impl NodeInfo {
    /// The shape `rust/tools/paneldump` prints.
    pub fn json(&self) -> serde_json::Value {
        let mut common = self.common.json();
        if let Some(m) = common.as_object_mut()
            && m.get("padding_scheme")
                .is_some_and(|v| v.is_null() || v.as_array().is_some_and(Vec::is_empty))
        {
            m.remove("padding_scheme");
        }
        let ns = self
            .common
            .network_settings
            .0
            .as_ref()
            .map_or(serde_json::Value::Null, |b| {
                String::from_utf8_lossy(b).into_owned().into()
            });
        serde_json::json!({
            "Common": common, "Id": self.id, "NetworkSettings": ns,
            "PullInterval": self.pull_interval, "PushInterval": self.push_interval,
            "Security": self.security, "Tag": self.tag, "Type": self.typ,
        })
    }
}
