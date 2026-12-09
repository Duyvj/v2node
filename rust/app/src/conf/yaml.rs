//! viper's YAML codec: go.yaml.in/yaml/v3 `Unmarshal` into `map[string]any`. The events come from
//! yaml-rust2; the scalar resolution, merge keys, duplicate-key and type errors follow go-yaml
//! v3 (resolve.go, decode.go). Syntax error wording is best-effort (ADR-019).

use std::collections::HashMap;

use regex::Regex;
use yaml_rust2::parser::{Event, MarkedEventReceiver, Parser, Tag};
use yaml_rust2::scanner::{Marker, TScalarStyle};

use super::value::{Value, key_string, map_set};
use crate::gofmt;

#[derive(Clone, Debug)]
enum Node {
    Scalar {
        text: String,
        style: TScalarStyle,
        tag: Option<Tag>,
        line: usize,
    },
    Seq(Vec<Node>, usize),
    Map(Vec<(Node, Node)>, usize),
}

impl Node {
    fn line(&self) -> usize {
        match self {
            Node::Scalar { line, .. } | Node::Seq(_, line) | Node::Map(_, line) => *line,
        }
    }
}

enum Open {
    Seq(Vec<Node>, usize, usize),
    Map(Vec<Node>, usize, usize),
}

#[derive(Default)]
struct Builder {
    stack: Vec<Open>,
    anchors: HashMap<usize, Node>,
    docs: Vec<Option<Node>>,
    root: Option<Node>,
}

impl Builder {
    fn push(&mut self, node: Node, anchor: usize) {
        if anchor > 0 {
            self.anchors.insert(anchor, node.clone());
        }
        match self.stack.last_mut() {
            Some(Open::Seq(items, _, _) | Open::Map(items, _, _)) => items.push(node),
            None => self.root = Some(node),
        }
    }
}

impl MarkedEventReceiver for Builder {
    fn on_event(&mut self, ev: Event, mark: Marker) {
        let line = mark.line();
        match ev {
            Event::DocumentStart => self.root = None,
            Event::DocumentEnd => self.docs.push(self.root.take()),
            Event::Scalar(text, style, anchor, tag) => self.push(
                Node::Scalar {
                    text,
                    style,
                    tag,
                    line,
                },
                anchor,
            ),
            Event::Alias(id) => {
                let node = self.anchors.get(&id).cloned().unwrap_or(Node::Scalar {
                    text: String::new(),
                    style: TScalarStyle::Plain,
                    tag: None,
                    line,
                });
                self.push(node, 0);
            }
            Event::SequenceStart(anchor, _) => self.stack.push(Open::Seq(Vec::new(), anchor, line)),
            Event::MappingStart(anchor, _) => self.stack.push(Open::Map(Vec::new(), anchor, line)),
            Event::SequenceEnd | Event::MappingEnd => match self.stack.pop() {
                Some(Open::Seq(items, anchor, line)) => self.push(Node::Seq(items, line), anchor),
                Some(Open::Map(items, anchor, line)) => {
                    let mut pairs = Vec::new();
                    let mut it = items.into_iter();
                    while let (Some(k), Some(v)) = (it.next(), it.next()) {
                        pairs.push((k, v));
                    }
                    self.push(Node::Map(pairs, line), anchor);
                }
                None => {}
            },
            Event::Nothing | Event::StreamStart | Event::StreamEnd => {}
        }
    }
}

fn yaml_float_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[-+]?(\.[0-9]+|[0-9]+(\.[0-9]*)?)([eE][-+]?[0-9]+)?$")
            .unwrap_or_else(|_| unreachable!())
    })
}

fn timestamp_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^[0-9]{4}-[0-9]{1,2}-[0-9]{1,2}(([Tt][0-9]{1,2}:[0-9]{1,2}:[0-9]{1,2}(\.[0-9]+)?(Z|[-+][0-9]{2}:[0-9]{2}))|( [0-9]{1,2}:[0-9]{1,2}:[0-9]{1,2}(\.[0-9]+)?))?$",
        )
        .unwrap_or_else(|_| unreachable!())
    })
}

