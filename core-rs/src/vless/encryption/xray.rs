//! The server-side `decryption` setting as the v2node Go core builds and checks it: v2node's
//! `buildVLess`, xray's `VLessInboundConfig.Build` (infra/conf) and `ServerInstance.Init`
//! (proxy/vless/encryption), with their accept/reject decisions and error texts.

use std::{sync::Arc, time::Duration};

use parking_lot::Mutex;

use super::{
    ServerEncryption,
    config::{Lifetime, Mode, Padding},
    keys::ServerKey,
    session::ServerSessions,
};
use crate::config::vless::VlessEncryptionLimits;

const PREFIX: &str = "mlkem768x25519plus";

/// xray keeps every session until it expires; these bounds only guard memory. At the high
/// water mark new tickets carry no lifetime, so clients fall back to 1-RTT handshakes.
pub(crate) const V2NODE_LIMITS: VlessEncryptionLimits = VlessEncryptionLimits {
    max_sessions: 1 << 18,
    max_replays: 1 << 20,
    max_replays_per_session: 1 << 16,
};

/// The panel's `encryption_settings`.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct V2nodeSettings<'a> {
    pub(crate) mode: &'a str,
    pub(crate) ticket: &'a str,
    pub(crate) server_padding: &'a str,
    pub(crate) private_key: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum XrayError {
    /// The Go core reports `build inbound error: <text>`.
    Build(String),
    /// The Go core reports `add inbound error: <text>` (the inbound handler failed to start).
    Add(String),
}

pub(crate) struct XrayDecryption {
    pub(crate) server: Arc<ServerEncryption>,
    /// The longest the server's own padding gaps can delay its first flight.
    pub(crate) max_gaps: Duration,
}

/// v2node's `buildVLess`: the `decryption` value for a node, `None` without encryption.
pub(crate) fn v2node_decryption(
    encryption: &str,
    settings: &V2nodeSettings<'_>,
) -> Result<Option<String>, XrayError> {
    match encryption {
        "" => Ok(None),
        PREFIX => {
            let mut parts = vec![PREFIX, settings.mode, settings.ticket];
            if !settings.server_padding.is_empty() {
                parts.push(settings.server_padding);
            }
            parts.push(settings.private_key);
            Ok(Some(parts.join(".")))
        }
        other => Err(XrayError::Build(format!(
            "vless decryption method {other} is not support"
        ))),
    }
}

fn unsupported(decryption: &str) -> XrayError {
    XrayError::Build(format!(
        "infra/conf: failed to build inbound handler for protocol vless > infra/conf: VLESS settings: unsupported \"decryption\": {decryption}"
    ))
}

fn init_error(inner: String) -> XrayError {
    XrayError::Add(format!(
        "proxy/vless/inbound: failed to use decryption > {inner}"
    ))
}

fn encryption_error(message: impl std::fmt::Display) -> String {
    format!("proxy/vless/encryption: {message}")
}

/// `strconv.Atoi`, with its error text.
fn atoi(text: &str) -> Result<i64, String> {
    text.parse::<i64>().map_err(|error| {
        let reason = match error.kind() {
            std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                "value out of range"
            }
            _ => "invalid syntax",
        };
        format!("strconv.Atoi: parsing {text:?}: {reason}")
    })
}

/// `base64.RawURLEncoding.DecodeString` with its error ignored, as xray calls it: the bytes of
/// the quanta before the first invalid character (CR and LF are skipped).
fn go_decode(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut quantum = [0u8; 4];
    let mut filled = 0;
    for c in text.bytes() {
        let value = match c {
            b'\r' | b'\n' => continue,
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return out,
        };
        quantum[filled] = value;
        filled += 1;
        if filled == 4 {
            out.push(quantum[0] << 2 | quantum[1] >> 4);
            out.push(quantum[1] << 4 | quantum[2] >> 2);
            out.push(quantum[2] << 6 | quantum[3]);
            filled = 0;
        }
    }
    if filled >= 2 {
        out.push(quantum[0] << 2 | quantum[1] >> 4);
    }
    if filled == 3 {
        out.push(quantum[1] << 4 | quantum[2] >> 2);
    }
    out
}

struct Conf<'a> {
    mode: Mode,
    from: i64,
    to: i64,
    padding: &'a str,
    keys: &'a str,
}

