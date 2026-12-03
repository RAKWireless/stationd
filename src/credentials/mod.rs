//! Which credentials and URIs are in use for the LNS ("TC") and for CUPS, and where they
//! came from.
//!
//! The LNS connection, router discovery, the CUPS client and the CRCs reported to CUPS all
//! take their set from `effective()`. The CRC a CUPS server sees is therefore always
//! computed over the bytes that were used to connect, which is what lets a credential
//! rotation converge: the server stops resending a set once the reported CRC matches it.

pub mod blob;
pub mod store;

use std::fmt;
use std::path::Path;

use anyhow::{Result, anyhow, bail};
use log::{error, info};

use crate::config::Configuration;
use crate::tls;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// The LNS ("traffic controller") set.
    Tc,
    /// The CUPS set.
    Cups,
}

impl Category {
    pub const ALL: [Category; 2] = [Category::Tc, Category::Cups];

    /// The prefix of the category's file names.
    pub fn prefix(self) -> &'static str {
        match self {
            Category::Tc => "tc",
            Category::Cups => "cups",
        }
    }
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Category::Tc => "TC",
            Category::Cups => "CUPS",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Config,
    Cups,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Source::Config => "config",
            Source::Cups => "CUPS",
        })
    }
}

/// The bytes of one element and a name for messages. Its `Debug` shows the length only,
/// so a set can be logged or asserted on without printing key material.
#[derive(Clone, PartialEq, Eq)]
pub struct Element {
    pub name: String,
    pub bytes: Vec<u8>,
}

impl fmt::Debug for Element {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Element({}, {} bytes)", self.name, self.bytes.len())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A client certificate and key.
    Mutual,
    /// A key and no certificate: the key is a token sent as an HTTP header.
    Token,
    /// Neither, or a certificate without a key.
    ServerOnly,
}

/// The set in use for one category. An unset path, a missing file in the store or an empty
/// file is `None`; empty bytes never appear.
#[derive(Debug, Clone)]
pub struct CredSet {
    pub category: Category,
    /// Where trust, certificate and key come from.
    pub source: Source,
    /// The CUPS generation the credentials come from.
    pub generation: Option<u32>,
    /// The generation before it, the backup.
    pub previous: Option<u32>,
    pub trust: Option<Element>,
    pub cert: Option<Element>,
    pub key: Option<Element>,
    pub uri: String,
    pub uri_source: Source,
    /// Configured files that could not be read, as `path: reason`.
    pub unreadable: Vec<String>,
}

impl CredSet {
    pub fn mode(&self) -> Mode {
        match (&self.cert, &self.key) {
            (Some(_), Some(_)) => Mode::Mutual,
            (None, Some(_)) => Mode::Token,
            _ => Mode::ServerOnly,
        }
    }

    fn check_readable(&self) -> Result<()> {
        match self.unreadable.first() {
            Some(problem) => bail!("{}", problem),
            None => Ok(()),
        }
    }

    /// The elements for the TLS configuration. A file that is configured but can't be read
    /// is an error naming it: falling back to "no trust file" would quietly trust the
    /// system roots instead.
    pub fn tls_elements(&self) -> Result<tls::Elements<'_>> {
        self.check_readable()?;
        fn elem(e: &Option<Element>) -> Option<tls::Elem<'_>> {
            e.as_ref().map(|e| tls::Elem {
                name: &e.name,
                bytes: &e.bytes,
            })
        }
        let mode = self.mode();
        Ok(tls::Elements {
            trust: elem(&self.trust),
            cert: if mode == Mode::Token { None } else { elem(&self.cert) },
            key: if mode == Mode::Mutual { elem(&self.key) } else { None },
        })
    }

    /// The HTTP headers of token mode, sent on discovery, the LNS connection and CUPS
    /// requests. A token from the config files is a bare token; one from CUPS is the
    /// header line the server sent.
    pub fn token_headers(&self) -> Result<Vec<(String, String)>> {
        self.check_readable()?;
        if self.mode() != Mode::Token {
            return Ok(Vec::new());
        }
        let Some(key) = &self.key else {
            return Ok(Vec::new());
        };
        match self.source {
            Source::Config => {
                let token = std::str::from_utf8(&key.bytes)
                    .map_err(|_| anyhow!("{}: the token is not valid UTF-8", key.name))?
                    .trim();
                Ok(vec![("Authorization".to_string(), format!("Bearer {}", token))])
            }
            Source::Cups => blob::token_header(&key.bytes)
                .map(|h| vec![h])
                .ok_or_else(|| anyhow!("{}: not an HTTP header line", key.name)),
        }
    }

    /// The CRC reported to CUPS for this set.
    pub fn crc(&self) -> u32 {
        fn bytes(e: &Option<Element>) -> Option<&[u8]> {
            e.as_ref().map(|e| e.bytes.as_slice())
        }
        blob::crc_elements([bytes(&self.trust), bytes(&self.cert), bytes(&self.key)])
    }

    /// `config`, or `CUPS (generation 4)`.
    pub fn describe_source(&self) -> String {
        match (self.source, self.generation) {
            (Source::Cups, Some(n)) => format!("CUPS (generation {})", n),
            (source, _) => source.to_string(),
        }
    }

    /// The rest of a connection's credential log line: `from config: <tls summary>; URI
    /// from CUPS`, with `, token` added in token mode.
    pub fn summary(&self, tls_summary: &str) -> String {
        format!(
            "from {}: {}{}; URI from {}",
            self.describe_source(),
            tls_summary,
            if self.mode() == Mode::Token { ", token" } else { "" },
            self.uri_source
        )
    }

    /// What to do about a CUPS-provided set that keeps failing. The server comes first: as
    /// long as it offers the set, it delivers it again whatever is restored here.
    pub fn restore_hint(&self, dir: &str) -> String {
        let pointer = store::pointer_path(Path::new(dir), self.category);
        let pointer = pointer.display();
        let mut hint =
            "If the CUPS server still offers this set, it will deliver it again: correct it there first."
                .to_string();
        match self.previous {
            Some(p) => hint.push_str(&format!(
                " Then, to restore generation {p}: echo {p} > {pointer}. To use the config files: rm {pointer}."
            )),
            None => hint.push_str(&format!(" Then, to use the config files: rm {pointer}.")),
        }
        hint
    }
}

