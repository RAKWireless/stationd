//! Load test utility for stationd.
//!
//! Simulates both sides simultaneously: a fake backend (Concentratord ZMQ or Semtech UDP)
//! injecting uplinks, and a fake LNS (WebSocket server) receiving them and optionally
//! sending downlinks back. Measures throughput, latency and message loss, and checks every
//! `dntxed` against what the fake backend actually acknowledged.
//!
//! ```text
//! [Load Tester]                    [stationd]                  [Load Tester]
//!  Fake Backend  ──uplinks──►  Backend ──► LNS client  ──►   Fake LNS Server
//!  (ZMQ or UDP)  ◄──downlinks──         ◄── WebSocket ◄──   (WebSocket server)
//! ```
//!
//! Usage:
//!   cargo run --example load_test -- --rate 10 --duration 30
//!
//! Generate a matching stationd config:
//!   cargo run --example load_test -- --generate-config > /tmp/lt.toml
//!   cargo run -- -c /tmp/lt.toml
//!
//! `--backend none` runs only the fake LNS, for use with `fake_concentratord` or a real
//! backend. The other options (TLS, acknowledgement patterns, `TX_ACK` behaviour, restarts)
//! are listed by `--help` and in examples/README.md.

#[allow(dead_code)]
#[path = "../tests/common/sim.rs"]
mod sim;

#[allow(dead_code)]
#[path = "../tests/common/msgs.rs"]
mod msgs;

#[allow(dead_code)]
#[path = "../tests/common/report.rs"]
mod report;

#[allow(dead_code)]
#[path = "../tests/common/tls.rs"]
mod tls;

#[allow(dead_code)]
#[path = "../tests/common/concentratord.rs"]
mod concentratord;

#[allow(dead_code)]
#[path = "../tests/common/udp_forwarder.rs"]
mod udp_forwarder;

#[allow(dead_code)]
#[path = "../tests/common/lns.rs"]
mod lns;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chirpstack_api::gw;
use clap::Parser;
use serde_json::{Value, json};

const EU868_FREQS: [u32; 8] = [
    868_100_000,
    868_300_000,
    868_500_000,
    867_100_000,
    867_300_000,
    867_500_000,
    867_700_000,
    867_900_000,
];

fn parse_u32(s: &str) -> Result<u32, String> {
    let parsed = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(&hex.replace('_', ""), 16),
        None => s.replace('_', "").parse(),
    };
    parsed.map_err(|e| format!("{}: {}", s, e))
}

fn parse_ratio(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|e| format!("{}: {}", s, e))?;
    if (0.0..=1.0).contains(&v) {
        Ok(v)
    } else {
        Err(format!("{} is not within 0..=1", s))
    }
}

#[derive(Parser, Clone)]
#[command(name = "load_test", about = "Load test utility for stationd")]
struct Args {
    /// Uplinks per second
    #[arg(long, default_value = "10")]
    rate: u64,

    /// Test duration in seconds
    #[arg(long, default_value = "60")]
    duration: u64,

    /// Backend type: concentratord, semtech_udp, or none (fake LNS only)
    #[arg(long, default_value = "concentratord")]
    backend: String,

    /// Fake LNS WebSocket listen address
    #[arg(long, default_value = "0.0.0.0:8887")]
    lns_bind: String,

    /// 16-char hex gateway EUI
    #[arg(long, default_value = "0016c001f156d7e5")]
    gateway_id: String,

    /// Fraction of uplinks triggering a downlink response
    #[arg(long, default_value = "0.1")]
    downlink_ratio: f64,

    /// ZMQ event socket bind address (concentratord backend)
    #[arg(long, default_value = "ipc:///tmp/lt_event")]
    zmq_event_bind: String,

    /// ZMQ command socket bind address (concentratord backend)
    #[arg(long, default_value = "ipc:///tmp/lt_command")]
    zmq_command_bind: String,

    /// Semtech UDP target address
    #[arg(long, default_value = "127.0.0.1:1700")]
    udp_target: String,

    /// Print a matching stationd TOML config and exit
    #[arg(long)]
    generate_config: bool,

    /// Start of the time-based uplink counter (count_us or tmst), decimal or 0x hex
    #[arg(long, default_value = "0", value_parser = parse_u32)]
    start_count_us: u32,

