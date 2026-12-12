//! xray's XHTTP (splithttp) server, ported from `transport/internet/splithttp/hub.go` and its
//! config (`config.go`, `xpadding.go`, `upload_queue.go`, `infra/conf` `SplitHTTPConfig`):
//! HTTP/1.1 and HTTP/2 (TLS ALPN or prior knowledge), the stream-one, stream-up and packet-up
//! modes, every padding, session, seq and uplink-data placement, and Go's `HTTP2Config`
//! (`h2Params`). Each session's download is one proxied stream for the protocol handler.

use std::collections::{BinaryHeap, HashMap};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Frame, Incoming, SizeHint};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use tokio_util::sync::{CancellationToken, PollSender};

use super::transport::{
    STREAM_CONNECT_TIMEOUT, STREAM_HANDSHAKE_TIMEOUT, apply_trusted_xff, int32_range,
    is_valid_http_host,
};
use crate::async_stream::{AsyncPing, AsyncStream};
use crate::resolver::Resolver;
use crate::resources::{Budget, BudgetPermit};
use crate::tcp::tcp_handler::{TcpServerHandler, TcpServerSetupResult};

const PLACEMENT_QUERY_IN_HEADER: &str = "queryInHeader";
const PLACEMENT_COOKIE: &str = "cookie";
const PLACEMENT_HEADER: &str = "header";
const PLACEMENT_QUERY: &str = "query";
const PLACEMENT_PATH: &str = "path";
const PLACEMENT_BODY: &str = "body";
const PLACEMENT_AUTO: &str = "auto";

fn build_error(message: impl std::fmt::Display) -> String {
    format!("Failed to build XHTTP config. > {message}")
}

/// `RangeConfig`: `From <= To` (xray's `Int32Range` orders them).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct Range {
    pub from: i32,
    pub to: i32,
}

impl Range {
    /// `crypto.RandBetween(From, To)`: `From` when they differ by at most one, otherwise a
    /// value in `[From, To)`.
    fn rand(self) -> i64 {
        let (from, to) = (i64::from(self.from), i64::from(self.to));
        let span = to - from;
        if span <= 1 {
            return from;
        }
        from + (rand::random::<u64>() % span as u64) as i64
    }
}

/// Go's `net/http.HTTP2Config` as xray reads `h2Params`, with net/http's server defaults.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct H2Params {
    pub max_concurrent_streams: u32,
    pub max_decoder_header_table_size: u32,
    pub max_encoder_header_table_size: u32,
    pub max_read_frame_size: u32,
    pub max_receive_buffer_per_connection: u32,
    pub max_receive_buffer_per_stream: u32,
    pub send_ping_timeout: Option<Duration>,
    pub ping_timeout: Duration,
    pub write_byte_timeout: Option<Duration>,
}

impl H2Params {
    /// `json.Unmarshal` into `http.HTTP2Config` (field names match without case), then
    /// `setConfigDefaults(conf, server)`: out-of-range values take the default.
    fn parse(value: Option<&Value>) -> Result<Self, String> {
        let mut fields: HashMap<String, &Value> = HashMap::new();
        match value {
            None | Some(Value::Null) => {}
            Some(Value::Object(map)) => {
                for (key, value) in map {
                    fields.insert(key.to_ascii_lowercase(), value);
                }
            }
            Some(other) => {
                return Err(format!(
                    "failed to parse HTTP2Config > json: cannot unmarshal {} into Go value of type http.HTTP2Config",
                    json_kind(other)
                ));
            }
        }
        let int = |name: &str, go_type: &str| -> Result<i64, String> {
            match fields.get(&name.to_ascii_lowercase()) {
                None | Some(Value::Null) => Ok(0),
                Some(Value::Number(n)) => n.as_i64().ok_or_else(|| {
                    format!(
                        "failed to parse HTTP2Config > json: cannot unmarshal number {n} into Go struct field HTTP2Config.{name} of type {go_type}"
                    )
                }),
                Some(other) => Err(format!(
                    "failed to parse HTTP2Config > json: cannot unmarshal {} into Go struct field HTTP2Config.{name} of type {go_type}",
                    json_kind(other)
                )),
            }
        };
        for name in [
            "StrictMaxConcurrentRequests",
            "PermitProhibitedCipherSuites",
        ] {
            match fields.get(&name.to_ascii_lowercase()) {
                None | Some(Value::Null) | Some(Value::Bool(_)) => {}
                Some(other) => {
                    return Err(format!(
                        "failed to parse HTTP2Config > json: cannot unmarshal {} into Go struct field HTTP2Config.{name} of type bool",
                        json_kind(other)
                    ));
                }
            }
        }
        let default = |value: i64, min: i64, max: i64, default: i64| {
            if value < min || value > max {
                default
            } else {
                value
            }
        };
        let max_int32 = i64::from(i32::MAX);
        let duration = |ns: i64| (ns > 0).then(|| Duration::from_nanos(ns as u64));
        Ok(Self {
            max_concurrent_streams: default(int("MaxConcurrentStreams", "int")?, 1, max_int32, 250)
                as u32,
            max_encoder_header_table_size: default(
                int("MaxEncoderHeaderTableSize", "int")?,
                1,
                max_int32,
                4096,
            ) as u32,
            max_decoder_header_table_size: default(
                int("MaxDecoderHeaderTableSize", "int")?,
                1,
                max_int32,
                4096,
            ) as u32,
            max_receive_buffer_per_connection: default(
                int("MaxReceiveBufferPerConnection", "int")?,
                65535,
                max_int32,
                1 << 20,
            ) as u32,
            max_receive_buffer_per_stream: default(
                int("MaxReceiveBufferPerStream", "int")?,
                1,
                max_int32,
                1 << 20,
            ) as u32,
            max_read_frame_size: default(
                int("MaxReadFrameSize", "int")?,
                16384,
                (1 << 24) - 1,
                1 << 20,
            ) as u32,
            send_ping_timeout: duration(int("SendPingTimeout", "time.Duration")?),
            ping_timeout: duration(int("PingTimeout", "time.Duration")?)
                .unwrap_or(Duration::from_secs(15)),
            write_byte_timeout: duration(int("WriteByteTimeout", "time.Duration")?),
        })
    }
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// The server side of xray's `splithttp.Config`, as `SplitHTTPConfig.Build` makes it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct XhttpConfig {
    pub host: String,
    /// `GetNormalizedPath()`.
    pub path: String,
    pub mode: String,
    pub x_padding_bytes: Range,
    pub x_padding_obfs_mode: bool,
    pub x_padding_key: String,
    pub x_padding_header: String,
    pub x_padding_placement: String,
    pub x_padding_method: String,
    pub session_placement: String,
    pub session_key: String,
    pub seq_placement: String,
    pub seq_key: String,
    pub uplink_data_placement: String,
    pub uplink_data_key: String,
    pub no_sse_header: bool,
    pub sc_max_each_post_bytes: Range,
    pub sc_max_buffered_posts: i64,
    pub sc_stream_up_server_secs: Range,
    pub server_max_header_bytes: i32,
    pub h2: H2Params,
}

