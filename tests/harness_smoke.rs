//! The harness's basic round trip over the Concentratord backend and a plain LNS.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, ensure};
use chirpstack_api::gw::channel_configuration::ModulationConfig;
use common::sim::UplinkSpec;
use common::{Harness, Setup, msgs};

static H: LazyLock<Harness> = LazyLock::new(|| Harness::start(Setup::concentratord()));

#[test]
fn version_and_router_config_round_trip() {
    H.run(async |h| {
        let c = h.concentratord.as_ref().context("Concentratord fake")?;

        // Reconnect once more, to see the version message and the configuration it leads to.
        let applied = c.applied();
        h.lns.close().await?;
        let version = h.lns.wait_version(Duration::from_secs(10)).await?;
        let firmware = version["firmware"].as_str().unwrap_or_default();
        ensure!(
            firmware.starts_with("stationd v") && firmware.ends_with("(concentratord backend)"),
            "firmware is {:?}",
            firmware
        );

        tokio::task::block_in_place(|| c.wait_applied(applied + 1, Duration::from_secs(10)))?;
        let cfg = c.last_configuration().context("no configuration applied")?;
        ensure!(cfg.channels.len() == 10, "{} channels", cfg.channels.len());
        let mut freqs: Vec<u32> = cfg.channels.iter().map(|ch| ch.frequency).collect();
        freqs.sort();
        let mut expected = msgs::EU868_CHANNEL_FREQUENCIES.to_vec();
        expected.sort();
        ensure!(freqs == expected, "channel frequencies {:?}", freqs);
        let (mut multi_sf, mut lora_std, mut fsk) = (0, 0, 0);
        for ch in &cfg.channels {
            match &ch.modulation_config {
                Some(ModulationConfig::LoraModulationConfig(l)) if l.spreading_factors.len() > 1 => multi_sf += 1,
                Some(ModulationConfig::LoraModulationConfig(_)) => lora_std += 1,
                Some(ModulationConfig::FskModulationConfig(_)) => fsk += 1,
                None => {}
            }
        }
        ensure!(
            (multi_sf, lora_std, fsk) == (8, 1, 1),
            "multi-SF {}, LoRa standard {}, FSK {}",
            multi_sf,
            lora_std,
            fsk
        );

        let count_us = h.publish(UplinkSpec::default()).await?;
        let updf = h.lns.recv("updf", Duration::from_secs(5)).await?;
        let xtime = updf.pointer("/upinfo/xtime").and_then(|v| v.as_i64()).context("xtime")?;
        ensure!(
            xtime & 0xFFFF_FFFF == count_us as i64,
            "xtime {:#x} does not carry count_us {:#x}",
            xtime,
            count_us
        );
        Ok(())
    });
}