/// The closure in `VLessInboundConfig.Build`. Where the original slices out of range (and the
/// Go core panics) this is `None` too.
fn conf(decryption: &str) -> Option<Conf<'_>> {
    let s: Vec<&str> = decryption.split('.').collect();
    if s.len() < 4 || s[0] != PREFIX {
        return None;
    }
    let mode = match s[1] {
        "native" => Mode::Native,
        "xorpub" => Mode::Xorpub,
        "random" => Mode::Random,
        _ => return None,
    };
    let ticket = s[2].strip_suffix('s').unwrap_or(s[2]);
    let (from, to) = match ticket.split_once('-') {
        Some((from, to)) => (atoi(from).ok()?, atoi(to).ok()?),
        None => (atoi(ticket).ok()?, 0),
    };
    let mut padding = 0;
    for token in &s[3..] {
        if token.len() < 20 {
            padding += token.len() + 1;
            continue;
        }
        if !matches!(go_decode(token).len(), 32 | 64) {
            return None;
        }
    }
    let rest = decryption.get(27 + s[2].len()..)?;
    let (padding, keys) = if padding > 0 {
        (rest.get(..padding - 1)?, rest.get(padding..)?)
    } else {
        ("", rest)
    };
    Some(Conf {
        mode,
        from,
        to,
        padding,
        keys,
    })
}

/// `ParsePadding`: entries in order, lengths and gaps interleaved.
fn parse_padding(padding: &str) -> Result<Vec<[i64; 3]>, String> {
    let mut entries = Vec::new();
    if padding.is_empty() {
        return Ok(entries);
    }
    let mut max_length = 0i64;
    for (i, token) in padding.split('.').enumerate() {
        let x: Vec<&str> = token.split('-').collect();
        if x.len() < 3 || x[..3].iter().any(|part| part.is_empty()) {
            return Err(encryption_error(format_args!(
                "invalid padding lenth/gap parameter: {token}"
            )));
        }
        let y = [atoi(x[0])?, atoi(x[1])?, atoi(x[2])?];
        if i == 0 && (y[0] < 100 || y[1] < 35 || y[2] < 35) {
            return Err(encryption_error(
                "first padding length must not be smaller than 35",
            ));
        }
        if i % 2 == 0 {
            max_length = max_length.saturating_add(y[1].max(y[2]));
        }
        entries.push(y);
    }
    if max_length > 18 + 65535 {
        return Err(encryption_error(
            "total padding length must not be larger than 65553",
        ));
    }
    Ok(entries)
}

