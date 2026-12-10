//! The restart hold, against a fake Concentratord: from start and after each channel plan,
//! the forwarder sends Concentratord nothing until it sees it back or the hold runs out. A
//! downlink in the hold is refused, and a plan waits.
//!
//! The fake answers commands at once after a plan, and restarts for one only when a test
//! asks it to, so these tests see the hold itself rather than a real restart's silence.

mod common;

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use common::concentratord::Handle;
use common::{Harness, Setup, msgs};

const HOLD: Duration = Duration::from_secs(3);
const WAIT: Duration = Duration::from_secs(10);
/// A margin for the hold's 100 ms polling and the harness's own steps.
const SLACK: Duration = Duration::from_millis(300);
/// EU868's RX2 frequency.
const P: u32 = 869_525_000;

/// The harness, and how long it took to start: its first plan waits out the start hold.
static H: LazyLock<(Harness, Duration)> = LazyLock::new(|| {
    let t0 = Instant::now();
    let h = Harness::start(
        Setup::concentratord().tweak(|c| c.backend.concentratord.restart_hold = HOLD),
    );
    (h, t0.elapsed())
});

fn fake(h: &Harness) -> Result<&Handle> {
    h.concentratord.as_ref().context("Concentratord fake")
}

#[test]
fn first_plan_waits_out_the_start_hold() {
    let boot = H.1;
    H.0.run(async |_| {
        ensure!(
            boot >= HOLD,
            "started and configured in {:?}, inside the {:?} hold",
            boot,
            HOLD
        );
        Ok(())
    });
}

#[test]
fn downlink_in_the_hold_is_refused_and_sent_after_it() {
    H.0.run(async |h| {
        let c = fake(h)?;
        // The harness has just had the plan of a new connection applied, and the fake
        // doesn't restart for it, so the hold runs its full length from about now.
        let applied_at = Instant::now();

        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_c_immediate(diid, P)).await?;
        let line = h.logs.wait_for("Downlink not sent", WAIT).await?;
        ensure!(
            line.contains("restarting to apply the channel plan") && line.contains("nothing was sent"),
            "{}",
            line
        );
        h.lns.assert_none_diid("dntxed", diid, SLACK).await?;
        ensure!(c.downlinks().is_empty(), "the fake got {:?}", c.downlinks());

        tokio::time::sleep(HOLD.saturating_sub(applied_at.elapsed()) + SLACK).await;
        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_c_immediate(diid, P)).await?;
        h.lns.recv_diid("dntxed", diid, WAIT).await?;
        ensure!(c.downlinks().len() == 1, "the fake got {} downlinks", c.downlinks().len());
        Ok(())
    });
}

#[test]
fn second_plan_waits_out_the_hold() {
    H.0.run(async |h| {
        let c = fake(h)?;
        let applied_at = Instant::now();
        let applied = c.applied();
        let connections = h.lns.connections();

        h.lns.send(&msgs::eu868_router_config()).await?;
        h.logs.wait_for("Holding the channel plan", WAIT).await?;
        tokio::time::sleep(HOLD / 2).await;
        ensure!(c.applied() == applied, "the second plan went out inside the hold");

        tokio::task::block_in_place(|| c.wait_applied(applied + 1, WAIT))?;
        let waited = applied_at.elapsed();
        ensure!(
            waited + SLACK >= HOLD,
            "the second plan went out {:?} after the first, inside the {:?} hold",
            waited,
            HOLD
        );
        ensure!(
            h.lns.connections() == connections,
            "the held plan closed the connection"
        );
        Ok(())
    });
}

#[test]
fn hold_ends_when_concentratord_is_back() {
    H.0.run(async |h| {
        let c = fake(h)?;
        // The plan the harness had applied gets no restart from the fake: wait out its
        // hold, then have the fake restart for the next plan, as Concentratord does.
        tokio::time::sleep(HOLD + SLACK).await;
        c.set_restart_on_configuration(true);
        let applied = c.applied();
        let restarts = c.restarts();

        h.lns.send(&msgs::eu868_router_config()).await?;
        tokio::task::block_in_place(|| c.wait_applied(applied + 1, WAIT))?;
        let applied_at = Instant::now();
        h.logs.wait_for("restarted to apply the channel plan", WAIT).await?;

        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_c_immediate(diid, P)).await?;
        h.lns.recv_diid("dntxed", diid, WAIT).await?;
        let took = applied_at.elapsed();
        ensure!(
            took < HOLD,
            "the downlink went out {:?} after the plan: the hold ran out instead of ending",
            took
        );
        ensure!(c.restarts() == restarts + 1, "{} restarts", c.restarts() - restarts);
        Ok(())
    });
}
