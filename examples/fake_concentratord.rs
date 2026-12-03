//! Fake Concentratord for testing.
//!
//! Mimics Concentratord's ZMQ API without hardware: answers commands on the command socket
//! and publishes uplinks and gateway stats on the event socket. Uplink counters follow a
//! monotonic clock, so they advance and wrap like a real concentrator's. It can also
//! simulate restarts, slow replies and failed downlinks.
//!
//! Usage:
//!
//! 1. Edit `examples/fake_concentratord.toml` (every option is documented there).
//! 2. Point `stationd.toml` at the same endpoints:
//!    ```toml
//!    event_url   = "ipc:///tmp/test_concentratord_event"
//!    command_url = "ipc:///tmp/test_concentratord_command"
//!    ```
//! 3. Run this example, optionally with a custom config:
//!    ```sh
//!    cargo run --example fake_concentratord
//!    cargo run --example fake_concentratord -- -c /path/to/config.toml
//!    ```
//! 4. Run the main service in another terminal.
//!
//! Send SIGUSR1 to simulate a restart: `kill -USR1 <pid>`.

#[allow(dead_code)]
#[path = "../tests/common/sim.rs"]
mod sim;

#[allow(dead_code)]
#[path = "../tests/common/concentratord.rs"]
mod concentratord;

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use chirpstack_api::gw;
use serde::Deserialize;
use signal_hook::consts::SIGUSR1;
use signal_hook::iterator::Signals;

use concentratord::{AckPolicy, Handle, Options, Trigger};

#[derive(Debug, Deserialize)]
struct Config {
    gateway_id: String,
    #[serde(default = "default_stats_interval")]
    stats_interval: u64,
    /// Seconds after start to simulate a restart; 0 never does.
    #[serde(default)]
    restart_after: u64,
    #[serde(default)]
    restart_start_count_us: u32,
    #[serde(default = "default_restart_down_ms")]
    restart_down_ms: u64,
    #[serde(default)]
    restart_on_configuration: bool,
    api: ApiConfig,
    uplink: UplinkConfig,
    #[serde(default)]
    downlink: DownlinkConfig,
    #[serde(default)]
    stats: StatsConfig,
}

#[derive(Debug, Default, Deserialize)]
struct StatsConfig {
    /// `[latitude, longitude, altitude]` reported with source GPS in every gateway stats
    /// message; none when unset.
    #[serde(default)]
    location: Option<[f64; 3]>,
}

#[derive(Debug, Deserialize)]
struct ApiConfig {
    event_bind: String,
    command_bind: String,
}

#[derive(Debug, Deserialize)]
struct UplinkConfig {
    #[serde(default = "default_frequency")]
    frequency: u32,
    #[serde(default = "default_sf")]
    spreading_factor: u32,
    #[serde(default = "default_bandwidth")]
    bandwidth: u32,
    #[serde(default = "default_uplink_interval")]
    interval: u64,
    #[serde(default)]
    start_count_us: u32,
    #[serde(default)]
    gps_time: bool,
}

#[derive(Debug, Deserialize)]
struct DownlinkConfig {
    #[serde(default = "default_ack_statuses")]
    ack_statuses: Vec<String>,
    #[serde(default)]
    response_delay_ms: u64,
}

impl Default for DownlinkConfig {
    fn default() -> Self {
        DownlinkConfig {
            ack_statuses: default_ack_statuses(),
            response_delay_ms: 0,
        }
    }
}

fn default_frequency() -> u32 { 868_100_000 }
fn default_sf() -> u32 { 7 }
fn default_bandwidth() -> u32 { 125_000 }
fn default_uplink_interval() -> u64 { 10 }
fn default_stats_interval() -> u64 { 30 }
fn default_restart_down_ms() -> u64 { 1000 }
fn default_ack_statuses() -> Vec<String> { vec!["OK".into()] }

