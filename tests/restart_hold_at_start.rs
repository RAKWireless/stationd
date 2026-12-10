//! The restart hold at start, against a fake Concentratord that finishes a restart just
//! after the forwarder has started: the restart for a plan an earlier stationd sent just
//! before it stopped. The forwarder takes it as the restart its start hold waits for, so it
//! keeps its LNS connection and sends its plan once Concentratord is back.

mod common;

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::ensure;
use common::{Harness, Setup};

const HOLD: Duration = Duration::from_secs(3);

/// The harness, how long it took to start, and how many LNS connections it had opened a
/// second after it started.
static H: LazyLock<(Harness, Duration, u32)> = LazyLock::new(|| {
    let t0 = Instant::now();
    let h = Harness::start(
        Setup::concentratord()
            .restart_at_start(true)
            .tweak(|c| c.backend.concentratord.restart_hold = HOLD),
    );
    let boot = t0.elapsed();
    // A connection closed for the restart is reopened 100 ms later.
    std::thread::sleep(Duration::from_secs(1));
    let connections = h.lns.connections();
    (h, boot, connections)
});

#[test]
fn restart_in_the_start_hold_keeps_the_connection() {
    let (_, boot, connections) = (&H.0, H.1, H.2);
    H.0.run(async |_| {
        ensure!(
            connections == 1,
            "{} LNS connections: the restart the start hold waited for was taken as unexpected",
            connections
        );
        ensure!(
            boot < HOLD,
            "started and configured in {:?}: the plan waited out the {:?} hold instead of going once Concentratord was back",
            boot,
            HOLD
        );
        Ok(())
    });
}
