//! viper's TOML (go-toml/v2) and dotenv (subosito/gotenv `StrictParse`) codecs.
//! TOML syntax error wording is best-effort (ADR-019).

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;

use super::value::{Value, map_set};

fn toml_value(v: toml::Value) -> Value {
    match v {
        toml::Value::String(s) => Value::Str(s),
        toml::Value::Integer(i) => Value::Int(i, "int64"),
        toml::Value::Float(f) => Value::Float(f),
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Datetime(d) => Value::Foreign(match (d.date, d.time, d.offset) {
            (_, _, Some(_)) => "time.Time",
            (Some(_), Some(_), None) => "toml.LocalDateTime",
            (Some(_), None, None) => "toml.LocalDate",
            _ => "toml.LocalTime",
        }),
        toml::Value::Array(items) => Value::Seq(items.into_iter().map(toml_value).collect()),
        toml::Value::Table(t) => {
            Value::Map(t.into_iter().map(|(k, v)| (k, toml_value(v))).collect())
        }
    }
}

pub fn toml_decode(text: &str) -> Result<Vec<(String, Value)>, String> {
    match text.parse::<toml::Table>() {
        Ok(t) => Ok(t.into_iter().map(|(k, v)| (k, toml_value(v))).collect()),
        Err(e) => Err(format!("toml: {}", toml_message(text, &e))),
    }
}

/// go-toml/v2's wording for the errors the `toml` crate words differently (best-effort, ADR-019).
fn toml_message(text: &str, e: &toml::de::Error) -> String {
    let msg = e.message().trim_end();
    let span = e.span().unwrap_or(0..0);
    let at = text.get(span.clone()).unwrap_or("").trim();
    let at_eof = span.start >= text.trim_end().len();
    if msg == "duplicate key" {
        return format!("key {at} is already defined");
    }
    if msg.starts_with("invalid type: integer")
        && at
            .bytes()
            .all(|c| c.is_ascii_digit() || c == b'-' || c == b'+')
    {
        return format!(
            "couldn't parse decimal number: strconv.ParseInt: parsing \"{at}\": value out of range"
        );
    }
    if msg.starts_with("unclosed table") && at_eof {
        return "expected character ] but the document ended here".into();
    }
    if at_eof && (msg.starts_with("string values must be quoted") || msg.starts_with("expected")) {
        return "expected value, not eof".into();
    }
    msg.to_string()
}

fn line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // gotenv linePattern with Go RE2's ASCII `\s` and `\w`.
        Regex::new(
            r#"\A[\t\n\f\r ]*(?:export[\t\n\f\r ]+)?([0-9A-Za-z_\.]+)(?:[\t\n\f\r ]*=[\t\n\f\r ]*|:[\t\n\f\r ]+?)('(?:'|[^'])*'|"(?:"|[^"])*"|[^#\n]+)?[\t\n\f\r ]*(?:[\t\n\f\r ]*#.*)?\z"#,
        )
        .unwrap_or_else(|_| unreachable!())
    })
}

fn unescape_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\([^$])").unwrap_or_else(|_| unreachable!()))
}

fn var_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(\\)?(\$)(\{?([A-Z0-9_]+)?\}?)").unwrap_or_else(|_| unreachable!())
    })
}

fn var_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\$)(\{?([A-Z0-9_]+)\}?)").unwrap_or_else(|_| unreachable!()))
}

fn var_replacement(s: &str, env: &HashMap<String, String>) -> String {
    if s.is_empty() {
        return String::new();
    }
    if let Some(rest) = s.strip_prefix('\\') {
        return rest.to_string();
    }
    let Some(caps) = var_name_re().captures(s) else {
        return s.to_string();
    };
    let name = caps.get(3).map_or("", |m| m.as_str());
    if let Ok(v) = std::env::var(name) {
        return v;
    }
    if let Some(v) = env.get(name) {
        return v.clone();
    }
    String::new()
}

fn parse_line(
    s: &str,
    env: &mut HashMap<String, String>,
    order: &mut Vec<String>,
) -> Result<(), String> {
    let Some(rm) = line_re().captures(s) else {
        let st = s.trim();
        if st.is_empty() || st.starts_with('#') {
            return Ok(());
        }
        if st.starts_with("export") {
            let mut parts = st.splitn(2, ' ');
            parts.next();
            if let Some(name) = parts.next()
                && !env.contains_key(name)
            {
                return Err(format!("line `{st}` has an unset variable"));
            }
        }
        return Err(format!("line `{s}` doesn't match format"));
    };
    let key = rm.get(1).map_or("", |m| m.as_str()).trim().to_string();
    let mut val = rm.get(2).map_or("", |m| m.as_str()).trim().to_string();
    let (mut hsq, mut hdq) = (false, false);
    if val.len() >= 2 {
        let b = val.as_bytes();
        let l = b.len() - 1;
        hdq = b[0] == b'"' && b[l] == b'"';
        hsq = b[0] == b'\'' && b[l] == b'\'';
        if hsq || hdq {
            val = val[1..l].to_string();
        }
    }
    if hdq {
        val = val.replace("\\n", "\n").replace("\\r", "\r");
        val = unescape_re().replace_all(&val, "$1").into_owned();
    }
    if !hsq {
        val = var_re()
            .replace_all(&val, |c: &regex::Captures| var_replacement(&c[0], env))
            .into_owned();
    }
    if !env.contains_key(&key) {
        order.push(key.clone());
    }
    env.insert(key, val);
    Ok(())
}

/// Lines split on CR, LF or CRLF (gotenv `splitLines`).
fn split_lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        match rest.find(['\r', '\n']) {
            None => {
                out.push(rest);
                break;
            }
            Some(i) => {
                out.push(&rest[..i]);
                let mut eol = i + 1;
                if rest.as_bytes()[i] == b'\r' && rest.as_bytes().get(eol) == Some(&b'\n') {
                    eol += 1;
                }
                rest = &rest[eol..];
            }
        }
    }
    out
}

pub fn dotenv_decode(text: &str) -> Result<Vec<(String, Value)>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines = split_lines(text);
    let mut env = HashMap::new();
    let mut order = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let mut line = lines[i].trim().to_string();
        i += 1;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut quote: Option<char> = None;
        let idx = line.find('=').or_else(|| line.find(':'));
        if let Some(idx) = idx
            && idx > 0
            && idx < line.len() - 1
        {
            let val = line[idx + 1..].trim();
            if let Some(q) = val.chars().next().filter(|c| *c == '"' || *c == '\'') {
                quote = Some(q);
                let inner = val[1..].trim();
                if let Some(j) = inner.rfind(q)
                    && val.as_bytes().get(j) != Some(&b'\\')
                {
                    quote = None;
                }
            }
        }
        while let Some(q) = quote {
            let Some(l) = lines.get(i) else { break };
            i += 1;
            line.push('\n');
            line.push_str(l);
            if let Some(j) = l.rfind(q) {
                if j > 0 && l.as_bytes()[j - 1] == b'\\' {
                    continue;
                }
                quote = None;
            }
        }
        if quote.is_some() {
            return Err("missing quotes".into());
        }
        parse_line(&line, &mut env, &mut order)?;
    }
    let mut out = Vec::new();
    for k in order {
        if let Some(v) = env.remove(&k) {
            map_set(&mut out, k, Value::Str(v));
        }
    }
    Ok(out)
}
