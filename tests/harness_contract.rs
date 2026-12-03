//! The harness machinery later tests rely on: recovery after a failed test, late replies
//! from the fake Concentratord, and its restart.

mod common;

use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context, ensure};
use chirpstack_api::gw::TxAckStatus;
use common::concentratord::{AckPolicy, ConfigReply, Handle};
use common::sim::UplinkSpec;
use common::{Harness, Setup, msgs};

static H: LazyLock<Harness> = LazyLock::new(|| Harness::start(Setup::concentratord()));

const WAIT: Duration = Duration::from_secs(10);

fn fake(h: &Harness) -> anyhow::Result<&Handle> {
    h.concentratord.as_ref().context("Concentratord fake")
}

/// The `Received ack` line the forwarder logged for a downlink, if any.
fn ack_line(h: &Harness, downlink_id: u32) -> Option<String> {
    let id = format!("downlink_id: {}", downlink_id);
    h.logs
        .lines()
        .into_iter()
        .find(|l| l.contains("Received ack") && l.ends_with(&id))
}

/// The fake's record of the downlink carrying `diid`: its downlink ID, `seen` count and
/// statuses.
fn downlink_for(c: &Handle, diid: i64) -> Option<(u32, u32, Vec<TxAckStatus>)> {
    c.downlinks().into_iter().find_map(|(frame, seen, statuses)| {
        let phy = &frame.items.first()?.phy_payload;
        (msgs::diid_from_phy(phy) == Some(diid)).then_some((frame.downlink_id, seen, statuses))
    })
}

/// A 3-channel plan: the EU868 example without radio 0's channels, the LoRa standard
/// channel and the FSK channel.
fn three_channel_router_config() -> serde_json::Value {
    let mut rc = msgs::eu868_router_config();
    let conf = rc["sx1301_conf"][0].as_object_mut().unwrap();
    for ch in ["chan_multiSF_3", "chan_multiSF_4", "chan_multiSF_5", "chan_multiSF_6", "chan_multiSF_7"] {
        conf.remove(ch);
    }
    conf.insert("chan_Lora_std".into(), serde_json::json!({ "enable": false }));
    conf.insert("chan_FSK".into(), serde_json::json!({ "enable": false }));
    rc
}

#[test]
fn reset_recovers_after_a_failed_test() {
    let first_diid = Mutex::new(0i64);

    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        H.run(async |h| {
            let c = fake(h)?;
            c.set_config_reply(ConfigReply::Drop);
            c.set_ack(AckPolicy::Fixed(vec![TxAckStatus::TooLate]));
            c.set_response_delay(Duration::from_millis(300));
            h.lns.set_router_config(Some(three_channel_router_config()));

            let updf = h.uplink(UplinkSpec::default()).await?;
            let diid = h.next_diid();
            *first_diid.lock().unwrap() = diid;
            h.lns.send(&msgs::dnmsg_class_a(&updf, diid, None)).await?;
            h.logs.wait_for("Sending downlink frame", WAIT).await?;
            anyhow::bail!("failing on purpose, with the fakes left changed")
        })
    }));
    assert!(failed.is_err(), "the first run was meant to fail");
    let first_diid = *first_diid.lock().unwrap();

    H.run(async |h| {
        let c = fake(h)?;

        // The router configuration was restored before the reconnect.
        let channels = c.last_configuration().map(|cfg| cfg.channels.len());
        ensure!(channels == Some(10), "the fake holds {:?} channels", channels);

        // Nothing from the first run is left in the recordings, the inbox or the logs.
        ensure!(downlink_for(c, first_diid).is_none(), "the first run's downlink is still recorded");
        ensure!(h.logs.count("Concentratord command failed") == 0, "the first run's log lines are still captured");
        h.lns
            .assert_none_diid("dntxed", first_diid, Duration::from_millis(300))
            .await?;

        // The ack policy and the delay were restored: a new downlink is acked OK at once.
        let updf = h.uplink(UplinkSpec::default()).await?;
        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_a(&updf, diid, None)).await?;
        h.lns.recv_diid("dntxed", diid, WAIT).await?;
        let (_, seen, statuses) = downlink_for(c, diid).context("the new downlink was not recorded")?;
        ensure!(seen == 1, "the new downlink was sent {} times", seen);
        ensure!(statuses.first() == Some(&TxAckStatus::Ok), "acked {:?}", statuses);

        // The configuration reply was restored: the next connection's configuration is answered.
        h.lns.close().await?;
        h.lns.wait_version(WAIT).await?;
        h.logs
            .wait_for("Concentratord reconfigured successfully", WAIT)
            .await?;
        Ok(())
    });
}

#[test]
fn late_replies_are_discarded() {
    H.run(async |h| {
        let c = fake(h)?;

        // Longer than the forwarder waits for a reply, so every reply to downlink A comes
        // after the forwarder has replaced the socket that asked for it.
        c.set_ack(AckPolicy::Fixed(vec![TxAckStatus::TooLate]));
        c.set_response_delay(Duration::from_millis(700));
        let updf = h.uplink(UplinkSpec::default()).await?;
        let a = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_a(&updf, a, None)).await?;
        h.logs.wait_for("Concentratord command failed", WAIT).await?;
        tokio::task::block_in_place(|| c.wait_idle(Duration::from_millis(200), WAIT))?;

        // Downlink B is answered with its own OK, not with one of A's stale TOO_LATE replies.
        c.restore_defaults();
        let updf = h.uplink(UplinkSpec::default()).await?;
        let b = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_a(&updf, b, None)).await?;
        h.lns.recv_diid("dntxed", b, WAIT).await?;
        let (b_id, _, _) = downlink_for(c, b).context("downlink B was not recorded")?;
        let line = ack_line(h, b_id).context("no Received ack line for downlink B")?;
        ensure!(
            line.contains("\"OK\"") && !line.contains("TOO_LATE"),
            "downlink B was acked with: {}",
            line
        );
        h.lns
            .assert_none_diid("dntxed", a, Duration::from_millis(200))
            .await?;
        Ok(())
    });
}

#[test]
fn restart_rebinds_and_forgets_configuration() {
    H.run(async |h| {
        let c = fake(h)?;
        ensure!(c.last_configuration().is_some(), "no configuration before the restart");
        let restarts = c.restarts();

        c.restart();
        tokio::task::block_in_place(|| -> anyhow::Result<()> {
            c.wait_restarts(restarts + 1, WAIT)?;
            c.wait_subscriber(WAIT)
        })?;
        ensure!(c.restarts() == restarts + 1);
        ensure!(c.last_configuration().is_none(), "a plain restart kept the configuration");

        // The counter starts again from restart_start_count_us (0 here).
        let count_us = h.publish(UplinkSpec::default()).await?;
        ensure!(count_us < 10_000_000, "count_us {:#x} was not reset", count_us);
        let updf = h.lns.recv("updf", WAIT).await?;
        let xtime = updf.pointer("/upinfo/xtime").and_then(|v| v.as_i64()).context("xtime")?;
        ensure!(xtime & 0xFFFF_FFFF == count_us as i64);
        Ok(())
    });
}
