//! A `router_config` the forwarder can't use, against a fake Concentratord: an invalid or
//! unparseable plan never reaches the backend, a plan the backend doesn't take installs
//! nothing, and either closes the connection, so that the forwarder reconnects and the LNS
//! sends its plan again. Each is logged once per connection.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chirpstack_api::gw;
use common::concentratord::{ConfigReply, Handle, Recorded};
use common::sim::UplinkSpec;
use common::{Harness, Setup, msgs};
use serde_json::{Value, json};

static H: LazyLock<Harness> = LazyLock::new(|| Harness::start(Setup::concentratord()));

const WAIT: Duration = Duration::from_secs(10);

const INVALID_RADIO: &str =
    "ERROR stationd::lns::websocket: router_config rejected: board 0, chan_multiSF_3: radio 2 is not 0 or 1";

fn fake(h: &Harness) -> Result<&Handle> {
    h.concentratord.as_ref().context("Concentratord fake")
}

/// The harness's EU868 plan with `edit` applied to its board.
fn eu868_board_edited(edit: impl FnOnce(&mut Value)) -> Value {
    let mut rc = msgs::eu868_router_config();
    edit(&mut rc["sx1301_conf"][0]);
    rc
}

fn invalid_radio_plan() -> Value {
    eu868_board_edited(|b| b["chan_multiSF_3"]["radio"] = json!(2))
}

fn fixture(name: &str) -> Result<Value> {
    let path = format!("{}/tests/fixtures/router_config/{}", env!("CARGO_MANIFEST_DIR"), name);
    let text = std::fs::read_to_string(&path).with_context(|| format!("read {}", path))?;
    Ok(serde_json::from_str(&text)?)
}

fn configurations_sent(c: &Handle) -> usize {
    c.commands()
        .iter()
        .filter(|r| matches!(r, Recorded::SetGatewayConfiguration(_)))
        .count()
}

