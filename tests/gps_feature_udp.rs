//! `gps` in the `version` features once the packet forwarder sends a `stat` location.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, ensure};
use common::{Harness, Setup};

static H: LazyLock<Harness> = LazyLock::new(|| Harness::start(Setup::semtech_udp()));

const WAIT: Duration = Duration::from_secs(10);

#[test]
fn gps_advertised_after_udp_stat_location() {
    H.run(async |h| {
        let u = h.udp.as_ref().context("UDP fake")?;
        h.lns.close().await?;
        let version = h.lns.wait_version(WAIT).await?;
        ensure!(version["features"] == "", "features before any GPS: {}", version["features"]);

        // A stat without coordinates doesn't count.
        u.push_stat(None).await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        ensure!(h.logs.count("Backend reports GPS") == 0);

        u.push_stat(Some((52.0, 4.3, 10.0))).await?;
        h.logs.wait_for("Backend reports GPS (location)", WAIT).await?;
        h.lns.close().await?;
        let version = h.lns.wait_version(WAIT).await?;
        ensure!(version["features"] == "gps", "features after a location: {}", version["features"]);
        Ok(())
    });
}
