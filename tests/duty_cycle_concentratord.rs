//! The EU868 duty cycle against a fake Concentratord, with the duty cycle on (`nodc`
//! false). The forwarder's airtime record lives as long as the process and survives
//! `reset()`, so each test keeps to bands of its own, and only P (360 s in the hour) is
//! shared, as RX2. Every test shows the outcome by what the next downlink may use.
//!
//! Each frame is 17 bytes at DR0 (SF12): 1 155 146 µs. A 0.1 % band (K, N: 3.6 s in the
//! hour) takes three, and a 1 % band (L, M, Q: 36 s) takes 31.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chirpstack_api::gw::{self, TxAckStatus};
use common::concentratord::{AckPolicy, Handle};
use common::sim::UplinkSpec;
use common::{Harness, Setup, msgs};
use serde_json::{Value, json};

static H: LazyLock<Harness> =
    LazyLock::new(|| Harness::start(Setup::concentratord().router_config(msgs::eu868_with_duty_cycle)));

const WAIT: Duration = Duration::from_secs(10);
const QUIET: Duration = Duration::from_millis(300);

const K_1: u32 = 863_500_000;
const K_2: u32 = 864_500_000;
const L_1: u32 = 867_100_000;
const L_2: u32 = 867_300_000;
const M_1: u32 = 868_300_000;
const M_2: u32 = 868_500_000;
const N: u32 = 868_900_000;
const P: u32 = 869_525_000;
const Q: u32 = 869_800_000;
/// Between bands M and N, and just above band P: no band allows either.
const NO_BAND_1: u32 = 868_650_000;
const NO_BAND_2: u32 = 869_650_000;

fn fake(h: &Harness) -> Result<&Handle> {
    h.concentratord.as_ref().context("Concentratord fake")
}

/// The frames the fake got for `diid`.
fn frames_for(c: &Handle, diid: i64) -> Vec<gw::DownlinkFrame> {
    c.downlinks()
        .into_iter()
        .map(|(frame, _, _)| frame)
        .filter(|f| f.items.first().and_then(|i| msgs::diid_from_phy(&i.phy_payload)) == Some(diid))
        .collect()
}

fn freqs(frame: &gw::DownlinkFrame) -> Vec<u32> {
    frame.items.iter().map(|i| i.tx_info.as_ref().map_or(0, |t| t.frequency)).collect()
}

/// Sends a `dnmsg` answering a fresh uplink, built by `make` from the uplink and a new
/// `diid`.
async fn send(h: &Harness, make: impl FnOnce(&Value, i64) -> Value) -> Result<i64> {
    let updf = h.uplink(UplinkSpec::default()).await?;
    let diid = h.next_diid();
    h.lns.send(&make(&updf, diid)).await?;
    Ok(diid)
}

/// A DR0 downlink that goes out; returns its `dntxed`.
async fn sent(h: &Harness, rx1: u32, rx2: u32) -> Result<Value> {
    let diid = send(h, |u, d| msgs::dnmsg_dr0(u, d, rx1, rx2)).await?;
    h.lns.recv_diid("dntxed", diid, WAIT).await
}

/// `n` DR0 downlinks, each sent in RX1.
async fn fill(h: &Harness, n: usize, rx1: u32, rx2: u32) -> Result<()> {
    for i in 0..n {
        let dntxed = sent(h, rx1, rx2).await?;
        ensure!(dntxed["Freq"] == rx1, "frame {} of {} went out on {}, not RX1", i + 1, n, dntxed["Freq"]);
    }
    Ok(())
}

/// A DR0 downlink with no window left: nothing reaches the fake, no `dntxed`, and the
/// warning, which is returned.
async fn nothing_sent(h: &Harness, rx1: u32, rx2: u32) -> Result<String> {
    let diid = send(h, |u, d| msgs::dnmsg_dr0(u, d, rx1, rx2)).await?;
    let line = h
        .logs
        .wait_for(&format!("No window within the EU868 duty cycle, diid: {}: [", diid), WAIT)
        .await?;
    h.lns.assert_none_diid("dntxed", diid, Duration::from_millis(500)).await?;
    let frames = frames_for(fake(h)?, diid);
    ensure!(frames.is_empty(), "the fake got {:?}", frames.iter().map(freqs).collect::<Vec<_>>());
    Ok(line)
}

#[test]
fn rx1_over_budget_falls_back_to_rx2() {
    H.run(async |h| {
        fill(h, 3, N, P).await?;
        let diid = send(h, |u, d| msgs::dnmsg_dr0(u, d, N, P)).await?;
        let dntxed = h.lns.recv_diid("dntxed", diid, WAIT).await?;
        ensure!(dntxed["Freq"] == P && dntxed["DR"] == 0, "not RX2: {}", dntxed);
        let frames = frames_for(fake(h)?, diid);
        ensure!(frames.len() == 1 && freqs(&frames[0]) == vec![P], "{:?}", frames.iter().map(freqs).collect::<Vec<_>>());

        // A new LNS connection doesn't give the gateway a fresh hour.
        h.reset().await?;
        let dntxed = sent(h, N, P).await?;
        ensure!(dntxed["Freq"] == P, "band N had room again after a reconnect: {}", dntxed);
        Ok(())
    });
}