/// The `SendDownlinkFrame` commands the fake received for frames carrying `diid`.
fn frames_for(c: &Handle, diid: i64) -> usize {
    c.commands()
        .iter()
        .filter(|r| match r {
            Recorded::SendDownlinkFrame { frame, .. } => {
                frame.items.first().and_then(|i| msgs::diid_from_phy(&i.phy_payload)) == Some(diid)
            }
            _ => false,
        })
        .count()
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) -> Result<()> {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !done() {
        ensure!(tokio::time::Instant::now() < deadline, "not within {:?}: {}", WAIT, what);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

/// Puts the valid plan back, waits until a connection has applied it, and returns how
/// many connections there were since `before`. The last one is the valid one, so the
/// others all got the plan the test set.
async fn restore_valid_plan(h: &Harness, before: u32) -> Result<u32> {
    let c = fake(h)?;
    let applied = c.applied();
    h.lns.set_router_config(Some(msgs::eu868_router_config()));
    tokio::task::block_in_place(|| c.wait_applied(applied + 1, WAIT))?;
    Ok(h.lns.connections() - before)
}

fn no_generic_error(h: &Harness) -> Result<()> {
    let n = h.logs.count("Handle text message error");
    ensure!(n == 0, "{} \"Handle text message error\" lines", n);
    Ok(())
}

#[test]
fn invalid_router_config_closes_connection_without_configuring_backend() {
    H.run(async |h| {
        let c = fake(h)?;
        let before = h.lns.connections();
        h.lns.set_router_config(Some(invalid_radio_plan()));
        h.lns.close().await?;
        wait_until("two connections with the invalid plan", || {
            h.logs.count(INVALID_RADIO) >= 2
        })
        .await?;

        ensure!(configurations_sent(c) == 0, "an invalid plan reached the backend");
        h.publish(UplinkSpec::default()).await?;
        h.lns.assert_none("updf", Duration::from_millis(500)).await?;

        let connections = restore_valid_plan(h, before).await?;
        let rejected = h.logs.count(INVALID_RADIO);
        ensure!(
            rejected as u32 == connections - 1,
            "{} rejection lines for {} connections with the invalid plan",
            rejected,
            connections - 1
        );
        let mentions = h.logs.count("radio 2 is not 0 or 1");
        ensure!(mentions == rejected, "the rejection is logged {} times, not once", mentions);
        no_generic_error(h)?;
        ensure!(configurations_sent(c) == 1, "only the valid plan reaches the backend");
        Ok(())
    });
}

#[test]
fn backend_apply_failure_closes_connection() {
    H.run(async |h| {
        let c = fake(h)?;
        let before = h.lns.connections();
        c.set_config_reply(ConfigReply::Drop);
        h.lns.close().await?;
        h.logs.wait_for_more("router_config not applied", 1, WAIT).await?;
        h.publish(UplinkSpec::default()).await?;
        h.lns.assert_none("updf", Duration::from_millis(500)).await?;

        // Answer again right after a failure is logged: the next attempt comes after the
        // reconnect interval, so no apply is cut short.
        let seen = h.logs.count("router_config not applied");
        h.logs.wait_for_more("router_config not applied", seen, WAIT).await?;
        c.set_config_reply(ConfigReply::Ok);
        let connections = restore_valid_plan(h, before).await?;

        let failures = h.logs.count("router_config not applied");
        ensure!(failures >= 2, "{} apply failures", failures);
        ensure!(
            failures as u32 == connections - 1,
            "{} \"router_config not applied\" lines for {} connections that failed",
            failures,
            connections - 1
        );
        let line = h.logs.wait_for("router_config not applied", WAIT).await?;
        ensure!(
            line.starts_with("ERROR stationd::lns::websocket: router_config not applied: backend error: SetGatewayConfiguration failed after 3 attempts"),
            "{}",
            line
        );
        // The backend's own lines stay, once per failed apply.
        for backend_line in [
            "Concentratord command failed (attempt 1/3)",
            "Concentratord command failed (attempt 2/3)",
            "Concentratord command failed (attempt 3/3)",
            "Failed to reconfigure concentratord",
        ] {
            let n = h.logs.count(backend_line);
            ensure!(n == failures, "{} lines \"{}\" for {} failures", n, backend_line, failures);
        }
        no_generic_error(h)?;

        h.uplink(UplinkSpec::default()).await?;
        Ok(())
    });
}

#[test]
fn two_board_plan_never_reaches_backend() {
    H.run(async |h| {
        let c = fake(h)?;
        let before = h.lns.connections();
        // How TTS and ChirpStack describe a gateway with two concentrators.
        let mut rc = msgs::eu868_router_config();
        let board = rc["sx1301_conf"][0].clone();
        rc["sx1301_conf"] = json!([board.clone(), board]);
        rc["hwspec"] = json!("sx1301/2");
        h.lns.set_router_config(Some(rc));
        h.lns.close().await?;
        let rejection =
            "ERROR stationd::lns::websocket: router_config rejected: hwspec sx1301/2 is not sx1301/1";
        wait_until("two rejected connections", || h.logs.count(rejection) >= 2).await?;
        ensure!(configurations_sent(c) == 0, "a two-board plan reached the backend");

        let connections = restore_valid_plan(h, before).await?;
        ensure!(h.logs.count(rejection) as u32 == connections - 1);
        no_generic_error(h)?;
        Ok(())
    });
}

#[test]
fn invalid_plan_change_drops_later_messages() {
    H.run(async |h| {
        let c = fake(h)?;
        let applied = c.applied();
        let updf = h.uplink(UplinkSpec::default()).await?;
        let diid = h.next_diid();
        // On a connection that runs the valid plan: an invalid plan, and right behind it a
        // downlink. The connection closes on the plan, so the downlink is never read.
        h.lns.send(&invalid_radio_plan()).await?;
        h.lns.send(&msgs::dnmsg_class_a(&updf, diid, Some(1))).await?;
        h.logs.wait_for(INVALID_RADIO, WAIT).await?;
        // The reconnection gets the valid plan from the fake LNS.
        tokio::task::block_in_place(|| c.wait_applied(applied + 1, WAIT))?;

        tokio::time::sleep(Duration::from_millis(500)).await;
        ensure!(frames_for(c, diid) == 0, "the downlink behind the invalid plan was sent");
        let dropped = h.logs.count("No router_config, dropping dnmsg");
        ensure!(dropped == 0, "the downlink behind the invalid plan was read");
        ensure!(h.logs.count(INVALID_RADIO) == 1);
        no_generic_error(h)?;
        Ok(())
    });
}

#[test]
fn valid_router_config_after_rejection_restores_forwarding() {
    H.run(async |h| {
        let c = fake(h)?;
        let before = h.lns.connections();
        h.lns.set_router_config(Some(invalid_radio_plan()));
        h.lns.close().await?;
        h.logs.wait_for(INVALID_RADIO, WAIT).await?;
        restore_valid_plan(h, before).await?;

        let updf = h.uplink(UplinkSpec::default()).await?;
        let diid = h.next_diid();
        h.lns.send(&msgs::dnmsg_class_a(&updf, diid, Some(1))).await?;
        wait_until("the downlink at the fake", || frames_for(c, diid) == 1).await?;
        Ok(())
    });
}

#[test]
fn unparseable_router_config_is_rejected() {
    H.run(async |h| {
        let c = fake(h)?;
        let before = h.lns.connections();
        h.lns
            .set_router_config(Some(eu868_board_edited(|b| b["chan_multiSF_0"]["radio"] = json!("x"))));
        h.lns.close().await?;
        let rejection = "ERROR stationd::lns::websocket: router_config rejected: cannot parse: invalid type: string \"x\", expected i64";
        wait_until("two rejected connections", || h.logs.count(rejection) >= 2).await?;
        ensure!(configurations_sent(c) == 0);

        let connections = restore_valid_plan(h, before).await?;
        ensure!(h.logs.count(rejection) as u32 == connections - 1);
        no_generic_error(h)?;
        Ok(())
    });
}

#[test]
fn chirpstack_router_config_is_applied() {
    H.run(async |h| {
        let c = fake(h)?;
        let applied = c.applied();
        h.lns.set_router_config(Some(fixture("chirpstack-eu868.json")?));
        h.lns.close().await?;
        tokio::task::block_in_place(|| c.wait_applied(applied + 1, WAIT))?;

        let sent = c.last_configuration().context("no configuration applied")?;
        ensure!(sent.channels.len() == 10, "{} channels", sent.channels.len());
        let fsk = sent
            .channels
            .iter()
            .find_map(|ch| match &ch.modulation_config {
                Some(gw::channel_configuration::ModulationConfig::FskModulationConfig(f)) => {
                    Some((ch.frequency, f.bandwidth, f.bitrate))
                }
                _ => None,
            })
            .context("no FSK channel")?;
        // ChirpStack sends `{"enable": true}` alone: radio 0, IF 0, the HAL's bandwidth and
        // LoRaWAN's FSK rate.
        ensure!(fsk == (867_500_000, 0, 50_000), "FSK channel {:?}", fsk);
        ensure!(configurations_sent(c) == 1);

        h.uplink(UplinkSpec::default()).await?;
        Ok(())
    });
}

#[test]
fn eu868_fixture_matches_harness_plan() -> Result<()> {
    let mut plan = msgs::eu868_router_config();
    plan.as_object_mut().context("an object")?.remove("MuxTime");
    ensure!(
        fixture("eu868.json")? == plan,
        "tests/fixtures/router_config/eu868.json differs from msgs::eu868_router_config()"
    );
    Ok(())
}