/// go-yaml v3 `resolve` for an untagged plain scalar: (short tag, value).
fn resolve_plain(s: &str) -> (&'static str, Value) {
    let hint = match s.as_bytes().first() {
        None => b'N',
        Some(b'+' | b'-') => b'S',
        Some(b'0'..=b'9') => b'D',
        Some(b'y' | b'Y' | b'n' | b'N' | b't' | b'T' | b'f' | b'F' | b'o' | b'O' | b'~') => b'M',
        Some(b'.') => b'.',
        Some(_) => 0,
    };
    if hint == 0 {
        return ("!!str", Value::Str(s.into()));
    }
    match s {
        "true" | "True" | "TRUE" => return ("!!bool", Value::Bool(true)),
        "false" | "False" | "FALSE" => return ("!!bool", Value::Bool(false)),
        "" | "~" | "null" | "Null" | "NULL" => return ("!!null", Value::Null),
        ".nan" | ".NaN" | ".NAN" => return ("!!float", Value::Float(f64::NAN)),
        ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF" => {
            return ("!!float", Value::Float(f64::INFINITY));
        }
        "-.inf" | "-.Inf" | "-.INF" => return ("!!float", Value::Float(f64::NEG_INFINITY)),
        "<<" => return ("!!merge", Value::Str(s.into())),
        _ => {}
    }
    match hint {
        b'.' => {
            if let Some(f) = go_parse_float(s) {
                return ("!!float", Value::Float(f));
            }
        }
        b'D' | b'S' => {
            if timestamp_re().is_match(s) {
                return ("!!timestamp", Value::Foreign("time.Time"));
            }
            let plain = s.replace('_', "");
            if let Ok(i) = parse_int(plain.as_bytes()) {
                return ("!!int", Value::Int(i, "int"));
            }
            if let Ok(u) = parse_uint(plain.as_bytes()) {
                return ("!!int", Value::Uint(u));
            }
            if yaml_float_re().is_match(&plain)
                && let Some(f) = go_parse_float(&plain)
            {
                return ("!!float", Value::Float(f));
            }
            let radix = |rest: &str, neg: bool, base: u32| -> Option<Value> {
                let digits = if neg {
                    format!("-{rest}")
                } else {
                    rest.to_string()
                };
                if let Ok(i) = i64::from_str_radix(&digits, base) {
                    return Some(Value::Int(i, "int"));
                }
                if !neg && let Ok(u) = u64::from_str_radix(rest, base) {
                    return Some(Value::Uint(u));
                }
                None
            };
            let found = if let Some(rest) = plain.strip_prefix("0b") {
                radix(rest, false, 2)
            } else if let Some(rest) = plain.strip_prefix("-0b") {
                radix(rest, true, 2)
            } else if let Some(rest) = plain.strip_prefix("0o") {
                radix(rest, false, 8)
            } else if let Some(rest) = plain.strip_prefix("-0o") {
                radix(rest, true, 8)
            } else {
                None
            };
            if let Some(v) = found {
                return ("!!int", v);
            }
        }
        _ => {}
    }
    ("!!str", Value::Str(s.into()))
}

/// Go `strconv.ParseFloat(s, 64)` for the decimal forms YAML hands it.
fn go_parse_float(s: &str) -> Option<f64> {
    let valid = s
        .bytes()
        .all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'E' | b'+' | b'-'));
    if !valid || !s.bytes().any(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse::<f64>().ok().filter(|f| f.is_finite())
}

