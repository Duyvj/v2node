//! `api/v2board`: the V2board panel client (`panel.Client`).

pub mod http;
mod jsontext;
pub mod node;
pub mod users;

#[cfg(test)]
mod tests;

use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

pub use node::NodeInfo;
pub use users::UserInfo;

/// What a panel call returns instead of a value.
#[derive(Debug, Clone)]
pub enum Error {
    /// A transport failure (resty already logged it).
    Http(http::Fail),
    /// An error the method built itself.
    Text(String),
    /// The original panics here and the process dies.
    Panic(String),
}

impl Error {
    /// `errors.Is(err, context.DeadlineExceeded)`.
    pub fn is_deadline(&self) -> bool {
        matches!(self, Error::Http(f) if f.deadline)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Http(h) => f.write_str(&h.text),
            Error::Text(t) | Error::Panic(t) => f.write_str(t),
        }
    }
}

pub struct UserTraffic {
    pub uid: i64,
    pub upload: i64,
    pub download: i64,
}

pub struct Client {
    http: http::Client,
    pub api_host: String,
    #[expect(
        dead_code,
        reason = "kept like panel.Client.Token, which nothing reads"
    )]
    pub token: String,
    pub node_id: i64,
    node_etag: Mutex<String>,
    user_etag: Mutex<String>,
    response_body_hash: Mutex<String>,
    /// Where `GetUserAlive` prints (`fmt.Printf`, stdout); tests capture it.
    pub stdout: Option<Arc<Mutex<String>>>,
}

/// Go `encoding/json` string escaping (HTML-safe, short escapes, U+2028/2029, U+FFFD).
fn json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", c as u32))
            }
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `json.Marshal(map[int]V)`: keys sorted as strings.
fn json_int_map<V>(entries: Vec<(i64, V)>, value: impl Fn(&mut String, &V)) -> Vec<u8> {
    let mut m: Vec<(String, V)> = Vec::new();
    for (k, v) in entries {
        let k = k.to_string();
        match m.iter_mut().find(|(k2, _)| *k2 == k) {
            Some(slot) => slot.1 = v,
            None => m.push((k, v)),
        }
    }
    m.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::from("{");
    for (i, (k, v)) in m.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(k);
        out.push_str("\":");
        value(&mut out, v);
    }
    out.push('}');
    out.into_bytes()
}

fn get(m: &Mutex<String>) -> String {
    m.lock().map(|s| s.clone()).unwrap_or_default()
}

fn set(m: &Mutex<String>, v: String) {
    if let Ok(mut s) = m.lock() {
        *s = v;
    }
}

impl Client {
    /// `panel.New`.
    pub fn new(c: &crate::conf::NodeConfig) -> Client {
        let retry = c
            .retry_count
            .unwrap_or(crate::conf::DEFAULT_NODE_RETRY_COUNT);
        Client {
            http: http::Client::new(&c.api_host, c.node_id, &c.key, c.timeout, retry),
            api_host: c.api_host.clone(),
            token: c.key.clone(),
            node_id: c.node_id,
            node_etag: Mutex::default(),
            user_etag: Mutex::default(),
            response_body_hash: Mutex::default(),
            stdout: None,
        }
    }

    /// `GetNodeInfo`: `Ok(None)` when nothing changed.
    pub async fn get_node_info(&self, ctx: http::Ctx) -> Result<Option<NodeInfo>, Error> {
        let r = self
            .http
            .request(
                http::Method::Get,
                "/api/v2/server/config",
                &[("If-None-Match", get(&self.node_etag))],
                None,
                false,
                ctx,
            )
            .await
            .map_err(Error::Http)?;
        let Some(r) = r else {
            return Err(Error::Text("received nil response".into()));
        };
        if r.status == 304 {
            return Ok(None);
        }
        let hash: String = Sha256::digest(&r.body)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if get(&self.response_body_hash) == hash {
            return Ok(None);
        }
        set(&self.response_body_hash, hash);
        set(&self.node_etag, r.header("etag"));
        match node::build(&r.body, &self.api_host, self.node_id) {
            Ok(n) => Ok(Some(n)),
            Err(node::Failure::Err(e)) => Err(Error::Text(e)),
            Err(node::Failure::Panic(p)) => Err(Error::Panic(p)),
        }
    }