fn read_config_element(path: &str, unreadable: &mut Vec<String>) -> Option<Element> {
    if path.is_empty() {
        return None;
    }
    match std::fs::read(path) {
        Ok(bytes) if bytes.is_empty() => None,
        Ok(bytes) => Some(Element {
            name: path.to_string(),
            bytes,
        }),
        Err(e) => {
            unreadable.push(format!("{}: {}", path, e));
            None
        }
    }
}

/// The set in use for `cat`.
///
/// Once CUPS has committed a set with credentials, it wins over the config files, which
/// are the bootstrap set. The URI is decided on its own: a committed URI wins over the
/// configured one. Nothing in `credentials_dir` is used while CUPS is disabled.
pub fn effective(conf: &Configuration, cat: Category) -> CredSet {
    let (trust, cert, key, uri) = match cat {
        Category::Tc => (&conf.lns.ca_cert, &conf.lns.tls_cert, &conf.lns.tls_key, &conf.lns.server),
        Category::Cups => (&conf.cups.ca_cert, &conf.cups.tls_cert, &conf.cups.tls_key, &conf.cups.server),
    };
    let stored = if conf.cups.enabled {
        store::read_current(Path::new(&conf.cups.credentials_dir), cat)
    } else {
        None
    };

    let (uri, uri_source) = match &stored {
        Some(s) if !s.uri.is_empty() => (s.uri.clone(), Source::Cups),
        _ => (uri.clone(), Source::Config),
    };

    match stored {
        // A blob without a trust certificate is refused before it is stored, so every
        // delivered set has one; a generation without it holds only a URI.
        Some(s) if s.trust.is_some() => CredSet {
            category: cat,
            source: Source::Cups,
            generation: Some(s.generation),
            previous: s.previous,
            trust: s.trust,
            cert: s.cert,
            key: s.key,
            uri,
            uri_source,
            unreadable: Vec::new(),
        },
        _ => {
            let mut unreadable = Vec::new();
            CredSet {
                category: cat,
                source: Source::Config,
                generation: None,
                previous: None,
                trust: read_config_element(trust, &mut unreadable),
                cert: read_config_element(cert, &mut unreadable),
                key: read_config_element(key, &mut unreadable),
                uri,
                uri_source,
                unreadable,
            }
        }
    }
}

/// Checks that a set can be used before it is stored: the certificates and key parse and
/// rustls accepts them together, or the token is a header line.
pub fn validate(trust: &[u8], cert: Option<&[u8]>, key: Option<&[u8]>, what: &str) -> Result<()> {
    let (trust_certs, _) = tls::parse_certs(trust, &format!("{} trust", what))?;
    let client = match (cert, key) {
        (Some(cert), Some(key)) => {
            let (certs, _) = tls::parse_certs(cert, &format!("{} cert", what))?;
            let (key, _) = tls::parse_key(key, &format!("{} key", what))?;
            Some((certs, key))
        }
        (Some(_), None) => bail!("{}: a client certificate without a key", what),
        (None, Some(key)) => {
            if blob::token_header(key).is_none() {
                bail!("{} key: neither a DER key nor a token header line", what);
            }
            None
        }
        (None, None) => None,
    };
    tls::build(Some(trust_certs), client, tls::Fallback::BundledRoots)?;
    Ok(())
}

