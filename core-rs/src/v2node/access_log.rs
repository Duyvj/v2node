//! xray's access log (`app/log`, `common/log.AccessMessage`): `Log.Access` of the v2node
//! config, sent as `access` in `core_start`. `none` (or empty) is off, anything else a file.
//!
//! One line per routed link, written when the router has picked its outbound
//! (`routedDispatch`), and one per request an inbound could not decode:
//!
//! ```text
//! 2026/12/12 10:00:00.123456 from 1.2.3.4:5678 accepted tcp:www.example.com:443 [node -> Default] email: node|uuid
//! 2026/12/12 10:00:00.123456 from 1.2.3.4:5678 rejected  invalid user
//! ```
//!
//! The timestamp is Go's `log.Ldate|log.Ltime|log.Lmicroseconds` in local time. As xray's
//! file writer, the file is opened in append mode when there is something to write and closed
//! after a minute without lines (so a rotated file is let go), and lines are dropped rather
//! than waited for when the writer falls behind.

use std::io::Write;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::time::Duration;

use parking_lot::Mutex;

use crate::address::{Address, NetLocation};
use crate::rules::Network;

static ENABLED: AtomicBool = AtomicBool::new(false);
static SINK: Mutex<Option<SyncSender<String>>> = Mutex::new(None);

/// Lines waiting for the writer; more are dropped.
const QUEUE: usize = 1024;
/// xray's file writer closes the file after a minute without lines.
const IDLE: Duration = Duration::from_secs(60);

/// Whether access lines are written.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Applies `Log.Access`. A file that cannot be opened turns the log off with an error (xray
/// fails to start instead; the nodes keep working here).
pub fn setup(access: &str) {
    let mut sink = SINK.lock();
    if matches!(access, "" | "none") {
        ENABLED.store(false, Ordering::Relaxed);
        *sink = None;
        return;
    }
    if let Err(error) = open(access) {
        log::error!("failed to open access log {access}: {error}");
        ENABLED.store(false, Ordering::Relaxed);
        *sink = None;
        return;
    }
    let (sender, receiver) = std::sync::mpsc::sync_channel(QUEUE);
    let path = access.to_string();
    let started = std::thread::Builder::new()
        .name("access-log".into())
        .spawn(move || write_loop(&path, receiver));
    if let Err(error) = started {
        log::error!("access log writer: {error}");
        ENABLED.store(false, Ordering::Relaxed);
        *sink = None;
        return;
    }
    // Replacing the sender ends the previous writer once its queue is written.
    *sink = Some(sender);
    ENABLED.store(true, Ordering::Relaxed);
}

