//! Logging of the core process: stderr or the control plane's log file, level set by the
//! `log` operation. Lines are logrus-like (`level=warning msg=...`) without timestamps.

use std::fs::File;
use std::io::Write;
use std::sync::OnceLock;

use log::{Level, LevelFilter, Log, Metadata, Record};
use parking_lot::Mutex;

struct CoreLogger {
    file: Mutex<Option<File>>,
}

static LOGGER: OnceLock<CoreLogger> = OnceLock::new();

impl Log for CoreLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        let (level, target) = (metadata.level(), metadata.target());
        if target.starts_with("shoes::v2node") {
            return level <= log::max_level();
        }
        // Dependencies (the control channel's HTTP/2 among them) only report errors.
        if !target.starts_with("shoes") {
            return level <= Level::Error;
        }
        // The proxy library reports every failed connection; those stay one level quieter
        // than this module's own lines.
        match log::max_level() {
            LevelFilter::Warn => level <= Level::Error,
            LevelFilter::Info => level <= Level::Warn,
            max => level <= max,
        }
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let level = match record.level() {
            Level::Error => "error",
            Level::Warn => "warning",
            Level::Info => "info",
            Level::Debug => "debug",
            Level::Trace => "trace",
        };
        let line = format!("level={level} msg={}\n", record.args());
        match &mut *self.file.lock() {
            Some(file) => {
                let _ = file.write_all(line.as_bytes());
            }
            None => {
                let _ = std::io::stderr().write_all(line.as_bytes());
            }
        }
    }

    fn flush(&self) {}
}

fn level_of(level: &str) -> Option<LevelFilter> {
    match level {
        "debug" => Some(LevelFilter::Debug),
        "info" => Some(LevelFilter::Info),
        "warn" | "warning" => Some(LevelFilter::Warn),
        "error" => Some(LevelFilter::Error),
        _ => None,
    }
}

/// Whether the log output file can be opened (an empty output is stdout).
pub fn open_output(output: &str) -> std::io::Result<()> {
    if output.is_empty() {
        return Ok(());
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(output)
        .map(drop)
}

/// `logSetup` of the Go core. An unknown level keeps the current one; an output file that
/// cannot be opened keeps the current output (the control plane reports the error).
pub fn setup(level: &str, output: &str, first: bool) {
    let logger = LOGGER.get_or_init(|| CoreLogger {
        file: Mutex::new(None),
    });
    if first && log::set_logger(logger).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
    if let Some(level) = level_of(level) {
        log::set_max_level(level);
    }
    if output.is_empty() {
        return;
    }
    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(output)
    {
        *logger.file.lock() = Some(file);
    }
}