#[test]
fn no_window_left_sends_nothing() {
    H.run(async |h| {
        fill(h, 3, K_1, K_2).await?;
        let line = nothing_sent(h, K_1, K_2).await?;
        ensure!(line.starts_with("WARN "), "{}", line);
        ensure!(line.matches("band K duty cycle").count() == 2, "both windows refused for band K: {}", line);
        Ok(())
    });
}

#[test]
fn out_of_band_window_is_dropped() {
    H.run(async |h| {
        let diid = send(h, |u, d| msgs::dnmsg_dr0(u, d, NO_BAND_1, P)).await?;
        let dntxed = h.lns.recv_diid("dntxed", diid, WAIT).await?;
        ensure!(dntxed["Freq"] == P, "not RX2: {}", dntxed);
        let frames = frames_for(fake(h)?, diid);
        ensure!(frames.len() == 1 && freqs(&frames[0]) == vec![P], "{:?}", frames.iter().map(freqs).collect::<Vec<_>>());

        let line = nothing_sent(h, NO_BAND_2, NO_BAND_1).await?;
        ensure!(line.matches("no EU868 band for this frequency").count() == 2, "{}", line);
        Ok(())
    });
}

#[test]
fn failed_ack_records_no_airtime() {
    H.run(async |h| {
        let c = fake(h)?;
        fill(h, 30, M_1, M_2).await?;
        c.set_ack(AckPolicy::Fixed(vec![TxAckStatus::TooLate, TxAckStatus::TooLate]));
        for _ in 0..5 {
            let diid = send(h, |u, d| msgs::dnmsg_dr0(u, d, M_1, M_2)).await?;
            h.logs.wait_for(&format!("Downlink not sent, diid: {},", diid), WAIT).await?;
            ensure!(frames_for(c, diid).len() == 1, "refused by the backend, not by the duty cycle");
        }
        c.set_ack(AckPolicy::default());
        // Room for exactly one more: none of the five refused frames was counted.
        fill(h, 1, M_1, M_2).await?;
        nothing_sent(h, M_1, M_2).await?;
        Ok(())
    });
}

#[test]
fn nodc_lifts_limit_and_keeps_recording() {
    H.run(async |h| {
        let c = fake(h)?;
        let applied = c.applied();
        let mut rc = msgs::eu868_with_duty_cycle();
        rc["nodc"] = json!(true);
        h.lns.set_router_config(Some(rc));
        h.lns.close().await?;
        h.lns.wait_version(WAIT).await?;
        tokio::task::block_in_place(|| c.wait_applied(applied + 1, WAIT))?;
        h.logs.wait_for("EU868 duty cycle: no limit (nodc)", WAIT).await?;

        // Past band L's 36 s: no limit.
        fill(h, 32, L_1, L_2).await?;

        // The binary's plan again, with the limit: the 32 frames were recorded.
        h.reset().await?;
        nothing_sent(h, L_1, L_2).await?;
        Ok(())
    });
}

#[test]
fn reply_timeout_keeps_reservation() {
    H.run(async |h| {
        let c = fake(h)?;
        fill(h, 30, Q, P).await?;
        // Longer than the forwarder waits for a downlink's reply: the frame may have been
        // queued, so its airtime is kept.
        c.set_response_delay(Duration::from_millis(700));
        let diid = send(h, |u, d| msgs::dnmsg_dr0(u, d, Q, P)).await?;
        let line = h.logs.wait_for(&format!("Downlink not sent, diid: {},", diid), WAIT).await?;
        ensure!(line.contains("may have been queued"), "{}", line);
        h.lns.assert_none_diid("dntxed", diid, Duration::from_millis(300)).await?;
        c.set_response_delay(Duration::ZERO);
        tokio::task::block_in_place(|| c.wait_idle(QUIET, WAIT))?;

        // 30 sent and one kept leave no room in band Q.
        let dntxed = sent(h, Q, P).await?;
        ensure!(dntxed["Freq"] == P, "went out in band Q: {}", dntxed);
        Ok(())
    });
}

#[test]
fn downlink_has_no_crc_unless_addcrc() {
    H.run(async |h| {
        let c = fake(h)?;
        for addcrc in [false, true] {
            let diid = send(h, |u, d| {
                let mut m = msgs::dnmsg_dr0(u, d, P, P);
                if addcrc {
                    m["addcrc"] = json!(true);
                }
                m
            })
            .await?;
            h.lns.recv_diid("dntxed", diid, WAIT).await?;
            let frames = frames_for(c, diid);
            let item = frames.first().and_then(|f| f.items.first()).context("no frame")?;
            match item.tx_info.as_ref().and_then(|t| t.modulation.as_ref()).and_then(|m| m.parameters.as_ref()) {
                Some(gw::modulation::Parameters::Lora(l)) => {
                    ensure!(l.no_crc != addcrc, "addcrc {}: no_crc {}", addcrc, l.no_crc);
                    ensure!(l.preamble == 0, "preamble {}: the backend's own 8 is meant", l.preamble);
                }
                other => anyhow::bail!("not LoRa: {:?}", other),
            }
        }
        Ok(())
    });
}
