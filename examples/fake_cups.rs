//! Fake CUPS server for testing stationd's CUPS client.
//!
//! Serves `POST /update-info` over HTTPS (or plain HTTP) and answers with the binary
//! response a LoRa Basics Station expects, assembled from files given on the command line:
//! new CUPS and TC URIs, CUPS and TC credential sets (trust plus certificate and key, or
//! trust plus token, each file in PEM or DER), and an update with its signature. Each
//! request is logged with its CRCs and URIs, and with what was delivered.
//!
//! Usage:
//!   cargo run --example fake_cups -- --bind 127.0.0.1:8443 \
//!       --tls-cert tests/fixtures/pki/server.pem --tls-key tests/fixtures/pki/server.key.pem \
//!       --client-ca tests/fixtures/pki/ca.pem \
//!       --tc-uri wss://127.0.0.1:8887 \
//!       --tc-trust tests/fixtures/pki/ca.der --tc-cert tests/fixtures/pki/client.der \
//!       --tc-key tests/fixtures/pki/client.key.pkcs8.der

#[allow(dead_code)]
#[path = "../tests/common/tls.rs"]
mod tls;

#[allow(dead_code)]
#[path = "../tests/common/cups.rs"]
mod cups;

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;

fn parse_u32(s: &str) -> Result<u32, String> {
    let parsed = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => s.parse(),
    };
    parsed.map_err(|e| format!("{}: {}", s, e))
}

#[derive(Parser)]
#[command(name = "fake_cups", about = "Fake CUPS server for stationd")]
struct Args {
    /// Listen address
    #[arg(long, default_value = "127.0.0.1:8443")]
    bind: SocketAddr,

    /// Server certificate (PEM) for HTTPS
    #[arg(long)]
    tls_cert: Option<PathBuf>,

    /// Server key (PEM) for HTTPS
    #[arg(long)]
    tls_key: Option<PathBuf>,

    /// Require a client certificate verified against this CA (PEM)
    #[arg(long)]
    client_ca: Option<PathBuf>,

    /// Serve plain HTTP instead of HTTPS
    #[arg(long)]
    plain: bool,

    /// New CUPS URI to deliver
    #[arg(long)]
    cups_uri: Option<String>,

    /// New TC (LNS) URI to deliver
    #[arg(long)]
    tc_uri: Option<String>,

    /// CUPS credential set: trust (PEM or DER)
    #[arg(long)]
    cups_trust: Option<PathBuf>,

    /// CUPS credential set: client certificate (PEM or DER)
    #[arg(long)]
    cups_cert: Option<PathBuf>,

    /// CUPS credential set: client key (PEM or DER)
    #[arg(long)]
    cups_key: Option<PathBuf>,

    /// CUPS credential set: token file, instead of a certificate and key
    #[arg(long)]
    cups_token: Option<PathBuf>,

    /// TC credential set: trust (PEM or DER)
    #[arg(long)]
    tc_trust: Option<PathBuf>,

    /// TC credential set: client certificate (PEM or DER)
    #[arg(long)]
    tc_cert: Option<PathBuf>,

    /// TC credential set: client key (PEM or DER)
    #[arg(long)]
    tc_key: Option<PathBuf>,

    /// TC credential set: token file, instead of a certificate and key
    #[arg(long)]
    tc_token: Option<PathBuf>,

    /// Update payload to deliver
    #[arg(long)]
    update: Option<PathBuf>,

    /// Signature over the update
    #[arg(long)]
    sig: Option<PathBuf>,

    /// CRC of the key that made the signature, decimal or 0x hex
    #[arg(long, value_parser = parse_u32)]
    sig_key_crc: Option<u32>,

    /// always, or when-different: send a URI or credential set only while the station
    /// reports a different one, as a real CUPS server does
    #[arg(long, default_value = "when-different")]
    deliver: String,
}

/// One credential set from the command line, as a station stores it.
fn cred_set(
    name: &str,
    trust: &Option<PathBuf>,
    cert: &Option<PathBuf>,
    key: &Option<PathBuf>,
    token: &Option<PathBuf>,
) -> Result<Option<Vec<u8>>> {
    let any = trust.is_some() || cert.is_some() || key.is_some() || token.is_some();
    if !any {
        return Ok(None);
    }
    let trust = trust
        .as_ref()
        .with_context(|| format!("--{}-trust is required with any other --{}-* option", name, name))?;
    let trust = cups::load_der(trust)?;
    let blob = match (cert, key, token) {
        (Some(cert), Some(key), None) => cups::cred_set(&trust, Some(&cups::load_der(cert)?), &cups::load_der(key)?),
        (None, None, Some(token)) => {
            let token = std::fs::read(token).with_context(|| format!("read {}", token.display()))?;
            cups::cred_set(&trust, None, &cups::token_header(&token))
        }
        _ => anyhow::bail!("--{0}-cert with --{0}-key, or --{0}-token alone", name),
    };
    println!(
        "  {} credentials: {} bytes, CRC 0x{:08x}",
        name.to_uppercase(),
        blob.len(),
        crc32fast::hash(&blob)
    );
    Ok(Some(blob))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    let tls = match (args.plain, &args.tls_cert, &args.tls_key) {
        (true, None, None) if args.client_ca.is_none() => None,
        (false, Some(cert), Some(key)) => Some(tls::Tls {
            cert: cert.clone(),
            key: key.clone(),
            client_ca: args.client_ca.clone(),
        }),
        _ => anyhow::bail!("give --tls-cert and --tls-key (and optionally --client-ca), or --plain"),
    };
    let deliver = match args.deliver.as_str() {
        "always" => cups::Deliver::Always,
        "when-different" => cups::Deliver::WhenDifferent,
        other => anyhow::bail!("--deliver must be always or when-different, not {}", other),
    };

    println!("Fake CUPS starting...");
    let offer = cups::Response {
        cups_uri: args.cups_uri.clone(),
        tc_uri: args.tc_uri.clone(),
        cups_cred: cred_set("cups", &args.cups_trust, &args.cups_cert, &args.cups_key, &args.cups_token)?,
        tc_cred: cred_set("tc", &args.tc_trust, &args.tc_cert, &args.tc_key, &args.tc_token)?,
        sig: match (&args.sig, args.sig_key_crc) {
            (Some(sig), Some(crc)) => Some((crc, std::fs::read(sig)?)),
            (None, None) => None,
            _ => anyhow::bail!("--sig and --sig-key-crc go together"),
        },
        update: args.update.as_ref().map(std::fs::read).transpose()?,
    };
    if args.sig.is_some() && args.update.is_none() {
        anyhow::bail!("--sig needs --update");
    }
    println!("  CUPS URI:   {}", offer.cups_uri.as_deref().unwrap_or("-"));
    println!("  TC URI:     {}", offer.tc_uri.as_deref().unwrap_or("-"));
    println!("  Update:     {}", offer.update.as_ref().map(|u| format!("{} bytes", u.len())).unwrap_or("-".into()));
    println!("  Deliver:    {}", args.deliver);

    let fake = cups::FakeCups::start(cups::Options {
        bind: args.bind,
        tls: tls.clone(),
        offer,
        deliver,
    })
    .await?;
    println!(
        "Listening on {}://{}{}",
        if tls.is_some() { "https" } else { "http" },
        fake.addr(),
        if args.client_ca.is_some() { " (client certificate required)" } else { "" }
    );

    let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM])?;
    tokio::task::spawn_blocking(move || signals.forever().next()).await?;
    println!("{} update-info requests served", fake.requests().len());
    Ok(())
}
