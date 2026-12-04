//! stationd's modules. The library exists so that the `stationd` binary and its
//! integration tests share code; its items are not a stable API.

#[macro_use]
extern crate anyhow;

pub mod airtime;
pub mod backend;
pub mod cmd;
pub mod config;
pub mod credentials;
pub mod cups;
pub mod dutycycle;
pub mod lns;
pub mod logging;
pub mod metadata;
pub mod tls;

#[cfg(test)]
pub(crate) mod test_log;

/// Identifies this daemon to the LNS (`firmware` in the `version` message) and to CUPS
/// (`package` in `update-info`). CUPS servers match update rules against this string, so
/// it is built from the crate metadata rather than written out by hand in each place.
pub fn firmware_version(backend: impl std::fmt::Display) -> String {
    format!(
        "{} v{} ({} backend)",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        backend
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BackendType;

    #[test]
    fn firmware_version_names_the_daemon() {
        assert_eq!(
            firmware_version(BackendType::Concentratord),
            format!(
                "stationd v{} (concentratord backend)",
                env!("CARGO_PKG_VERSION")
            )
        );
        assert_eq!(
            firmware_version(BackendType::SemtechUdp),
            format!(
                "stationd v{} (semtech_udp backend)",
                env!("CARGO_PKG_VERSION")
            )
        );
    }
}
