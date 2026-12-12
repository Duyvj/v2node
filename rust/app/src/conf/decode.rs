//! mapstructure v2.5.0 `Decode` into conf.Conf as viper configures it: WeaklyTypedInput, the
//! string-to-slice hook, errors joined in field declaration order.

use super::value::Value;
use super::yaml::parse_int;
use super::{Conf, LogConfig, NodeConfig};
use crate::gofmt;

/// Go `strings.EqualFold` for ASCII field names: besides case, `k` matches KELVIN SIGN and `s`
/// matches LATIN SMALL LETTER LONG S (Unicode simple folding).
fn equal_fold(key: &str, field: &str) -> bool {
    let mut a = key.chars();
    let mut b = field.chars();
    loop {
        match (a.next(), b.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) => {
                let y = y.to_ascii_lowercase();
                let ok = x.to_ascii_lowercase() == y
                    || (y == 'k' && x == '\u{212a}')
                    || (y == 's' && x == '\u{17f}');
                if !ok {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

fn field<'a>(map: &'a [(String, Value)], name: &str) -> Option<&'a Value> {
    map.iter()
        .find(|(k, _)| k == name)
        .or_else(|| map.iter().find(|(k, _)| equal_fold(k, name)))
        .map(|(_, v)| v)
}

fn join(name: &str, field: &str) -> String {
    if name.is_empty() {
        field.to_string()
    } else {
        format!("{name}.{field}")
    }
}

fn unconvertible(name: &str, expected: &str, v: &Value) -> String {
    format!(
        "'{name}' expected type '{expected}', got unconvertible type '{}'",
        v.go_type()
    )
}

fn decode_string(name: &str, v: &Value, out: &mut String) -> Result<(), String> {
    *out = match v {
        Value::Null => return Ok(()),
        Value::Str(s) => s.clone(),
        Value::Bool(b) => if *b { "1" } else { "0" }.into(),
        Value::Int(i, _) => i.to_string(),
        Value::Uint(u) => u.to_string(),
        Value::Float(f) => gofmt::format_float_f(*f),
        _ => return Err(unconvertible(name, "string", v)),
    };
    Ok(())
}

fn decode_int(name: &str, v: &Value, out: &mut i64) -> Result<(), String> {
    *out = match v {
        Value::Null => return Ok(()),
        Value::Int(i, _) => *i,
        Value::Uint(u) => *u as i64,
        Value::Float(f) => gofmt::f64_to_i64(*f),
        Value::Bool(b) => i64::from(*b),
        Value::Str(s) => {
            let s = if s.is_empty() { "0" } else { s.as_str() };
            match parse_int(s.as_bytes()) {
                Ok(i) => i,
                Err(e) => {
                    return Err(format!(
                        "'{name}' cannot parse value as 'int': strconv.ParseInt: {e}"
                    ));
                }
            }
        }
        _ => return Err(unconvertible(name, "int", v)),
    };
    Ok(())
}

/// mapstructure's weak `bool` decoding (v1.0.1 `DisableSniffing`).
fn decode_bool(name: &str, v: &Value, out: &mut bool) -> Result<(), String> {
    *out = match v {
        Value::Null => return Ok(()),
        Value::Bool(b) => *b,
        Value::Int(i, _) => *i != 0,
        Value::Uint(u) => *u != 0,
        Value::Float(f) => *f != 0.0,
        Value::Str(s) => match s.as_str() {
            "" => false,
            "1" | "t" | "T" | "true" | "TRUE" | "True" => true,
            "0" | "f" | "F" | "false" | "FALSE" | "False" => false,
            _ => {
                return Err(format!(
                    "cannot parse '{name}' as bool: strconv.ParseBool: parsing \"{s}\": invalid syntax"
                ));
            }
        },
        _ => return Err(unconvertible(name, "bool", v)),
    };
    Ok(())
}

/// `decodeStruct`: the struct's map, or the "expected a map or struct" error.
type Fields = [(String, Value)];

fn struct_map<'a>(name: &str, v: &'a Value) -> Result<Option<&'a Fields>, Vec<String>> {
    match v {
        Value::Null => Ok(None),
        Value::Map(m) => Ok(Some(m)),
        other => Err(vec![format!(
            "'{name}' expected a map or struct, got \"{}\"",
            other.go_kind()
        )]),
    }
}

