//! The EU868 duty cycle for frames not timed from an uplink: Class C frames sent at once,
//! and frames at a GPS time, against a fake Concentratord that stamps uplinks with GPS
//! time. A binary of its own, so that its bands are fresh. Each DR0 frame takes 1.155 s:
//! three fill a 0.1 % band, 31 a 1 % band.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chirpstack_api::gw;
use common::concentratord::Handle;
use common::sim::UplinkSpec;
use common::{Harness, Setup, msgs};

static H: LazyLock<Harness> = LazyLock::new(|| {
    Harness::start(Setup::concentratord().router_config(msgs::eu868_with_duty_cycle).gps_time(true))
});

const WAIT: Duration = Duration::from_secs(10);
const QUIET: Duration = Duration::from_millis(300);
const SEC: i64 = 1_000_000;

const L: u32 = 867_100_000;
const N: u32 = 868_900_000;

fn fake(h: &Harness) -> Result<&Handle> {
    h.concentratord.as_ref().context("Concentratord fake")
}

fn frames_for(c: &Handle, diid: i64) -> Vec<gw::DownlinkFrame> {
    c.downlinks()
        .into_iter()
        .map(|(frame, _, _)| frame)
        .filter(|f| f.items.first().and_then(|i| msgs::diid_from_phy(&i.phy_payload)) == Some(diid))
        .collect()
}

/// Where each frame sent at once really goes can't be seen through the fake, so the ranges
/// are pinned by unit tests (`immediate_range_*`, `immediate_stream_stays_bounded`, and the
/// on-air replay). This shows that such frames are counted at all.
#[test]
fn class_c_immediate_frames_are_counted() {
    H.run(async |h| {
        let c = fake(h)?;
        for i in 0..3 {
            let diid = h.next_diid();
            h.lns.send(&msgs::dnmsg_class_c_immediate(diid, N)).await?;
            let dntxed = h.lns.recv_diid("dntxed", diid, WAIT).await?;
            ensure!(dntxed["Freq"] == N, "frame {}: {}", i + 1, dntxed);
            ensure!(frames_for(c, diid).len() == 1, "frame {} not at the fake", i + 1);
        }
        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_c_immediate(diid, N)).await?;
        let line = h
            .logs
            .wait_for(&format!("No window within the EU868 duty cycle, diid: {}: [", diid), WAIT)
            .await?;
        ensure!(line.contains("band N duty cycle"), "{}", line);
        h.lns.assert_none_diid("dntxed", diid, Duration::from_millis(500)).await?;
        ensure!(frames_for(c, diid).is_empty(), "the 4th frame reached the fake");
        Ok(())
    });
}

#[test]
fn scheduled_and_class_b_frames_are_filtered() {
    H.run(async |h| {
        let c = fake(h)?;
        // An uplink stamped with GPS time: the forwarder takes GPS time from it.
        let updf = h.uplink(UplinkSpec::default()).await?;
        ensure!(updf.pointer("/upinfo/gpstime").and_then(|v| v.as_i64()).unwrap_or(0) > 0, "no GPS time: {}", updf);

        let now = msgs::gps_now_us();
        let diids: Vec<i64> = (0..32).map(|_| h.next_diid()).collect();
        let entries: Vec<(i64, i64)> =
            diids.iter().enumerate().map(|(k, d)| (*d, now + (10 + 10 * k as i64) * SEC)).collect();
        h.lns.send(&msgs::dnsched_dr0(L, &entries)).await?;
        let line = h.logs.wait_for("dnsched entry not sent, Freq: 867100000", WAIT).await?;
        ensure!(line.contains("status: DUTY_CYCLE_OVERFLOW"), "{}", line);
        tokio::task::block_in_place(|| c.wait_idle(QUIET, WAIT))?;
        let sent: Vec<i64> = diids.iter().copied().filter(|d| !frames_for(c, *d).is_empty()).collect();
        ensure!(sent == diids[..31], "sent {:?} of {:?}", sent, diids);
        ensure!(h.logs.count("dnsched entry not sent") == 1, "only the 32nd entry is refused");

        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_b(diid, L, now + 400 * SEC)).await?;
        h.logs.wait_for(&format!("No window within the EU868 duty cycle, diid: {}: [", diid), WAIT).await?;
        h.lns.assert_none_diid("dntxed", diid, Duration::from_millis(500)).await?;
        ensure!(frames_for(c, diid).is_empty(), "the Class B frame was sent");
        Ok(())
    });
}
