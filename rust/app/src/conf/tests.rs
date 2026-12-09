//! The recorded corpus: fixtures/conf/spec.jsonl loaded by the original
//! (`rust/tools/confdump`) gave fixtures/conf/expected.jsonl; the port must give the same.
//! A case whose only difference is the wording of a parser error passes only when its name is in
//! fixtures/conf/wording-approved.txt, which the user approves case by case (ADR-019).

use serde_json::{Value as J, json};

use super::{Conf, load_from_path};

const SPEC: &str = include_str!("../../fixtures/conf/spec.jsonl");
const EXPECTED: &str = include_str!("../../fixtures/conf/expected.jsonl");
const APPROVED: &str = include_str!("../../fixtures/conf/wording-approved.txt");

fn to_json(c: &Conf) -> J {
    let nodes = c.nodes.as_ref().map(|nodes| {
        nodes
            .iter()
            .map(|n| {
                json!({"APIHost": n.api_host, "NodeID": n.node_id, "Key": n.key,
                       "Timeout": n.timeout, "RetryCount": n.retry_count})
            })
            .collect::<Vec<_>>()
    });
    json!({
        "LogConfig": {"Level": c.log.level, "Output": c.log.output, "Access": c.log.access},
        "NodeConfigs": nodes,
        "PprofPort": c.pprof_port,
    })
}

#[test]
fn corpus_matches_original() {
    let work = std::env::temp_dir().join(format!("v2node-conf-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).expect("work dir");
    let specs: Vec<J> = SPEC
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("spec line"))
        .collect();
    for s in &specs {
        let p = work.join(s["name"].as_str().expect("name"));
        if s["dir"].as_bool() == Some(true) {
            std::fs::create_dir_all(&p).expect("dir");
        } else {
            std::fs::write(&p, s["text"].as_str().unwrap_or("")).expect("write");
        }
    }
    let approved: Vec<&str> = APPROVED
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let prefix = format!("{}/", work.display());
    let mut failures = Vec::new();
    let mut wording = Vec::new();
    for line in EXPECTED.lines().filter(|l| !l.trim().is_empty()) {
        let e: J = serde_json::from_str(line).expect("expected line");
        let name = e["name"].as_str().expect("name");
        let path = format!("{prefix}{name}");
        let mut c = Conf::new();
        let got = match load_from_path(&mut c, path.as_bytes()) {
            Ok(()) => json!({"conf": to_json(&c)}),
            Err(err) => json!({"err": err.replace(&prefix, "@W/")}),
        };
        let results = e["results"].as_array().expect("results");
        if results.contains(&got) {
            continue;
        }
        let both_errors =
            got.get("err").is_some() && results.iter().all(|r| r.get("err").is_some());
        if both_errors && approved.contains(&name) {
            continue;
        }
        let msg = format!(
            "{name}\n  want: {}\n  got:  {got}",
            J::Array(results.clone())
        );
        if both_errors {
            wording.push(msg);
        } else {
            failures.push(msg);
        }
    }
    let _ = std::fs::remove_dir_all(&work);
    for w in &wording {
        eprintln!("WORDING ONLY (needs approval): {w}");
    }
    for f in &failures {
        eprintln!("MISMATCH: {f}");
    }
    assert!(
        failures.is_empty() && wording.is_empty(),
        "{} behaviour mismatches, {} wording-only differences",
        failures.len(),
        wording.len()
    );
}
