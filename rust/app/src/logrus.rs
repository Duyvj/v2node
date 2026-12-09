//! The logrus v1.10.2 `TextFormatter` output the original prints, byte for byte
//! (research: rust/research/cli-logging.md section 4).

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use crate::gofmt;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[expect(dead_code, reason = "logrus levels the original never logs at")]
pub enum Level {
    Panic,
    Fatal,
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl Level {
    /// logrus `Level.String()`.
    pub fn name(self) -> &'static str {
        match self {
            Level::Panic => "panic",
            Level::Fatal => "fatal",
            Level::Error => "error",
            Level::Warn => "warning",
            Level::Info => "info",
            Level::Debug => "debug",
            Level::Trace => "trace",
        }
    }

    fn color(self) -> &'static str {
        match self {
            Level::Trace => "\x1b[2;37m",
            Level::Debug => "\x1b[2;36m",
            Level::Warn => "\x1b[33m",
            Level::Error | Level::Fatal | Level::Panic => "\x1b[31m",
            Level::Info => "\x1b[36m",
        }
    }
}

/// The two `TextFormatter` configurations the original uses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    /// `TextFormatter{}`: timestamp, quoting. Only the "Execute command failed" line.
    Default,
    /// `TextFormatter{DisableTimestamp: true, DisableQuote: true}` (cmd/server.go:46-50).
    Server,
}

struct Formatter {
    style: Style,
    /// logrus decides colours once per formatter, on its first entry (`terminalInitOnce`).
    colored: Option<bool>,
}

pub enum Out {
    Stderr,
    File(std::fs::File),
    /// `SetOutput` with the nil `*os.File` a failed open returned: every write fails.
    Nil,
}

struct Logger {
    out: Out,
    level: Level,
    formatter: Formatter,
}

static START: OnceLock<Instant> = OnceLock::new();
static LOGGER: Mutex<Option<Logger>> = Mutex::new(None);

/// logrus' `baseTimestamp` is taken at package init: call this first thing in `main`.
pub fn init() {
    let _ = START.set(Instant::now());
}

fn with<R>(f: impl FnOnce(&mut Logger) -> R) -> R {
    let mut guard = LOGGER.lock().unwrap_or_else(|e| e.into_inner());
    let logger = guard.get_or_insert_with(|| Logger {
        out: Out::Stderr,
        level: Level::Info,
        formatter: Formatter {
            style: Style::Default,
            colored: None,
        },
    });
    f(logger)
}

/// `log.SetFormatter(...)`: a new formatter instance, so the terminal check runs again.
pub fn set_style(style: Style) {
    with(|l| {
        l.formatter = Formatter {
            style,
            colored: None,
        }
    });
}

pub fn set_level(level: Level) {
    with(|l| l.level = level);
}

pub fn set_output(out: Out) {
    with(|l| l.out = out);
}

/// Go `log` (the standard library logger): `2006/01/02 15:04:05 msg`, on stderr.
pub fn std_log(msg: &str) {
    let now = chrono::Local::now().format("%Y/%m/%d %H:%M:%S");
    let nl = if msg.ends_with('\n') { "" } else { "\n" };
    let _ = write!(std::io::stderr(), "{now} {msg}{nl}");
}

fn is_safe_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_' | b'/' | b'@' | b'^' | b'+')
}

fn append_value(b: &mut Vec<u8>, value: &[u8], style: Style) {
    if style == Style::Default && !value.iter().all(|&c| is_safe_byte(c)) {
        b.extend_from_slice(&gofmt::quote(value));
    } else {
        b.extend_from_slice(value);
    }
}

/// Go `%-44s`: pads to 44 runes (an invalid byte counts as one).
fn pad44(b: &mut Vec<u8>, msg: &[u8]) {
    b.extend_from_slice(msg);
    let runes: usize = msg
        .utf8_chunks()
        .map(|c| c.valid().chars().count() + c.invalid().len())
        .sum();
    b.extend(std::iter::repeat_n(b' ', 44usize.saturating_sub(runes)));
}

