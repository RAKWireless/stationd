//! The harness over `wss://`, with the LNS requiring a client certificate.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, ensure};
use common::sim::UplinkSpec;
use common::tls::Tls;
use common::{Harness, Setup, pki};

static H: LazyLock<Harness> = LazyLock::new(|| {
    Harness::start(Setup::concentratord().lns_tls(
        Tls {
            cert: pki::path("server.pem"),
            key: pki::path("server.key.pem"),
            client_ca: Some(pki::path("ca.pem")),
        },
        true,
    ))
});

#[test]
fn mtls_version_and_router_config_round_trip() {
    H.run(async |h| {
        let c = h.concentratord.as_ref().context("Concentratord fake")?;
        ensure!(h.lns.server_uri().starts_with("wss://"));

        let applied = c.applied();
        h.lns.close().await?;
        let version = h.lns.wait_version(Duration::from_secs(10)).await?;
        ensure!(version["firmware"].as_str().unwrap_or_default().starts_with("stationd v"));
        tokio::task::block_in_place(|| c.wait_applied(applied + 1, Duration::from_secs(10)))?;
        ensure!(c.last_configuration().map(|cfg| cfg.channels.len()) == Some(10));
        ensure!(h.lns.handshake_failures() == 0, "a TLS handshake failed");

        let count_us = h.publish(UplinkSpec::default()).await?;
        let updf = h.lns.recv("updf", Duration::from_secs(5)).await?;
        let xtime = updf.pointer("/upinfo/xtime").and_then(|v| v.as_i64()).context("xtime")?;
        ensure!(xtime & 0xFFFF_FFFF == count_us as i64);
        Ok(())
    });
}
