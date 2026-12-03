//! A process-wide log capture for unit tests. Tests run in parallel and share it, so a
//! test only looks at lines that carry something of its own, such as its temporary
//! directory, and never clears it.

use std::sync::{Mutex, Once};

use log::{LevelFilter, Log, Metadata, Record};

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;

impl Log for Capture {
    fn enabled(&self, _: &Metadata) -> bool {
        true
    }

    fn log(&self, record: &Record) {
        let line = format!("{} {}", record.level(), record.args());
        LINES.lock().unwrap_or_else(|e| e.into_inner()).push(line);
    }

    fn flush(&self) {}
}

static CAPTURE: Capture = Capture;

/// Installs the capture, once per test process.
pub(crate) fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if log::set_logger(&CAPTURE).is_ok() {
            log::set_max_level(LevelFilter::Debug);
        }
    });
}

/// Every captured line containing `pattern`, as `"<LEVEL> <message>"`.
pub(crate) fn lines_with(pattern: &str) -> Vec<String> {
    install();
    LINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|l| l.contains(pattern))
        .cloned()
        .collect()
}