/// Go `strconv.ParseUint(s, 0, 64)`.
pub fn parse_uint(s: &[u8]) -> Result<u64, &'static str> {
    const SYNTAX: &str = "invalid syntax";
    const RANGE: &str = "value out of range";
    if s.is_empty() {
        return Err(SYNTAX);
    }
    let s0 = s;
    let mut s = s;
    let mut base: u64 = 10;
    if s[0] == b'0' {
        let lower = s.get(1).map(u8::to_ascii_lowercase);
        if s.len() >= 3 && lower == Some(b'b') {
            base = 2;
            s = &s[2..];
        } else if s.len() >= 3 && lower == Some(b'o') {
            base = 8;
            s = &s[2..];
        } else if s.len() >= 3 && lower == Some(b'x') {
            base = 16;
            s = &s[2..];
        } else {
            base = 8;
            s = &s[1..];
        }
    }
    let cutoff = u64::MAX / base + 1;
    let mut underscores = false;
    let mut n: u64 = 0;
    for &c in s {
        let d = match c {
            b'_' => {
                underscores = true;
                continue;
            }
            b'0'..=b'9' => c - b'0',
            _ if c.to_ascii_lowercase().is_ascii_lowercase() => c.to_ascii_lowercase() - b'a' + 10,
            _ => return Err(SYNTAX),
        };
        if u64::from(d) >= base {
            return Err(SYNTAX);
        }
        if n >= cutoff {
            return Err(RANGE);
        }
        n *= base;
        let Some(n1) = n.checked_add(u64::from(d)) else {
            return Err(RANGE);
        };
        n = n1;
    }
    if underscores && !underscore_ok(s0) {
        return Err(SYNTAX);
    }
    Ok(n)
}

/// Go `strconv.underscoreOK`.
fn underscore_ok(s: &[u8]) -> bool {
    let mut saw = b'^';
    let mut s = s;
    if let Some(b'-' | b'+') = s.first() {
        s = &s[1..];
    }
    let mut i = 0;
    let mut hex = false;
    if s.len() >= 2 && s[0] == b'0' && matches!(s[1].to_ascii_lowercase(), b'b' | b'o' | b'x') {
        i = 2;
        saw = b'0';
        hex = s[1].eq_ignore_ascii_case(&b'x');
    }
    while i < s.len() {
        let c = s[i];
        i += 1;
        if c.is_ascii_digit() || (hex && (b'a'..=b'f').contains(&c.to_ascii_lowercase())) {
            saw = b'0';
            continue;
        }
        if c == b'_' {
            if saw != b'0' {
                return false;
            }
            saw = b'_';
            continue;
        }
        if saw == b'_' {
            return false;
        }
        saw = b'!';
    }
    saw != b'_'
}

/// Go `strconv.ParseInt(s, 0, 64)`.
pub fn parse_int(s: &[u8]) -> Result<i64, &'static str> {
    if s.is_empty() {
        return Err("invalid syntax");
    }
    let (neg, rest) = match s[0] {
        b'+' => (false, &s[1..]),
        b'-' => (true, &s[1..]),
        _ => (false, s),
    };
    let un = parse_uint(rest)?;
    let cutoff = 1u64 << 63;
    if !neg && un >= cutoff {
        return Err("value out of range");
    }
    if neg && un > cutoff {
        return Err("value out of range");
    }
    Ok(if neg {
        (un as i64).wrapping_neg()
    } else {
        un as i64
    })
}

fn is_str_tag(tag: &Option<Tag>) -> bool {
    tag.as_ref().is_some_and(|t| t.suffix == "str")
}

fn scalar(text: &str, style: TScalarStyle, tag: &Option<Tag>) -> (&'static str, Value) {
    if style != TScalarStyle::Plain || is_str_tag(tag) {
        return ("!!str", Value::Str(text.into()));
    }
    resolve_plain(text)
}

struct Decoder {
    terrors: Vec<String>,
}

impl Decoder {
    fn value(&mut self, n: &Node) -> Value {
        match n {
            Node::Scalar {
                text, style, tag, ..
            } => scalar(text, *style, tag).1,
            Node::Seq(items, _) => Value::Seq(items.iter().map(|i| self.value(i)).collect()),
            Node::Map(pairs, _) => Value::Map(self.mapping(pairs, false)),
        }
    }

