//! Every downlink carries the region's EIRP for its own frequency, as Basic Station sets
//! it, against a fake Concentratord: 16 dBm in EU868, and 27 dBm on 869.4-869.65 MHz.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use common::concentratord::Handle;
use common::sim::UplinkSpec;
use common::{Harness, Setup, msgs};

static H: LazyLock<Harness> = LazyLock::new(|| {
    Harness::start(Setup::concentratord().router_config(msgs::eu868_without_max_eirp))
});

const WAIT: Duration = Duration::from_secs(10);
/// A band L frequency, and EU868's RX2 frequency in band P.
const L: u32 = 867_100_000;
const P: u32 = 869_525_000;

fn fake(h: &Harness) -> Result<&Handle> {
    h.concentratord.as_ref().context("Concentratord fake")
}

/// The frequency and power of each item of the downlink carrying `diid`, once the fake
/// has received it.
async fn items_for(c: &Handle, diid: i64) -> Result<Vec<(u32, i32)>> {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let frame = c.downlinks().into_iter().map(|(frame, _, _)| frame).find(|f| {
            f.items.first().and_then(|i| msgs::diid_from_phy(&i.phy_payload)) == Some(diid)
        });
        if let Some(frame) = frame {
            return Ok(frame
                .items
                .iter()
                .map(|i| {
                    let tx = i.tx_info.as_ref().expect("tx_info");
                    (tx.frequency, tx.power)
                })
                .collect());
        }
        ensure!(tokio::time::Instant::now() < deadline, "the fake got no downlink for diid {}", diid);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn class_a_windows_carry_the_power_of_their_frequency() {
    H.run(async |h| {
        let c = fake(h)?;
        let updf = h.uplink(UplinkSpec::default()).await?;
        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_dr0(&updf, diid, L, P)).await?;
        let items = items_for(c, diid).await?;
        ensure!(items == vec![(L, 16), (P, 27)], "items: {:?}", items);
        Ok(())
    });
}

#[test]
fn class_c_sent_at_once_carries_the_rx2_power() {
    H.run(async |h| {
        let c = fake(h)?;
        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_c_immediate(diid, P)).await?;
        let items = items_for(c, diid).await?;
        ensure!(items == vec![(P, 27)], "items: {:?}", items);
        Ok(())
    });
}

/// The `router_config` log line states the power rule, as EIRP from which the backend
/// subtracts its antenna gain. The harness clears the log once connected, so this test
/// makes stationd reconnect and receive the plan again.
#[test]
fn router_config_log_states_the_power_rule() {
    H.run(async |h| {
        h.lns.close().await?;
        let line = h.logs.wait_for("Downlink TX power", WAIT).await?;
        println!("{line}");
        ensure!(
            line.contains(
                "Downlink TX power (EIRP; the backend subtracts its configured antenna gain), \
                 region: EU868, max_eirp: absent, 16 dBm, 27 dBm on 869400000-869650000 Hz"
            ),
            "{}",
            line
        );
        Ok(())
    });
}
