//! `gps` in the `version` features once Concentratord reports a GPS location.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, ensure};
use common::{Harness, Setup};

static H: LazyLock<Harness> = LazyLock::new(|| Harness::start(Setup::concentratord()));

const WAIT: Duration = Duration::from_secs(10);

#[test]
fn gps_advertised_after_stats_location() {
    H.run(async |h| {
        let c = h.concentratord.as_ref().context("Concentratord fake")?;
        h.lns.close().await?;
        let version = h.lns.wait_version(WAIT).await?;
        ensure!(version["features"] == "", "features before any GPS: {}", version["features"]);

        c.publish_stats_with_location(52.0, 4.3, 10.0);
        h.logs.wait_for("Backend reports GPS (location)", WAIT).await?;
        h.lns.close().await?;
        let version = h.lns.wait_version(WAIT).await?;
        ensure!(version["features"] == "gps", "features after a location: {}", version["features"]);
        Ok(())
    });
}