    fn key(&mut self, k: &Node, top: bool) -> String {
        match k {
            // A `map[string]any` key takes the scalar's text; a nested map with other keys
            // is `map[any]any`, which viper turns into strings with `fmt.Sprint`.
            Node::Scalar {
                text, style, tag, ..
            } => {
                let (short, v) = scalar(text, *style, tag);
                if short == "!!null" {
                    if top { String::new() } else { "<nil>".into() }
                } else if top || short == "!!str" {
                    text.clone()
                } else {
                    key_string(&v)
                }
            }
            other => key_string(&self.value(other)),
        }
    }

    fn mapping(&mut self, pairs: &[(Node, Node)], top: bool) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        let mut merges = Vec::new();
        for (i, (k, v)) in pairs.iter().enumerate() {
            if let Node::Scalar {
                text,
                style: TScalarStyle::Plain,
                tag: None,
                ..
            } = k
                && text == "<<"
            {
                merges.push(v);
                continue;
            }
            if let Node::Scalar { text: kt, line, .. } = k {
                for (kj, _) in &pairs[..i] {
                    if let Node::Scalar {
                        text: jt, line: jl, ..
                    } = kj
                        && jt == kt
                    {
                        let q = String::from_utf8_lossy(&gofmt::quote(kt.as_bytes())).into_owned();
                        self.terrors.push(format!(
                            "line {line}: mapping key {q} already defined at line {jl}"
                        ));
                    }
                }
            }
            let key = self.key(k, top);
            let value = self.value(v);
            map_set(&mut out, key, value);
        }
        for m in merges {
            let sources: Vec<&Node> = match m {
                Node::Seq(items, _) => items.iter().collect(),
                other => vec![other],
            };
            for src in sources {
                if let Node::Map(p, _) = src {
                    for (k, v) in self.mapping(p, top) {
                        if !out.iter().any(|(ok, _)| *ok == k) {
                            out.push((k, v));
                        }
                    }
                }
            }
        }
        out
    }
}

/// The top-level map, or the codec's error text (without viper's prefix).
pub fn decode(text: &str) -> Result<Vec<(String, Value)>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut b = Builder::default();
    let mut parser = Parser::new_from_str(text);
    if let Err(e) = parser.load(&mut b, false) {
        // libyaml's wording where yaml-rust2 words it differently (best-effort, ADR-019).
        let info = e.info();
        let info = if info.starts_with("tabs disallowed") {
            "found character that cannot start any token".to_string()
        } else if let Some((_, rest)) = info.split_once(", expected ")
            && info.starts_with("while parsing")
        {
            format!("did not find expected {rest}")
        } else {
            info.to_string()
        };
        return Err(format!("yaml: line {}: {info}", e.marker().line()));
    }
    let root = b.docs.into_iter().next().flatten();
    let mut d = Decoder {
        terrors: Vec::new(),
    };
    let out = match &root {
        None => Vec::new(),
        Some(Node::Map(pairs, _)) => d.mapping(pairs, true),
        Some(
            n @ Node::Scalar {
                text, style, tag, ..
            },
        ) => {
            let (short, _) = scalar(text, *style, tag);
            if short != "!!null" {
                let shown = if text.chars().count() > 10 {
                    format!(" `{}...`", text.chars().take(7).collect::<String>())
                } else {
                    format!(" `{text}`")
                };
                d.terrors.push(format!(
                    "line {}: cannot unmarshal {short}{shown} into map[string]interface {{}}",
                    n.line()
                ));
            }
            Vec::new()
        }
        Some(n @ Node::Seq(..)) => {
            d.terrors.push(format!(
                "line {}: cannot unmarshal !!seq into map[string]interface {{}}",
                n.line()
            ));
            Vec::new()
        }
    };
    if !d.terrors.is_empty() {
        return Err(format!(
            "yaml: unmarshal errors:\n  {}",
            d.terrors.join("\n  ")
        ));
    }
    Ok(out)
}
