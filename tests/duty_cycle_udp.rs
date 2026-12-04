//! The EU868 duty cycle against a fake packet forwarder, with the duty cycle on (`nodc`
//! false). As in `duty_cycle_concentratord`, each test keeps to bands of its own, P being
//! shared as RX2, and each DR0 frame takes 1.155 s: three fill a 0.1 % band, 31 a 1 % band.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use common::sim::UplinkSpec;
use common::udp_forwarder::{Handle, RecordedPullResp, TxAckPolicy};
use common::{Harness, Setup, msgs};
use serde_json::{Value, json};

static H: LazyLock<Harness> =
    LazyLock::new(|| Harness::start(Setup::semtech_udp().router_config(msgs::eu868_with_duty_cycle)));

const WAIT: Duration = Duration::from_secs(10);
const QUIET: Duration = Duration::from_millis(300);
const SEC: i64 = 1_000_000;

const K_1: u32 = 863_500_000;
const K_2: u32 = 864_500_000;
const L_1: u32 = 867_100_000;
const M_1: u32 = 868_300_000;
const M_2: u32 = 868_500_000;
const N: u32 = 868_900_000;
const P: u32 = 869_525_000;
const Q_1: u32 = 869_800_000;
const Q_2: u32 = 869_900_000;

fn fake(h: &Harness) -> Result<&Handle> {
    h.udp.as_ref().context("UDP fake")
}

fn policy(attempts: &[&str]) -> TxAckPolicy {
    TxAckPolicy {
        pattern: vec![attempts.iter().map(|s| s.to_string()).collect()],
        ..Default::default()
    }
}

/// The `PULL_RESP`s the fake got for `diid`.
fn pull_resps_for(u: &Handle, diid: i64) -> Vec<RecordedPullResp> {
    u.pull_resps()
        .into_iter()
        .filter(|r| msgs::diid_from_phy(&r.phy_payload) == Some(diid))
        .collect()
}

fn freq_of(r: &RecordedPullResp) -> u32 {
    (r.txpk["freq"].as_f64().unwrap_or(0.0) * 1e6).round() as u32
}

async fn send(h: &Harness, make: impl FnOnce(&Value, i64) -> Value) -> Result<i64> {
    let updf = h.uplink(UplinkSpec::default()).await?;
    let diid = h.next_diid();
    h.lns.send(&make(&updf, diid)).await?;
    Ok(diid)
}

async fn sent(h: &Harness, rx1: u32, rx2: u32) -> Result<Value> {
    let diid = send(h, |u, d| msgs::dnmsg_dr0(u, d, rx1, rx2)).await?;
    h.lns.recv_diid("dntxed", diid, WAIT).await
}

async fn fill(h: &Harness, n: usize, rx1: u32, rx2: u32) -> Result<()> {
    for i in 0..n {
        let dntxed = sent(h, rx1, rx2).await?;
        ensure!(dntxed["Freq"] == rx1, "frame {} of {} went out on {}, not RX1", i + 1, n, dntxed["Freq"]);
    }
    Ok(())
}

/// A DR0 downlink with no window left: no `PULL_RESP`, no `dntxed`, and the warning.
async fn nothing_sent(h: &Harness, rx1: u32, rx2: u32) -> Result<String> {
    let diid = send(h, |u, d| msgs::dnmsg_dr0(u, d, rx1, rx2)).await?;
    let line = h
        .logs
        .wait_for(&format!("No window within the EU868 duty cycle, diid: {}: [", diid), WAIT)
        .await?;
    h.lns.assert_none_diid("dntxed", diid, Duration::from_millis(500)).await?;
    let resps = pull_resps_for(fake(h)?, diid);
    ensure!(resps.is_empty(), "PULL_RESPs at {:?}", resps.iter().map(freq_of).collect::<Vec<_>>());
    Ok(line)
}

#[test]
fn udp_rx1_over_budget_falls_back_to_rx2() {
    H.run(async |h| {
        fill(h, 3, N, P).await?;
        let diid = send(h, |u, d| msgs::dnmsg_dr0(u, d, N, P)).await?;
        let dntxed = h.lns.recv_diid("dntxed", diid, WAIT).await?;
        ensure!(dntxed["Freq"] == P && dntxed["DR"] == 0, "not RX2: {}", dntxed);
        let resps = pull_resps_for(fake(h)?, diid);
        ensure!(resps.len() == 1 && freq_of(&resps[0]) == P, "{:?}", resps.iter().map(freq_of).collect::<Vec<_>>());
        Ok(())
    });
}

#[test]
fn udp_no_window_left_sends_nothing() {
    H.run(async |h| {
        fill(h, 3, K_1, K_2).await?;
        let line = nothing_sent(h, K_1, K_2).await?;
        ensure!(line.matches("band K duty cycle").count() == 2, "{}", line);
        Ok(())
    });
}