fn format(
    style: Style,
    colored: bool,
    level: Level,
    msg: &[u8],
    fields: &BTreeMap<String, Vec<u8>>,
) -> Vec<u8> {
    let mut b = Vec::new();
    if colored {
        let msg = msg.strip_suffix(b"\n").unwrap_or(msg);
        let upper = level.name().to_ascii_uppercase();
        b.extend_from_slice(level.color().as_bytes());
        b.extend_from_slice(&upper.as_bytes()[..4]);
        b.extend_from_slice(b"\x1b[0m");
        if style == Style::Default {
            let secs = START.get().map_or(0, |s| s.elapsed().as_secs());
            b.extend_from_slice(format!("[{secs:04}]").as_bytes());
        }
        b.push(b' ');
        pad44(&mut b, msg);
        b.push(b' ');
        for (k, v) in fields {
            b.push(b' ');
            b.extend_from_slice(level.color().as_bytes());
            b.extend_from_slice(k.as_bytes());
            b.extend_from_slice(b"\x1b[0m=");
            append_value(&mut b, v, style);
        }
    } else {
        let mut sep = false;
        let mut kv = |b: &mut Vec<u8>, k: &str, v: &[u8]| {
            if sep {
                b.push(b' ');
            }
            sep = true;
            b.extend_from_slice(k.as_bytes());
            b.push(b'=');
            append_value(b, v, style);
        };
        if style == Style::Default {
            let now = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            kv(&mut b, "time", now.as_bytes());
        }
        kv(&mut b, "level", level.name().as_bytes());
        if !msg.is_empty() {
            kv(&mut b, "msg", msg);
        }
        for (k, v) in fields {
            kv(&mut b, k, v);
        }
    }
    b.push(b'\n');
    b
}

/// One log entry. Field names that clash with `time`, `level` or `msg` get the `fields.` prefix.
pub fn log(level: Level, msg: &[u8], fields: &[(&str, &[u8])]) {
    let mut map = BTreeMap::new();
    for (k, v) in fields {
        let key = match *k {
            "time" | "level" | "msg" => format!("fields.{k}"),
            other => other.to_string(),
        };
        map.insert(key, v.to_vec());
    }
    with(|l| {
        if level > l.level {
            return;
        }
        let colored = *l.formatter.colored.get_or_insert_with(|| match &l.out {
            Out::Stderr => std::io::stderr().is_terminal(),
            Out::File(f) => f.is_terminal(),
            Out::Nil => false,
        });
        let line = format(l.formatter.style, colored, level, msg, &map);
        let written = match &mut l.out {
            Out::Stderr => std::io::stderr().write_all(&line),
            Out::File(f) => f.write_all(&line),
            Out::Nil => Err(std::io::Error::from_raw_os_error(22)),
        };
        if let Err(e) = written {
            // logrus entry.go:392 `Fprintln(os.Stderr, "Failed to write to log:", err)`; a nil
            // *os.File gives os.ErrInvalid.
            let text = match l.out {
                Out::Nil => "invalid argument".to_string(),
                _ => crate::conf::errno_text(&e),
            };
            let _ = writeln!(std::io::stderr(), "Failed to write to log: {text}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(pairs: &[(&str, &str)]) -> BTreeMap<String, Vec<u8>> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.as_bytes().to_vec()))
            .collect()
    }

    #[test]
    fn server_plain() {
        let f = fields(&[("tag", "[http://h]-vless:1"), ("err", "x = y \"q\"")]);
        let line = format(
            Style::Server,
            false,
            Level::Error,
            b"Get node info failed",
            &f,
        );
        assert_eq!(
            line,
            b"level=error msg=Get node info failed err=x = y \"q\" tag=[http://h]-vless:1\n"
        );
        let line = format(Style::Server, false, Level::Warn, b"", &BTreeMap::new());
        assert_eq!(line, b"level=warning\n");
    }

    #[test]
    fn colored_padding() {
        let line = format(
            Style::Server,
            true,
            Level::Warn,
            b"Task nodeInfoMonitor stopped",
            &BTreeMap::new(),
        );
        let mut want = b"\x1b[33mWARN\x1b[0m Task nodeInfoMonitor stopped".to_vec();
        want.extend(std::iter::repeat_n(b' ', 44 - 28));
        want.extend_from_slice(b" \n");
        assert_eq!(line, want);
    }

    #[test]
    fn default_quotes() {
        let f = fields(&[("err", "unknown flag: --port")]);
        let line = format(
            Style::Default,
            false,
            Level::Error,
            b"Execute command failed",
            &f,
        );
        let text = String::from_utf8(line).unwrap();
        assert!(text.starts_with("time=\""));
        assert!(text.ends_with(
            "\" level=error msg=\"Execute command failed\" err=\"unknown flag: --port\"\n"
        ));
    }
}
