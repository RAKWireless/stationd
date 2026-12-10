//! Frames the radio hears that aren't uplinks, such as a nearby gateway's downlinks and
//! join accepts, over the Concentratord backend with the context cache on: dropped with a
//! debug line, never sent to the LNS, cached or logged as an error.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, ensure};
use common::sim::{UplinkSpec, unconfirmed_data_up};
use common::{Harness, Setup};

static H: LazyLock<Harness> = LazyLock::new(|| {
    Harness::start(Setup::concentratord().tweak(|c| c.backend.concentratord.context_caching = true))
});

const WAIT: Duration = Duration::from_secs(5);

/// A frame with the MHDR `mhdr` and a data frame's layout behind it.
fn frame(mhdr: u8, dev_addr: u32) -> UplinkSpec {
    let mut phy_payload = unconfirmed_data_up(dev_addr, 1, &[1, 2, 3]);
    phy_payload[0] = mhdr;
    UplinkSpec {
        phy_payload,
        ..Default::default()
    }
}

#[test]
fn overheard_downlinks_are_dropped_quietly() {
    H.run(async |h| {
        let overheard = [
            (0x20, "Not forwarding a join accept (MType 1)"),
            (0x60, "Not forwarding an unconfirmed downlink (MType 3)"),
            (0xA0, "Not forwarding a confirmed downlink (MType 5)"),
        ];
        for (mhdr, line) in overheard {
            h.publish(frame(mhdr, 0x2601_0BAD)).await?;
            h.logs.wait_for(line, WAIT).await?;
        }
        // A real uplink after them: the fake's event socket keeps the order, so by the time
        // its updf arrives the others have been handled.
        h.publish(frame(0x40, 0x2601_600D)).await?;
        let updf = h.lns.recv("updf", WAIT).await?;
        let dev_addr = updf["DevAddr"].as_i64().context("DevAddr")?;
        ensure!(
            dev_addr == 0x2601_600D,
            "the first updf is for {:08x}",
            dev_addr
        );

        let noisy: Vec<String> = h
            .logs
            .lines()
            .into_iter()
            .filter(|l| l.starts_with("ERROR") || l.starts_with("WARN"))
            .collect();
        ensure!(noisy.is_empty(), "errors or warnings: {:?}", noisy);
        ensure!(
            h.logs.count("Received uplink frame") == 1,
            "{} frames logged as received uplinks",
            h.logs.count("Received uplink frame")
        );
        ensure!(
            h.logs.count("Cached uplink context") == 1,
            "{} contexts cached for one uplink",
            h.logs.count("Cached uplink context")
        );
        Ok(())
    });
}
