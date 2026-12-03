//! The Semtech UDP backend has no way to take a channel plan, but the forwarder still uses
//! the plan's data rates and frequency range, so an invalid one is rejected there too: the
//! connection closes and nothing is forwarded until the LNS sends a valid plan.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::ensure;
use common::sim::UplinkSpec;
use common::{Harness, Setup, msgs};
use serde_json::json;

static H: LazyLock<Harness> = LazyLock::new(|| Harness::start(Setup::semtech_udp()));

const WAIT: Duration = Duration::from_secs(10);

const INVALID_RADIO: &str =
    "ERROR stationd::lns::websocket: router_config rejected: board 0, chan_multiSF_3: radio 2 is not 0 or 1";

#[test]
fn invalid_router_config_is_rejected_on_udp_backend() {
    H.run(async |h| {
        let before = h.lns.connections();
        let mut rc = msgs::eu868_router_config();
        rc["sx1301_conf"][0]["chan_multiSF_3"]["radio"] = json!(2);
        h.lns.set_router_config(Some(rc));
        h.lns.close().await?;
        h.logs.wait_for_more(INVALID_RADIO, 1, WAIT).await?;

        h.publish(UplinkSpec::default()).await?;
        h.lns.assert_none("updf", Duration::from_millis(500)).await?;

        // Back to the valid plan: the next connection forwards again. An uplink that
        // arrives before that connection has its plan is dropped, so try until one passes.
        h.lns.set_router_config(Some(msgs::eu868_router_config()));
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            h.publish(UplinkSpec::default()).await?;
            match h.lns.recv("updf", Duration::from_secs(1)).await {
                Ok(_) => break,
                Err(e) => ensure!(tokio::time::Instant::now() < deadline, "no updf: {:#}", e),
            }
        }
        let connections = h.lns.connections() - before;
        let rejected = h.logs.count(INVALID_RADIO) as u32;
        ensure!(
            rejected == connections - 1,
            "{} rejection lines for {} connections with the invalid plan",
            rejected,
            connections - 1
        );
        ensure!(h.logs.count("Handle text message error") == 0);
        Ok(())
    });
}