fn decode_log(name: &str, v: &Value, out: &mut LogConfig) -> Result<(), Vec<String>> {
    let Some(m) = struct_map(name, v)? else {
        return Ok(());
    };
    let mut errs = Vec::new();
    for (tag, slot) in [
        ("Level", &mut out.level),
        ("Output", &mut out.output),
        ("Access", &mut out.access),
    ] {
        if let Some(fv) = field(m, tag)
            && let Err(e) = decode_string(&join(name, tag), fv, slot)
        {
            errs.push(e);
        }
    }
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

fn decode_node(name: &str, v: &Value, out: &mut NodeConfig) -> Result<(), Vec<String>> {
    let Some(m) = struct_map(name, v)? else {
        return Ok(());
    };
    let mut errs = Vec::new();
    let mut push = |r: Result<(), String>| {
        if let Err(e) = r {
            errs.push(e);
        }
    };
    if let Some(fv) = field(m, "ApiHost") {
        push(decode_string(&join(name, "ApiHost"), fv, &mut out.api_host));
    }
    if let Some(fv) = field(m, "NodeID") {
        push(decode_int(&join(name, "NodeID"), fv, &mut out.node_id));
    }
    if let Some(fv) = field(m, "ApiKey") {
        push(decode_string(&join(name, "ApiKey"), fv, &mut out.key));
    }
    if let Some(fv) = field(m, "Timeout") {
        push(decode_int(&join(name, "Timeout"), fv, &mut out.timeout));
    }
    if let Some(fv) = field(m, "RetryCount")
        && !matches!(fv, Value::Null)
    {
        let mut n = 0;
        let r = decode_int(&join(name, "RetryCount"), fv, &mut n);
        if r.is_ok() {
            out.retry_count = Some(n);
        }
        push(r);
    }
    if let Some(fv) = field(m, "DisableSniffing") {
        push(decode_bool(
            &join(name, "DisableSniffing"),
            fv,
            &mut out.disable_sniffing,
        ));
    }
    if let Some(fv) = field(m, "Core") {
        push(decode_string(&join(name, "Core"), fv, &mut out.core));
    }
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

fn decode_nodes(
    name: &str,
    v: &Value,
    out: &mut Option<Vec<NodeConfig>>,
) -> Result<(), Vec<String>> {
    // The string-to-slice hook, then `decodeSlice` lifting anything else into one element.
    let items: Vec<Value> = match v {
        Value::Null => return Ok(()),
        Value::Str(s) if s.is_empty() => Vec::new(),
        Value::Str(s) => s.split(',').map(|p| Value::Str(p.to_string())).collect(),
        Value::Seq(items) => items.clone(),
        Value::Map(m) if m.is_empty() => Vec::new(),
        other => vec![other.clone()],
    };
    let mut nodes = out.take().unwrap_or_default();
    nodes.truncate(items.len());
    let mut errs = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if nodes.len() <= i {
            nodes.push(NodeConfig::default());
        }
        if let Err(e) = decode_node(&format!("{name}[{i}]"), item, &mut nodes[i]) {
            errs.extend(e);
        }
    }
    *out = Some(nodes);
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

/// `v.Unmarshal(p)`: decodes `settings` into `conf`, keeping what decoded before an error.
pub fn unmarshal(settings: &[(String, Value)], conf: &mut Conf) -> Result<(), String> {
    let mut errs = Vec::new();
    if let Some(v) = field(settings, "Log")
        && let Err(e) = decode_log("Log", v, &mut conf.log)
    {
        errs.extend(e);
    }
    if let Some(v) = field(settings, "Nodes")
        && let Err(e) = decode_nodes("Nodes", v, &mut conf.nodes)
    {
        errs.extend(e);
    }
    if let Some(v) = field(settings, "PprofPort")
        && let Err(e) = decode_int("PprofPort", v, &mut conf.pprof_port)
    {
        errs.push(e);
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "decoding failed due to the following error(s):\n\n{}",
            errs.join("\n")
        ))
    }
}