impl Config {
    fn ack_statuses(&self) -> anyhow::Result<Vec<gw::TxAckStatus>> {
        sim::parse_statuses(&self.downlink.ack_statuses.join(","))
    }

    fn options(&self) -> anyhow::Result<Options> {
        Ok(Options {
            gateway_id: self.gateway_id.clone(),
            event_bind: self.api.event_bind.clone(),
            command_bind: self.api.command_bind.clone(),
            start_count_us: self.uplink.start_count_us,
            gps_time: self.uplink.gps_time,
            ack: AckPolicy::Fixed(self.ack_statuses()?),
            response_delay: Duration::from_millis(self.downlink.response_delay_ms),
            restart_start_count_us: self.restart_start_count_us,
            restart_down: Duration::from_millis(self.restart_down_ms),
            restart_on_configuration: self.restart_on_configuration,
        })
    }
}

fn main() {
    let config_path = parse_args();
    let config_str = std::fs::read_to_string(&config_path)
        .unwrap_or_else(|e| panic!("Failed to read config '{}': {}", config_path, e));
    let config: Config = toml::from_str(&config_str)
        .unwrap_or_else(|e| panic!("Failed to parse config '{}': {}", config_path, e));
    let options = config
        .options()
        .unwrap_or_else(|e| panic!("Invalid config '{}': {}", config_path, e));

    println!("Fake Concentratord starting...");
    println!("  Config:       {}", config_path);
    println!("  Gateway ID:   {}", config.gateway_id);
    println!("  Event bind:   {}", config.api.event_bind);
    println!("  Command bind: {}", config.api.command_bind);
    println!(
        "  Uplink:       {} Hz, SF{}, BW {} Hz, every {}s, count_us from 0x{:08x}, GPS time {}",
        config.uplink.frequency,
        config.uplink.spreading_factor,
        config.uplink.bandwidth,
        config.uplink.interval,
        config.uplink.start_count_us,
        if config.uplink.gps_time { "on" } else { "off" },
    );
    println!(
        "  Downlink:     acks {:?}, reply delay {} ms",
        config.downlink.ack_statuses, config.downlink.response_delay_ms
    );
    println!(
        "  Restart:      {}, down {} ms, count_us after 0x{:08x}, on configuration {}",
        if config.restart_after > 0 {
            format!("after {}s or on SIGUSR1", config.restart_after)
        } else {
            "on SIGUSR1".to_string()
        },
        config.restart_down_ms,
        config.restart_start_count_us,
        config.restart_on_configuration,
    );
    println!(
        "  Stats:        every {}s{}",
        config.stats_interval,
        match config.stats.location {
            Some([lat, lon, alt]) => format!(", location {} {} {} (GPS)", lat, lon, alt),
            None => String::new(),
        }
    );

    let handle = Arc::new(Handle::spawn(options).unwrap_or_else(|e| panic!("Failed to start: {:#}", e)));
    println!("Event socket bound on {}", handle.event_endpoint());
    println!("Command socket bound on {}", handle.command_endpoint());

    if config.restart_after > 0 {
        let handle = handle.clone();
        let after = Duration::from_secs(config.restart_after);
        thread::spawn(move || {
            thread::sleep(after);
            handle.restart_by(Trigger::Timer);
        });
    }

    {
        let handle = handle.clone();
        let mut signals = Signals::new([SIGUSR1]).expect("install SIGUSR1 handler");
        thread::spawn(move || {
            for _ in signals.forever() {
                handle.restart_by(Trigger::Signal);
            }
        });
    }

    println!("\nWaiting for a subscriber...");
    while handle.wait_subscriber(Duration::from_secs(3600)).is_err() {}
    println!("Subscriber connected, publishing events...\n");

    let mut uplink_count: u32 = 0;
    let mut tick: u64 = 0;
    loop {
        tick += 1;

        if config.stats_interval > 0 && tick % config.stats_interval == 0 {
            match config.stats.location {
                Some([lat, lon, alt]) => handle.publish_stats_with_location(lat, lon, alt),
                None => handle.publish_stats(),
            }
        }

        if config.uplink.interval > 0 && tick % config.uplink.interval == 0 {
            uplink_count += 1;
            handle.publish_uplink(sim::UplinkSpec {
                frequency: config.uplink.frequency,
                sf: config.uplink.spreading_factor,
                bw: config.uplink.bandwidth,
                phy_payload: sim::unconfirmed_data_up(0x2601_1234, uplink_count as u16, &[0xDE, 0xAD, 0xBE, 0xEF]),
            });
        }

        thread::sleep(Duration::from_secs(1));
    }
}

