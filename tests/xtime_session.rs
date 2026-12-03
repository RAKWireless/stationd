//! Sessions with a fake Concentratord that restarts to apply every configuration, as the
//! real one does: in-place switches, unexpected restarts, and the downlink session check.
//!
//! Every `reset()` ends after the forwarder has switched its session for the restart its
//! own channel plan caused. A test's own `restart()` is therefore unexpected.

mod common;

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use common::sim::UplinkSpec;
use common::{Harness, Setup, msgs};
use serde_json::Value;

static H: LazyLock<Harness> =
    LazyLock::new(|| Harness::start(Setup::concentratord().restart_on_configuration(true)));

const WAIT: Duration = Duration::from_secs(10);

const IN_PLACE: &str = "restarted to apply the channel plan";
const RESET: &str = "counter reset detected";
const STALE: &str = "Dropping dnmsg from an earlier session";

fn session_of(updf: &Value) -> Result<u8> {
    let xtime = updf.pointer("/upinfo/xtime").and_then(|v| v.as_i64()).context("xtime")?;
    Ok(((xtime >> 48) & 0xFF) as u8)
}

fn next_tag(tag: u8) -> u8 {
    if tag == u8::MAX { 1 } else { tag + 1 }
}

/// Whether the fake received a `SendDownlinkFrame` for `diid`, waiting up to `within`.
fn fake_saw_downlink(h: &Harness, diid: i64, within: Duration) -> Result<bool> {
    let c = h.concentratord.as_ref().context("Concentratord fake")?;
    let deadline = Instant::now() + within;
    loop {
        let seen = c.downlinks().iter().any(|(frame, _, _)| {
            frame
                .items
                .iter()
                .any(|item| msgs::diid_from_phy(&item.phy_payload) == Some(diid))
        });
        if seen || Instant::now() >= deadline {
            return Ok(seen);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Applies the channel plan again on the open connection: the fake restarts, and the
/// forwarder switches its session in place.
async fn switch_in_place(h: &Harness) -> Result<()> {
    let seen = h.logs.count(IN_PLACE);
    h.lns.send(&msgs::eu868_router_config()).await?;
    h.logs.wait_for_more(IN_PLACE, seen, WAIT).await?;
    Ok(())
}

/// Closes the LNS connection and waits until the forwarder is back and has switched its
/// session for the restart its channel plan causes.
async fn reconnect(h: &Harness) -> Result<()> {
    let seen = h.logs.count(IN_PLACE);
    h.lns.close().await?;
    h.lns.wait_version(WAIT).await?;
    h.logs.wait_for_more(IN_PLACE, seen, WAIT).await?;
    Ok(())
}

/// Restarts the fake as an outside cause would, and waits until the forwarder has
/// reconnected and settled on the session after the one the reconnect started.
async fn unexpected_restart(h: &Harness) -> Result<String> {
    let c = h.concentratord.as_ref().context("Concentratord fake")?;
    let (resets, switches) = (h.logs.count(RESET), h.logs.count(IN_PLACE));
    c.restart();
    let line = h.logs.wait_for_more(RESET, resets, WAIT).await?;
    h.lns.wait_version(WAIT).await?;
    h.logs.wait_for_more(IN_PLACE, switches, WAIT).await?;
    Ok(line)
}

#[test]
fn dnmsg_with_current_session_is_sent() {
    H.run(async |h| {
        let updf = h.uplink(UplinkSpec::default()).await?;
        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_a(&updf, diid, Some(1))).await?;
        h.lns.recv_diid("dntxed", diid, WAIT).await?;
        ensure!(
            tokio::task::block_in_place(|| fake_saw_downlink(h, diid, WAIT))?,
            "the fake never got the downlink"
        );
        ensure!(h.logs.count(STALE) == 0);
        Ok(())
    });
}

#[test]
fn dnmsg_with_obsolete_session_is_dropped() {
    H.run(async |h| {
        let updf = h.uplink(UplinkSpec::default()).await?;
        let old = session_of(&updf)?;
        let connections = h.lns.connections();
        switch_in_place(h).await?;
        ensure!(h.lns.connections() == connections, "the switch reconnected");

        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_a(&updf, diid, Some(1))).await?;
        let line = h.logs.wait_for(STALE, WAIT).await?;
        ensure!(line.contains(&format!("diid: {}", diid)), "{}", line);
        ensure!(line.contains(&format!("xtime session: {}", old)), "{}", line);
        ensure!(line.contains(&format!("current session: {}", next_tag(old))), "{}", line);
        h.lns.assert_none_diid("dntxed", diid, Duration::from_secs(2)).await?;
        ensure!(
            !tokio::task::block_in_place(|| fake_saw_downlink(h, diid, Duration::ZERO))?,
            "a SendDownlinkFrame went out for the dropped dnmsg"
        );

        // A dnmsg for an uplink of the new session goes out.
        let fresh = h.uplink(UplinkSpec::default()).await?;
        ensure!(session_of(&fresh)? == next_tag(old));
        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_a(&fresh, diid, Some(1))).await?;
        h.lns.recv_diid("dntxed", diid, WAIT).await?;
        Ok(())
    });
}

