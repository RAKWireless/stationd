use std::process;
use std::str::FromStr;
use std::time::Duration;

use clap::{Parser, Subcommand};
use log::{error, info};
use signal_hook::{consts::SIGINT, consts::SIGTERM, iterator::Signals};
use tokio::time::sleep;

use stationd::{backend, cmd, config, cups, lns, logging, metadata};

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Cli {
    #[arg(short, long, value_name = "FILE")]
    config: Vec<String>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Print the configuration template
    Configfile {},
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let config = config::Configuration::get(&cli.config).expect("Read configuration error");

    if let Some(Commands::Configfile {}) = &cli.command {
        cmd::configfile::run(&config);
        process::exit(0);
    }

    let log_level = log::Level::from_str(&config.logging.level).expect("Parse log_level error");

    // Loop until success, as this will fail when syslog hasn't been fully started.
    while let Err(e) = logging::setup(
        env!("CARGO_PKG_NAME"),
        log_level,
        config.logging.log_to_syslog,
    ) {
        println!("Setup log error: {}", e);
        sleep(Duration::from_secs(1)).await;
    }

    info!(
        "Starting {} (version: {}, docs: {})",
        env!("CARGO_PKG_DESCRIPTION"),
        env!("CARGO_PKG_VERSION"),
        env!("CARGO_PKG_HOMEPAGE"),
    );

    metadata::setup(&config).unwrap_or_else(|e| fatal("Setup metadata error", e));
    backend::setup(&config)
        .await
        .unwrap_or_else(|e| fatal("Setup backend error", e));
    lns::setup(&config)
        .await
        .unwrap_or_else(|e| fatal("Setup LNS client error", e));
    cups::setup(&config)
        .await
        .unwrap_or_else(|e| fatal("Setup CUPS client error", e));

    let mut signals = Signals::new([SIGINT, SIGTERM]).unwrap();
    signals.forever().next();
}

/// Logs a setup error and exits. A panic would print it on stderr only, which the OpenWrt
/// service doesn't keep, so the log would show stationd stop with no reason given.
fn fatal(what: &str, e: anyhow::Error) -> ! {
    error!("{}: {:#}", what, e);
    log::logger().flush();
    process::exit(1);
}