fn parse_args() -> String {
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "-c" && i + 1 < args.len() {
            return args[i + 1].clone();
        }
        i += 1;
    }

    // Default: look for config next to the example source.
    let default = "examples/fake_concentratord.toml";
    if std::path::Path::new(default).exists() {
        return default.to_string();
    }

    eprintln!("Usage: fake_concentratord [-c CONFIG_FILE]");
    eprintln!("Default config: {}", default);
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use chirpstack_api::gw::TxAckStatus;

    use super::sim::{self, CountUs};
    use super::Config;

    #[test]
    fn count_us_tracks_monotonic_clock() {
        let t0 = Instant::now();
        let counter = CountUs::with_epoch(1_000, t0);
        assert_eq!(counter.at(t0), 1_000);
        assert_eq!(counter.at(t0 + Duration::from_millis(1_500)), 1_000 + 1_500_000);
        assert_eq!(counter.at(t0 + Duration::from_secs(60)), 1_000 + 60_000_000);
    }

    #[test]
    fn count_us_wraps_at_u32() {
        // 65.536 s before the wrap.
        let t0 = Instant::now();
        let counter = CountUs::with_epoch(0xFC18_0000, t0);
        assert_eq!(counter.at(t0 + Duration::from_millis(65_535)), 0xFFFF_FC18);
        assert_eq!(counter.at(t0 + Duration::from_millis(65_536)), 0);
        assert_eq!(counter.at(t0 + Duration::from_millis(65_537)), 1_000);
    }

    fn statuses(config: &str, n_items: usize) -> Vec<TxAckStatus> {
        let toml = format!(
            "gateway_id = \"0016c001f156d7e5\"\n[api]\nevent_bind = \"x\"\ncommand_bind = \"y\"\n[uplink]\n{}",
            config
        );
        let config: Config = toml::from_str(&toml).unwrap();
        sim::ack_items(&config.ack_statuses().unwrap(), n_items)
            .iter()
            .map(|i| i.status())
            .collect()
    }

    #[test]
    fn ack_statuses_follow_config() {
        use TxAckStatus::*;
        // No [downlink] section: today's single OK.
        assert_eq!(statuses("", 1), vec![Ok]);
        assert_eq!(statuses("[downlink]\nack_statuses = [\"OK\"]", 2), vec![Ok, Ignored]);
        assert_eq!(
            statuses("[downlink]\nack_statuses = [\"TOO_LATE\", \"OK\"]", 3),
            vec![TooLate, Ok, Ignored]
        );
        assert_eq!(statuses("[downlink]\nack_statuses = [\"TOO_LATE\"]", 2), vec![TooLate, TooLate]);
    }

    #[test]
    fn gps_time_is_utc_plus_leap_offset() {
        let utc = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let gps = sim::time_since_gps_epoch(utc);
        assert_eq!(gps.seconds, 1_700_000_000 - 315_964_800 + 18);
        assert_eq!(gps.nanos, 0);

        let gps = sim::time_since_gps_epoch(utc + Duration::from_millis(250));
        assert_eq!(gps.nanos, 250_000_000);

        // The clock-driven path stamps something close to now.
        let now = sim::time_since_gps_epoch(SystemTime::now());
        assert!(now.seconds > 1_700_000_000 - 315_964_800);
    }
}