#[test]
fn dnmsg_from_previous_connection_is_dropped() {
    H.run(async |h| {
        let updf = h.uplink(UplinkSpec::default()).await?;
        let old = session_of(&updf)?;
        reconnect(h).await?;

        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_a(&updf, diid, Some(1))).await?;
        let line = h.logs.wait_for(STALE, WAIT).await?;
        ensure!(line.contains(&format!("xtime session: {}", old)), "{}", line);
        h.lns.assert_none_diid("dntxed", diid, Duration::from_secs(2)).await?;
        ensure!(!tokio::task::block_in_place(|| fake_saw_downlink(h, diid, Duration::ZERO))?);
        Ok(())
    });
}

#[test]
fn lns_reconnect_starts_new_session() {
    H.run(async |h| {
        let before = session_of(&h.uplink(UplinkSpec::default()).await?)?;
        reconnect(h).await?;
        let after = session_of(&h.uplink(UplinkSpec::default()).await?)?;
        // One tag for the connection, one for the restart its channel plan caused.
        ensure!(
            after == next_tag(next_tag(before)),
            "session {} after {}",
            after,
            before
        );
        Ok(())
    });
}

#[test]
fn handler_sees_session_change_mid_connection() {
    H.run(async |h| {
        let before = session_of(&h.uplink(UplinkSpec::default()).await?)?;
        let connections = h.lns.connections();
        switch_in_place(h).await?;
        let after = session_of(&h.uplink(UplinkSpec::default()).await?)?;
        ensure!(after == next_tag(before), "session {} after {}", after, before);
        ensure!(h.lns.connections() == connections, "the connection was replaced");

        // The dnmsg handler reads the session in force, not the one the connection
        // opened with: a downlink for the new session goes out.
        let updf = h.uplink(UplinkSpec::default()).await?;
        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_a(&updf, diid, Some(1))).await?;
        h.lns.recv_diid("dntxed", diid, WAIT).await?;
        Ok(())
    });
}

#[test]
fn uplink_after_reset_has_new_session() {
    H.run(async |h| {
        let before = session_of(&h.uplink(UplinkSpec::default()).await?)?;
        let connections = h.lns.connections();

        let line = unexpected_restart(h).await?;
        ensure!(line.contains("concentratord"), "{}", line);

        let updf = h.uplink(UplinkSpec::default()).await?;
        let after = session_of(&updf)?;
        ensure!(after != before, "session {} before and after the restart", before);
        // Exactly one reconnect, and no loop after it.
        tokio::time::sleep(Duration::from_secs(1)).await;
        ensure!(
            h.lns.connections() == connections + 1,
            "{} connections after one restart",
            h.lns.connections() - connections
        );
        ensure!(h.logs.count(RESET) == 1, "{} resets", h.logs.count(RESET));
        Ok(())
    });
}

#[test]
fn concentratord_restart_without_uplinks_is_detected() {
    H.run(async |h| {
        let connections = h.lns.connections();
        let line = unexpected_restart(h).await?;
        ensure!(line.contains("event socket reconnected"), "{}", line);
        ensure!(h.lns.connections() == connections + 1);
        Ok(())
    });
}

#[test]
fn channel_plan_reapplied_after_concentratord_restart() {
    H.run(async |h| {
        let c = h.concentratord.as_ref().context("Concentratord fake")?;
        let plan = c.last_configuration().context("no plan before the restart")?;
        let applied = c.applied();

        unexpected_restart(h).await?;
        ensure!(c.applied() > applied, "the plan was not sent again");

        let again = c.last_configuration().context("no plan after the restart")?;
        ensure!(again.channels.len() == plan.channels.len(), "{} channels", again.channels.len());
        for (a, b) in plan.channels.iter().zip(&again.channels) {
            ensure!(a == b, "channel {} became {:?}", a.frequency, b);
        }
        Ok(())
    });
}