    /// Restart the fake backend once, this many seconds into the test (0: never)
    #[arg(long, default_value_t = 0)]
    restart_after: u64,

    /// Serve wss:// with this PEM certificate (needs --lns-tls-key)
    #[arg(long)]
    lns_tls_cert: Option<PathBuf>,

    /// PEM key for --lns-tls-cert
    #[arg(long)]
    lns_tls_key: Option<PathBuf>,

    /// Require a client certificate verified against this PEM CA
    #[arg(long)]
    lns_client_ca: Option<PathBuf>,

    /// Per-downlink acknowledgements, round robin: ';' separates downlinks, ',' items
    /// (ZMQ) or attempts (UDP), e.g. "OK;TOO_LATE,OK"
    #[arg(long, default_value = "OK")]
    ack_pattern: String,

    /// UDP: add this warn string to successful TX_ACKs
    #[arg(long)]
    tx_ack_warn: Option<String>,

    /// UDP: delay before each TX_ACK, in milliseconds
    #[arg(long, default_value_t = 0)]
    tx_ack_delay_ms: u64,

    /// UDP: share of TX_ACKs never sent, within 0..=1
    #[arg(long, default_value = "0", value_parser = parse_ratio)]
    tx_ack_drop_ratio: f64,

    /// UDP: send each TX_ACK again after this many milliseconds
    #[arg(long)]
    tx_ack_duplicate_after_ms: Option<u64>,

    /// ZMQ: delay before each SendDownlinkFrame reply, in milliseconds
    #[arg(long, default_value_t = 0)]
    response_delay_ms: u64,
}

#[derive(Default)]
struct Metrics {
    uplinks_sent: u64,
    uplinks_received: u64,
    dnmsg_sent: u64,
    connections: u64,
    dntxed: BTreeSet<i64>,
    latencies: Vec<Duration>,
    sent_at: HashMap<u32, Instant>,
    test_start: Option<Instant>,
}

enum Backend {
    Zmq(Arc<concentratord::Handle>),
    Udp(Arc<udp_forwarder::Handle>),
    None,
}

fn build_uplink_payload(seq: u32) -> Vec<u8> {
    // FCnt is the low 16 bits of seq and FRMPayload all of it, so latency can be measured
    // per uplink.
    sim::unconfirmed_data_up(msgs::DEV_ADDR, seq as u16, &seq.to_be_bytes())
}

fn uplink_spec(seq: u32) -> sim::UplinkSpec {
    sim::UplinkSpec {
        frequency: EU868_FREQS[(seq as usize) % EU868_FREQS.len()],
        sf: 7,
        bw: 125_000,
        phy_payload: build_uplink_payload(seq),
    }
}

fn generate_config(args: &Args) {
    let backend = if args.backend == "semtech_udp" {
        "semtech_udp"
    } else {
        "concentratord"
    };

    let lns_host = if args.lns_bind.starts_with("0.0.0.0") {
        args.lns_bind.replacen("0.0.0.0", "127.0.0.1", 1)
    } else {
        args.lns_bind.clone()
    };

    // TLS paths are relative to the repository root, where `cargo run` starts.
    let (scheme, tls) = match (&args.lns_tls_cert, &args.lns_client_ca) {
        (Some(_), Some(_)) => (
            "wss",
            "  ca_cert = \"tests/fixtures/pki/ca.pem\"\n  tls_cert = \"tests/fixtures/pki/client.pem\"\n  tls_key = \"tests/fixtures/pki/client.key.pkcs8.pem\"\n",
        ),
        (Some(_), None) => ("wss", "  ca_cert = \"tests/fixtures/pki/ca.pem\"\n"),
        _ => ("ws", ""),
    };

    println!(
        r#"# Auto-generated config for use with the load test utility.
# Generated by: cargo run --example load_test -- --generate-config

[logging]
  level = "warn"

[backend]
  enabled = "{backend}"
  gateway_id = "{gateway_id}"

  [backend.concentratord]
    event_url = "{event_url}"
    command_url = "{command_url}"

  [backend.semtech_udp]
    bind = "{udp_bind}"

[lns]
  server = "{scheme}://{lns_host}"
  reconnect_interval = "1s"
{tls}
[cups]
  enabled = false
"#,
        backend = backend,
        gateway_id = args.gateway_id,
        event_url = args.zmq_event_bind,
        command_url = args.zmq_command_bind,
        udp_bind = args.udp_target,
        scheme = scheme,
        lns_host = lns_host,
        tls = tls,
    );
}