impl XhttpConfig {
    /// `SplitHTTPConfig.Build` on the panel's `network_settings`.
    pub(super) fn build(settings: &Value) -> Result<Self, String> {
        let object = match settings {
            Value::Object(map) => map.clone(),
            Value::Null => serde_json::Map::new(),
            // PHP's empty array.
            Value::Array(items) if items.is_empty() => serde_json::Map::new(),
            other => {
                return Err(format!(
                    "unmarshal xhttp settings error: json: cannot unmarshal {} into Go value of type conf.SplitHTTPConfig",
                    json_kind(other)
                ));
            }
        };
        type Map = serde_json::Map<String, Value>;
        let get = |map: &Map, key: &str| -> Option<Value> {
            // Go's encoding/json matches field names without case.
            map.iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(key))
                .map(|(_, value)| value.clone())
        };
        let string = |map: &Map, key: &str| -> Result<String, String> {
            match get(map, key) {
                None | Some(Value::Null) => Ok(String::new()),
                Some(Value::String(s)) => Ok(s),
                Some(other) => Err(format!(
                    "unmarshal xhttp settings error: json: cannot unmarshal {} into Go struct field SplitHTTPConfig.{key} of type string",
                    json_kind(&other)
                )),
            }
        };
        let boolean = |map: &Map, key: &str| -> Result<bool, String> {
            match get(map, key) {
                None | Some(Value::Null) => Ok(false),
                Some(Value::Bool(b)) => Ok(b),
                Some(other) => Err(format!(
                    "unmarshal xhttp settings error: json: cannot unmarshal {} into Go struct field SplitHTTPConfig.{key} of type bool",
                    json_kind(&other)
                )),
            }
        };
        let integer = |map: &Map, key: &str, go_type: &str| -> Result<i64, String> {
            match get(map, key) {
                None | Some(Value::Null) => Ok(0),
                Some(Value::Number(n)) => n.as_i64().ok_or_else(|| {
                    format!(
                        "unmarshal xhttp settings error: json: cannot unmarshal number {n} into Go struct field SplitHTTPConfig.{key} of type {go_type}"
                    )
                }),
                Some(other) => Err(format!(
                    "unmarshal xhttp settings error: json: cannot unmarshal {} into Go struct field SplitHTTPConfig.{key} of type {go_type}",
                    json_kind(&other)
                )),
            }
        };
        let range = |map: &Map, key: &str| -> Result<Range, String> {
            let (from, to) = int32_range(get(map, key).as_ref(), key)?;
            Ok(Range { from, to })
        };
        let host = string(&object, "host")?;
        let path = string(&object, "path")?;
        let mut mode = string(&object, "mode")?;
        // `extra` replaces everything but host, path and mode.
        let fields = match get(&object, "extra") {
            None | Some(Value::Null) => object.clone(),
            Some(Value::Object(extra)) => extra,
            Some(_) => return Err(build_error("Failed to unmarshal \"extra\".")),
        };
        match mode.as_str() {
            "" => mode = "auto".into(),
            "auto" | "packet-up" | "stream-up" | "stream-one" => {}
            other => return Err(build_error(format_args!("unsupported mode: {other}"))),
        }
        match get(&fields, "headers") {
            None | Some(Value::Null) => {}
            Some(Value::Object(headers)) => {
                if headers.keys().any(|name| name.eq_ignore_ascii_case("host")) {
                    return Err(build_error("\"headers\" can't contain \"host\""));
                }
            }
            Some(other) => {
                return Err(format!(
                    "unmarshal xhttp settings error: json: cannot unmarshal {} into Go struct field SplitHTTPConfig.headers of type map[string]string",
                    json_kind(&other)
                ));
            }
        }
        let x_padding_bytes = range(&fields, "xPaddingBytes")?;
        if x_padding_bytes != Range::default()
            && (x_padding_bytes.from <= 0 || x_padding_bytes.to <= 0)
        {
            return Err(build_error("xPaddingBytes cannot be disabled"));
        }
        let mut x_padding_key = string(&fields, "xPaddingKey")?;
        if x_padding_key.is_empty() {
            x_padding_key = "x_padding".into();
        }
        let mut x_padding_header = string(&fields, "xPaddingHeader")?;
        if x_padding_header.is_empty() {
            x_padding_header = "X-Padding".into();
        }
        let mut x_padding_placement = string(&fields, "xPaddingPlacement")?;
        match x_padding_placement.as_str() {
            "" => x_padding_placement = PLACEMENT_QUERY_IN_HEADER.into(),
            "cookie" | "header" | "query" | "queryInHeader" => {}
            other => {
                return Err(build_error(format_args!(
                    "unsupported padding placement: {other}"
                )));
            }
        }
        let mut x_padding_method = string(&fields, "xPaddingMethod")?;
        match x_padding_method.as_str() {
            "" => x_padding_method = "repeat-x".into(),
            "repeat-x" | "tokenish" => {}
            other => {
                return Err(build_error(format_args!(
                    "unsupported padding method: {other}"
                )));
            }
        }
        let mut uplink_data_placement = string(&fields, "uplinkDataPlacement")?;
        match uplink_data_placement.as_str() {
            "" => uplink_data_placement = PLACEMENT_AUTO.into(),
            PLACEMENT_AUTO | PLACEMENT_BODY => {}
            PLACEMENT_COOKIE | PLACEMENT_HEADER => {
                if mode != "packet-up" {
                    return Err(build_error(format_args!(
                        "UplinkDataPlacement can be {uplink_data_placement} only in packet-up mode"
                    )));
                }
            }
            other => {
                return Err(build_error(format_args!(
                    "unsupported uplink data placement: {other}"
                )));
            }
        }
        let mut uplink_http_method = string(&fields, "uplinkHTTPMethod")?;
        if uplink_http_method.is_empty() {
            uplink_http_method = "POST".into();
        }
        if uplink_http_method.to_uppercase() == "GET" && mode != "packet-up" {
            return Err(build_error(
                "uplinkHTTPMethod can be GET only in packet-up mode",
            ));
        }
        let mut session_placement = string(&fields, "sessionIDPlacement")?;
        match session_placement.as_str() {
            "" => session_placement = PLACEMENT_PATH.into(),
            "path" | "cookie" | "header" | "query" => {}
            other => {
                return Err(build_error(format_args!(
                    "unsupported session placement: {other}"
                )));
            }
        }
        let mut seq_placement = string(&fields, "seqPlacement")?;
        match seq_placement.as_str() {
            "" => seq_placement = PLACEMENT_PATH.into(),
            "path" | "cookie" | "header" | "query" => {}
            other => {
                return Err(build_error(format_args!(
                    "unsupported seq placement: {other}"
                )));
            }
        }
        let mut session_key = string(&fields, "sessionIDKey")?;
        if session_placement != PLACEMENT_PATH && session_key.is_empty() {
            session_key = match session_placement.as_str() {
                "header" => "X-Session".into(),
                _ => "x_session".into(),
            };
        }
        let session_table = string(&fields, "sessionIDTable")?;
        let session_length = range(&fields, "sessionIDLength")?;
        if !session_table.is_empty() {
            let table = predefined_table(&session_table).unwrap_or(&session_table);
            // The number of session IDs must reach 2^31.
            let mut room = 0f64;
            for k in session_length.from..=session_length.to {
                room += (table.len() as f64).powi(k);
                if room >= f64::from(2u32 << 30) {
                    break;
                }
            }
            if room < f64::from(2u32 << 30) {
                return Err(build_error(
                    "sessionIDTable or sessionIDLength is too small",
                ));
            }
            if session_length.from <= 0 {
                return Err(build_error("sessionIDLength.from must be greater than 0"));
            }
            if !table.is_ascii() {
                return Err(build_error(
                    "sessionIDTable must contain only ASCII characters",
                ));
            }
        }
        let mut seq_key = string(&fields, "seqKey")?;
        if seq_placement != PLACEMENT_PATH && seq_key.is_empty() {
            seq_key = match seq_placement.as_str() {
                "header" => "X-Seq".into(),
                _ => "x_seq".into(),
            };
        }
        let mut uplink_data_key = string(&fields, "uplinkDataKey")?;
        if uplink_data_placement != PLACEMENT_BODY && uplink_data_key.is_empty() {
            uplink_data_key = match uplink_data_placement.as_str() {
                PLACEMENT_COOKIE => "x_data".into(),
                _ => "X-Data".into(),
            };
        }
        let server_max_header_bytes = integer(&fields, "serverMaxHeaderBytes", "int32")?;
        let server_max_header_bytes = i32::try_from(server_max_header_bytes).map_err(|_| {
            format!(
                "unmarshal xhttp settings error: json: cannot unmarshal number {server_max_header_bytes} into Go struct field SplitHTTPConfig.serverMaxHeaderBytes of type int32"
            )
        })?;
        if server_max_header_bytes < 0 {
            return Err(build_error("invalid negative value of maxHeaderBytes"));
        }
        if let Some(Value::Object(xmux)) = get(&fields, "xmux") {
            let max_connections = range(&xmux, "maxConnections")?;
            let max_concurrency = range(&xmux, "maxConcurrency")?;
            if max_connections.to > 0 && max_concurrency.to > 0 {
                return Err(build_error(
                    "maxConnections cannot be specified together with maxConcurrency",
                ));
            }
        }
        if !matches!(get(&fields, "downloadSettings"), None | Some(Value::Null))
            && mode == "stream-one"
        {
            return Err(build_error(
                "Can not use \"downloadSettings\" in \"stream-one\" mode.",
            ));
        }
        let h2 = H2Params::parse(get(&fields, "h2Params").as_ref())?;
        let sc_max_each_post_bytes = range(&fields, "scMaxEachPostBytes")?;
        let sc_max_buffered_posts = integer(&fields, "scMaxBufferedPosts", "int64")?;
        let sc_stream_up_server_secs = range(&fields, "scStreamUpServerSecs")?;
        let no_sse_header = boolean(&fields, "noSSEHeader")?;
        let x_padding_obfs_mode = boolean(&fields, "xPaddingObfsMode")?;
        let mut config = Self {
            host,
            path: String::new(),
            mode,
            x_padding_bytes,
            x_padding_obfs_mode,
            x_padding_key,
            x_padding_header,
            x_padding_placement,
            x_padding_method,
            session_placement,
            session_key,
            seq_placement,
            seq_key,
            uplink_data_placement,
            uplink_data_key,
            no_sse_header,
            sc_max_each_post_bytes,
            sc_max_buffered_posts,
            sc_stream_up_server_secs,
            server_max_header_bytes,
            h2,
        };
        config.path = config.normalized_path(&path);
        Ok(config)
    }

    /// `GetNormalizedPath()`: no query, a leading `/`, and a trailing one when the session or
    /// seq is in the path.
    fn normalized_path(&self, path: &str) -> String {
        let mut path = path.split('?').next().unwrap_or_default().to_string();
        if !path.starts_with('/') {
            path.insert(0, '/');
        }
        if (self.session_placement == PLACEMENT_PATH || self.seq_placement == PLACEMENT_PATH)
            && !path.ends_with('/')
        {
            path.push('/');
        }
        path
    }

    fn padding_range(&self) -> Range {
        if self.x_padding_bytes.to == 0 {
            Range {
                from: 100,
                to: 1000,
            }
        } else {
            self.x_padding_bytes
        }
    }

    fn max_each_post_bytes(&self) -> i64 {
        if self.sc_max_each_post_bytes.to == 0 {
            1_000_000
        } else {
            i64::from(self.sc_max_each_post_bytes.to)
        }
    }

    fn max_buffered_posts(&self) -> i64 {
        if self.sc_max_buffered_posts == 0 {
            30
        } else {
            self.sc_max_buffered_posts
        }
    }

    fn stream_up_server_secs(&self) -> Range {
        if self.sc_stream_up_server_secs.to == 0 {
            Range { from: 20, to: 80 }
        } else {
            self.sc_stream_up_server_secs
        }
    }

    pub(super) fn max_header_bytes(&self) -> usize {
        if self.server_max_header_bytes <= 0 {
            8192
        } else {
            self.server_max_header_bytes as usize
        }
    }

    fn cookie_placed(&self) -> bool {
        self.session_placement == PLACEMENT_COOKIE
            || self.seq_placement == PLACEMENT_COOKIE
            || self.x_padding_placement == PLACEMENT_COOKIE
            || self.uplink_data_placement == PLACEMENT_COOKIE
    }

    /// `h2Params` this server cannot apply, for a warning.
    pub(super) fn h2_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.h2.max_encoder_header_table_size != 4096 {
            warnings.push(format!(
                "h2Params.MaxEncoderHeaderTableSize {} is not applied (the encoder follows the client's SETTINGS_HEADER_TABLE_SIZE)",
                self.h2.max_encoder_header_table_size
            ));
        }
        if let Some(timeout) = self.h2.write_byte_timeout {
            warnings.push(format!(
                "h2Params.WriteByteTimeout {timeout:?} is not applied"
            ));
        }
        warnings
    }
}

