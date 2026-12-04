//! `dntxed` follows the backend's result, against a fake Concentratord: sent once for a
//! window acked OK, never for a refused or failed downlink, never for a `dnsched` entry,
//! and never on a connection other than the one the `dnmsg` came in on.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chirpstack_api::gw::TxAckStatus;
use common::concentratord::{AckPolicy, Handle, Recorded};
use common::sim::UplinkSpec;
use common::{Harness, Setup, msgs};
use serde_json::{Value, json};

static H: LazyLock<Harness> = LazyLock::new(|| Harness::start(Setup::concentratord()));

const WAIT: Duration = Duration::from_secs(10);
/// RX2 of `msgs::dnmsg_class_a`.
const RX2_FREQ: u64 = 869_525_000;

fn fake(h: &Harness) -> Result<&Handle> {
    h.concentratord.as_ref().context("Concentratord fake")
}

/// The `SendDownlinkFrame` commands the fake received for frames carrying `diid`.
fn frames_for(c: &Handle, diid: i64) -> Vec<(u32, Vec<TxAckStatus>)> {
    c.commands()
        .into_iter()
        .filter_map(|r| match r {
            Recorded::SendDownlinkFrame { frame, seen, statuses }
                if frame
                    .items
                    .first()
                    .and_then(|i| msgs::diid_from_phy(&i.phy_payload))
                    == Some(diid) =>
            {
                Some((seen, statuses))
            }
            _ => None,
        })
        .collect()
}