/// The statuses each downlink gets in turn on the ZMQ backend.
fn zmq_ack_policy(pattern: &[Vec<String>]) -> Result<concentratord::AckPolicy> {
    let lists = pattern
        .iter()
        .map(|items| sim::parse_statuses(&items.join(",")))
        .collect::<Result<Vec<_>>>()?;
    Ok(concentratord::AckPolicy::Cycle(lists))
}

fn udp_tx_ack_policy(args: &Args, pattern: Vec<Vec<String>>) -> Result<udp_forwarder::TxAckPolicy> {
    udp_forwarder::TxAckPolicy::new(
        pattern,
        args.tx_ack_warn.clone(),
        Duration::from_millis(args.tx_ack_delay_ms),
        args.tx_ack_drop_ratio,
        args.tx_ack_duplicate_after_ms.map(Duration::from_millis),
    )
}

async fn start_backend(args: &Args, pattern: Vec<Vec<String>>) -> Result<Backend> {
    match args.backend.as_str() {
        "concentratord" => {
            println!("ZMQ event bind:  {}", args.zmq_event_bind);
            println!("ZMQ command bind: {}", args.zmq_command_bind);
            let handle = concentratord::Handle::spawn(concentratord::Options {
                gateway_id: args.gateway_id.clone(),
                event_bind: args.zmq_event_bind.clone(),
                command_bind: args.zmq_command_bind.clone(),
                start_count_us: args.start_count_us,
                ack: zmq_ack_policy(&pattern)?,
                response_delay: Duration::from_millis(args.response_delay_ms),
                restart_start_count_us: args.start_count_us,
                ..Default::default()
            })?;
            Ok(Backend::Zmq(Arc::new(handle)))
        }
        "semtech_udp" => {
            println!("UDP target:      {}", args.udp_target);
            let handle = udp_forwarder::Handle::spawn(udp_forwarder::Options {
                gateway_id: args.gateway_id.clone(),
                target: args.udp_target.parse().context("invalid --udp-target")?,
                start_count_us: args.start_count_us,
                pull_interval: Duration::from_secs(5),
                tx_ack: udp_tx_ack_policy(args, pattern)?,
            })
            .await?;
            if let Some(addr) = handle.local_addr() {
                println!("UDP local addr:  {}", addr);
            }
            Ok(Backend::Udp(Arc::new(handle)))
        }
        "none" => Ok(Backend::None),
        other => anyhow::bail!("Unknown backend: {}. Use concentratord, semtech_udp or none.", other),
    }
}

async fn publish(backend: &Backend, spec: sim::UplinkSpec) -> Result<()> {
    match backend {
        Backend::Zmq(h) => {
            h.publish_uplink(spec);
            Ok(())
        }
        Backend::Udp(h) => h.push_uplink(spec).await.map(|_| ()),
        Backend::None => Ok(()),
    }
}

async fn uplink_generator(backend: Arc<Backend>, metrics: Arc<Mutex<Metrics>>, rate: u64, test_end: Instant) {
    let interval = if rate > 0 {
        Duration::from_secs_f64(1.0 / rate as f64)
    } else {
        Duration::from_secs(1)
    };
    let mut ticker = tokio::time::interval(interval);
    let mut seq: u32 = 0;
    while Instant::now() < test_end {
        ticker.tick().await;
        seq += 1;
        if publish(&backend, uplink_spec(seq)).await.is_ok() {
            let mut m = metrics.lock().unwrap();
            m.uplinks_sent += 1;
            m.sent_at.insert(seq, Instant::now());
        }
    }
}

async fn progress_reporter(metrics: Arc<Mutex<Metrics>>) {
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    interval.tick().await; // skip first immediate tick
    loop {
        interval.tick().await;
        let m = metrics.lock().unwrap();
        let Some(start) = m.test_start else { continue };
        let elapsed = start.elapsed().as_secs();
        let pct = if m.uplinks_sent > 0 {
            (m.uplinks_received as f64 / m.uplinks_sent as f64) * 100.0
        } else {
            0.0
        };
        let throughput = if elapsed > 0 {
            m.uplinks_received as f64 / elapsed as f64
        } else {
            0.0
        };
        println!(
            "[{:>3}s] uplinks: {}/{} ({:.1}%) | dnmsg: {} | dntxed: {} | throughput: {:.1} msg/s",
            elapsed,
            m.uplinks_received,
            m.uplinks_sent,
            pct,
            m.dnmsg_sent,
            m.dntxed.len(),
            throughput,
        );
    }
}

