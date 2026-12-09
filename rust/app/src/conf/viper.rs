//! viper v1.21.0 between the codec and mapstructure: `insensitiviseMap`, then `Unmarshal`'s
//! `getSettings(AllKeys())` rebuild (rust/research/config-loading.md section 2).

use super::value::{Value, map_get, map_set};
use crate::gofmt;

fn lower(s: &str) -> String {
    String::from_utf8_lossy(&gofmt::to_lower(s.as_bytes())).into_owned()
}

fn insensitive_value(v: Value) -> Value {
    match v {
        Value::Map(m) => Value::Map(insensitivise(m)),
        Value::Seq(items) => Value::Seq(items.into_iter().map(insensitive_value).collect()),
        other => other,
    }
}

/// `insensitiviseMap`. Go ranges over a map, so when keys collide the result depends on the
/// iteration order, except that a non-lower-case key always beats the lower-case one. Here the
/// last non-lower-case key in file order wins.
pub fn insensitivise(m: Vec<(String, Value)>) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let (already, other): (Vec<_>, Vec<_>) = m.into_iter().partition(|(k, _)| lower(k) == *k);
    for (k, v) in already.into_iter().chain(other) {
        map_set(&mut out, lower(&k), insensitive_value(v));
    }
    out
}

/// `AllKeys` over the config map: dotted leaf keys; a map is never a leaf, an array always is.
pub fn all_keys(m: &[(String, Value)]) -> Vec<String> {
    fn flatten(shadow: &mut Vec<String>, m: &[(String, Value)], prefix: &str) {
        if !prefix.is_empty() && shadow.iter().any(|k| k == prefix) {
            return;
        }
        let prefix = if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}.")
        };
        for (k, v) in m {
            let full = format!("{prefix}{k}");
            match v {
                Value::Map(inner) => flatten(shadow, inner, &full),
                _ => {
                    let key = lower(&full);
                    if !shadow.contains(&key) {
                        shadow.push(key);
                    }
                }
            }
        }
    }
    let mut keys = Vec::new();
    flatten(&mut keys, m, "");
    keys
}

/// `searchIndexableWithPathPrefixes`: the longest dotted prefix first.
fn search<'a>(source: &'a Value, path: &[&str]) -> Option<&'a Value> {
    if path.is_empty() {
        return Some(source);
    }
    for i in (1..=path.len()).rev() {
        let prefix = lower(&path[..i].join("."));
        let next = match source {
            Value::Map(m) => map_get(m, &prefix),
            Value::Seq(items) => prefix.parse::<usize>().ok().and_then(|idx| items.get(idx)),
            _ => None,
        };
        let Some(next) = next else { continue };
        if i == path.len() {
            if matches!(next, Value::Null) {
                continue;
            }
            return Some(next);
        }
        if matches!(next, Value::Map(_) | Value::Seq(_))
            && let Some(found) = search(next, &path[i..])
        {
            return Some(found);
        }
    }
    None
}

/// `getSettings(AllKeys())`: every non-nil leaf, rebuilt into nested maps.
pub fn settings(config: Vec<(String, Value)>) -> Vec<(String, Value)> {
    let keys = all_keys(&config);
    let root = Value::Map(config);
    let mut out: Vec<(String, Value)> = Vec::new();
    for k in keys {
        let path: Vec<&str> = k.split('.').collect();
        let Some(value) = search(&root, &path) else {
            continue;
        };
        let value = value.clone();
        let (last, parents) = path.split_last().unwrap_or((&"", &[]));
        deep_set(&mut out, parents, lower(last), value);
    }
    out
}

/// `deepSearch` then the innermost assignment: a missing or non-map step becomes a new map.
fn deep_set(m: &mut Vec<(String, Value)>, parents: &[&str], last: String, value: Value) {
    let Some((p, rest)) = parents.split_first() else {
        map_set(m, last, value);
        return;
    };
    let idx = match m.iter().position(|(key, _)| key == p) {
        Some(i) => {
            if !matches!(m[i].1, Value::Map(_)) {
                m[i].1 = Value::Map(Vec::new());
            }
            i
        }
        None => {
            m.push(((*p).to_string(), Value::Map(Vec::new())));
            m.len() - 1
        }
    };
    if let Value::Map(inner) = &mut m[idx].1 {
        deep_set(inner, rest, last, value);
    }
}
