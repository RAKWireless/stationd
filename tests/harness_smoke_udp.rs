//! The harness's basic round trip over the Semtech UDP backend.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, ensure};
use common::sim::UplinkSpec;
use common::{Harness, Setup};

static H: LazyLock<Harness> = LazyLock::new(|| Harness::start(Setup::semtech_udp()));

#[test]
fn udp_backend_round_trip() {
    H.run(async |h| {
        h.lns.close().await?;
        let version = h.lns.wait_version(Duration::from_secs(10)).await?;
        let firmware = version["firmware"].as_str().unwrap_or_default();
        ensure!(
            firmware.starts_with("stationd v") && firmware.ends_with("(semtech_udp backend)"),
            "firmware is {:?}",
            firmware
        );
        h.logs.wait_for("Received router_config", Duration::from_secs(5)).await?;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let tmst = h.publish(UplinkSpec::default()).await?;
        let updf = h.lns.recv("updf", Duration::from_secs(5)).await?;
        let xtime = updf.pointer("/upinfo/xtime").and_then(|v| v.as_i64()).context("xtime")?;
        ensure!(
            xtime & 0xFFFF_FFFF == tmst as i64,
            "xtime {:#x} does not carry tmst {:#x}",
            xtime,
            tmst
        );
        Ok(())
    });
}
