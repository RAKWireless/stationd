//! `dntxed` follows the packet forwarder's `TX_ACK`.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, ensure};
use common::sim::UplinkSpec;
use common::udp_forwarder::TxAckPolicy;
use common::{Harness, Setup, msgs};

static H: LazyLock<Harness> = LazyLock::new(|| Harness::start(Setup::semtech_udp()));

const WAIT: Duration = Duration::from_secs(10);

fn policy(attempts: &[&str]) -> TxAckPolicy {
    TxAckPolicy {
        pattern: vec![attempts.iter().map(|s| s.to_string()).collect()],
        ..Default::default()
    }
}

#[test]
fn udp_dntxed_follows_tx_ack() {
    H.run(async |h| {
        let u = h.udp.as_ref().context("UDP fake")?;

        // RX1 refused, RX2 accepted: one dntxed, for RX2.
        u.set_tx_ack(policy(&["TOO_LATE", "NONE"]));
        let updf = h.uplink(UplinkSpec::default()).await?;
        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_a(&updf, diid, Some(1))).await?;
        let dntxed = h.lns.recv_diid("dntxed", diid, WAIT).await?;
        ensure!(dntxed["Freq"] == 869_525_000 && dntxed["DR"] == 0, "not RX2: {}", dntxed);
        h.lns.assert_none_diid("dntxed", diid, Duration::from_secs(1)).await?;

        // Both refused: no dntxed.
        u.set_tx_ack(policy(&["TOO_LATE", "TOO_LATE"]));
        let updf = h.uplink(UplinkSpec::default()).await?;
        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_a(&updf, diid, Some(1))).await?;
        h.logs
            .wait_for(&format!("Downlink not sent, diid: {},", diid), WAIT)
            .await?;
        h.lns.assert_none_diid("dntxed", diid, Duration::from_millis(1500)).await?;
        Ok(())
    });
}