/// The LNS side of the test: count uplinks, answer some with downlinks, count `dntxed`,
/// answer timesync.
async fn lns_policy(lns: &lns::FakeLns, metrics: &Mutex<Metrics>, downlink_ratio: f64, until: Instant) {
    let downlink_every = if downlink_ratio > 0.0 {
        (1.0 / downlink_ratio).round() as u64
    } else {
        0
    };
    let mut uplink_count: u64 = 0;
    let mut diid: i64 = 0;

    while Instant::now() < until {
        let Some(msg) = lns.next(Duration::from_millis(200)).await else {
            continue;
        };
        match msg.get("msgtype").and_then(|v| v.as_str()).unwrap_or("") {
            "version" => {
                let mut m = metrics.lock().unwrap();
                m.connections += 1;
                println!("[LNS] stationd reconnected (connection {})", m.connections);
            }
            "updf" => {
                uplink_count += 1;
                {
                    let mut m = metrics.lock().unwrap();
                    m.uplinks_received += 1;
                    if let Some(frm) = msg.get("FRMPayload").and_then(|v| v.as_str())
                        && let Ok(bytes) = hex::decode(frm)
                        && let Ok(seq) = <[u8; 4]>::try_from(bytes.as_slice())
                        && let Some(sent_at) = m.sent_at.remove(&u32::from_be_bytes(seq))
                    {
                        m.latencies.push(sent_at.elapsed());
                    }
                }
                if downlink_every > 0 && uplink_count % downlink_every == 0 {
                    diid += 1;
                    if lns.send(&msgs::dnmsg_class_a(&msg, diid, Some(1))).await.is_ok() {
                        metrics.lock().unwrap().dnmsg_sent += 1;
                    }
                }
            }
            "dntxed" => {
                if let Some(d) = msgs::diid_of(&msg) {
                    metrics.lock().unwrap().dntxed.insert(d);
                }
            }
            "timesync" => {
                let txtime = msg.get("txtime").and_then(|v| v.as_i64()).unwrap_or(0);
                let _ = lns
                    .send(&json!({ "msgtype": "timesync", "txtime": txtime }))
                    .await;
            }
            _ => {}
        }
    }
}

/// What the fake backend did with the downlinks: how many distinct ones it received, and
/// which `diid`s it acknowledged as sent.
fn backend_downlinks(backend: &Backend) -> Option<(usize, BTreeSet<i64>)> {
    match backend {
        Backend::Zmq(h) => {
            let mut received = BTreeSet::new();
            let mut acked = BTreeSet::new();
            for (frame, _, statuses) in h.downlinks() {
                let Some(diid) = frame.items.first().and_then(|i| msgs::diid_from_phy(&i.phy_payload)) else {
                    continue;
                };
                received.insert(diid);
                if statuses.contains(&gw::TxAckStatus::Ok) {
                    acked.insert(diid);
                }
            }
            Some((received.len(), acked))
        }
        Backend::Udp(h) => {
            let mut received = BTreeSet::new();
            let mut acked = BTreeSet::new();
            for resp in h.pull_resps() {
                let Some(diid) = msgs::diid_from_phy(&resp.phy_payload) else {
                    continue;
                };
                received.insert(diid);
                let sent_ok = resp.tx_ack_sent.as_deref().is_some_and(|json| {
                    serde_json::from_str::<Value>(json)
                        .ok()
                        .and_then(|v| v.get("txpk_ack").cloned())
                        .is_some_and(|ack| ack.get("error").is_none_or(|e| e == "NONE"))
                });
                if sent_ok {
                    acked.insert(diid);
                }
            }
            Some((received.len(), acked))
        }
        Backend::None => None,
    }
}

