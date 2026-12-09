//! The values viper's decoders hand to mapstructure, with the Go type each one has.

/// A decoded config value. Maps keep file order; Go's map order is random and only matters in
/// the collision cases documented in rust/research/config-loading.md section 2.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    /// A signed integer and its Go type name (`int` from YAML, `int64` from TOML).
    Int(i64, &'static str),
    /// YAML integers above `i64::MAX`.
    Uint(u64),
    Float(f64),
    Str(String),
    Seq(Vec<Value>),
    Map(Vec<(String, Value)>),
    /// A value mapstructure cannot convert: `time.Time`, `toml.LocalDate`, ...
    Foreign(&'static str),
}

impl Value {
    /// `reflect.TypeOf(v).String()`.
    pub fn go_type(&self) -> &'static str {
        match self {
            Value::Null => "<nil>",
            Value::Bool(_) => "bool",
            Value::Int(_, t) => t,
            Value::Uint(_) => "uint64",
            Value::Float(_) => "float64",
            Value::Str(_) => "string",
            Value::Seq(_) => "[]interface {}",
            Value::Map(_) => "map[string]interface {}",
            Value::Foreign(t) => t,
        }
    }

    /// `reflect.Kind.String()`.
    pub fn go_kind(&self) -> &'static str {
        match self {
            Value::Null => "invalid",
            Value::Bool(_) => "bool",
            Value::Int(_, t) => t,
            Value::Uint(_) => "uint64",
            Value::Float(_) => "float64",
            Value::Str(_) => "string",
            Value::Seq(_) => "slice",
            Value::Map(_) => "map",
            Value::Foreign(_) => "struct",
        }
    }
}

/// Inserts like a Go map assignment: an existing key keeps its place and takes the new value.
pub fn map_set(map: &mut Vec<(String, Value)>, key: String, value: Value) {
    match map.iter_mut().find(|(k, _)| *k == key) {
        Some(slot) => slot.1 = value,
        None => map.push((key, value)),
    }
}

pub fn map_get<'a>(map: &'a [(String, Value)], key: &str) -> Option<&'a Value> {
    map.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

/// Go `fmt.Sprint` of a scalar map key (`cast.ToStringMap`).
pub fn key_string(v: &Value) -> String {
    match v {
        Value::Null => "<nil>".into(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i, _) => i.to_string(),
        Value::Uint(u) => u.to_string(),
        Value::Float(f) => crate::gofmt::format_float_v(*f),
        Value::Str(s) => s.clone(),
        Value::Seq(_) | Value::Map(_) | Value::Foreign(_) => format!("{v:?}"),
    }
}
