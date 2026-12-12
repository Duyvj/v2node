//! The panel client against the original's recorded behaviour: `rust/tools/paneldump` ran the
//! Go client over `fixtures/panel/spec.jsonl` and wrote `fixtures/panel/expected.jsonl`
//! (request bytes, results, errors, stdout). This test replays the same canned responses.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use serde_json::{Value as J, json};

use super::{Client, Error, UserTraffic};

const SPEC: &str = include_str!("../../fixtures/panel/spec.jsonl");
const EXPECTED: &str = include_str!("../../fixtures/panel/expected.jsonl");

fn status_text(code: u64) -> &'static str {
    match code {
        200 => "OK",
        304 => "Not Modified",
        404 => "Not Found",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Status",
    }
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap_or(0))
        .collect()
}

/// The same canned server as paneldump's: one response per request, in order.
fn serve(listener: TcpListener, pending: Arc<Mutex<VecDeque<J>>>, tx: mpsc::Sender<String>) {
    let host = format!(
        "http://{}",
        listener
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_default()
    );
    for conn in listener.incoming() {
        let host = host.clone();
        let Ok(conn) = conn else { return };
        let pending = pending.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut w = match conn.try_clone() {
                Ok(w) => w,
                Err(_) => return,
            };
            let mut r = BufReader::new(conn);
            loop {
                let mut head = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0u8; length];
                if r.read_exact(&mut body).is_err() {
                    return;
                }
                let Some(st) = pending.lock().ok().and_then(|mut p| p.pop_front()) else {
                    return;
                };
                let _ = tx.send(head + &String::from_utf8_lossy(&body));
                if let Some(ms) = st["delay_ms"].as_u64() {
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                }
                if st["close"].as_bool() == Some(true) {
                    return;
                }
                let payload = if let Some(h) = st["body_hex"].as_str() {
                    hex(h)
                } else {
                    st["body"].as_str().unwrap_or("").as_bytes().to_vec()
                };
                let status = st["status"].as_u64().unwrap_or(200);
                let mut resp =
                    format!("HTTP/1.1 {status} {}\r\n", status_text(status)).into_bytes();
                if let Some(h) = st["headers"].as_object() {
                    let mut keys: Vec<&String> = h.keys().collect();
                    keys.sort();
                    for k in keys {
                        resp.extend_from_slice(
                            format!(
                                "{k}: {}\r\n",
                                h[k].as_str().unwrap_or("").replace("@HOST", &host)
                            )
                            .as_bytes(),
                        );
                    }
                }
                resp.extend_from_slice(
                    format!("Content-Length: {}\r\n\r\n", payload.len()).as_bytes(),
                );
                resp.extend_from_slice(&payload);
                if w.write_all(&resp).is_err() {
                    return;
                }
            }
        });
    }
}

/// Numbers compare as float64 (Go and serde_json spell them differently); Go's random
/// `cannot`/`unable to` is one word.
fn norm(v: &J) -> J {
    match v {
        J::Number(n) => json!(n.as_f64()),
        J::Array(a) => J::Array(a.iter().map(norm).collect()),
        J::Object(o) => J::Object(o.iter().map(|(k, v)| (k.clone(), norm(v))).collect()),
        J::String(s) => J::String(s.replace("unable to unmarshal", "cannot unmarshal")),
        other => other.clone(),
    }
}

