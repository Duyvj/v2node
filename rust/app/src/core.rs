//! The connection to `v2node-core-rs`, the data plane (ADR-001, ADR-009, ADR-011, ADR-016,
//! ADR-027).
//!
//! The core is started with `--socket <path>` and its stdin piped: it exits when this process
//! does. Calls are gRPC unary calls (`/v2node.Core/Call`, JSON messages) over that Unix socket.
//! When the core dies, this process exits with its status, as the original single process
//! would have.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http2::SendRequest;
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::{Value, json};

use crate::panel::{NodeInfo, UserInfo, UserTraffic};

/// The data-plane process.
pub struct Core {
    sender: SendRequest<Full<Bytes>>,
    /// Kept open for the core's lifetime: closing it stops the core.
    _stdin: tokio::process::ChildStdin,
}

const CORE_NAME: &str = "v2node-core-rs";
pub const MAX_CALL_TIME: Duration = Duration::from_secs(300);
const EXIT_GRACE: Duration = Duration::from_secs(10);

tokio::task_local! {
    // Periodic work uses the original task budget for each RPC. Calls outside
    // a periodic task (including startup and reload) use the five-minute cap.
    pub static CALL_TIME: Duration;
}

fn channel_error(op: &str, reason: &str) {
    crate::logrus::log(
        crate::logrus::Level::Error,
        b"Core control channel failed, exiting",
        &[("op", op.as_bytes()), ("err", reason.as_bytes())],
    );
}

/// The core next to this executable, or `$V2NODE_CORE_RS`.
fn core_path() -> PathBuf {
    if let Some(p) = std::env::var_os("V2NODE_CORE_RS").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join(CORE_NAME)))
        .unwrap_or_else(|| PathBuf::from(CORE_NAME))
}

/// The core's socket path, removed when the core dies.
static SOCKET: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Ends this process with the core's exit status. An abnormal exit is logged first (the core
/// prints its own panic, if any, before that).
fn exit_like(status: std::io::Result<std::process::ExitStatus>) -> ! {
    if !status.as_ref().is_ok_and(|s| s.success()) {
        let text = match &status {
            Ok(s) => s.to_string(),
            Err(e) => e.to_string(),
        };
        crate::logrus::log(
            crate::logrus::Level::Error,
            format!("{CORE_NAME} exited, exiting").as_bytes(),
            &[("status", text.as_bytes())],
        );
    }
    let code = status.ok().and_then(|s| s.code()).unwrap_or(2);
    // A core that died could not remove its socket.
    if let Some(socket) = SOCKET.get() {
        let _ = std::fs::remove_file(socket);
    }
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

/// `disable_sniffing` (v1.0.1) is an addition, not in the original: sent only when set.
pub fn node_raw(n: &NodeInfo, conf: &crate::conf::NodeConfig) -> Value {
    let mut v = json!({"body": base64(&n.raw), "api_host": conf.api_host, "node_id": n.id});
    if conf.disable_sniffing {
        v["disable_sniffing"] = json!(true);
    }
    v
}

fn log_req(c: &crate::conf::Conf, first: bool) -> Value {
    json!({"op": "log", "first": first, "level": c.log.level,
           "output": c.log.output, "pprof": c.pprof_port})
}

/// `core.New(c)` + `Start(infos)`; a node fetched as unchanged (304) is nil.
fn start_req(
    c: &crate::conf::Conf,
    infos: &[(Option<&NodeInfo>, &crate::conf::NodeConfig)],
) -> Value {
    let nodes: Vec<Value> = infos
        .iter()
        .map(|(n, conf)| n.map_or(Value::Null, |n| node_raw(n, conf)))
        .collect();
    json!({"op": "core_start", "level": c.log.level, "output": c.log.output,
           "access": c.log.access, "nodes": nodes})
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
    /// Starts the core and connects to it. A core that cannot be started is an error here; one
    /// that exits before or after opening its socket ends this process with its status.
    pub async fn spawn(_c: &crate::conf::Conf) -> Result<Core, String> {
        let socket = std::env::temp_dir().join(format!("{CORE_NAME}-{}.sock", std::process::id()));
        let _ = SOCKET.set(socket.clone());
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
        let stream = stream.ok_or_else(|| format!("{CORE_NAME} did not open its socket"))?;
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

    /// An application error in a valid reply belongs to the caller. On a broken
    /// channel, give the child watcher its original grace period to report status.
    async fn call(&self, req: Value) -> Value {
        let op = req["op"].as_str().unwrap_or("unknown");
        let limit = CALL_TIME.try_with(|d| *d).unwrap_or(MAX_CALL_TIME);
        match tokio::time::timeout(limit, self.try_call(&req)).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                channel_error(op, &e);
                tokio::time::sleep(EXIT_GRACE).await;
                std::process::exit(2)
            }
            Err(_) if limit < MAX_CALL_TIME => {
                // The periodic task owns recovery at this deadline. A slow call
                // is a local error until the five-minute watchdog expires.
                json!({"err": format!("{op} call timed out after {limit:?}")})
            }
            Err(_) => {
                channel_error(op, &format!("call timed out after {limit:?}"));
                std::process::exit(2)
            }
        }
    }

    /// serverHandle's (first) or reload's logrus setup, pprof and `limiter.Init()` (first).
    pub async fn log(&self, c: &crate::conf::Conf, first: bool) {
        self.call(log_req(c, first)).await;
    }

    /// `core.New(c)` + `Start(infos)`; a node fetched as unchanged (304) is nil.
    pub async fn start(
        &self,
        c: &crate::conf::Conf,
        infos: &[(Option<&NodeInfo>, &crate::conf::NodeConfig)],
    ) -> Result<(), String> {
        err_of(&self.call(start_req(c, infos)).await)
    }

    /// `defer v2core.Close()` as serverHandle returns: the core closes and exits at once (status
    /// 0), as the original process does, and this process exits with the core's status through
    /// the exit watcher. Allow 10 s for shutdown. A stalled RPC exits with 2.
    pub async fn close_and_exit(&self) -> ! {
        // A normal close exits the child before it replies. The watcher then
        // propagates its exit status. Bound the request as well as the wait.
        let until = tokio::time::Instant::now() + EXIT_GRACE;
        if tokio::time::timeout_at(until, self.try_call(&json!({"op": "close_exit"})))
            .await
            .is_err()
        {
            channel_error("close_exit", "call timed out after 10s");
            std::process::exit(2);
        }
        tokio::time::sleep_until(until).await;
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

    /// Every `cert_mode`, ACME (`dns`, `http`) included (ADR-026).
    pub async fn request_cert(&self, node: &Value) -> Result<(), String> {
        err_of(&self.call(json!({"op": "request_cert", "node": node})).await)
    }

    /// `renewCertTask` (ACME modes only); the core logs its own errors.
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
