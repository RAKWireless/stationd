//! A `log` backend that keeps the forwarder's log lines so tests can assert on them.

use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use log::{Level, LevelFilter, Log, Metadata, Record};
use tokio::sync::Notify;

pub struct Capture {
    lines: Mutex<Vec<String>>,
    changed: Notify,
    echo: bool,
}

static CAPTURE: LazyLock<Capture> = LazyLock::new(|| Capture {
    lines: Mutex::new(Vec::new()),
    changed: Notify::new(),
    echo: std::env::var("TEST_LOG").is_ok_and(|v| v == "1"),
});

/// Installs the capture as the process logger, once, and returns it. Records whose target
/// starts with `stationd`, at debug and above, are kept as one `"<LEVEL> <target>: <msg>"`
/// line each; with `TEST_LOG=1` they are also echoed to stderr.
pub fn install() -> &'static Capture {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        if log::set_logger(&*CAPTURE).is_ok() {
            log::set_max_level(LevelFilter::Debug);
        }
    });
    &CAPTURE
}

impl Log for Capture {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= Level::Debug && metadata.target().starts_with("stationd")
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!("{} {}: {}", record.level(), record.target(), record.args());
        if self.echo {
            eprintln!("{}", line);
        }
        self.lines.lock().unwrap().push(line);
        self.changed.notify_waiters();
    }

    fn flush(&self) {}
}

impl Capture {
    /// Every line since the last `clear`.
    pub fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }

    /// The last `n` lines, for failure messages.
    pub fn tail(&self, n: usize) -> Vec<String> {
        let lines = self.lines.lock().unwrap();
        lines[lines.len().saturating_sub(n)..].to_vec()
    }

    /// The first line containing `pattern`, including lines captured before the call.
    pub async fn wait_for(&self, pattern: &str, timeout: Duration) -> anyhow::Result<String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(line) = self.lines.lock().unwrap().iter().find(|l| l.contains(pattern)) {
                return Ok(line.clone());
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                anyhow::bail!("no log line containing {:?} within {:?}", pattern, timeout);
            }
        }
    }

    /// Waits until more than `seen` lines contain `pattern` and returns the newest: a line
    /// that appeared after the caller counted `seen`, not one left from earlier.
    pub async fn wait_for_more(
        &self,
        pattern: &str,
        seen: usize,
        timeout: Duration,
    ) -> anyhow::Result<String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let lines = self.lines.lock().unwrap();
                let matching: Vec<&String> = lines.iter().filter(|l| l.contains(pattern)).collect();
                if matching.len() > seen {
                    return Ok(matching[matching.len() - 1].clone());
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                anyhow::bail!(
                    "no new log line containing {:?} within {:?} ({} before)",
                    pattern,
                    timeout,
                    seen
                );
            }
        }
    }

    /// How many lines contain `pattern`.
    pub fn count(&self, pattern: &str) -> usize {
        self.lines
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.contains(pattern))
            .count()
    }

    pub fn clear(&self) {
        self.lines.lock().unwrap().clear();
    }
}
