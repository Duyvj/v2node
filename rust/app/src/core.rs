//! The connection to `v2node-core`, the Go data plane (ADR-001, ADR-009, ADR-011, ADR-016).
//!
//! The core is started with `--socket <path>` and its stdin piped: it exits when this process
//! does. Calls are gRPC unary calls (`/v2node.Core/Call`, JSON messages) over that Unix socket.
//! When the core dies (a panic in the original's code), this process exits with its status, as
//! the original single process would have.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http2::SendRequest;
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::{Value, json};

use crate::panel::{NodeInfo, UserInfo, UserTraffic};

pub struct Core {
    sender: SendRequest<Full<Bytes>>,
    /// Kept open for the core's lifetime: closing it stops the core.
    _stdin: tokio::process::ChildStdin,
}

/// `v2node-core` next to this executable, or `$V2NODE_CORE`.
fn core_path() -> PathBuf {
    if let Some(p) = std::env::var_os("V2NODE_CORE").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("v2node-core")))
        .unwrap_or_else(|| PathBuf::from("v2node-core"))
}

/// Ends this process with the core's exit status.
fn exit_like(status: std::io::Result<std::process::ExitStatus>) -> ! {
    let code = status.ok().and_then(|s| s.code()).unwrap_or(2);
    std::process::exit(code)
}

/// Go `[]byte` in JSON: standard base64.
fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// `disable_sniffing` is a v1.0.1 addition (not in the original): sent only when set.
pub fn node_raw(n: &NodeInfo, conf: &crate::conf::NodeConfig) -> Value {
    let mut v = json!({"body": base64(&n.raw), "api_host": conf.api_host, "node_id": n.id});
    if conf.disable_sniffing {
        v["disable_sniffing"] = json!(true);
    }
    v
}

fn users_json(users: &[UserInfo]) -> Value {
    users
        .iter()
        .map(|u| {
            json!({"id": u.id, "uuid": u.uuid, "speed_limit": u.speed_limit,
                   "device_limit": u.device_limit})
        })
        .collect()
}

fn alive_json(alive: &[(i64, i64)]) -> Value {
    let mut m = serde_json::Map::new();
    for (k, v) in alive {
        m.insert(k.to_string(), json!(v));
    }
    Value::Object(m)
}

fn err_of(v: &Value) -> Result<(), String> {
    match v.get("err").and_then(Value::as_str) {
        Some(e) => Err(e.to_string()),
        None => Ok(()),
    }
}

impl Core {
    /// Starts the core and connects to it.
    pub async fn spawn() -> Result<Core, String> {
        let socket = std::env::temp_dir().join(format!("v2node-core-{}.sock", std::process::id()));
        let path = core_path();
        let mut child = tokio::process::Command::new(&path)
            .arg("--socket")
            .arg(&socket)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| format!("start {}: {e}", path.display()))?;
        let stdin = child.stdin.take().ok_or("core stdin")?;
        let mut stream = None;
        for _ in 0..400 {
            if let Ok(Some(status)) = child.try_wait() {
                exit_like(Ok(status));
            }
            if let Ok(s) = tokio::net::UnixStream::connect(&socket).await {
                stream = Some(s);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let stream = stream.ok_or("v2node-core did not open its socket")?;
        let (sender, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
                .await
                .map_err(|e| e.to_string())?;
        tokio::spawn(conn);
        // The original is one process: when the core dies, so does this one.
        tokio::spawn(async move { exit_like(child.wait().await) });
        Ok(Core {
            sender,
            _stdin: stdin,
        })
    }

    async fn try_call(&self, req: &Value) -> Result<Value, String> {
        let msg = serde_json::to_vec(req).map_err(|e| e.to_string())?;
        let len = u32::try_from(msg.len()).map_err(|e| e.to_string())?;
        let mut frame = Vec::with_capacity(msg.len() + 5);
        frame.push(0);
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(&msg);
        let request = hyper::Request::post("http://localhost/v2node.Core/Call")
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(Full::new(Bytes::from(frame)))
            .map_err(|e| e.to_string())?;
        let mut sender = self.sender.clone();
        sender.ready().await.map_err(|e| e.to_string())?;
        let resp = sender
            .send_request(request)
            .await
            .map_err(|e| e.to_string())?;
        let (parts, body) = resp.into_parts();
        let collected = body.collect().await.map_err(|e| e.to_string())?;
        let status = collected
            .trailers()
            .and_then(|t| t.get("grpc-status"))
            .or_else(|| parts.headers.get("grpc-status"))
            .map(|v| v.as_bytes().to_vec());
        if status.as_deref() != Some(b"0") {
            return Err(format!("grpc status {status:?}"));
        }
        let data = collected.to_bytes();
        let payload = data.get(5..).ok_or("short grpc message")?;
        serde_json::from_slice(payload).map_err(|e| e.to_string())
    }

    /// One call. A broken connection means the core died: the exit watcher ends this process.
    async fn call(&self, req: Value) -> Value {
        match self.try_call(&req).await {
            Ok(v) => v,
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(10)).await;
                std::process::exit(2)
            }
        }
    }

