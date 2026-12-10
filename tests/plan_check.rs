//! The forwarder checks the channel plan Concentratord reports in its stats against the
//! one it applied. Behind Gateway Mesh it can't see Concentratord restart, so a restart
//! that brings Concentratord back on its own plan shows only there; the forwarder then
//! reconnects to the LNS, which sends the plan again.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use common::concentratord::Handle;
use common::{Harness, Setup};

static H: LazyLock<Harness> = LazyLock::new(|| Harness::start(Setup::concentratord()));

/// After a plan, stats don't count for the forwarder's restart window (12 s): those sent
/// before the restart that applies it still carry the plan before.
const AFTER_WINDOW: Duration = Duration::from_millis(12_500);
const WAIT: Duration = Duration::from_secs(10);

fn fake(h: &Harness) -> Result<&Handle> {
    h.concentratord.as_ref().context("Concentratord fake")
}

fn applied_version(c: &Handle) -> Result<String> {
    let version = c.last_configuration().context("no plan applied")?.version;
    ensure!(version.starts_with("stationd-"), "the plan's version is {:?}", version);
    Ok(version)
}

#[test]
fn stats_confirm_the_plan() {
    H.run(async |h| {
        let c = fake(h)?;
        let version = applied_version(c)?;
        tokio::time::sleep(AFTER_WINDOW).await;
        c.publish_stats();
        let line = format!("Concentratord runs the channel plan stationd applied, version: {}", version);
        h.logs.wait_for(&line, WAIT).await?;
        Ok(())
    });
}

#[test]
fn lost_plan_is_applied_again() {
    H.run(async |h| {
        let c = fake(h)?;
        let version = applied_version(c)?;
        tokio::time::sleep(AFTER_WINDOW).await;
        let connections = h.lns.connections();
        let applied = c.applied();

        c.forget_configuration();
        c.publish_stats();
        h.logs
            .wait_for("reconnecting to the LNS to apply the plan again", WAIT)
            .await?;
        tokio::task::block_in_place(|| c.wait_applied(applied + 1, WAIT))?;
        ensure!(
            applied_version(c)? == version,
            "the plan applied again has another version"
        );
        ensure!(
            h.lns.connections() == connections + 1,
            "{} new LNS connections",
            h.lns.connections() - connections
        );
        Ok(())
    });
}