fn print_report(args: &Args, m: &mut Metrics, downlinks: Option<(usize, BTreeSet<i64>)>) {
    let elapsed = m
        .test_start
        .map(|s| s.elapsed().as_secs_f64())
        .unwrap_or(args.duration as f64);
    let lost = m.uplinks_sent.saturating_sub(m.uplinks_received);
    let loss_pct = if m.uplinks_sent > 0 {
        (lost as f64 / m.uplinks_sent as f64) * 100.0
    } else {
        0.0
    };
    let throughput = if elapsed > 0.0 {
        m.uplinks_received as f64 / elapsed
    } else {
        0.0
    };

    m.latencies.sort();
    let (p50, p95, p99, max) = if !m.latencies.is_empty() {
        let p = |pct: f64| {
            let idx = ((pct / 100.0) * (m.latencies.len() - 1) as f64).round() as usize;
            m.latencies[idx]
        };
        (p(50.0), p(95.0), p(99.0), *m.latencies.last().unwrap())
    } else {
        (Duration::ZERO, Duration::ZERO, Duration::ZERO, Duration::ZERO)
    };
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;

    println!();
    println!("=== Load Test Report ===");
    println!("Duration:            {:.1}s", elapsed);
    println!("Backend:             {}", args.backend);
    println!("Rate (configured):   {} msg/s", args.rate);
    println!();
    println!("--- Uplinks ---");
    println!("  Sent:              {}", m.uplinks_sent);
    println!("  Received:          {}", m.uplinks_received);
    println!("  Lost:              {} ({:.2}%)", lost, loss_pct);
    println!("  Throughput:        {:.2} msg/s", throughput);
    println!();
    println!("--- Downlinks ---");
    println!("  dnmsg sent:                     {}", m.dnmsg_sent);
    match &downlinks {
        Some((received, acked)) => {
            let r = report::reconcile(acked, &m.dntxed);
            println!("  Received by fake backend:       {}", received);
            println!("  Acked OK by fake backend:       {}", acked.len());
            println!("  dntxed received:                {}", m.dntxed.len());
            println!(
                "  dntxed without an OK ack:       {:<6} diids: {:?}",
                r.dntxed_without_ok.len(),
                r.dntxed_without_ok
            );
            println!(
                "  OK acks without dntxed:         {:<6} diids: {:?}",
                r.ok_without_dntxed.len(),
                r.ok_without_dntxed
            );
        }
        None => {
            println!("  Acked OK by fake backend:       n/a (no fake backend)");
            println!("  dntxed received:                {}", m.dntxed.len());
        }
    }
    println!();
    println!("--- Latency (end-to-end uplink) ---");
    println!("  Samples:           {}", m.latencies.len());
    println!("  p50:               {:.2} ms", ms(p50));
    println!("  p95:               {:.2} ms", ms(p95));
    println!("  p99:               {:.2} ms", ms(p99));
    println!("  Max:               {:.2} ms", ms(max));
    println!("========================");
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    if args.generate_config {
        generate_config(&args);
        return Ok(());
    }

    let tls = match (&args.lns_tls_cert, &args.lns_tls_key) {
        (Some(cert), Some(key)) => Some(tls::Tls {
            cert: cert.clone(),
            key: key.clone(),
            client_ca: args.lns_client_ca.clone(),
        }),
        (None, None) if args.lns_client_ca.is_none() => None,
        _ => anyhow::bail!("--lns-tls-cert and --lns-tls-key go together, and --lns-client-ca needs both"),
    };
    let pattern = sim::parse_ack_pattern(&args.ack_pattern)?;

    println!("=== stationd Load Test ===");
    println!("Backend:         {}", args.backend);
    println!("Rate:            {} msg/s", args.rate);
    println!("Duration:        {}s", args.duration);
    println!("LNS bind:        {}", args.lns_bind);
    println!("Gateway ID:      {}", args.gateway_id);
    println!("Downlink ratio:  {}", args.downlink_ratio);
    println!("Ack pattern:     {}", args.ack_pattern);

    let lns = lns::FakeLns::start(lns::Options {
        bind: Some(args.lns_bind.parse().context("invalid --lns-bind")?),
        tls,
        router_config: Some(msgs::eu868_router_config()),
    })
    .await?;
    println!("Fake LNS listening on {}", lns.server_uri());

    let backend = Arc::new(start_backend(&args, pattern).await?);
    let metrics = Arc::new(Mutex::new(Metrics::default()));

    println!();
    println!("Waiting for stationd to connect...");
    println!("Start it with a matching config, e.g.:");
    println!("  cargo run --example load_test -- --generate-config > /tmp/lt.toml");
    println!("  cargo run -- -c /tmp/lt.toml");
    println!();

    let version = lns
        .wait_version(Duration::from_secs(300))
        .await
        .context("stationd did not connect within 5 minutes")?;
    println!(
        "[LNS] stationd connected, firmware: {}",
        version.get("firmware").and_then(|v| v.as_str()).unwrap_or("unknown")
    );
    metrics.lock().unwrap().connections = 1;

    match &*backend {
        Backend::Zmq(h) => {
            // stationd may be connected to another backend (fake_concentratord, say), so a
            // missing subscriber is not fatal: the uplinks are published regardless.
            let h = h.clone();
            if tokio::task::spawn_blocking(move || h.wait_subscriber(Duration::from_secs(5))).await?.is_err() {
                println!("No subscriber on the ZMQ event socket after 5 s; publishing anyway.");
            }
            println!("Starting uplink generation (concentratord)...");
        }
        Backend::Udp(h) => {
            // The first PULL_DATA went out before stationd was listening, so pull again
            // now: until it does, stationd has nowhere to send downlinks.
            h.pull().await?;
            if h.wait_pull_ack(Duration::from_secs(5)).await.is_err() {
                println!("No PULL_ACK from stationd after 5 s; continuing anyway.");
            }
            println!("Starting uplink generation (semtech_udp)...");
        }
        Backend::None => println!("Fake LNS only: uplinks come from another backend."),
    }

    let test_start = Instant::now();
    let test_end = test_start + Duration::from_secs(args.duration);
    metrics.lock().unwrap().test_start = Some(test_start);

    tokio::spawn(progress_reporter(metrics.clone()));
    if !matches!(&*backend, Backend::None) {
        tokio::spawn(uplink_generator(backend.clone(), metrics.clone(), args.rate, test_end));
    }
    if args.restart_after > 0 {
        let backend = backend.clone();
        let after = Duration::from_secs(args.restart_after);
        let start_count_us = args.start_count_us;
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            match &*backend {
                Backend::Zmq(h) => h.restart_by(concentratord::Trigger::Timer),
                Backend::Udp(h) => {
                    if let Err(e) = h.restart(start_count_us).await {
                        eprintln!("UDP restart failed: {:#}", e);
                    }
                }
                Backend::None => {}
            }
        });
    }

    // Run to the end of the test, plus a grace period for in-flight messages.
    lns_policy(&lns, &metrics, args.downlink_ratio, test_end + Duration::from_secs(2)).await;

    let downlinks = backend_downlinks(&backend);
    print_report(&args, &mut metrics.lock().unwrap(), downlinks);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{concentratord, sim, udp_forwarder};

    fn assert_time_based(first: u32, second: u32) {
        let step = second.wrapping_sub(first);
        assert!(
            (180_000..=260_000).contains(&step),
            "200 ms apart, the counter moved by {} µs",
            step
        );
        // The first uplink's value is not derived from its sequence number (1 * 1000).
        assert_ne!(first, 1_000);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn load_test_counters_are_time_based() {
        // Concentratord context.
        let zmq = concentratord::Handle::spawn(concentratord::Options {
            start_count_us: 0x1234_0000,
            ..Default::default()
        })
        .unwrap();
        let first = zmq.publish_uplink(sim::UplinkSpec::default());
        tokio::time::sleep(Duration::from_millis(200)).await;
        let second = zmq.publish_uplink(sim::UplinkSpec::default());
        assert!(first >= 0x1234_0000);
        assert_time_based(first, second);

        // Semtech UDP tmst. Nothing listens on the target; the datagrams are just dropped.
        let udp = udp_forwarder::Handle::spawn(udp_forwarder::Options {
            gateway_id: "0016c001f156d7e5".into(),
            target: "127.0.0.1:9".parse().unwrap(),
            start_count_us: 0,
            pull_interval: Duration::from_secs(60),
            tx_ack: udp_forwarder::TxAckPolicy::default(),
        })
        .await
        .unwrap();
        let first = udp.push_uplink(sim::UplinkSpec::default()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let second = udp.push_uplink(sim::UplinkSpec::default()).await.unwrap();
        assert_time_based(first, second);
    }
}