    /// serverHandle's (first) or reload's logrus setup, pprof and `limiter.Init()` (first).
    pub async fn log(&self, c: &crate::conf::Conf, first: bool) {
        self.call(json!({"op": "log", "first": first, "level": c.log.level,
                         "output": c.log.output, "pprof": c.pprof_port}))
            .await;
    }

    /// `core.New(c)` + `Start(infos)`; a node fetched as unchanged (304) is nil.
    pub async fn start(
        &self,
        c: &crate::conf::Conf,
        infos: &[(Option<&NodeInfo>, &crate::conf::NodeConfig)],
    ) -> Result<(), String> {
        let nodes: Vec<Value> = infos
            .iter()
            .map(|(n, conf)| n.map_or(Value::Null, |n| node_raw(n, conf)))
            .collect();
        let r = self
            .call(
                json!({"op": "core_start", "level": c.log.level, "output": c.log.output,
                         "access": c.log.access, "nodes": nodes}),
            )
            .await;
        err_of(&r)
    }

    /// `defer v2core.Close()` as serverHandle returns: the core closes and exits at once, as the
    /// original process does; this process exits with it.
    pub async fn close_and_exit(&self) -> ! {
        let _ = self.try_call(&json!({"op": "close_exit"})).await;
        tokio::time::sleep(Duration::from_secs(10)).await;
        std::process::exit(0)
    }

    pub async fn close(&self) -> Result<(), String> {
        err_of(&self.call(json!({"op": "core_close"})).await)
    }

    pub async fn add_node(&self, tag: &str, node: &Value) -> Result<(), String> {
        err_of(
            &self
                .call(json!({"op": "add_node", "tag": tag, "node": node}))
                .await,
        )
    }

    pub async fn del_node(&self, tag: &str) -> Result<(), String> {
        err_of(&self.call(json!({"op": "del_node", "tag": tag})).await)
    }

    pub async fn add_users(
        &self,
        tag: &str,
        node: &Value,
        users: &[UserInfo],
    ) -> Result<i64, String> {
        let r = self
            .call(json!({"op": "add_users", "tag": tag, "node": node, "users": users_json(users)}))
            .await;
        err_of(&r)?;
        Ok(r.get("added").and_then(Value::as_i64).unwrap_or(0))
    }

    pub async fn del_users(
        &self,
        tag: &str,
        node: &Value,
        users: &[UserInfo],
    ) -> Result<(), String> {
        let r = self
            .call(json!({"op": "del_users", "tag": tag, "node": node, "users": users_json(users)}))
            .await;
        err_of(&r)
    }

    /// `GetUserTrafficSlice`.
    pub async fn traffic(&self, tag: &str, min: i64) -> Vec<UserTraffic> {
        let r = self
            .call(json!({"op": "traffic", "tag": tag, "min": min}))
            .await;
        r.get("traffic")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|t| UserTraffic {
                uid: t["UID"].as_i64().unwrap_or(0),
                upload: t["Upload"].as_i64().unwrap_or(0),
                download: t["Download"].as_i64().unwrap_or(0),
            })
            .collect()
    }

    pub async fn limiter_add(
        &self,
        typ: &str,
        tag: &str,
        users: &[UserInfo],
        alive: &[(i64, i64)],
    ) {
        self.call(json!({"op": "limiter_add", "type": typ, "tag": tag,
                         "users": users_json(users), "alive": alive_json(alive)}))
            .await;
    }

    pub async fn limiter_del(&self, tag: &str) {
        self.call(json!({"op": "limiter_del", "tag": tag})).await;
    }

    pub async fn limiter_alive(&self, tag: &str, alive: &[(i64, i64)]) {
        self.call(json!({"op": "limiter_alive", "tag": tag, "alive": alive_json(alive)}))
            .await;
    }

    pub async fn limiter_update(
        &self,
        tag: &str,
        added: &[UserInfo],
        deleted: &[UserInfo],
        modified: &[UserInfo],
    ) {
        self.call(
            json!({"op": "limiter_update", "tag": tag, "added": users_json(added),
                         "deleted": users_json(deleted), "modified": users_json(modified)}),
        )
        .await;
    }

    /// `GetOnlineDevice`: (uid, ip) pairs.
    pub async fn online(&self, tag: &str) -> Result<Vec<(i64, String)>, String> {
        let r = self.call(json!({"op": "online", "tag": tag})).await;
        err_of(&r)?;
        Ok(r.get("online")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|o| {
                (
                    o["UID"].as_i64().unwrap_or(0),
                    o["IP"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect())
    }

    pub async fn request_cert(&self, node: &Value) -> Result<(), String> {
        err_of(&self.call(json!({"op": "request_cert", "node": node})).await)
    }

    pub async fn renew_cert(&self, tag: &str, node: &Value) {
        self.call(json!({"op": "renew_cert", "tag": tag, "node": node}))
            .await;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_matches_go() {
        assert_eq!(super::base64(b""), "");
        assert_eq!(super::base64(b"f"), "Zg==");
        assert_eq!(super::base64(b"fo"), "Zm8=");
        assert_eq!(super::base64(b"foo"), "Zm9v");
        assert_eq!(super::base64(b"{\"a\":1}"), "eyJhIjoxfQ==");
    }
}
