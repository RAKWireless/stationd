//! The harness with a fake Concentratord that restarts after every configuration, as the
//! real one does to apply it.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, ensure};
use common::sim::UplinkSpec;
use common::{Harness, Setup};

static H: LazyLock<Harness> =
    LazyLock::new(|| Harness::start(Setup::concentratord().restart_on_configuration(true)));

#[test]
fn restart_follows_each_configuration() {
    H.run(async |h| {
        let c = h.concentratord.as_ref().context("Concentratord fake")?;
        let restarts = c.restarts();

        h.reset().await?;
        ensure!(
            c.restarts() == restarts + 1,
            "{} restarts for one configuration",
            c.restarts() - restarts
        );
        let channels = c.last_configuration().map(|cfg| cfg.channels.len());
        ensure!(channels == Some(10), "the restart kept {:?} channels", channels);

        let count_us = h.publish(UplinkSpec::default()).await?;
        let updf = h.lns.recv("updf", Duration::from_secs(5)).await?;
        let xtime = updf.pointer("/upinfo/xtime").and_then(|v| v.as_i64()).context("xtime")?;
        ensure!(xtime & 0xFFFF_FFFF == count_us as i64);
        Ok(())
    });
}