fn predefined_table(name: &str) -> Option<&'static str> {
    Some(match name {
        "ALPHABET" => "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "Alphabet" => "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz",
        "BASE36" => "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "Base62" => "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz",
        "HEX" => "0123456789ABCDEF",
        "alphabet" => "abcdefghijklmnopqrstuvwxyz",
        "base36" => "0123456789abcdefghijklmnopqrstuvwxyz",
        "hex" => "0123456789abcdef",
        "number" => "0123456789",
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------
// Padding (`xpadding.go`)

/// HPACK's Huffman code lengths in bits (RFC 7541 appendix B; Go's `huffmanCodeLen`).
#[rustfmt::skip]
const HUFFMAN_CODE_LEN: [u8; 256] = [
    13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28,
    28, 28, 28, 28, 28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 28,
    6, 10, 10, 12, 13, 6, 8, 11, 10, 10, 8, 11, 8, 6, 6, 6,
    5, 5, 5, 6, 6, 6, 6, 6, 6, 6, 7, 8, 15, 6, 12, 10,
    13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
    7, 7, 7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6,
    15, 5, 6, 5, 6, 5, 6, 6, 6, 5, 7, 7, 6, 6, 6, 5,
    6, 7, 6, 5, 5, 6, 7, 7, 7, 7, 7, 15, 11, 14, 13, 28,
    20, 22, 20, 20, 22, 22, 22, 23, 22, 23, 23, 23, 23, 23, 24, 23,
    24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23, 22, 23, 23, 24,
    22, 21, 20, 22, 22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23,
    21, 21, 22, 21, 23, 22, 23, 23, 20, 22, 22, 22, 23, 22, 22, 23,
    26, 26, 20, 19, 22, 23, 22, 25, 26, 26, 26, 27, 27, 26, 24, 25,
    19, 21, 26, 27, 27, 26, 27, 24, 21, 21, 26, 26, 28, 27, 27, 27,
    20, 24, 20, 21, 22, 21, 21, 23, 22, 22, 25, 25, 24, 24, 26, 23,
    26, 27, 26, 26, 27, 27, 27, 27, 27, 28, 27, 27, 27, 27, 27, 26,
];

/// `hpack.HuffmanEncodeLength`.
pub(super) fn huffman_encode_length(value: &str) -> u64 {
    let bits: u64 = value
        .bytes()
        .map(|b| u64::from(HUFFMAN_CODE_LEN[b as usize]))
        .sum();
    bits.div_ceil(8)
}

const BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const VALIDATION_TOLERANCE: i64 = 2;

/// `GenerateTokenishPaddingBase62`: base62 characters whose Huffman encoding is about
/// `target` bytes.
fn tokenish_padding(target: i64) -> String {
    let n = ((target as f64) / 0.8).ceil().max(1.0) as usize;
    let mut value: String = (0..n)
        .map(|_| BASE62[(rand::random::<u32>() % 62) as usize] as char)
        .collect();
    let mut adjust = 'X';
    for _ in 0..150 {
        let diff = huffman_encode_length(&value) as i64 - target;
        if diff.abs() <= VALIDATION_TOLERANCE {
            return value;
        }
        if diff < 0 {
            value.push(adjust);
            adjust = if adjust == 'X' { 'Z' } else { 'X' };
        } else {
            if value.len() <= 1 {
                return value;
            }
            value.pop();
        }
    }
    value
}

/// `GeneratePadding`.
fn generate_padding(method: &str, length: i64) -> String {
    if length <= 0 {
        return String::new();
    }
    match method {
        "tokenish" => tokenish_padding(length),
        _ => "X".repeat(length as usize),
    }
}

/// `IsPaddingValid`.
fn is_padding_valid(config: &XhttpConfig, value: &str, range: Range, method: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let (mut from, mut to) = (i64::from(range.from), i64::from(range.to));
    if to <= 0 {
        let range = config.padding_range();
        (from, to) = (i64::from(range.from), i64::from(range.to));
    }
    match method {
        "tokenish" => {
            let n = huffman_encode_length(value) as i64;
            let from = (from - VALIDATION_TOLERANCE).max(0);
            n >= from && n <= to + VALIDATION_TOLERANCE
        }
        _ => {
            let n = value.len() as i64;
            n >= from && n <= to
        }
    }
}

// ---------------------------------------------------------------------------------------
// Go's URL, query and cookie parsing, as far as the hub uses them

/// `url.QueryUnescape`; `None` on a bad escape.
fn query_unescape(value: &str) -> Option<String> {
    unescape(value, true)
}

fn unescape(value: &str, plus_is_space: bool) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = bytes.get(i + 1..i + 3)?;
                let hex = std::str::from_utf8(hex).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b'+' if plus_is_space => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// `url.Values.Get` on `url.ParseQuery(raw)`: pairs with a `;` or a bad escape are dropped.
fn query_get(raw: &str, key: &str) -> String {
    for pair in raw.split('&') {
        if pair.is_empty() || pair.contains(';') {
            continue;
        }
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let (Some(name), Some(value)) = (query_unescape(name), query_unescape(value)) else {
            continue;
        };
        if name == key {
            return value;
        }
    }
    String::new()
}

/// The raw query of `url.Parse(value)`; `None` where Go fails (a control character).
fn url_raw_query(value: &str) -> Option<&str> {
    if value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let value = value.split('#').next().unwrap_or_default();
    Some(value.split_once('?').map(|(_, query)| query).unwrap_or(""))
}

/// `Request.Cookie(name)`: the first valid cookie of that name.
fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let valid_name = |name: &str| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    };
    for line in headers.get_all(http::header::COOKIE) {
        let Ok(line) = line.to_str() else { continue };
        for part in line.split(';') {
            let part = part.trim_matches(|c| c == ' ' || c == '\t');
            if part.is_empty() {
                continue;
            }
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            let key = key.trim_matches(|c| c == ' ' || c == '\t');
            if !valid_name(key) || key != name {
                continue;
            }
            let value = if value.len() > 1 && value.starts_with('"') && value.ends_with('"') {
                &value[1..value.len() - 1]
            } else {
                value
            };
            if value
                .bytes()
                .all(|b| (0x20..0x7f).contains(&b) && !matches!(b, b'"' | b';' | b'\\'))
            {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// `Header.Get`: the first value, or empty.
fn header_get(headers: &HeaderMap, name: &str) -> String {
    HeaderName::from_bytes(name.as_bytes())
        .ok()
        .and_then(|name| headers.get(name))
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
        .unwrap_or_default()
}

/// A request as the hub sees it.
struct RequestView<'a> {
    method: &'a Method,
    headers: &'a HeaderMap,
    /// `URL.Path` (unescaped).
    path: String,
    /// `URL.RawQuery`.
    query: &'a str,
}

impl XhttpConfig {
    /// `ExtractXPaddingFromRequest`: the padding and where it was found.
    fn extract_padding(&self, request: &RequestView<'_>) -> (String, String) {
        if !self.x_padding_obfs_mode {
            let referrer = header_get(request.headers, "Referer");
            if !referrer.is_empty() {
                if let Some(query) = url_raw_query(&referrer) {
                    return (
                        query_get(query, "x_padding"),
                        format!("{PLACEMENT_QUERY_IN_HEADER}=Referer, key=x_padding"),
                    );
                }
            } else {
                return (
                    query_get(request.query, "x_padding"),
                    format!("{PLACEMENT_QUERY}, key=x_padding"),
                );
            }
        }
        let key = &self.x_padding_key;
        let header = &self.x_padding_header;
        if let Some(value) = cookie(request.headers, key).filter(|v| !v.is_empty()) {
            return (value, format!("{PLACEMENT_COOKIE}, key={key}"));
        }
        let header_value = header_get(request.headers, header);
        if !header_value.is_empty() {
            if self.x_padding_placement == PLACEMENT_HEADER {
                return (header_value, format!("{PLACEMENT_HEADER}={header}"));
            }
            if let Some(query) = url_raw_query(&header_value) {
                return (
                    query_get(query, key),
                    format!("{PLACEMENT_QUERY_IN_HEADER}={header}, key={key}"),
                );
            }
        }
        let query_value = query_get(request.query, key);
        if !query_value.is_empty() {
            return (query_value, format!("{PLACEMENT_QUERY}, key={key}"));
        }
        (String::new(), String::new())
    }

    /// `ExtractMetaFromRequest`: the session ID and the seq.
    fn extract_meta(&self, request: &RequestView<'_>) -> (String, String) {
        let subpath: Vec<&str> =
            if self.session_placement == PLACEMENT_PATH || self.seq_placement == PLACEMENT_PATH {
                request.path[self.path.len()..].split('/').collect()
            } else {
                Vec::new()
            };
        let mut part = 0;
        let mut take = |placement: &str, key: &str| -> String {
            match placement {
                PLACEMENT_PATH => {
                    let value = subpath.get(part).copied().unwrap_or_default().to_string();
                    if part < subpath.len() {
                        part += 1;
                    }
                    value
                }
                PLACEMENT_QUERY => query_get(request.query, key),
                PLACEMENT_HEADER => header_get(request.headers, key),
                PLACEMENT_COOKIE => cookie(request.headers, key).unwrap_or_default(),
                _ => String::new(),
            }
        };
        let session = take(&self.session_placement, &self.session_key);
        let seq = take(&self.seq_placement, &self.seq_key);
        (session, seq)
    }

    /// `WriteResponseHeader` and `ApplyXPaddingToResponse`.
    fn response_headers(&self, request: &RequestView<'_>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let origin = header_get(request.headers, "Origin");
        let origin = if origin.is_empty() {
            "*".into()
        } else {
            origin
        };
        insert(&mut headers, "access-control-allow-origin", &origin);
        if self.cookie_placed() {
            insert(&mut headers, "access-control-allow-credentials", "true");
        }
        if request.method == Method::OPTIONS {
            let methods = header_get(request.headers, "Access-Control-Request-Method");
            insert(
                &mut headers,
                "access-control-allow-methods",
                if methods.is_empty() { "*" } else { &methods },
            );
            let requested = header_get(request.headers, "Access-Control-Request-Headers");
            insert(
                &mut headers,
                "access-control-allow-headers",
                if requested.is_empty() {
                    "*"
                } else {
                    &requested
                },
            );
        }
        let length = self.padding_range().rand();
        if self.x_padding_obfs_mode {
            let padding = generate_padding(&self.x_padding_method, length);
            match self.x_padding_placement.as_str() {
                PLACEMENT_HEADER => insert(&mut headers, &self.x_padding_header, &padding),
                PLACEMENT_QUERY_IN_HEADER => insert(
                    &mut headers,
                    &self.x_padding_header,
                    &format!("?{}={padding}", self.x_padding_key),
                ),
                PLACEMENT_COOKIE if !self.x_padding_key.is_empty() && !padding.is_empty() => {
                    let cookie = format!("{}={padding}; Path=/", self.x_padding_key);
                    if let Ok(value) = HeaderValue::from_str(&cookie) {
                        headers.append(http::header::SET_COOKIE, value);
                    }
                }
                _ => {}
            }
        } else {
            insert(&mut headers, "x-padding", &generate_padding("", length));
        }
        headers
    }
}

fn insert(headers: &mut HeaderMap, name: &str, value: &str) {
    if let (Ok(name), Ok(value)) = (
        HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(value),
    ) {
        headers.insert(name, value);
    }
}

// ---------------------------------------------------------------------------------------
// Sessions and the upload queue (`upload_queue.go`)

// Xray's queue length and POST size are independent wire settings. Bound retained
// bytes separately, including in-flight bodies and packets waiting for a missing seq.
const SESSION_BYTES: usize = 8_000_000;
const GLOBAL_BYTES: usize = 64_000_000;
static UPLOAD_BYTES: LazyLock<Arc<Budget>> =
    LazyLock::new(|| Arc::new(Budget::new(Some(GLOBAL_BYTES))));
const NODE_SLOTS: usize = 1024;
const SOURCE_SLOTS: usize = 64;

#[derive(Debug)]
struct Source {
    slots: Arc<Budget>,
    downloads: Arc<Budget>,
    bytes: Arc<Budget>,
}

#[derive(Debug)]
struct Pending {
    _source: Arc<Source>,
    _node_slot: BudgetPermit,
    _source_slot: BudgetPermit,
}

// A session's outstanding allocations move together, including in-flight
// bodies, out-of-order posts and Bytes slices already passed to the reader.
#[derive(Debug)]
struct UploadCharge {
    limit: usize,
    used: usize,
    pool: Arc<Budget>,
    held: BudgetPermit,
}

impl UploadCharge {
    fn new(limit: usize, pool: Arc<Budget>) -> Self {
        Self {
            limit,
            used: 0,
            held: pool.acquire(0).unwrap(),
            pool,
        }
    }

    fn reserve(&mut self, size: usize) -> Result<(), StatusCode> {
        if size > self.limit - self.used {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        self.held.merge(
            self.pool
                .acquire(size)
                .ok_or(StatusCode::TOO_MANY_REQUESTS)?,
        );
        self.used += size;
        Ok(())
    }

    fn authenticate(&mut self, global: &Arc<Budget>) -> io::Result<()> {
        if !Arc::ptr_eq(&self.pool, global) {
            self.held = global
                .acquire(self.used)
                .ok_or_else(crate::resources::exhausted)?;
            self.pool = global.clone();
        }
        Ok(())
    }
}

// A matching GET alone is not proof of protocol authentication. Promote the
// reservation only after the inner VLESS/VMess/etc. handshake has succeeded.
#[derive(Debug)]
struct AuthenticateUpload {
    inner: Arc<dyn TcpServerHandler>,
    pending: Arc<parking_lot::Mutex<Option<Pending>>>,
    charge: Arc<parking_lot::Mutex<UploadCharge>>,
}

#[async_trait]
impl TcpServerHandler for AuthenticateUpload {
    async fn setup_server_stream(
        &self,
        stream: Box<dyn AsyncStream>,
    ) -> io::Result<TcpServerSetupResult> {
        let result = self.inner.setup_server_stream(stream).await?;
        self.charge.lock().authenticate(&UPLOAD_BYTES)?;
        self.pending.lock().take();
        Ok(result)
    }
}

struct BufferedPost {
    data: Vec<u8>,
    source: Arc<Source>,
    source_bytes: BudgetPermit,
    charge: Arc<parking_lot::Mutex<UploadCharge>>,
    reserved: usize,
}

impl Drop for BufferedPost {
    fn drop(&mut self) {
        let mut charge = self.charge.lock();
        charge.used -= self.reserved;
        drop(charge.held.split(self.reserved));
    }
}

impl AsRef<[u8]> for BufferedPost {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl BufferedPost {
    fn new(session: &Session, source: Arc<Source>, capacity: usize) -> Result<Self, StatusCode> {
        let source_bytes = source
            .bytes
            .acquire(capacity)
            .ok_or(StatusCode::TOO_MANY_REQUESTS)?;
        session.bytes.lock().reserve(capacity)?;
        Ok(Self {
            data: Vec::with_capacity(capacity),
            source,
            source_bytes,
            charge: session.bytes.clone(),
            reserved: capacity,
        })
    }

    async fn read_body(&mut self, mut body: Incoming, limit: usize) -> Result<(), StatusCode> {
        while let Some(frame) = body.frame().await {
            let Ok(chunk) = frame.map_err(|_| StatusCode::BAD_REQUEST)?.into_data() else {
                continue;
            };
            let needed = self.data.len() + chunk.len();
            if needed > limit {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            if needed > self.data.capacity() {
                // Unknown-length body. Charge capacity before growing, including spare room.
                let capacity = needed.max((self.data.capacity() * 2).min(limit).min(GLOBAL_BYTES));
                let extra = capacity - self.data.capacity();
                let source = self
                    .source
                    .bytes
                    .acquire(extra)
                    .ok_or(StatusCode::TOO_MANY_REQUESTS)?;
                self.charge.lock().reserve(extra)?;
                self.source_bytes.merge(source);
                self.reserved += extra;
                self.data.reserve_exact(capacity - self.data.len());
            }
            self.data.extend_from_slice(&chunk);
        }
        Ok(())
    }
}

enum Packet {
    Payload {
        seq: u64,
        data: Bytes,
    },
    /// A stream-up request body.
    Stream(Incoming),
}

struct UploadQueue {
    sender: mpsc::Sender<Packet>,
    receiver: parking_lot::Mutex<Option<mpsc::Receiver<Packet>>>,
    has_reader: AtomicBool,
    closed: CancellationToken,
    max_packets: usize,
}

impl UploadQueue {
    fn new(max_packets: usize) -> Self {
        let (sender, receiver) = mpsc::channel(max_packets);
        Self {
            sender,
            receiver: parking_lot::Mutex::new(Some(receiver)),
            has_reader: AtomicBool::new(false),
            closed: CancellationToken::new(),
            max_packets,
        }
    }

    /// `Push`: waits while the queue is full.
    async fn push(&self, packet: Packet) -> Result<(), &'static str> {
        let stream = matches!(packet, Packet::Stream(_));
        if self.has_reader.load(Ordering::Acquire)
            || (stream
                && self
                    .has_reader
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err())
        {
            return Err("h.reader already exists");
        }
        tokio::select! {
            result = self.sender.send(packet) => {
                if result.is_err() || self.closed.is_cancelled() {
                    return Err("packet queue closed");
                }
                Ok(())
            }
            () = self.closed.cancelled() => Err("packet queue closed"),
        }
    }

    fn close(&self) {
        self.closed.cancel();
    }
}

/// `uploadQueue.Read` as a task: the session's upload in order, into `out`.
async fn assemble(
    queue: Arc<UploadQueue>,
    mut receiver: mpsc::Receiver<Packet>,
    out: mpsc::Sender<io::Result<Bytes>>,
) {
    struct Pending(u64, Bytes);
    impl PartialEq for Pending {
        fn eq(&self, other: &Self) -> bool {
            self.0 == other.0
        }
    }
    impl Eq for Pending {}
    impl PartialOrd for Pending {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for Pending {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            other.0.cmp(&self.0)
        }
    }
    async fn receive(
        receiver: &mut mpsc::Receiver<Packet>,
        closed: &CancellationToken,
    ) -> Option<Packet> {
        tokio::select! {
            packet = receiver.recv() => packet,
            () = closed.cancelled() => None,
        }
    }
    let mut heap: BinaryHeap<Pending> = BinaryHeap::new();
    let mut next = 0u64;
    loop {
        if heap.is_empty() {
            match receive(&mut receiver, &queue.closed).await {
                None => return,
                Some(Packet::Stream(body)) => return forward_body(body, out, &queue.closed).await,
                Some(Packet::Payload { seq, data }) => heap.push(Pending(seq, data)),
            }
        }
        while let Some(Pending(seq, data)) = heap.pop() {
            if seq == next {
                next = seq + 1;
                if !data.is_empty() && out.send(Ok(data)).await.is_err() {
                    return;
                }
                break;
            }
            if seq > next {
                if heap.len() > queue.max_packets {
                    let _ = out
                        .send(Err(io::Error::other("packet queue is too large")))
                        .await;
                    return;
                }
                heap.push(Pending(seq, data));
                match receive(&mut receiver, &queue.closed).await {
                    None => return,
                    Some(Packet::Stream(body)) => {
                        return forward_body(body, out, &queue.closed).await;
                    }
                    Some(Packet::Payload { seq, data }) => heap.push(Pending(seq, data)),
                }
            }
            // An already delivered seq is dropped.
        }
    }
}

/// A request body as a byte stream, until it ends or `closed`.
async fn forward_body(
    mut body: Incoming,
    out: mpsc::Sender<io::Result<Bytes>>,
    closed: &CancellationToken,
) {
    loop {
        let frame = tokio::select! {
            frame = body.frame() => frame,
            () = closed.cancelled() => return,
        };
        match frame {
            None => return,
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data()
                    && !data.is_empty()
                    && out.send(Ok(data)).await.is_err()
                {
                    return;
                }
            }
            Some(Err(error)) => {
                let _ = out.send(Err(io::Error::other(error))).await;
                return;
            }
        }
    }
}

struct Session {
    queue: Arc<UploadQueue>,
    bytes: Arc<parking_lot::Mutex<UploadCharge>>,
    pending: Arc<parking_lot::Mutex<Option<Pending>>>,
    /// `isFullyConnected`: the download request arrived.
    connected: CancellationToken,
}

// ---------------------------------------------------------------------------------------
// The proxied connection (`splitConn`) and response bodies

/// A response body fed by a channel; dropping it (the client went away, or the response is
/// complete) cancels `gone`.
struct ResponseBody {
    receiver: Option<mpsc::Receiver<Bytes>>,
    _gone: Option<tokio_util::sync::DropGuard>,
}

impl ResponseBody {
    fn empty() -> Self {
        Self {
            receiver: None,
            _gone: None,
        }
    }
}

impl hyper::body::Body for ResponseBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        let this = self.get_mut();
        let Some(receiver) = &mut this.receiver else {
            return Poll::Ready(None);
        };
        match std::task::ready!(receiver.poll_recv(cx)) {
            Some(data) => Poll::Ready(Some(Ok(Frame::data(data)))),
            None => {
                this.receiver = None;
                Poll::Ready(None)
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.receiver.is_none()
    }

    fn size_hint(&self) -> SizeHint {
        if self.receiver.is_none() {
            SizeHint::with_exact(0)
        } else {
            SizeHint::default()
        }
    }
}

/// The connection the protocol handler sees: reads the upload, writes the download.
struct SplitConn {
    reader: mpsc::Receiver<io::Result<Bytes>>,
    pending: Bytes,
    writer: PollSender<Bytes>,
    peer: Option<SocketAddr>,
    local: Option<SocketAddr>,
}

impl AsyncRead for SplitConn {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if !this.pending.is_empty() {
                let count = this.pending.len().min(buf.remaining());
                buf.put_slice(&this.pending.split_to(count));
                return Poll::Ready(Ok(()));
            }
            match std::task::ready!(this.reader.poll_recv(cx)) {
                Some(Ok(data)) => this.pending = data,
                Some(Err(error)) => return Poll::Ready(Err(error)),
                None => return Poll::Ready(Ok(())),
            }
        }
    }
}

impl AsyncWrite for SplitConn {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if std::task::ready!(this.writer.poll_reserve(cx)).is_err() {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        let count = buf.len().min(64 * 1024);
        if this
            .writer
            .send_item(Bytes::copy_from_slice(&buf[..count]))
            .is_err()
        {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        Poll::Ready(Ok(count))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    /// `splitConn.Close`: the response ends.
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().writer.close();
        Poll::Ready(Ok(()))
    }
}

impl AsyncPing for SplitConn {
    fn supports_ping(&self) -> bool {
        false
    }

    fn poll_write_ping(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        Poll::Ready(Ok(false))
    }
}

impl AsyncStream for SplitConn {
    fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer
    }

    fn local_addr(&self) -> Option<SocketAddr> {
        self.local
    }
}

// ---------------------------------------------------------------------------------------
// The server

pub(super) struct XhttpServer {
    state: Arc<State>,
}

struct State {
    config: XhttpConfig,
    inner: Arc<dyn TcpServerHandler>,
    resolver: Arc<dyn Resolver>,
    trusted: Arc<[String]>,
    pending_bytes: Arc<Budget>,
    pending_slots: Arc<Budget>,
    download_slots: Arc<Budget>,
    sources: parking_lot::Mutex<HashMap<Option<IpAddr>, std::sync::Weak<Source>>>,
    sessions: parking_lot::Mutex<HashMap<String, Arc<Session>>>,
}

impl std::fmt::Debug for XhttpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("XhttpServer")
            .field("path", &self.state.config.path)
            .finish_non_exhaustive()
    }
}