/// Recovers the store after a crash and imports the files of earlier versions, once per
/// process. Nothing is done while CUPS is disabled.
pub fn prepare(conf: &Configuration) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if !conf.cups.enabled {
        return;
    }
    ONCE.call_once(|| prepare_dir(Path::new(&conf.cups.credentials_dir)));
}

/// `prepare` for one directory, without the once-per-process guard.
pub fn prepare_dir(dir: &Path) {
    for cat in Category::ALL {
        if let Err(e) = store::recover(dir, cat) {
            error!("Recovering the {} credential store: {:#}", cat, e);
        }
        match store::import_legacy(dir, cat) {
            Ok(_) => {}
            Err(e) => error!("Importing the earlier {} credentials: {:#}", cat, e),
        }
    }
    for cat in Category::ALL {
        if let Some(g) = store::current(dir, cat) {
            info!("CUPS-provided {} set: generation {}", cat, g.number);
        }
    }
}

/// Marks an error as "the set in use could not be loaded", which counts toward the failure
/// streak like a TLS failure does.
#[derive(Debug, Clone, Copy)]
pub struct LoadFailure(pub Category);

impl fmt::Display for LoadFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} credentials", self.0)
    }
}

fn auth_status(code: u16) -> bool {
    code == 401 || code == 403
}

fn io_carries_tls(e: &std::io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<rustls::Error>())
}

fn cause_is_tls_or_auth(cause: &(dyn std::error::Error + 'static)) -> bool {
    use tokio_tungstenite::tungstenite::{self, error::TlsError};

    if cause.is::<rustls::Error>() {
        return true;
    }
    // TLS stacks hand rustls errors up inside an `io::Error`, whose `source()` skips the
    // inner error, so the chain alone never reaches it.
    if let Some(e) = cause.downcast_ref::<std::io::Error>() {
        return io_carries_tls(e);
    }
    if let Some(e) = cause.downcast_ref::<tungstenite::Error>() {
        return match e {
            tungstenite::Error::Tls(TlsError::Rustls(_)) => true,
            tungstenite::Error::Io(e) => io_carries_tls(e),
            tungstenite::Error::Http(response) => auth_status(response.status().as_u16()),
            _ => false,
        };
    }
    if let Some(e) = cause.downcast_ref::<reqwest::Error>() {
        return e.status().is_some_and(|s| auth_status(s.as_u16()));
    }
    false
}

/// True when an error could come from the credentials rather than from the network: the
/// set could not be loaded, the TLS handshake failed, or the server answered 401 or 403.
/// DNS, connection and timeout failures, and other HTTP errors, say nothing about the
/// set, so they don't count toward the warning that suggests restoring an older one.
pub fn tls_or_auth_failure(err: &anyhow::Error) -> bool {
    err.downcast_ref::<LoadFailure>().is_some() || err.chain().any(cause_is_tls_or_auth)
}

/// Consecutive failed attempts with one CUPS-provided generation. Only failures that
/// `tls_or_auth_failure` accepts are recorded; others leave the count alone.
#[derive(Debug, Default)]
pub struct FailureStreak {
    generation: Option<u32>,
    count: u32,
    warned: bool,
}

impl FailureStreak {
    pub const LIMIT: u32 = 3;

    /// Records a failed attempt with `generation`. True exactly once per streak, when the
    /// count reaches `LIMIT`. Another generation starts a new streak.
    pub fn failed(&mut self, generation: u32) -> bool {
        if self.generation != Some(generation) {
            *self = FailureStreak {
                generation: Some(generation),
                ..Default::default()
            };
        }
        self.count += 1;
        if self.count >= Self::LIMIT && !self.warned {
            self.warned = true;
            return true;
        }
        false
    }

    pub fn succeeded(&mut self) {
        *self = FailureStreak::default();
    }
}

/// The warning logged when a streak reaches its limit. `attempts` names what failed, such
/// as "LNS connection attempts".
pub fn streak_warning(attempts: &str, set: &CredSet, dir: &str) -> String {
    format!(
        "{} {} in a row failed at TLS or authentication with the CUPS-provided {} set (generation {}). The set may be the cause. {}",
        FailureStreak::LIMIT,
        attempts,
        set.category,
        set.generation.map_or("?".to_string(), |n| n.to_string()),
        set.restore_hint(dir)
    )
}

#[cfg(test)]
mod tests;
