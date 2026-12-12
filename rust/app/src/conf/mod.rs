//! conf/conf.go: `New` and `LoadFromPath` with viper v1.21.0 + mapstructure v2.5.0 semantics
//! (rust/research/config-loading.md; the recorded corpus is fixtures/conf/).

mod decode;
mod formats;
mod json;
mod value;
mod viper;
mod yaml;

use std::ffi::OsStr;
use std::io::Read;

use crate::gofmt;

pub const DEFAULT_NODE_RETRY_COUNT: i64 = 1;
pub const DEFAULT_NODE_TIMEOUT: i64 = 15;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LogConfig {
    pub level: String,
    pub output: String,
    pub access: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NodeConfig {
    pub api_host: String,
    pub node_id: i64,
    pub key: String,
    pub timeout: i64,
    pub retry_count: Option<i64>,
    /// `DisableSniffing`: v1.0.1 addition, not in the original (sniffing is always on there).
    pub disable_sniffing: bool,
    /// `Core`: v1.1.0 addition (`"shoes"` chose the Rust core). Since v1.2.0 every node is
    /// served by `v2node-core-rs`; the value is still accepted and ignored (ADR-027).
    pub core: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Conf {
    pub log: LogConfig,
    /// `nil` and empty differ in the original (`Nodes: []` vs no `Nodes`).
    pub nodes: Option<Vec<NodeConfig>>,
    pub pprof_port: i64,
}

impl Conf {
    /// `conf.New()`.
    pub fn new() -> Conf {
        Conf {
            log: LogConfig {
                level: "info".into(),
                output: String::new(),
                access: "none".into(),
            },
            nodes: None,
            pprof_port: 0,
        }
    }
}

/// Go's text for a Linux errno (syscall `errors` table), never the C library's.
pub fn errno_text(e: &std::io::Error) -> String {
    let Some(n) = e.raw_os_error() else {
        return e.to_string();
    };
    let text = match n {
        1 => "operation not permitted",
        2 => "no such file or directory",
        3 => "no such process",
        4 => "interrupted system call",
        5 => "input/output error",
        6 => "no such device or address",
        7 => "argument list too long",
        8 => "exec format error",
        9 => "bad file descriptor",
        10 => "no child processes",
        11 => "resource temporarily unavailable",
        12 => "cannot allocate memory",
        13 => "permission denied",
        14 => "bad address",
        15 => "block device required",
        16 => "device or resource busy",
        17 => "file exists",
        18 => "invalid cross-device link",
        19 => "no such device",
        20 => "not a directory",
        21 => "is a directory",
        22 => "invalid argument",
        23 => "too many open files in system",
        24 => "too many open files",
        25 => "inappropriate ioctl for device",
        26 => "text file busy",
        27 => "file too large",
        28 => "no space left on device",
        29 => "illegal seek",
        30 => "read-only file system",
        31 => "too many links",
        32 => "broken pipe",
        36 => "file name too long",
        40 => "too many levels of symbolic links",
        75 => "value too large for defined data type",
        99 => "cannot assign requested address",
        101 => "network is unreachable",
        103 => "software caused connection abort",
        104 => "connection reset by peer",
        110 => "connection timed out",
        111 => "connection refused",
        113 => "no route to host",
        _ => return format!("errno {n}"),
    };
    text.into()
}

fn os_str(b: &[u8]) -> &OsStr {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        OsStr::from_bytes(b)
    }
    #[cfg(not(unix))]
    {
        OsStr::new(std::str::from_utf8(b).unwrap_or(""))
    }
}

/// Go `filepath.Ext` (Unix), without the dot, as viper's `getConfigType` returns it.
fn config_type(path: &[u8]) -> &[u8] {
    for i in (0..path.len()).rev() {
        match path[i] {
            b'/' => break,
            b'.' => {
                return if path.len() - i > 1 {
                    &path[i + 1..]
                } else {
                    b""
                };
            }
            _ => {}
        }
    }
    b""
}

const SUPPORTED: [&[u8]; 12] = [
    b"json",
    b"toml",
    b"yaml",
    b"yml",
    b"properties",
    b"props",
    b"prop",
    b"hcl",
    b"tfvars",
    b"dotenv",
    b"env",
    b"ini",
];

fn read_in_config(path: &[u8]) -> Result<Vec<(String, value::Value)>, String> {
    let shown = String::from_utf8_lossy(path);
    let ty = config_type(path);
    if !SUPPORTED.contains(&ty) {
        let q = gofmt::quote(ty);
        return Err(format!(
            "Unsupported Config Type {}",
            String::from_utf8_lossy(&q)
        ));
    }
    let mut bytes = Vec::new();
    let mut file = std::fs::File::open(os_str(path))
        .map_err(|e| format!("open {shown}: {}", errno_text(&e)))?;
    file.read_to_end(&mut bytes)
        .map_err(|e| format!("read {shown}: {}", errno_text(&e)))?;
    let text = String::from_utf8_lossy(&bytes);
    let parsed = match gofmt::to_lower(ty).as_slice() {
        b"yaml" | b"yml" => yaml::decode(&text),
        b"json" => json::decode(&bytes),
        b"toml" => formats::toml_decode(&text),
        b"dotenv" | b"env" => formats::dotenv_decode(&text),
        _ => Err("decoder not found for this format".to_string()),
    };
    let map = parsed.map_err(|e| format!("While parsing config: {e}"))?;
    Ok(viper::insensitivise(map))
}

/// `(*Conf).LoadFromPath`. On error `conf` keeps what was decoded before it, as in the original.
pub fn load_from_path(conf: &mut Conf, path: &[u8]) -> Result<(), String> {
    if let Err(e) = std::fs::File::open(os_str(path)) {
        return Err(format!(
            "open config file error: open {}: {}",
            String::from_utf8_lossy(path),
            errno_text(&e)
        ));
    }
    let config = read_in_config(path).map_err(|e| format!("read config file error: {e}"))?;
    let settings = viper::settings(config);
    decode::unmarshal(&settings, conf).map_err(|e| format!("unmarshal config error: {e}"))?;
    if let Some(nodes) = &mut conf.nodes {
        for n in nodes {
            n.retry_count.get_or_insert(DEFAULT_NODE_RETRY_COUNT);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
