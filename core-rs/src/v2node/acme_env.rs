//! The environment lego reads its settings from.
//!
//! The original calls `os.Setenv` for every `dns_env` pair of a node before creating the DNS
//! provider (`node/lego.go` `SetProvider`), so a value stays set for the rest of the process
//! and is seen by later certificate requests of any node. This overlay keeps those values
//! without touching the real environment (which other threads read); a name that was never
//! set this way falls back to the process environment.

use std::collections::HashMap;
use std::sync::OnceLock;

use parking_lot::Mutex;

fn overlay() -> &'static Mutex<HashMap<String, String>> {
    static OVERLAY: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    OVERLAY.get_or_init(Default::default)
}

/// `os.Setenv(k, v)` for each pair.
pub fn set_all(values: &HashMap<String, String>) {
    let mut overlay = overlay().lock();
    for (name, value) in values {
        overlay.insert(name.clone(), value.clone());
    }
}

/// `os.Getenv(name)`, `None` when unset.
pub fn get(name: &str) -> Option<String> {
    if let Some(value) = overlay().lock().get(name) {
        return Some(value.clone());
    }
    std::env::var(name).ok()
}

/// Every pair set through [`set_all`]: what a child process started by lego (the `exec` DNS
/// provider) inherits on top of the real environment, since the original's `os.Setenv`
/// changed the process environment itself.
pub fn overlay_pairs() -> Vec<(String, String)> {
    overlay()
        .lock()
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// lego's `env.Get`-style lookup: the value, or `None` when unset or empty.
pub fn non_empty(name: &str) -> Option<String> {
    get(name).filter(|value| !value.is_empty())
}
