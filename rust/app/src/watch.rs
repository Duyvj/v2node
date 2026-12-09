//! conf/watch.go: `Conf.Watch` on fsnotify v1.10.1's inotify backend, logging with Go's
//! standard `log` package (stderr, `2006/01/02 15:04:05 `).

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use inotify::{EventMask, Inotify, WatchMask};

use crate::conf;
use crate::logrus::std_log;

/// fsnotify's default ops: Create, Write, Remove, Rename, Chmod.
fn mask() -> WatchMask {
    WatchMask::CREATE
        | WatchMask::MODIFY
        | WatchMask::DELETE
        | WatchMask::DELETE_SELF
        | WatchMask::MOVED_TO
        | WatchMask::MOVED_FROM
        | WatchMask::MOVE_SELF
        | WatchMask::ATTRIB
}

pub fn watch(path: &[u8], reload: impl Fn() + Send + Sync + 'static) -> Result<(), String> {
    let mut ino =
        Inotify::init().map_err(|e| format!("new watcher error: {}", conf::errno_text(&e)))?;
    ino.watches()
        .add(OsStr::from_bytes(path), mask())
        .map_err(|e| format!("watch file error: {}", conf::errno_text(&e)))?;
    let path = path.to_vec();
    let reload = Arc::new(reload);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut pre: Option<Instant> = None;
        loop {
            let Ok(events) = ino.read_events_blocking(&mut buf) else {
                return;
            };
            let mut moved = Vec::new();
            for ev in events {
                if ev.mask.contains(EventMask::Q_OVERFLOW) {
                    std_log("File watcher error: fsnotify: queue or buffer overflow");
                    continue;
                }
                if ev.mask.intersects(EventMask::IGNORED | EventMask::UNMOUNT) {
                    continue;
                }
                if ev.mask.contains(EventMask::MOVE_SELF) {
                    // The watch is removed; the Rename event is still delivered.
                    moved.push(ev.wd.clone());
                }
                if ev.mask.contains(EventMask::ATTRIB) {
                    continue;
                }
                let now = Instant::now();
                if pre.is_some_and(|p| p + Duration::from_secs(10) > now) {
                    continue;
                }
                pre = Some(now);
                let path = path.clone();
                let reload = reload.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(5));
                    std_log("config file changed, reloading...");
                    let mut c = conf::Conf::new();
                    if let Err(e) = conf::load_from_path(&mut c, &path) {
                        std_log(&format!("reload config error: {e}"));
                    }
                    reload();
                    std_log("reload config success");
                });
            }
            for wd in moved {
                let _ = ino.watches().remove(wd);
            }
        }
    });
    Ok(())
}
