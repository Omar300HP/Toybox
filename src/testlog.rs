//! Optional line-based log for automated end-to-end tests (`--test-log`).
//!
//! Each line is appended as UTF-8 with a ` t=<ms since start>` suffix and
//! flushed immediately so an external test script can follow it while the
//! app runs. Line prefixes (which test scripts anchor on): `READY hwnd=0x..`,
//! `STATE <mode>`, `KEY vk=<n>`, `FPS ...`, `EXIT <reason>`, plus diagnostic
//! traces (`HOOK`, `WINKEY`, `FOCUS`, `OCCLUDED`, `REINSTALL`, `GUARD`,
//! `STALL`). Test-instrumentation lines (only written with `--test-log`):
//! * `SOUND kind=<note|animal|fanfare|sample> name=<name> voice=<i>`: a sound
//!   actually started on a voice (skipped sounds are not logged)
//! * `AUDIO pulled=<u64> peak=<f32>`: every 2 s, samples pulled by the output
//!   device from our sources since start, and the peak of the last 2 s
//! * `LOOPBACK peak=<f> rms=<f>`: every 500 ms, the real system output
//!   (or once `LOOPBACK unavailable reason=<text>`)
//! * `UI name=<id> x=<i> y=<i> w=<i> h=<i> visible=<0|1>`: Home widget rects
//!   in physical screen pixels (when Home is shown and whenever one changes)
//! * `SETTINGS theme=.. muted=.. volume=.. letters=.. hide_cursor=..
//!   confine=.. quality=..`: on every settings save
//! * `PASSWORD changed` / `PASSWORD rejected reason=<text>`
//!
//! The log is shared between threads (main loop, watchdog, loopback).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

/// Appends lines to the test log file (no-op when disabled).
pub struct TestLog {
    file: Option<Mutex<File>>,
    start: Instant,
}

impl TestLog {
    /// Opens `path` for appending; `None` disables logging.
    pub fn open(path: Option<&Path>) -> Self {
        let file = path.and_then(|p| {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            OpenOptions::new().create(true).append(true).open(p).ok()
        });
        Self {
            file: file.map(Mutex::new),
            start: Instant::now(),
        }
    }

    /// True when a log file is open (tracing is only done then).
    pub fn enabled(&self) -> bool {
        self.file.is_some()
    }

    /// Milliseconds since the log was opened.
    pub fn elapsed_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    /// Writes one line (with the ` t=<ms>` suffix) and flushes it.
    pub fn line(&self, text: &str) {
        if let Some(f) = &self.file {
            if let Ok(mut f) = f.lock() {
                let _ = writeln!(f, "{text} t={}", self.elapsed_ms());
                let _ = f.flush();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_lines_with_time() {
        let path = std::env::temp_dir().join(format!("toybox_testlog_{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let log = TestLog::open(Some(&path));
        assert!(log.enabled());
        log.line("STATE Home");
        log.line("EXIT quit");
        drop(log);
        let log = TestLog::open(Some(&path));
        log.line("STATE Playing");
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("STATE Home t="));
        assert!(lines[1].starts_with("EXIT quit t="));
        assert!(lines[2].starts_with("STATE Playing t="));
        let _ = std::fs::remove_file(&path);
        assert!(!TestLog::open(None).enabled());
    }
}
