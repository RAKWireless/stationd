//! A restart of the Semtech UDP packet forwarder starts a new session by reconnecting.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use common::sim::UplinkSpec;
use common::{Harness, Setup};
use serde_json::Value;

static H: LazyLock<Harness> = LazyLock::new(|| Harness::start(Setup::semtech_udp()));

const WAIT: Duration = Duration::from_secs(10);

fn session_of(updf: &Value) -> Result<u8> {
    let xtime = updf.pointer("/upinfo/xtime").and_then(|v| v.as_i64()).context("xtime")?;
    Ok(((xtime >> 48) & 0xFF) as u8)
}

#[test]
fn udp_forwarder_restart_starts_new_session() {
    H.run(async |h| {
        let u = h.udp.as_ref().context("UDP fake")?;
        let before = session_of(&h.uplink(UplinkSpec::default()).await?)?;
        let connections = h.lns.connections();

        // Far from the running counter, so the jump can't fall within the tolerance.
        let configs = h.logs.count("Received router_config");
        u.restart(2_000_000_000).await?;
        u.push_uplink(UplinkSpec::default()).await?;
        let line = h.logs.wait_for("counter reset detected", WAIT).await?;
        ensure!(line.contains("semtech_udp"), "{}", line);
        ensure!(line.contains("counter jumped"), "{}", line);
        // The uplink that revealed the reset is dropped.
        h.lns.assert_none("updf", Duration::from_millis(500)).await?;

        h.lns.wait_version(WAIT).await?;
        h.logs.wait_for_more("Received router_config", configs, WAIT).await?;
        let updf = h.uplink(UplinkSpec::default()).await?;
        ensure!(session_of(&updf)? != before, "session {} before and after the restart", before);
        ensure!(h.lns.connections() == connections + 1);
        Ok(())
    });
}
