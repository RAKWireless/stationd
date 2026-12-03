//! The 32-bit counter wraps inside one session: the fake restarts, after applying the
//! forwarder's channel plan, 3 s before the wrap.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use common::sim::UplinkSpec;
use common::{Harness, Setup};
use serde_json::Value;

static H: LazyLock<Harness> = LazyLock::new(|| {
    Harness::start(
        Setup::concentratord()
            .restart_on_configuration(true)
            .restart_start_count_us(0xFFFF_FFFF - 3_000_000),
    )
});

fn xtime(updf: &Value) -> Result<i64> {
    updf.pointer("/upinfo/xtime").and_then(|v| v.as_i64()).context("xtime")
}

#[test]
fn xtime_crosses_wrap_in_one_session() {
    H.run(async |h| {
        let first = h.uplink(UplinkSpec::default()).await?;
        tokio::time::sleep(Duration::from_millis(3_500)).await;
        let second = h.uplink(UplinkSpec::default()).await?;
        let (a, b) = (xtime(&first)?, xtime(&second)?);
        ensure!(a >> 48 == b >> 48, "the session changed: {:#x} then {:#x}", a, b);
        ensure!(a & (1 << 32) == 0, "the first uplink {:#x} came after the wrap", a);
        ensure!(b > a, "xtime went back: {:#x} then {:#x}", a, b);
        ensure!(b & (1 << 32) != 0, "the second xtime {:#x} has not crossed 2^32", b);
        ensure!(h.logs.count("counter reset detected") == 0, "the wrap was taken for a reset");
        Ok(())
    });
}