#[test]
fn udp_failed_tx_ack_records_no_airtime() {
    H.run(async |h| {
        let u = fake(h)?;
        fill(h, 30, M_1, M_2).await?;
        u.set_tx_ack(policy(&["TOO_LATE", "TOO_LATE"]));
        for _ in 0..5 {
            let diid = send(h, |up, d| msgs::dnmsg_dr0(up, d, M_1, M_2)).await?;
            h.logs.wait_for(&format!("Downlink not sent, diid: {},", diid), WAIT).await?;
            ensure!(pull_resps_for(u, diid).len() == 2, "both windows tried and refused by the forwarder");
        }
        u.set_tx_ack(TxAckPolicy::default());
        fill(h, 1, M_1, M_2).await?;
        nothing_sent(h, M_1, M_2).await?;
        Ok(())
    });
}

#[test]
fn udp_concurrent_downlinks_share_one_budget() {
    H.run(async |h| {
        let u = fake(h)?;
        fill(h, 30, Q_1, P).await?;
        // Each TX_ACK late, so that both downlinks are in flight together. Both have both
        // windows in band Q, which has room for one frame.
        u.set_tx_ack(TxAckPolicy { delay: Duration::from_millis(300), ..Default::default() });
        let (up_a, up_b) = (h.uplink(UplinkSpec::default()).await?, h.uplink(UplinkSpec::default()).await?);
        let (a, b) = (h.next_diid(), h.next_diid());
        h.lns.send(&msgs::dnmsg_dr0(&up_a, a, Q_1, Q_2)).await?;
        h.lns.send(&msgs::dnmsg_dr0(&up_b, b, Q_1, Q_2)).await?;

        let line = h.logs.wait_for("No window within the EU868 duty cycle, diid: ", WAIT).await?;
        let refused = if line.contains(&format!("diid: {}: [", a)) { a } else { b };
        let other = if refused == a { b } else { a };
        ensure!(line.contains(&format!("diid: {}: [", refused)), "{}", line);
        h.lns.recv_diid("dntxed", other, WAIT).await?;
        u.wait_idle(QUIET, WAIT).await?;
        let in_q: Vec<u32> = [a, b]
            .iter()
            .flat_map(|d| pull_resps_for(u, *d))
            .map(|r| freq_of(&r))
            .filter(|f| (869_700_000..870_000_000).contains(f))
            .collect();
        ensure!(in_q.len() == 1, "{} frames in band Q: {:?}", in_q.len(), in_q);
        Ok(())
    });
}

#[test]
fn udp_scheduled_and_class_b_frames_are_filtered() {
    H.run(async |h| {
        let u = fake(h)?;
        // The fake forwarder's uplinks carry no GPS time, so the forwarder reads GPS time
        // from the host clock, as this test does. 31 entries fit in band L's 36 s.
        let now = msgs::gps_now_us();
        let diids: Vec<i64> = (0..32).map(|_| h.next_diid()).collect();
        let entries: Vec<(i64, i64)> =
            diids.iter().enumerate().map(|(k, d)| (*d, now + (10 + 10 * k as i64) * SEC)).collect();
        h.lns.send(&msgs::dnsched_dr0(L_1, &entries)).await?;
        let line = h.logs.wait_for("dnsched entry not sent, Freq: 867100000", WAIT).await?;
        ensure!(line.contains("status: DUTY_CYCLE_OVERFLOW"), "{}", line);
        u.wait_idle(QUIET, WAIT).await?;
        let sent: Vec<i64> = diids.iter().copied().filter(|d| !pull_resps_for(u, *d).is_empty()).collect();
        ensure!(sent == diids[..31], "sent {:?} of {:?}", sent, diids);
        ensure!(h.logs.count("dnsched entry not sent") == 1, "only the 32nd entry is refused");

        // Class B in the same band: no room either. These 31 frames stay pending for up
        // to five minutes, and no later test in this binary uses band L.
        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_b(diid, L_1, now + 400 * SEC)).await?;
        h.logs.wait_for(&format!("No window within the EU868 duty cycle, diid: {}: [", diid), WAIT).await?;
        h.lns.assert_none_diid("dntxed", diid, Duration::from_millis(500)).await?;
        ensure!(pull_resps_for(u, diid).is_empty(), "the Class B frame was sent");
        Ok(())
    });
}

#[test]
fn udp_downlink_has_no_crc_unless_addcrc() {
    H.run(async |h| {
        let u = fake(h)?;
        for addcrc in [false, true] {
            let diid = send(h, |up, d| {
                let mut m = msgs::dnmsg_dr0(up, d, P, P);
                if addcrc {
                    m["addcrc"] = json!(true);
                }
                m
            })
            .await?;
            h.lns.recv_diid("dntxed", diid, WAIT).await?;
            let resps = pull_resps_for(u, diid);
            let txpk = &resps.first().context("no PULL_RESP")?.txpk;
            let ncrc = txpk.get("ncrc").and_then(|v| v.as_bool()).unwrap_or(false);
            ensure!(ncrc != addcrc, "addcrc {}: txpk {}", addcrc, txpk);
        }
        Ok(())
    });
}