fn open(path: &str) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn write_loop(path: &str, lines: Receiver<String>) {
    let mut file = None;
    loop {
        match lines.recv_timeout(IDLE) {
            Ok(line) => {
                if file.is_none() {
                    file = open(path).ok();
                }
                if let Some(out) = &mut file
                    && out.write_all(line.as_bytes()).is_err()
                {
                    file = None;
                }
            }
            Err(RecvTimeoutError::Timeout) => file = None,
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Go's `log.Ldate|log.Ltime|log.Lmicroseconds` prefix.
fn timestamp() -> String {
    chrono::Local::now()
        .format("%Y/%m/%d %H:%M:%S%.6f")
        .to_string()
}

fn record(message: String) {
    let line = format!("{} {message}\n", timestamp());
    let sink = SINK.lock();
    if let Some(sender) = sink.as_ref()
        && let Err(TrySendError::Disconnected(_)) = sender.try_send(line)
    {
        ENABLED.store(false, Ordering::Relaxed);
    }
}

/// `AccessMessage.String()`.
pub(crate) fn message(
    from: &str,
    accepted: bool,
    to: &str,
    detour: &str,
    reason: &str,
    email: &str,
) -> String {
    let mut line = format!(
        "from {from} {} {to}",
        if accepted { "accepted" } else { "rejected" }
    );
    if !detour.is_empty() {
        line.push_str(" [");
        line.push_str(detour);
        line.push(']');
    }
    if !reason.is_empty() {
        line.push(' ');
        line.push_str(reason);
    }
    if !email.is_empty() {
        line.push_str(" email: ");
        line.push_str(email);
    }
    line
}

/// `net.Destination.String()`: `tcp:host:port`, IPv6 in brackets.
pub(crate) fn destination(network: Network, location: &NetLocation) -> String {
    let network = match network {
        Network::Tcp => "tcp",
        Network::Udp => "udp",
    };
    match location.address() {
        Address::Ipv4(ip) => format!("{network}:{ip}:{}", location.port()),
        Address::Ipv6(ip) => format!("{network}:[{ip}]:{}", location.port()),
        Address::Hostname(host) => format!("{network}:{host}:{}", location.port()),
    }
}

/// A routed link: `[inTag -> outTag]` when a rule picked the outbound, `[inTag >> outTag]`
/// for the default one.
pub(crate) fn accepted(
    from: &str,
    to: &str,
    in_tag: &str,
    out_tag: &str,
    by_rule: bool,
    email: &str,
) {
    if !enabled() {
        return;
    }
    let detour = format!("{in_tag} {} {out_tag}", if by_rule { "->" } else { ">>" });
    record(message(from, true, to, &detour, "", email));
}

/// A request an inbound could not decode.
pub(crate) fn rejected(from: &str, reason: &str) {
    if enabled() {
        record(message(from, false, "", "", reason, ""));
    }
}

/// [`rejected`] for a TCP inbound's setup error, except those xray does not log: the client
/// closing (`io.EOF`) and the limiter's refusals (in xray's dispatcher, after the inbound).
pub(crate) fn rejected_request(source: Option<SocketAddr>, error: &std::io::Error) {
    use std::io::ErrorKind;
    if !enabled()
        || matches!(
            error.kind(),
            ErrorKind::UnexpectedEof
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::PermissionDenied
        )
        || error.to_string().starts_with("get limiter")
    {
        return;
    }
    let from = source.map_or_else(String::new, |address| {
        SocketAddr::new(address.ip().to_canonical(), address.port()).to_string()
    });
    rejected(&from, &error.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_have_xrays_shape() {
        let to = destination(
            Network::Tcp,
            &NetLocation::from_str("www.example.com:443", None).unwrap(),
        );
        assert_eq!(to, "tcp:www.example.com:443");
        assert_eq!(
            destination(
                Network::Udp,
                &NetLocation::from_str("[2001:db8::1]:53", None).unwrap()
            ),
            "udp:[2001:db8::1]:53"
        );
        assert_eq!(
            message(
                "1.2.3.4:5678",
                true,
                &to,
                "node -> block",
                "",
                "node|b0e80a62"
            ),
            "from 1.2.3.4:5678 accepted tcp:www.example.com:443 [node -> block] email: node|b0e80a62"
        );
        // A rejected request has no destination: two spaces before the reason.
        assert_eq!(
            message("1.2.3.4:5678", false, "", "", "invalid user", ""),
            "from 1.2.3.4:5678 rejected  invalid user"
        );
        let stamp = timestamp();
        // 2006/01/02 15:04:05.000000
        assert_eq!(stamp.len(), 26, "{stamp}");
        assert_eq!(&stamp[4..5], "/");
        assert_eq!(&stamp[19..20], ".");
    }

    #[test]
    fn file_gets_the_lines_and_none_turns_it_off() {
        let _guard = TEST_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("access.log");
        setup(path.to_str().unwrap());
        assert!(enabled());
        accepted(
            "1.2.3.4:5678",
            "tcp:a.test:80",
            "n",
            "Default",
            false,
            "n|u",
        );
        rejected_request(
            Some("[::ffff:5.6.7.8]:9".parse().unwrap()),
            &std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid user"),
        );
        // Not logged: the client went away, or the limiter refused.
        rejected_request(
            None,
            &std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof"),
        );
        rejected_request(
            None,
            &std::io::Error::new(std::io::ErrorKind::PermissionDenied, "Limited"),
        );
        setup("none");
        assert!(!enabled());
        accepted("x", "tcp:b.test:80", "n", "Default", false, "");
        let mut text = String::new();
        for _ in 0..50 {
            text = std::fs::read_to_string(&path).unwrap_or_default();
            if text.lines().count() >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let lines: Vec<&str> = text.lines().map(|l| &l[27..]).collect();
        assert_eq!(
            lines,
            [
                "from 1.2.3.4:5678 accepted tcp:a.test:80 [n >> Default] email: n|u",
                "from 5.6.7.8:9 rejected  invalid user",
            ]
        );
    }

    /// The log is process-wide.
    pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());
}