impl XhttpServer {
    pub(super) fn new(
        config: XhttpConfig,
        inner: Arc<dyn TcpServerHandler>,
        resolver: Arc<dyn Resolver>,
        trusted: Arc<[String]>,
    ) -> Self {
        for warning in config.h2_warnings() {
            log::warn!("xhttp: {warning}");
        }
        Self {
            state: Arc::new(State {
                config,
                inner,
                resolver,
                trusted,
                pending_bytes: Arc::new(Budget::new(Some(GLOBAL_BYTES))),
                download_slots: Arc::new(Budget::new(Some(NODE_SLOTS))),
                pending_slots: Arc::new(Budget::new(Some(NODE_SLOTS))),
                sources: Default::default(),
                sessions: Default::default(),
            }),
        }
    }
}

type Reply = Result<http::Response<ResponseBody>, io::Error>;

fn status(code: StatusCode) -> http::Response<ResponseBody> {
    let mut response = http::Response::new(ResponseBody::empty());
    *response.status_mut() = code;
    response
}

fn with_headers(code: StatusCode, headers: &HeaderMap) -> http::Response<ResponseBody> {
    let mut response = status(code);
    response.headers_mut().extend(headers.clone());
    response
}

#[async_trait]
impl TcpServerHandler for XhttpServer {
    async fn setup_server_stream(
        &self,
        mut stream: Box<dyn AsyncStream>,
    ) -> io::Result<TcpServerSetupResult> {
        let peer = stream.peer_addr();
        let local = stream.local_addr();
        // net/http serves HTTP/2 to a client that starts with its preface (after TLS ALPN h2,
        // or in clear text), HTTP/1.1 otherwise.
        let mut prefix = [0u8; 3];
        stream.read_exact(&mut prefix).await?;
        let h2 = &prefix == b"PRI";
        let stream = crate::prepend_stream::PrependStream::new(stream, Some(Box::new(prefix)));
        let io = hyper_util::rt::TokioIo::new(stream);
        let state = self.state.clone();
        Ok(TcpServerSetupResult::Session(Box::pin(async move {
            let config = &state.config;
            let header_bytes = config.max_header_bytes();
            let service_state = state.clone();
            let service = hyper::service::service_fn(move |request| {
                let state = service_state.clone();
                async move { state.serve(request, peer, local).await }
            });
            let result = if h2 {
                let params = &config.h2;
                let mut builder =
                    hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new());
                builder
                    .timer(hyper_util::rt::TokioTimer::new())
                    .adaptive_window(false)
                    .max_concurrent_streams(params.max_concurrent_streams)
                    .header_table_size(params.max_decoder_header_table_size)
                    .max_frame_size(params.max_read_frame_size)
                    .initial_connection_window_size(params.max_receive_buffer_per_connection)
                    .initial_stream_window_size(params.max_receive_buffer_per_stream)
                    // Go: MaxHeaderBytes plus 32 bytes for each of 10 typical fields.
                    .max_header_list_size((header_bytes + 320) as u32)
                    .keep_alive_interval(params.send_ping_timeout)
                    .keep_alive_timeout(params.ping_timeout);
                builder.serve_connection(io, service).await
            } else {
                hyper::server::conn::http1::Builder::new()
                    .timer(hyper_util::rt::TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(4))
                    // Go reads up to MaxHeaderBytes plus 4096 bytes before it answers 431.
                    .max_header_size(header_bytes + 4096)
                    // net/http writes canonical header names (`X-Padding`).
                    .title_case_headers(true)
                    .serve_connection(io, service)
                    .await
            };
            if let Err(error) = result {
                log::debug!("XHTTP connection from {peer:?} ended: {error}");
            }
        })))
    }
}