async fn run_case(spec: &J, host: &str, addr: &str, rx: &mpsc::Receiver<String>) -> Vec<J> {
    let n = &spec["node"];
    let api_host = n["ApiHost"].as_str().unwrap_or("");
    let api_host = if api_host.is_empty() {
        host.to_string()
    } else {
        api_host.replace("@HOST", host)
    };
    let nc = crate::conf::NodeConfig {
        api_host,
        node_id: n["NodeID"].as_i64().unwrap_or(0),
        key: n["ApiKey"].as_str().unwrap_or("").to_string(),
        timeout: n["Timeout"].as_i64().unwrap_or(0),
        retry_count: n["RetryCount"].as_i64(),
        disable_sniffing: false,
        core: String::new(),
    };
    let mut c = Client::new(&nc);
    let out = Arc::new(Mutex::new(String::new()));
    c.stdout = Some(out.clone());
    let mut steps = Vec::new();
    for st in spec["steps"].as_array().into_iter().flatten() {
        if st["skip"].as_bool() == Some(true) {
            continue;
        }
        let mut o = serde_json::Map::new();
        let result: Result<Option<J>, Error> = match st["call"].as_str().unwrap_or("") {
            "node" => c.get_node_info(None).await.map(|r| {
                Some(r.map_or(json!("nil"), |n| {
                    serde_json::from_str(&n.json().to_string().replace(host, "@HOST")).unwrap_or(J::Null)
                }))
            }),
            "user" => c.get_user_list(None).await.map(|r| {
                Some(r.map_or(json!("nil"), |u| {
                    J::Array(
                        u.iter()
                            .map(|u| json!({"id": u.id, "uuid": u.uuid, "speed_limit": u.speed_limit, "device_limit": u.device_limit}))
                            .collect(),
                    )
                }))
            }),
            "alive" => c.get_user_alive(None).await.map(|r| {
                Some(r.map_or(json!("nil"), |m| {
                    J::Object(m.iter().map(|(k, v)| (k.to_string(), json!(v))).collect())
                }))
            }),
            "push" => {
                let mut t: Vec<UserTraffic> = st["push"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(k, v)| UserTraffic {
                        uid: k.parse().unwrap_or(0),
                        upload: v[0].as_i64().unwrap_or(0),
                        download: v[1].as_i64().unwrap_or(0),
                    })
                    .collect();
                t.sort_by_key(|x| x.uid.to_string());
                c.report_user_traffic(&t, None).await.map(|()| None)
            }
            "online" => {
                let d: Vec<(i64, Vec<String>)> = st["online"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(k, v)| {
                        let ips = v.as_array().into_iter().flatten().map(|s| s.as_str().unwrap_or("").to_string()).collect();
                        (k.parse().unwrap_or(0), ips)
                    })
                    .collect();
                c.report_node_online_users(&d, None).await.map(|()| None)
            }
            other => panic!("unknown call {other}"),
        };
        let request: String = rx.try_iter().map(|r| r.replace(addr, "@ADDR")).collect();
        o.insert("request".into(), json!(request));
        match result {
            Ok(Some(v)) => {
                o.insert("result".into(), v);
            }
            Ok(None) => {}
            Err(Error::Panic(p)) => {
                o.insert("panic".into(), json!(p));
            }
            Err(e) => {
                o.insert("err".into(), json!(e.to_string().replace(host, "@HOST")));
            }
        }
        let printed = std::mem::take(&mut *out.lock().unwrap_or_else(|e| e.into_inner()));
        if !printed.is_empty() {
            o.insert("stdout".into(), json!(printed));
        }
        steps.push(J::Object(o));
    }
    steps
}

#[test]
fn panel_client_matches_original() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| panic!("runtime: {e}"));
    let specs: Vec<J> = SPEC
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("spec"))
        .collect();
    let expected: Vec<J> = EXPECTED
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("expected"))
        .collect();
    assert_eq!(specs.len(), expected.len());
    let mut failures = Vec::new();
    let mut compared = 0;
    for (spec, want) in specs.iter().zip(&expected) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        let host = format!("http://{addr}");
        let pending = Arc::new(Mutex::new(
            spec["steps"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect(),
        ));
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || serve(listener, pending, tx));
        let got = rt.block_on(run_case(spec, &host, &addr, &rx));
        let want_steps: Vec<J> = want["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|s| {
                let mut s = s.clone();
                if let Some(o) = s.as_object_mut() {
                    o.entry("request").or_insert(json!(""));
                }
                s
            })
            .collect();
        for (i, (g, w)) in got.iter().zip(&want_steps).enumerate() {
            compared += 1;
            if norm(g) != norm(w) {
                failures.push(format!(
                    "{} #{}\n  want: {w}\n  got:  {g}",
                    spec["name"],
                    i + 1
                ));
            }
        }
        if got.len() != want_steps.len() {
            failures.push(format!(
                "{}: {} steps, want {}",
                spec["name"],
                got.len(),
                want_steps.len()
            ));
        }
    }
    for f in &failures {
        println!("MISMATCH {f}");
    }
    println!("compared {compared} steps of {} cases", specs.len());
    assert!(compared >= 243, "the corpus shrank");
    assert!(failures.is_empty(), "{} panel steps differ", failures.len());
}
