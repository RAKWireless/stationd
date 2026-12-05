//! Every downlink carries the region's EIRP for its own frequency as `powe`, against a
//! fake Semtech UDP packet forwarder: 16 dBm in EU868, and 27 dBm on 869.4-869.65 MHz.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, ensure};
use common::sim::UplinkSpec;
use common::udp_forwarder::TxAckPolicy;
use common::{Harness, Setup, msgs};

static H: LazyLock<Harness> = LazyLock::new(|| {
    Harness::start(Setup::semtech_udp().router_config(msgs::eu868_without_max_eirp))
});

const WAIT: Duration = Duration::from_secs(10);
/// A band L frequency, and EU868's RX2 frequency in band P.
const L: u32 = 867_100_000;
const P: u32 = 869_525_000;

#[test]
fn udp_windows_carry_the_power_of_their_frequency() {
    H.run(async |h| {
        let u = h.udp.as_ref().context("UDP fake")?;
        // RX1 refused, so the RX2 attempt is sent too.
        u.set_tx_ack(TxAckPolicy {
            pattern: vec![vec!["TOO_LATE".to_string(), "NONE".to_string()]],
            ..Default::default()
        });
        let updf = h.uplink(UplinkSpec::default()).await?;
        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_dr0(&updf, diid, L, P)).await?;
        let dntxed = h.lns.recv_diid("dntxed", diid, WAIT).await?;
        ensure!(dntxed["Freq"] == P, "not RX2: {}", dntxed);

        let sent: Vec<(u32, u64)> = u
            .pull_resps()
            .into_iter()
            .filter(|r| msgs::diid_from_phy(&r.phy_payload) == Some(diid))
            .map(|r| {
                let freq = (r.txpk["freq"].as_f64().unwrap_or(0.0) * 1e6).round() as u32;
                (freq, r.txpk["powe"].as_u64().unwrap_or(u64::MAX))
            })
            .collect();
        ensure!(sent == vec![(L, 16), (P, 27)], "PULL_RESPs (freq, powe): {:?}", sent);
        Ok(())
    });
}
