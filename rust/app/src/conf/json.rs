//! viper's JSON codec: Go `json.Unmarshal(b, &map[string]any{})` as built with
//! GOEXPERIMENT=jsonv2 (v1 API on the v2 engine), with its error texts
//! (rust/app/fixtures/conf/expected.jsonl holds the recorded ones).

use super::value::{Value, map_set};
use crate::gojson::{self, Node, Raw};

/// The first number (in input order) that does not fit a float64, with its path (`.Nodes.0.NodeID`).
fn overflow(n: &Node, path: &mut Vec<String>) -> Option<(String, String)> {
    match &n.v {
        Raw::Num(text) if text.parse::<f64>().map_or(true, f64::is_infinite) => {
            let p: String = path.iter().map(|p| format!(".{p}")).collect();
            Some((text.clone(), p))
        }
        Raw::Arr(items) => items.iter().enumerate().find_map(|(i, item)| {
            path.push(i.to_string());
            let r = overflow(item, path);
            path.pop();
            r
        }),
        Raw::Obj(members) => members.iter().find_map(|(k, v)| {
            path.push(k.clone());
            let r = overflow(v, path);
            path.pop();
            r
        }),
        _ => None,
    }
}

fn convert(n: Node) -> Value {
    match n.v {
        Raw::Null => Value::Null,
        Raw::Bool(b) => Value::Bool(b),
        Raw::Num(text) => Value::Float(text.parse().unwrap_or(f64::INFINITY)),
        Raw::Str(s) => Value::Str(s),
        Raw::Arr(items) => Value::Seq(items.into_iter().map(convert).collect()),
        Raw::Obj(members) => {
            let mut map = Vec::new();
            for (k, v) in members {
                map_set(&mut map, k, convert(v));
            }
            Value::Map(map)
        }
    }
}

/// The top-level map, or the codec's error text.
pub fn decode(b: &[u8]) -> Result<Vec<(String, Value)>, String> {
    let n = gojson::parse(b)?;
    if !matches!(n.v, Raw::Obj(_) | Raw::Null) {
        return Err(format!(
            "json: cannot unmarshal {} into Go value of type map[string]interface {{}}",
            n.kind()
        ));
    }
    if let Some((text, path)) = overflow(&n, &mut Vec::new()) {
        return Err(format!(
            "json: cannot unmarshal number {text} into Go struct field {path} of type float64"
        ));
    }
    match convert(n) {
        Value::Map(m) => Ok(m),
        _ => Ok(Vec::new()),
    }
}