impl State {
    fn session_limit(&self) -> usize {
        (self.config.max_each_post_bytes().max(0) as usize).clamp(SESSION_BYTES, GLOBAL_BYTES)
    }

    fn source_budget(&self, source: Option<SocketAddr>) -> Arc<Source> {
        let ip = source.map(|addr| addr.ip().to_canonical());
        let mut sources = self.sources.lock();
        if let Some(existing) = sources.get(&ip).and_then(std::sync::Weak::upgrade) {
            return existing;
        }
        // A short-lived source must not leave an unbounded history of IPs.
        if sources.len() >= NODE_SLOTS {
            sources.retain(|_, source| source.strong_count() > 0);
        }
        let source = Arc::new(Source {
            downloads: Arc::new(Budget::new(Some(SOURCE_SLOTS))),
            slots: Arc::new(Budget::new(Some(SOURCE_SLOTS))),
            bytes: Arc::new(Budget::new(Some(self.session_limit()))),
        });
        sources.insert(ip, Arc::downgrade(&source));
        source
    }

    /// `requestHandler.ServeHTTP`.
    async fn serve(
        self: Arc<Self>,
        request: http::Request<Incoming>,
        peer: Option<SocketAddr>,
        local: Option<SocketAddr>,
    ) -> Reply {
        let config = &self.config;
        let (parts, body) = request.into_parts();
        // `Request.Host`: the Host header in HTTP/1.1, `:authority` in HTTP/2.
        let host = parts
            .uri
            .authority()
            .map(|a| a.as_str().to_string())
            .or_else(|| {
                parts
                    .headers
                    .get(http::header::HOST)
                    .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            })
            .unwrap_or_default();
        if !config.host.is_empty() && !is_valid_http_host(&host, &config.host) {
            log::info!(
                "failed to validate host, request: {host}, config: {}",
                config.host
            );
            return Ok(status(StatusCode::NOT_FOUND));
        }
        // net/http answers 400 to a path it cannot unescape.
        let Some(path) = unescape(parts.uri.path(), false) else {
            return Ok(status(StatusCode::BAD_REQUEST));
        };
        if !path.starts_with(&config.path) {
            log::info!(
                "failed to validate path, request: {path}, config: {}",
                config.path
            );
            return Ok(status(StatusCode::NOT_FOUND));
        }
        let view = RequestView {
            method: &parts.method,
            headers: &parts.headers,
            path,
            query: parts.uri.query().unwrap_or_default(),
        };
        let headers = config.response_headers(&view);
        if parts.method == Method::OPTIONS
            && !header_get(&parts.headers, "Access-Control-Request-Method").is_empty()
        {
            return Ok(with_headers(StatusCode::OK, &headers));
        }
        let valid_range = config.padding_range();
        let (padding, placement) = config.extract_padding(&view);
        if !is_padding_valid(config, &padding, valid_range, &config.x_padding_method) {
            log::info!("invalid padding ({placement}) length: {}", padding.len());
            return Ok(with_headers(StatusCode::BAD_REQUEST, &headers));
        }
        let obfs_padding_accepted = config.x_padding_obfs_mode && !padding.is_empty();
        let (session_id, seq) = config.extract_meta(&view);
        let mode = config.mode.as_str();
        if session_id.is_empty() && !matches!(mode, "" | "auto" | "stream-one" | "stream-up") {
            log::info!("stream-one mode is not allowed");
            return Ok(with_headers(StatusCode::BAD_REQUEST, &headers));
        }
        let source = apply_trusted_xff(&parts.headers, &self.trusted, peer);
        let uplink = parts.method != Method::GET || !seq.is_empty();
        let session = if session_id.is_empty() {
            None
        } else {
            let Some(session) = self.upsert_session(&session_id, uplink, source)? else {
                return Ok(with_headers(StatusCode::TOO_MANY_REQUESTS, &headers));
            };
            Some(session)
        };
        if uplink && let Some(session) = &session {
            if seq.is_empty() {
                // stream-up
                if !matches!(mode, "" | "auto" | "stream-up") {
                    log::info!("stream-up mode is not allowed");
                    return Ok(with_headers(StatusCode::BAD_REQUEST, &headers));
                }
                if let Err(error) = session.queue.push(Packet::Stream(body)).await {
                    log::info!("failed to upload (PushReader): {error}");
                    return Ok(with_headers(StatusCode::CONFLICT, &headers));
                }
                let referer = !header_get(&parts.headers, "Referer").is_empty();
                return Ok(self.stream_up_response(
                    headers,
                    session.queue.clone(),
                    referer || obfs_padding_accepted,
                ));
            }
            // packet-up
            if !matches!(mode, "" | "auto" | "packet-up") {
                log::info!("packet-up mode is not allowed");
                return Ok(with_headers(StatusCode::BAD_REQUEST, &headers));
            }
            let placement = config.uplink_data_placement.as_str();
            let key = &config.uplink_data_key;
            let decode = |encoded: &str| {
                base64::engine::GeneralPurpose::new(
                    &base64::alphabet::URL_SAFE,
                    base64::engine::GeneralPurposeConfig::new()
                        .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone)
                        .with_decode_allow_trailing_bits(true),
                )
                .decode(encoded)
            };
            let mut header_payload = Vec::new();
            if matches!(placement, PLACEMENT_AUTO | PLACEMENT_HEADER) {
                let mut encoded = String::new();
                for i in 0.. {
                    let chunk = header_get(&parts.headers, &format!("{key}-{i}"));
                    if chunk.is_empty() {
                        break;
                    }
                    encoded.push_str(&chunk);
                }
                match decode(&encoded) {
                    Ok(data) => header_payload = data,
                    Err(error) => {
                        log::info!("Invalid base64 in header's payload: {error}");
                        return Ok(with_headers(StatusCode::BAD_REQUEST, &headers));
                    }
                }
            }
            let mut cookie_payload = Vec::new();
            if matches!(placement, PLACEMENT_AUTO | PLACEMENT_COOKIE) {
                let mut encoded = String::new();
                for i in 0.. {
                    match cookie(&parts.headers, &format!("{key}_{i}")) {
                        Some(chunk) => encoded.push_str(&chunk),
                        None => break,
                    }
                }
                match decode(&encoded) {
                    Ok(data) => cookie_payload = data,
                    Err(error) => {
                        log::info!("Invalid base64 in cookies' payload: {error}");
                        return Ok(with_headers(StatusCode::BAD_REQUEST, &headers));
                    }
                }
            }
            use hyper::body::Body as _;
            let read_body = matches!(placement, PLACEMENT_AUTO | PLACEMENT_BODY);
            let content_length = if read_body {
                body.size_hint().exact()
            } else {
                Some(0)
            };
            let prefix = header_payload.len() + cookie_payload.len();
            let max_each_post = config.max_each_post_bytes();
            if prefix as i64 > max_each_post
                || content_length.unwrap_or(0) > (max_each_post - prefix as i64) as u64
            {
                return Ok(with_headers(StatusCode::PAYLOAD_TOO_LARGE, &headers));
            }
            let capacity = prefix + content_length.unwrap_or(0) as usize;
            let mut payload = match BufferedPost::new(session, self.source_budget(source), capacity)
            {
                Ok(post) => post,
                Err(code) => return Ok(with_headers(code, &headers)),
            };
            payload.data.extend(header_payload);
            payload.data.extend(cookie_payload);
            if read_body {
                let result = tokio::select! {
                    result = payload.read_body(body, max_each_post as usize) => result,
                    () = session.queue.closed.cancelled() => Err(StatusCode::CONFLICT),
                };
                if let Err(code) = result {
                    return Ok(with_headers(code, &headers));
                }
                if content_length.is_some() && payload.data.len() != capacity {
                    return Ok(with_headers(StatusCode::BAD_REQUEST, &headers));
                }
            }
            let empty_body = payload.data.len() == prefix;
            let Ok(seq) = seq.parse::<u64>() else {
                log::info!("failed to upload (ParseUint): invalid seq {seq:?}");
                return Ok(with_headers(StatusCode::INTERNAL_SERVER_ERROR, &headers));
            };
            if let Err(error) = session
                .queue
                .push(Packet::Payload {
                    seq,
                    data: Bytes::from_owner(payload),
                })
                .await
            {
                log::info!("failed to upload (PushPayload): {error}");
                return Ok(with_headers(StatusCode::INTERNAL_SERVER_ERROR, &headers));
            }
            let mut response = with_headers(StatusCode::OK, &headers);
            if empty_body {
                // Methods without a body are usually cached by default.
                insert(response.headers_mut(), "cache-control", "no-store");
            }
            return Ok(response);
        }
        if parts.method == Method::GET || session.is_none() {
            // stream-down, stream-one
            return Ok(self.download(headers, session, session_id, body, source, local));
        }
        log::info!("unsupported method: {}", parts.method);
        Ok(with_headers(StatusCode::METHOD_NOT_ALLOWED, &headers))
    }

    /// `upsertSession`; a session not downloaded within 30 seconds is reaped.
    fn upsert_session(
        self: &Arc<Self>,
        id: &str,
        uplink: bool,
        source: Option<SocketAddr>,
    ) -> io::Result<Option<Arc<Session>>> {
        let mut sessions = self.sessions.lock();
        if let Some(session) = sessions.get(id) {
            return Ok(Some(session.clone()));
        }
        let max_packets = self.config.max_buffered_posts();
        if max_packets < 0 {
            // Go: make(chan Packet, n) panics; net/http recovers and drops the request.
            log::error!("http: panic serving XHTTP request: makechan: size out of range");
            return Err(io::Error::other("makechan: size out of range"));
        }
        // GET-first handshakes have a separate allowance so waiting POSTs cannot
        // exclude them. Neither path frees its slot on an unauthenticated pair.
        let peer = self.source_budget(source);
        let (slots, node_slots) = if uplink {
            (&peer.slots, &self.pending_slots)
        } else {
            (&peer.downloads, &self.download_slots)
        };
        let Some(slot) = slots.acquire(1) else {
            return Ok(None);
        };
        let Some(node) = node_slots.acquire(1) else {
            return Ok(None);
        };
        let pending = Pending {
            _source: peer,
            _node_slot: node,
            _source_slot: slot,
        };
        let session = Arc::new(Session {
            queue: Arc::new(UploadQueue::new(max_packets.max(1) as usize)),
            bytes: Arc::new(parking_lot::Mutex::new(UploadCharge::new(
                self.session_limit(),
                self.pending_bytes.clone(),
            ))),
            pending: Arc::new(parking_lot::Mutex::new(Some(pending))),
            connected: CancellationToken::new(),
        });
        sessions.insert(id.to_string(), session.clone());
        if !uplink {
            return Ok(Some(session));
        }
        let state = Arc::downgrade(self);
        let id = id.to_string();
        let reaped = Arc::downgrade(&session);
        let connected = session.connected.clone();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        tokio::spawn(async move {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => {
                    if let Some(reaped) = reaped.upgrade()
                        && reaped.pending.lock().take().is_some()
                    {
                        if let Some(state) = state.upgrade() {
                            state.remove_session(&id, &reaped);
                        }
                        reaped.queue.close();
                    }
                }
                () = connected.cancelled() => {}
            }
        });
        Ok(Some(session))
    }

    fn remove_session(&self, id: &str, session: &Arc<Session>) {
        let mut sessions = self.sessions.lock();
        if sessions.get(id).is_some_and(|s| Arc::ptr_eq(s, session)) {
            sessions.remove(id);
        }
    }

    /// The stream-up response: optional padding every `scStreamUpServerSecs`, until the
    /// session ends.
    fn stream_up_response(
        &self,
        headers: HeaderMap,
        queue: Arc<UploadQueue>,
        padding: bool,
    ) -> http::Response<ResponseBody> {
        let (sender, receiver) = mpsc::channel(1);
        let gone = CancellationToken::new();
        let secs = self.config.stream_up_server_secs();
        let padding_range = self.config.padding_range();
        let watch = gone.clone();
        tokio::spawn(async move {
            let closed = queue.closed.clone();
            let run = async {
                if padding && secs.to > 0 {
                    loop {
                        let length = padding_range.rand().max(0) as usize;
                        if sender.send(Bytes::from(vec![b'X'; length])).await.is_err() {
                            return;
                        }
                        let wait = secs.rand().max(0) as u64;
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                    }
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                () = run => {}
                () = closed.cancelled() => {}
                () = watch.cancelled() => {}
            }
        });
        let mut response = with_headers(StatusCode::OK, &headers);
        insert(response.headers_mut(), "x-accel-buffering", "no");
        insert(response.headers_mut(), "cache-control", "no-store");
        *response.body_mut() = ResponseBody {
            receiver: Some(receiver),
            _gone: Some(gone.drop_guard()),
        };
        response
    }

    /// The download (stream-down) or stream-one request: the proxied connection.
    fn download(
        self: &Arc<Self>,
        headers: HeaderMap,
        session: Option<Arc<Session>>,
        session_id: String,
        body: Incoming,
        source: Option<SocketAddr>,
        local: Option<SocketAddr>,
    ) -> http::Response<ResponseBody> {
        let (response_sender, response_receiver) = mpsc::channel(4);
        let (upload_sender, upload_receiver) = mpsc::channel(2);
        let gone = CancellationToken::new();
        match &session {
            Some(session) => {
                session.connected.cancel();
                match session.queue.receiver.lock().take() {
                    Some(receiver) => {
                        tokio::spawn(assemble(session.queue.clone(), receiver, upload_sender));
                    }
                    // A second download of the session reads nothing.
                    None => drop(upload_sender),
                }
                let state = Arc::downgrade(self);
                let session = session.clone();
                let watch = gone.clone();
                tokio::spawn(async move {
                    watch.cancelled().await;
                    session.queue.close();
                    if let Some(state) = state.upgrade() {
                        state.remove_session(&session_id, &session);
                    }
                });
            }
            None => {
                let watch = gone.clone();
                tokio::spawn(async move { forward_body(body, upload_sender, &watch).await });
            }
        }
        let conn = SplitConn {
            reader: upload_receiver,
            pending: Bytes::new(),
            writer: PollSender::new(response_sender),
            peer: source,
            local,
        };
        match crate::resources::try_stream() {
            Some(permit) => {
                let inner: Arc<dyn TcpServerHandler> = match session {
                    Some(session) => Arc::new(AuthenticateUpload {
                        inner: self.inner.clone(),
                        pending: session.pending.clone(),
                        charge: session.bytes.clone(),
                    }),
                    None => self.inner.clone(),
                };
                let resolver = self.resolver.clone();
                tokio::spawn(async move {
                    if let Err(error) = crate::tcp::tcp_server::process_stream_with_timeouts(
                        conn,
                        inner,
                        resolver,
                        permit,
                        STREAM_HANDSHAKE_TIMEOUT,
                        STREAM_CONNECT_TIMEOUT,
                    )
                    .await
                    {
                        log::info!("XHTTP stream from {source:?} ended: {error}");
                    }
                });
            }
            None => drop(conn),
        }
        let mut response = with_headers(StatusCode::OK, &headers);
        insert(response.headers_mut(), "x-accel-buffering", "no");
        insert(response.headers_mut(), "cache-control", "no-store");
        if !self.config.no_sse_header {
            insert(response.headers_mut(), "content-type", "text/event-stream");
        }
        *response.body_mut() = ResponseBody {
            receiver: Some(response_receiver),
            _gone: Some(gone.drop_guard()),
        };
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config(settings: Value) -> XhttpConfig {
        XhttpConfig::build(&settings).unwrap()
    }

    fn error(settings: Value) -> String {
        XhttpConfig::build(&settings).unwrap_err()
    }

    #[test]
    fn settings_build_as_xray_builds_them() {
        let c = config(json!({}));
        assert_eq!(c.mode, "auto");
        assert_eq!(c.path, "/");
        assert_eq!(c.x_padding_key, "x_padding");
        assert_eq!(c.x_padding_header, "X-Padding");
        assert_eq!(c.x_padding_placement, "queryInHeader");
        assert_eq!(c.x_padding_method, "repeat-x");
        assert_eq!(c.uplink_data_placement, "auto");
        assert_eq!(c.uplink_data_key, "X-Data");
        assert_eq!(
            (c.session_placement.as_str(), c.session_key.as_str()),
            ("path", "")
        );
        assert_eq!(c.max_each_post_bytes(), 1_000_000);
        assert_eq!(c.max_buffered_posts(), 30);
        assert_eq!(c.stream_up_server_secs(), Range { from: 20, to: 80 });
        assert_eq!(c.max_header_bytes(), 8192);
        assert_eq!(c.h2.max_concurrent_streams, 250);
        assert_eq!(c.h2.max_receive_buffer_per_stream, 1 << 20);
        assert_eq!(c.h2.ping_timeout, Duration::from_secs(15));
        assert_eq!(c.h2.send_ping_timeout, None);

        let c = config(json!({
            "path": "/x?y=1", "host": "a.example:443", "mode": "packet-up",
            "xPaddingObfsMode": true, "xPaddingPlacement": "cookie", "xPaddingMethod": "tokenish",
            "sessionIDPlacement": "header", "seqPlacement": "query",
            "uplinkDataPlacement": "cookie", "uplinkHTTPMethod": "get",
            "scMaxEachPostBytes": -5, "scMaxBufferedPosts": -1, "serverMaxHeaderBytes": 16384,
            "h2Params": {"maxconcurrentstreams": 7, "SendPingTimeout": 3000000000u64,
                         "MaxReadFrameSize": 5, "MaxEncoderHeaderTableSize": 100}
        }));
        // No path placement: no trailing slash.
        assert_eq!(c.path, "/x");
        assert_eq!(c.host, "a.example:443");
        assert_eq!(
            (c.session_key.as_str(), c.seq_key.as_str()),
            ("X-Session", "x_seq")
        );
        assert_eq!(c.uplink_data_key, "x_data");
        assert!(c.cookie_placed());
        assert_eq!(c.max_each_post_bytes(), -5);
        assert_eq!(c.max_buffered_posts(), -1);
        assert_eq!(c.max_header_bytes(), 16384);
        assert_eq!(c.h2.max_concurrent_streams, 7);
        assert_eq!(c.h2.send_ping_timeout, Some(Duration::from_secs(3)));
        // Out of range: net/http's default.
        assert_eq!(c.h2.max_read_frame_size, 1 << 20);
        assert_eq!(c.h2_warnings().len(), 1);
        // `extra` replaces all but host, path and mode.
        let c = config(json!({"path": "/p", "noSSEHeader": true,
                              "extra": {"path": "/no", "xPaddingBytes": "50-60"}}));
        assert_eq!((c.path.as_str(), c.no_sse_header), ("/p/", false));
        assert_eq!(c.x_padding_bytes, Range { from: 50, to: 60 });

        for (settings, message) in [
            (json!({"mode": "x"}), "unsupported mode: x"),
            (
                json!({"headers": {"HOST": "a"}}),
                "\"headers\" can't contain \"host\"",
            ),
            (
                json!({"xPaddingBytes": "-1-5"}),
                "xPaddingBytes cannot be disabled",
            ),
            (
                json!({"xPaddingPlacement": "body"}),
                "unsupported padding placement: body",
            ),
            (
                json!({"xPaddingMethod": "x"}),
                "unsupported padding method: x",
            ),
            (
                json!({"uplinkDataPlacement": "header"}),
                "UplinkDataPlacement can be header only in packet-up mode",
            ),
            (
                json!({"uplinkHTTPMethod": "GET"}),
                "uplinkHTTPMethod can be GET only in packet-up mode",
            ),
            (
                json!({"seqPlacement": "body"}),
                "unsupported seq placement: body",
            ),
            (
                json!({"sessionIDTable": "hex", "sessionIDLength": 4}),
                "sessionIDTable or sessionIDLength is too small",
            ),
            (
                json!({"serverMaxHeaderBytes": -1}),
                "invalid negative value of maxHeaderBytes",
            ),
            (
                json!({"xmux": {"maxConnections": 2, "maxConcurrency": 3}}),
                "maxConnections cannot be specified together with maxConcurrency",
            ),
            (
                json!({"mode": "stream-one", "downloadSettings": {}}),
                "Can not use \"downloadSettings\" in \"stream-one\" mode.",
            ),
            (
                json!({"h2Params": {"PingTimeout": "1s"}}),
                "failed to parse HTTP2Config",
            ),
            (
                json!({"path": 5}),
                "cannot unmarshal number into Go struct field SplitHTTPConfig.path",
            ),
        ] {
            let got = error(settings.clone());
            assert!(got.contains(message), "{settings}: {got}");
        }
        assert!(
            XhttpConfig::build(&json!({"sessionIDTable": "Base62", "sessionIDLength": "8-16"}))
                .is_ok()
        );
    }

    #[test]
    fn huffman_lengths_are_hpacks() {
        // RFC 7541 C.4.1: "www.example.com" is 12 bytes Huffman-encoded.
        assert_eq!(huffman_encode_length("www.example.com"), 12);
        assert_eq!(huffman_encode_length("XXXX"), 4);
        for target in [1, 50, 333, 1000] {
            let padding = tokenish_padding(target);
            let length = huffman_encode_length(&padding) as i64;
            assert!(
                (length - target).abs() <= VALIDATION_TOLERANCE,
                "{target}: {length}"
            );
            assert!(padding.bytes().all(|b| BASE62.contains(&b)));
        }
    }

    fn view<'a>(headers: &'a HeaderMap, path: &str, query: &'a str) -> RequestView<'a> {
        static POST: Method = Method::POST;
        RequestView {
            method: &POST,
            headers,
            path: path.into(),
            query,
        }
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    #[test]
    fn padding_is_found_where_xray_looks() {
        let plain = config(json!({}));
        let referer = headers(&[("referer", "https://a/b?x_padding=XXXXXXXXXX&z=1#f")]);
        assert_eq!(
            plain.extract_padding(&view(&referer, "/", "")).0,
            "X".repeat(10)
        );
        // Without Referer, the request's own query.
        let none = HeaderMap::new();
        assert_eq!(
            plain.extract_padding(&view(&none, "/", "x_padding=XX")).0,
            "XX"
        );
        assert!(!is_padding_valid(
            &plain,
            "XX",
            plain.padding_range(),
            "repeat-x"
        ));
        assert!(is_padding_valid(
            &plain,
            &"X".repeat(100),
            plain.padding_range(),
            "repeat-x"
        ));
        assert!(!is_padding_valid(
            &plain,
            "",
            plain.padding_range(),
            "repeat-x"
        ));

        let obfs = config(
            json!({"xPaddingObfsMode": true, "xPaddingPlacement": "header",
                                 "xPaddingHeader": "X-Pad", "xPaddingKey": "pk"}),
        );
        let pad = headers(&[("x-pad", "abc")]);
        assert_eq!(obfs.extract_padding(&view(&pad, "/", "")).0, "abc");
        let cookie = headers(&[("cookie", "a=1; pk=\"cookiepad\"")]);
        assert_eq!(obfs.extract_padding(&view(&cookie, "/", "")).0, "cookiepad");
        assert_eq!(obfs.extract_padding(&view(&none, "/", "pk=q%20q")).0, "q q");
        // queryInHeader: the header holds a URL whose query has the key.
        let qih = config(json!({"xPaddingObfsMode": true}));
        let header = headers(&[("x-padding", "/p?x_padding=YYY")]);
        assert_eq!(qih.extract_padding(&view(&header, "/", "")).0, "YYY");
        // Response padding follows the placement.
        let response = obfs.response_headers(&view(&none, "/", ""));
        assert!(response.get("x-pad").is_some());
        let response = plain.response_headers(&view(&none, "/", ""));
        assert!(response["x-padding"].len() >= 100);
        assert_eq!(response["access-control-allow-origin"], "*");
        let cookie_padding =
            config(json!({"xPaddingObfsMode": true, "xPaddingPlacement": "cookie"}));
        let response = cookie_padding.response_headers(&view(&none, "/", ""));
        assert!(
            response["set-cookie"]
                .to_str()
                .unwrap()
                .starts_with("x_padding=X")
        );
        assert_eq!(response["access-control-allow-credentials"], "true");
    }

    #[test]
    fn session_and_seq_are_found_where_xray_looks() {
        let none = HeaderMap::new();
        let path = config(json!({"path": "/xh"}));
        assert_eq!(
            path.extract_meta(&view(&none, "/xh/abc/7", "")),
            ("abc".into(), "7".into())
        );
        assert_eq!(
            path.extract_meta(&view(&none, "/xh/abc", "")),
            ("abc".into(), "".into())
        );
        assert_eq!(
            path.extract_meta(&view(&none, "/xh/", "")),
            ("".into(), "".into())
        );
        let other = config(
            json!({"sessionIDPlacement": "header", "seqPlacement": "cookie",
                                  "sessionIDKey": "S", "seqKey": "q"}),
        );
        let h = headers(&[("s", "id1"), ("cookie", "q=3")]);
        assert_eq!(
            other.extract_meta(&view(&h, "/", "")),
            ("id1".into(), "3".into())
        );
        let query = config(json!({"sessionIDPlacement": "query", "seqPlacement": "path"}));
        assert_eq!(query.path, "/");
        assert_eq!(
            query.extract_meta(&view(&none, "/5", "x_session=s9")),
            ("s9".into(), "5".into())
        );
        assert_eq!(query_get("a=1&b=%zz&b=2;&b=3&c", "b"), "3");
        assert_eq!(query_get("c&a=+", "a"), " ");
        assert_eq!(
            cookie(&headers(&[("cookie", "bad name=1; k=v\\x; k=ok")]), "k"),
            Some("ok".into())
        );
    }

    #[derive(Debug)]
    struct EchoUpload;

    #[async_trait]
    impl TcpServerHandler for EchoUpload {
        async fn setup_server_stream(
            &self,
            mut stream: Box<dyn AsyncStream>,
        ) -> io::Result<TcpServerSetupResult> {
            use tokio::io::AsyncWriteExt;
            let mut data = [0; 9];
            stream.read_exact(&mut data).await?;
            stream.write_all(&data).await?;
            Ok(TcpServerSetupResult::Session(Box::pin(async {})))
        }
    }

    fn packet_server(settings: Value) -> Arc<XhttpServer> {
        Arc::new(XhttpServer::new(
            config(settings),
            Arc::new(EchoUpload),
            Arc::new(crate::resolver::NativeResolver::new()),
            Arc::from(["x-test-peer".to_owned()]),
        ))
    }

    // Exercise the HTTP parser, upload queue, assembler and inner stream without a network.
    async fn request(server: &Arc<XhttpServer>, path: &str, fields: &str, body: &[u8]) -> String {
        use tokio::io::AsyncWriteExt;
        let (mut client, stream) = tokio::io::duplex(64 * 1024);
        let server = server.clone();
        let task = tokio::spawn(async move {
            let TcpServerSetupResult::Session(run) =
                server.setup_server_stream(Box::new(stream)).await.unwrap()
            else {
                panic!()
            };
            run.await;
        });
        let method = if path.contains('/') { "POST" } else { "GET" };
        let head = format!(
            "{method} /{path}?x_padding={} HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n{fields}\r\n",
            "X".repeat(120)
        );
        client.write_all(head.as_bytes()).await.unwrap();
        // On early rejection the server may already have closed the request body.
        let _ = client.write_all(body).await;
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        task.await.unwrap();
        response
    }

    async fn post(server: &Arc<XhttpServer>, path: &str, body: &[u8]) -> u16 {
        let fields = format!("Content-Length: {}\r\n", body.len());
        request(server, path, &fields, body).await[9..12]
            .parse()
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn review_large_configured_post_fits() {
        let server = packet_server(json!({"mode":"packet-up","scMaxEachPostBytes":9000000}));
        assert_eq!(post(&server, "large/0", &vec![7; 9_000_000]).await, 200);
        assert_eq!(post(&server, "large/1", b"x").await, 429);
        assert_eq!(post(&server, "oversize/0", &vec![7; 9_000_001]).await, 413);
    }

    #[test]
    fn review_promotion_moves_all_bytes_atomically_and_rolls_back_on_denial() {
        let node = Arc::new(Budget::new(Some(GLOBAL_BYTES)));
        let global = Arc::new(Budget::new(Some(GLOBAL_BYTES)));
        let mut charge = UploadCharge::new(GLOBAL_BYTES, node.clone());
        charge.reserve(GLOBAL_BYTES).unwrap();
        let busy = global.acquire(1).unwrap();
        assert!(charge.authenticate(&global).is_err());
        assert_eq!(node.snapshot().active, GLOBAL_BYTES);
        assert_eq!(global.snapshot().active, 1);
        drop(busy);
        charge.authenticate(&global).unwrap();
        assert_eq!(node.snapshot().active, 0);
        assert_eq!(global.snapshot().active, GLOBAL_BYTES);
        assert!(global.acquire(1).is_none());
        drop(charge);
        assert_eq!(global.snapshot().active, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn review_pending_source_is_bounded_and_node_local() {
        let server = packet_server(json!({"mode":"packet-up"}));
        let other = packet_server(json!({"mode":"packet-up"}));
        for i in 0..64 {
            assert_eq!(post(&server, &format!("id{i}/0"), b"").await, 200);
        }
        assert_eq!(post(&server, "extra/0", b"").await, 429);
        let another = Some(SocketAddr::from(([192, 0, 2, 1], 1)));
        assert!(
            server
                .state
                .upsert_session("other-ip", true, another)
                .unwrap()
                .is_some()
        );
        for i in 0..64 {
            assert!(
                server
                    .state
                    .upsert_session(&format!("get{i}"), false, None)
                    .unwrap()
                    .is_some()
            );
        }
        assert!(
            server
                .state
                .upsert_session("get-over", false, None)
                .unwrap()
                .is_none()
        );
        assert_eq!(post(&other, "other/0", b"hello").await, 200);
        tokio::time::sleep(Duration::from_secs(31)).await;
        assert_eq!(post(&server, "retry/0", b"x").await, 200);
    }

    #[tokio::test(start_paused = true)]
    async fn packet_up_bounds_pending_uploads_and_preserves_ordered_delivery() {
        let server = packet_server(json!({"mode":"packet-up"}));
        let other = packet_server(json!({"mode":"packet-up"}));
        let chunk = vec![42; 1_000_000];
        for i in 0..8 {
            let fields = format!(
                "X-Test-Peer: yes\r\nX-Forwarded-For: 192.0.2.{i}\r\nContent-Length: 1000000\r\n"
            );
            for seq in 0..8 {
                assert!(
                    request(&server, &format!("s{i}/{seq}"), &fields, &chunk)
                        .await
                        .starts_with("HTTP/1.1 200")
                );
            }
            for path in [format!("s{i}/8"), format!("more{i}/0")] {
                assert!(
                    request(&server, &path, &fields, &chunk)
                        .await
                        .starts_with("HTTP/1.1 429")
                );
            }
        }
        assert_eq!(post(&server, "full/0", &chunk).await, 429);
        assert_eq!(server.state.pending_bytes.snapshot().active, 64_000_000);
        assert_eq!(server.state.pending_bytes.snapshot().peak, 64_000_000);
        assert_eq!(UPLOAD_BYTES.snapshot().active, 0);
        assert_eq!(post(&other, "full/0", &chunk).await, 200);
        tokio::time::sleep(Duration::from_secs(31)).await;
        assert!(server.state.sessions.lock().is_empty());
        assert_eq!(server.state.pending_bytes.snapshot().active, 0);
        assert_eq!(UPLOAD_BYTES.snapshot().active, 0);
        // Empty uploads still consume pending slots. Pairing an existing ID frees
        // one after authentication. GET-first streams have their own quota.
        for i in 0..1024 {
            assert!(
                server
                    .state
                    .upsert_session(
                        &format!("pending{i}"),
                        true,
                        Some(SocketAddr::from(([192, 0, 2, (i / 64) as u8], 1234)))
                    )
                    .unwrap()
                    .is_some()
            );
        }
        assert_eq!(post(&server, "blocked/0", b"").await, 429);
        assert_eq!(post(&other, "blocked/0", b"").await, 200);
        let get_first = other
            .state
            .upsert_session("download", false, None)
            .unwrap()
            .unwrap();
        other.state.remove_session("download", &get_first);
        assert_eq!(post(&server, "pending0/0", b"hey world").await, 200);
        assert!(
            request(&server, "pending0", "", &[])
                .await
                .contains("hey world")
        );
        assert_eq!(post(&server, "free/0", &chunk).await, 200);
        assert_eq!(post(&other, "free/0", &chunk).await, 200);
        tokio::time::sleep(Duration::from_secs(31)).await;
        assert_eq!(UPLOAD_BYTES.snapshot().active, 0);
        assert_eq!(server.state.pending_slots.available_permits(), 1024);
        assert_eq!(server.state.pending_bytes.snapshot().active, 0);
        assert_eq!(post(&server, "normal/1", b"world").await, 200);
        assert_eq!(post(&server, "normal/0", b"hey ").await, 200);
        let response = request(&server, "normal", "", &[]).await;
        assert_eq!(UPLOAD_BYTES.snapshot().active, 0);
        assert!(
            response.starts_with("HTTP/1.1 200") && response.contains("hey world"),
            "{response}"
        );

        // The upper end of the configured range applies to all placements together.
        let small = packet_server(json!({"mode":"packet-up","scMaxEachPostBytes":"4-9"}));
        let fields = "X-Data-0: YWJj\r\nCookie: X-Data_0=ZGVm\r\nTransfer-Encoding: chunked\r\n";
        let too_large = request(&small, "mixed/0", fields, b"4\r\nghij\r\n0\r\n\r\n").await;
        assert!(too_large.starts_with("HTTP/1.1 413"), "{too_large}");
        let accepted = request(&small, "mixed/0", fields, b"3\r\nghi\r\n0\r\n\r\n").await;
        assert!(accepted.starts_with("HTTP/1.1 200"), "{accepted}");
        assert!(
            request(&small, "mixed", "", &[])
                .await
                .contains("abcdefghi")
        );
        assert_eq!(UPLOAD_BYTES.snapshot().active, 0);
    }

    #[tokio::test]
    async fn the_upload_queue_reorders_packets() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let queue = Arc::new(UploadQueue::new(4));
            let receiver = queue.receiver.lock().take().unwrap();
            let (out, mut input) = mpsc::channel(1);
            tokio::spawn(assemble(queue.clone(), receiver, out));
            for seq in [2u64, 0, 1, 1, 3] {
                queue
                    .push(Packet::Payload {
                        seq,
                        data: Bytes::from(vec![seq as u8; 2]),
                    })
                    .await
                    .unwrap();
            }
            let mut got = Vec::new();
            while got.len() < 8 {
                got.extend_from_slice(&input.recv().await.unwrap().unwrap());
            }
            assert_eq!(got, [0, 0, 1, 1, 2, 2, 3, 3]);
            queue.close();
            assert!(input.recv().await.is_none());
            assert!(
                queue
                    .push(Packet::Payload {
                        seq: 4,
                        data: Bytes::new()
                    })
                    .await
                    .is_err()
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn too_many_misordered_packets_end_the_upload() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let queue = Arc::new(UploadQueue::new(2));
            let receiver = queue.receiver.lock().take().unwrap();
            let (out, mut input) = mpsc::channel(1);
            tokio::spawn(assemble(queue.clone(), receiver, out));
            for seq in 1..=4u64 {
                let _ = queue
                    .push(Packet::Payload {
                        seq,
                        data: Bytes::from_static(b"x"),
                    })
                    .await;
            }
            assert!(input.recv().await.unwrap().is_err());
        })
        .await
        .unwrap();
    }
}