/// The inbound's `decryption` as xray builds it (config, then `ServerInstance.Init`).
pub(crate) fn server_from_xray(
    decryption: &str,
    limits: VlessEncryptionLimits,
) -> Result<XrayDecryption, XrayError> {
    let conf = conf(decryption).ok_or_else(|| unsupported(decryption))?;
    let mut keys = Vec::new();
    for token in conf.keys.split('.') {
        let raw = zeroize::Zeroizing::new(go_decode(token));
        if raw.len() != 32 && raw.len() != 64 {
            return Err(init_error("mlkem: invalid seed length".to_string()));
        }
        keys.push(ServerKey::new(&raw).map_err(|e| init_error(e.to_string()))?);
    }
    let entries = parse_padding(conf.padding).map_err(init_error)?;
    let relay_len = keys.iter().map(|key| key.relay_len() + 32).sum::<usize>() - 32;
    let max_gaps = if entries.is_empty() {
        Duration::from_millis(111)
    } else {
        Duration::from_millis(
            entries
                .iter()
                .skip(1)
                .step_by(2)
                .map(|y| y[1].max(y[2]).clamp(0, i64::from(u32::MAX)) as u64)
                .sum(),
        )
    };
    let padding = if entries.is_empty() {
        Padding::default_padding()
    } else {
        Padding::from_xray(&entries)
    };
    Ok(XrayDecryption {
        server: Arc::new(ServerEncryption {
            mode: conf.mode,
            padding,
            keys,
            relay_len,
            lifetime: Lifetime::Xray {
                from: conf.from,
                to: conf.to,
            },
            sessions: Mutex::new(ServerSessions::new(limits)),
        }),
        max_gaps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: &str = "AEwDsXJpUlW98yauwUQU4l9GbGduZ1Xycv1-TlUag3E";

    fn build(mode: &str, ticket: &str, padding: &str, key: &str) -> Result<XrayDecryption, String> {
        let settings = V2nodeSettings {
            mode,
            ticket,
            server_padding: padding,
            private_key: key,
        };
        let decryption = v2node_decryption(PREFIX, &settings)
            .map_err(|e| format!("{e:?}"))?
            .unwrap();
        server_from_xray(&decryption, V2NODE_LIMITS).map_err(|e| match e {
            XrayError::Build(text) => format!("build inbound error: {text}"),
            XrayError::Add(text) => format!("add inbound error: {text}"),
        })
    }

    /// Texts recorded from the Go core (v2node 1.1.3, xray 26.10.31) for the same settings.
    #[test]
    fn error_texts_match_the_go_core() {
        let conf = |d: &str| {
            format!(
                "build inbound error: infra/conf: failed to build inbound handler for protocol vless > infra/conf: VLESS settings: unsupported \"decryption\": {d}"
            )
        };
        let init = |t: &str| {
            format!("add inbound error: proxy/vless/inbound: failed to use decryption > {t}")
        };
        let cases = [
            (("", "", "", ""), conf("mlkem768x25519plus...")),
            (
                ("bad", "600s", "", K),
                conf(&format!("mlkem768x25519plus.bad.600s.{K}")),
            ),
            (
                ("native", "abc", "", K),
                conf(&format!("mlkem768x25519plus.native.abc.{K}")),
            ),
            (
                ("native", "600s", "", &format!("{K}AAAA")),
                conf(&format!("mlkem768x25519plus.native.600s.{K}AAAA")),
            ),
            (
                ("native", "600s", "99-35-35", K),
                init("proxy/vless/encryption: first padding length must not be smaller than 35"),
            ),
            (
                ("native", "600s", "100-35", K),
                init("proxy/vless/encryption: invalid padding lenth/gap parameter: 100-35"),
            ),
            (
                ("native", "600s", "100-35-x", K),
                init("strconv.Atoi: parsing \"x\": invalid syntax"),
            ),
            (
                ("native", "600s", "100-40000-40000.0-0-0.100-30000-30000", K),
                init("proxy/vless/encryption: total padding length must not be larger than 65553"),
            ),
            (
                ("native", "600s", "100-35-99999999999999999999", K),
                conf(&format!(
                    "mlkem768x25519plus.native.600s.100-35-99999999999999999999.{K}"
                )),
            ),
            (
                ("native", "600s", "100-35-35.", K),
                init("proxy/vless/encryption: invalid padding lenth/gap parameter: "),
            ),
            (
                ("random", "+5s", "", &format!("{K}!")),
                conf(&format!("mlkem768x25519plus.random.+5s.{K}!")),
            ),
            // The Go core panics on these (slice out of range); here they are refused.
            (
                ("native", "600s", "", "AAAA"),
                conf("mlkem768x25519plus.native.600s.AAAA"),
            ),
            (
                ("native", "600s", "", ""),
                conf("mlkem768x25519plus.native.600s."),
            ),
        ];
        for ((mode, ticket, padding, key), expected) in cases {
            let error = build(mode, ticket, padding, key).err().unwrap();
            assert_eq!(error, expected);
        }
        assert_eq!(
            v2node_decryption("foo", &V2nodeSettings::default()).unwrap_err(),
            XrayError::Build("vless decryption method foo is not support".into())
        );
        assert_eq!(
            v2node_decryption("", &V2nodeSettings::default()).unwrap(),
            None
        );
    }

    #[test]
    fn accepted_like_the_go_core() {
        let ok = build("xorpub", "10-0", "150-80-35-7.10-5-1", K).unwrap();
        assert_eq!(ok.server.mode, Mode::Xorpub);
        assert_eq!(ok.server.lifetime, Lifetime::Xray { from: 10, to: 0 });
        assert_eq!(ok.max_gaps, Duration::from_millis(5));
        let ok = build("random", "5--3", "", K).unwrap();
        assert_eq!(ok.server.lifetime, Lifetime::Xray { from: 5, to: -3 });
        assert_eq!(ok.max_gaps, Duration::from_millis(111));
        build("random", "70000", "", K).unwrap();
        let chain = build("native", "600s", "", &format!("{K}.{K}")).unwrap();
        assert_eq!(chain.server.keys.len(), 2);
        assert_eq!(chain.server.relay_len, 32 + 32 + 32);
        // The padding is taken by position: a short token after the key cuts into the key.
        let error = build("native", "600s", "", &format!("{K}.100-35-35"))
            .err()
            .unwrap();
        assert!(error.ends_with("mlkem: invalid seed length"), "{error}");
    }

    #[test]
    fn lifetimes_sample_like_rand_between() {
        let mut rng = rand::rng();
        for _ in 0..200 {
            let s = Lifetime::Xray { from: 600, to: 0 }.sample(&mut rng);
            assert!((300..=594).contains(&s), "{s}");
            let s = Lifetime::Xray { from: 20, to: 10 }.sample(&mut rng);
            assert!((10..20).contains(&s), "{s}");
            assert_eq!(Lifetime::Xray { from: 7, to: 8 }.sample(&mut rng), 7);
        }
        assert!(!Lifetime::Xray { from: 0, to: 0 }.resumes());
        assert!(Lifetime::Xray { from: 0, to: 5 }.resumes());
        assert_eq!(Lifetime::Xray { from: 5, to: -3 }.retention(), 5);
        // A negative lifetime is sent as its low 16 bits and never stored, as in xray.
        assert_eq!((-3i64 as u16).to_be_bytes(), [0xff, 0xfd]);
    }

    #[test]
    fn go_base64_decoding_keeps_whole_quanta_only() {
        assert_eq!(go_decode(K).len(), 32);
        assert_eq!(go_decode(&format!("{K}!")).len(), 30);
        assert_eq!(go_decode(&format!("{}\n{}", &K[..20], &K[20..])).len(), 32);
        assert_eq!(go_decode("QUJD"), b"ABC");
        assert_eq!(go_decode("QUI"), b"AB");
        assert_eq!(go_decode("QQ"), b"A");
        assert_eq!(go_decode("Q"), b"");
    }
}