    /// A new inbound needs the complete list even when the panel has not changed.
    pub fn reset_user_etag(&self) {
        set(&self.user_etag, String::new());
    }

    /// `GetUserList`: `Ok(None)` is Go's nil slice (304 or an empty list).
    pub async fn get_user_list(&self, ctx: http::Ctx) -> Result<Option<Vec<UserInfo>>, Error> {
        let r = self
            .http
            .request(
                http::Method::Get,
                "/api/v1/server/UniProxy/user",
                &[
                    ("If-None-Match", get(&self.user_etag)),
                    ("X-Response-Format", "msgpack".into()),
                ],
                None,
                true,
                ctx,
            )
            .await
            .map_err(Error::Http)?;
        let Some(r) = r else {
            return Err(Error::Text("received nil response or raw response".into()));
        };
        if r.status == 304 {
            return Ok(None);
        }
        if let Some(f) = r.body_err {
            // The decoder hits the read error (`%w` keeps errors.Is(DeadlineExceeded)).
            return Err(Error::Http(http::Fail {
                text: format!("decode user list error: {}", f.text),
                deadline: f.deadline,
            }));
        }
        let users = if r.header("content-type").contains("application/x-msgpack") {
            users::decode_msgpack(&r.body)
                .map_err(|e| Error::Text(format!("decode user list error: {e}")))?
        } else {
            users::decode_json(&r.body).map_err(Error::Text)?
        };
        set(&self.user_etag, r.header("etag"));
        Ok(users)
    }

    fn print(&self, s: &str) {
        match &self.stdout {
            Some(buf) => {
                if let Ok(mut b) = buf.lock() {
                    b.push_str(s);
                }
            }
            None => {
                use std::io::Write;
                let mut out = std::io::stdout();
                let _ = out.write_all(s.as_bytes());
                let _ = out.flush();
            }
        }
    }

    /// `GetUserAlive`: `Ok(None)` is a nil map (the caller keeps its old list).
    pub async fn get_user_alive(&self, ctx: http::Ctx) -> Result<Option<Vec<(i64, i64)>>, Error> {
        let r = match self
            .http
            .request(
                http::Method::Get,
                "/api/v1/server/UniProxy/alivelist",
                &[],
                None,
                false,
                ctx,
            )
            .await
        {
            Err(f) if f.deadline => return Err(Error::Http(f)),
            Err(_) | Ok(None) => return Ok(Some(Vec::new())),
            Ok(Some(r)) => r,
        };
        if r.status >= 399 {
            return Ok(Some(Vec::new()));
        }
        match users::decode_alive(&r.body) {
            Ok(m) => Ok(m),
            Err(e) => {
                self.print(&format!("unmarshal user alive list error: {e}"));
                Ok(Some(Vec::new()))
            }
        }
    }

    /// `ReportUserTraffic`.
    pub async fn report_user_traffic(
        &self,
        traffic: &[UserTraffic],
        ctx: http::Ctx,
    ) -> Result<(), Error> {
        let body = json_int_map(
            traffic
                .iter()
                .map(|t| (t.uid, [t.upload, t.download]))
                .collect(),
            |out, v| out.push_str(&format!("[{},{}]", v[0], v[1])),
        );
        self.http
            .request(
                http::Method::Post,
                "/api/v1/server/UniProxy/push",
                &[],
                Some(body),
                false,
                ctx,
            )
            .await
            .map_err(Error::Http)?;
        Ok(())
    }

    /// `ReportNodeOnlineUsers`.
    pub async fn report_node_online_users(
        &self,
        data: &[(i64, Vec<String>)],
        ctx: http::Ctx,
    ) -> Result<(), Error> {
        let body = json_int_map(data.to_vec(), |out, v: &Vec<String>| {
            out.push('[');
            for (i, s) in v.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_string(out, s);
            }
            out.push(']');
        });
        self.http
            .request(
                http::Method::Post,
                "/api/v1/server/UniProxy/alive",
                &[],
                Some(body),
                false,
                ctx,
            )
            .await
            .map_err(Error::Http)?;
        Ok(())
    }
}