/// Waits until the fake has answered `n` downlinks carrying `diid`.
fn wait_frames(c: &Handle, diid: i64, n: usize) -> Result<()> {
    let deadline = std::time::Instant::now() + WAIT;
    while frames_for(c, diid).len() < n {
        ensure!(std::time::Instant::now() < deadline, "the fake got no downlink for diid {}", diid);
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// An uplink, then a Class A `dnmsg` answering it. Returns the uplink and the `diid`.
async fn dnmsg(h: &Harness) -> Result<(Value, i64)> {
    let updf = h.uplink(UplinkSpec::default()).await?;
    let diid = h.next_diid();
    h.lns.send(&msgs::dnmsg_class_a(&updf, diid, Some(1))).await?;
    Ok((updf, diid))
}

/// A `dnsched` with one entry per `(diid, freq)`; each pdu carries its `diid`.
fn dnsched(entries: &[(i64, u32)]) -> Value {
    let schedule: Vec<Value> = entries
        .iter()
        .map(|(diid, freq)| {
            json!({
                "pdu": msgs::pdu_for(*diid),
                "DR": 5,
                "Freq": freq,
                "gpstime": 1_400_000_000_000_000i64 + diid,
                "rctx": 0,
            })
        })
        .collect();
    json!({ "msgtype": "dnsched", "schedule": schedule })
}

#[test]
fn dntxed_sent_when_rx1_ok() {
    H.run(async |h| {
        let (updf, diid) = dnmsg(h).await?;
        let dntxed = h.lns.recv_diid("dntxed", diid, WAIT).await?;
        ensure!(dntxed["Freq"] == updf["Freq"], "Freq {} for RX1 {}", dntxed["Freq"], updf["Freq"]);
        ensure!(dntxed["DR"] == updf["DR"], "DR {} for RX1 {}", dntxed["DR"], updf["DR"]);
        h.lns.assert_none_diid("dntxed", diid, Duration::from_secs(1)).await?;
        Ok(())
    });
}

#[test]
fn dntxed_sent_when_rx2_ok_after_rx1_fails() {
    H.run(async |h| {
        fake(h)?.set_ack(AckPolicy::Fixed(vec![TxAckStatus::TooLate, TxAckStatus::Ok]));
        let (_, diid) = dnmsg(h).await?;
        let dntxed = h.lns.recv_diid("dntxed", diid, WAIT).await?;
        ensure!(dntxed["Freq"] == RX2_FREQ, "Freq {} is not RX2's", dntxed["Freq"]);
        ensure!(dntxed["DR"] == 0, "DR {} is not RX2's", dntxed["DR"]);
        h.lns.assert_none_diid("dntxed", diid, Duration::from_secs(1)).await?;
        Ok(())
    });
}

#[test]
fn no_dntxed_for_each_failure_status() {
    H.run(async |h| {
        let c = fake(h)?;
        for status in [
            TxAckStatus::TooLate,
            TxAckStatus::TooEarly,
            TxAckStatus::CollisionPacket,
            TxAckStatus::CollisionBeacon,
            TxAckStatus::TxFreq,
            TxAckStatus::TxPower,
            TxAckStatus::GpsUnlocked,
            TxAckStatus::QueueFull,
            TxAckStatus::DutyCycleOverflow,
            TxAckStatus::InternalError,
            TxAckStatus::Ignored,
        ] {
            c.set_ack(AckPolicy::Fixed(vec![status, status]));
            let (_, diid) = dnmsg(h).await?;
            let line = h
                .logs
                .wait_for(&format!("Downlink not sent, diid: {},", diid), WAIT)
                .await?;
            let name = status.as_str_name();
            ensure!(
                line.matches(&format!(": {}", name)).count() == 2,
                "{}: the warning doesn't name both windows' status: {}",
                name,
                line
            );
            h.lns.assert_none_diid("dntxed", diid, Duration::from_millis(500)).await?;
            let hint = h
                .logs
                .count(&format!("Downlink not sent, diid: {}: the backend reports no GPS lock", diid));
            ensure!(
                hint == usize::from(status == TxAckStatus::GpsUnlocked),
                "{}: {} GPS hints",
                name,
                hint
            );
        }
        Ok(())
    });
}

#[test]
fn dntxed_reports_window_used() {
    H.run(async |h| {
        let (updf, diid) = dnmsg(h).await?;
        let dntxed = h.lns.recv_diid("dntxed", diid, WAIT).await?;
        ensure!(dntxed["seqno"] == diid, "seqno {}", dntxed["seqno"]);
        ensure!(dntxed["xtime"] == updf["upinfo"]["xtime"], "xtime {} for an echo of {}", dntxed["xtime"], updf["upinfo"]["xtime"]);
        ensure!(dntxed["DevEui"] == "00-00-00-00-00-00-00-01");
        Ok(())
    });
}

#[test]
fn class_b_dntxed_carries_current_session() {
    H.run(async |h| {
        let updf = h.uplink(UplinkSpec::default()).await?;
        let session = updf["upinfo"]["xtime"].as_i64().context("xtime")? >> 48;
        let diid = h.next_diid();
        h.lns
            .send(&json!({
                "msgtype": "dnmsg",
                "DevEui": "00-00-00-00-00-00-00-01",
                "dC": 1,
                "diid": diid,
                "pdu": msgs::pdu_for(diid),
                "DR": 3,
                "Freq": 869_525_000,
                "gpstime": 1_400_000_000_000_000i64,
                "priority": 0,
            }))
            .await?;
        let dntxed = h.lns.recv_diid("dntxed", diid, WAIT).await?;
        let xtime = dntxed["xtime"].as_i64().context("dntxed xtime")?;
        ensure!(xtime != 0, "a Class B dntxed reported xtime 0");
        ensure!(xtime >> 48 == session, "session {} for {}", xtime >> 48, session);
        ensure!(dntxed["DR"] == 3 && dntxed["Freq"] == 869_525_000, "{}", dntxed);
        Ok(())
    });
}

#[test]
fn dnsched_never_sends_dntxed() {
    H.run(async |h| {
        let c = fake(h)?;
        let (a, b) = (h.next_diid(), h.next_diid());
        h.lns.send(&dnsched(&[(a, 869_525_000), (b, 869_525_000)])).await?;
        tokio::task::block_in_place(|| {
            wait_frames(c, a, 1)?;
            wait_frames(c, b, 1)
        })?;
        h.lns.assert_none("dntxed", Duration::from_secs(1)).await?;
        Ok(())
    });
}

#[test]
fn dnsched_failure_is_logged() {
    H.run(async |h| {
        fake(h)?.set_ack(AckPolicy::Fixed(vec![TxAckStatus::TooLate]));
        let diid = h.next_diid();
        h.lns.send(&dnsched(&[(diid, 869_100_000)])).await?;
        let line = h.logs.wait_for("dnsched entry not sent", WAIT).await?;
        ensure!(
            line.contains("Freq: 869100000") && line.contains("DR: 5") && line.contains("status: TOO_LATE"),
            "{}",
            line
        );
        h.lns.assert_none("dntxed", Duration::from_millis(500)).await?;
        Ok(())
    });
}

#[test]
fn dnsched_continues_after_failed_entry() {
    H.run(async |h| {
        let c = fake(h)?;
        // Every entry is refused; the second is still sent after the first fails. Both
        // frequencies are in EU868 bands, so the duty cycle lets them through.
        c.set_ack(AckPolicy::Fixed(vec![TxAckStatus::TooLate]));
        let (a, b) = (h.next_diid(), h.next_diid());
        h.lns.send(&dnsched(&[(a, 869_100_000), (b, 869_525_000)])).await?;
        tokio::task::block_in_place(|| wait_frames(c, b, 1))?;
        ensure!(frames_for(c, a).len() == 1, "the first entry was sent {} times", frames_for(c, a).len());
        let first = h.logs.wait_for("dnsched entry not sent, Freq: 869100000", WAIT).await?;
        let second = h.logs.wait_for("dnsched entry not sent, Freq: 869525000", WAIT).await?;
        ensure!(first.contains("TOO_LATE") && second.contains("TOO_LATE"));
        Ok(())
    });
}

#[test]
fn dnsched_skips_malformed_entry() {
    H.run(async |h| {
        let c = fake(h)?;
        let good = h.next_diid();
        let mut msg = dnsched(&[(0, 869_100_000), (good, 869_525_000)]);
        msg["schedule"][0]["pdu"] = json!("not hex");
        h.lns.send(&msg).await?;
        tokio::task::block_in_place(|| wait_frames(c, good, 1))?;
        let line = h.logs.wait_for("dnsched entry 0 skipped", WAIT).await?;
        ensure!(line.contains("bad pdu"), "{}", line);
        Ok(())
    });
}

#[test]
fn result_after_reconnect_sends_no_dntxed() {
    H.run(async |h| {
        // Under the reply timeout, so the ack is OK, but it arrives after the close.
        fake(h)?.set_response_delay(Duration::from_millis(300));
        let (_, diid) = dnmsg(h).await?;
        h.lns.close().await?;
        h.lns.wait_version(WAIT).await?;
        h.lns.assert_none_diid("dntxed", diid, Duration::from_millis(1500)).await?;
        h.logs
            .wait_for(&format!("LNS connection closed before the result; no dntxed for diid {}", diid), WAIT)
            .await?;
        Ok(())
    });
}

#[test]
fn no_dntxed_when_backend_errors() {
    H.run(async |h| {
        // Longer than the forwarder waits for a downlink's reply.
        fake(h)?.set_response_delay(Duration::from_millis(700));
        let (_, diid) = dnmsg(h).await?;
        let line = h
            .logs
            .wait_for(&format!("Downlink not sent, diid: {},", diid), WAIT)
            .await?;
        ensure!(
            line.contains("backend error: no reply to SendDownlinkFrame") && line.contains("may have been queued"),
            "{}",
            line
        );
        h.lns.assert_none_diid("dntxed", diid, Duration::from_millis(500)).await?;
        Ok(())
    });
}

#[test]
fn slow_ack_is_failure_and_sent_once() {
    H.run(async |h| {
        let c = fake(h)?;
        c.set_response_delay(Duration::from_millis(700));
        let (_, diid) = dnmsg(h).await?;
        h.logs
            .wait_for(&format!("Downlink not sent, diid: {},", diid), WAIT)
            .await?;
        // Long enough for any resend to have arrived.
        tokio::task::block_in_place(|| c.wait_idle(Duration::from_millis(500), WAIT))?;
        let frames = frames_for(c, diid);
        ensure!(
            frames.len() == 1 && frames[0].0 == 1,
            "the downlink reached the fake {} times (seen {:?})",
            frames.len(),
            frames.iter().map(|f| f.0).collect::<Vec<_>>()
        );
        Ok(())
    });
}
