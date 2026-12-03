use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, bail};
use log::{debug, error, info, warn};

use crate::config::Configuration;
use crate::credentials::{self, Category, FailureStreak, Source, blob, store};
use crate::lns::discovery::gateway_id_to_id6;

pub mod client;

pub async fn setup(conf: &Configuration) -> Result<()> {
    if !conf.cups.enabled {
        info!("CUPS is disabled");
        return Ok(());
    }

    // Normally done by the LNS setup already; whichever runs first does it.
    credentials::prepare(conf);

    let gateway_id = crate::backend::get_gateway_id().await?;
    let conf = Arc::new(conf.clone());

    tokio::spawn(async move {
        update_loop(conf, gateway_id).await;
    });

    Ok(())
}

async fn update_loop(conf: Arc<Configuration>, gateway_id: String) {
    let mut streak = FailureStreak::default();
    loop {
        let interval = match run_update(&conf, &gateway_id).await {
            Ok(()) => {
                info!("CUPS update check succeeded");
                streak.succeeded();
                conf.cups.oksync_interval
            }
            Err(e) => {
                error!("CUPS update check failed: {:#}", e);
                let cups = credentials::effective(&conf, Category::Cups);
                if cups.source == Source::Cups
                    && credentials::tls_or_auth_failure(&e)
                    && let Some(generation) = cups.generation
                    && streak.failed(generation)
                {
                    warn!(
                        "{}",
                        credentials::streak_warning("CUPS requests", &cups, &conf.cups.credentials_dir)
                    );
                }
                conf.cups.resync_interval
            }
        };

        debug!("Next CUPS check in {:?}", interval);
        tokio::time::sleep(interval).await;
    }
}

/// CRC32 of each signature key file, sent as `keys` so that a server can tell which keys
/// the station holds. Updates themselves are not applied.
fn sig_key_crcs(sig_keys: &[String]) -> Result<Vec<u32>> {
    let mut crcs = Vec::new();
    for path in sig_keys {
        if path.is_empty() {
            continue;
        }
        let data = std::fs::read(path).map_err(|e| anyhow!("{}: {}", path, e))?;
        crcs.push(crc32fast::hash(&data));
    }
    Ok(crcs)
}

/// Checks and commits what CUPS sent for one category. Nothing is written for the category
/// unless all of it is valid, its URI included.
fn apply(conf: &Configuration, cat: Category, uri: Option<&String>, cred: Option<&Vec<u8>>) -> Result<()> {
    if let Some(uri) = uri {
        info!("CUPS provided a new {} URI: {}", cat, uri);
    }
    let split = match cred {
        Some(bytes) => {
            info!("CUPS provided new {} credentials ({} bytes)", cat, bytes.len());
            let what = format!("CUPS {} credentials", cat);
            let split = blob::split(bytes).map_err(|e| anyhow!("{}: {}", what, e))?;
            credentials::validate(&split.trust, split.cert.as_deref(), split.key.as_deref(), &what)?;
            if split.ignored_tail > 0 {
                warn!(
                    "{}: {} bytes after the key ignored; the stored set's CRC will differ from the server's, so it will be sent again",
                    what, split.ignored_tail
                );
            }
            Some(split)
        }
        None => None,
    };
    let update = store::Update {
        uri: uri.cloned(),
        cred: split,
    };
    store::commit(Path::new(&conf.cups.credentials_dir), cat, &update)?;
    Ok(())
}

/// Runs one `update-info` exchange with the CUPS server and commits what it sends. Used by
/// the update loop and by the integration tests.
///
/// The request reports the URIs and CRCs of the sets in effect, so a server that delivered
/// a set sees it reported back and stops resending it. A category whose delivery doesn't
/// split or validate is not written at all, and the exchange then counts as failed, so it
/// is retried at the resync interval.
pub async fn run_update(conf: &Configuration, gateway_id: &str) -> Result<()> {
    let id6 = gateway_id_to_id6(gateway_id)?;

    let cups = credentials::effective(conf, Category::Cups);
    let tc = credentials::effective(conf, Category::Tc);
    let keys = sig_key_crcs(&conf.cups.sig_keys)?;

    let resp = client::post_update_info(&cups, &id6, &tc.uri, cups.crc(), tc.crc(), &keys, conf).await?;
    let update = client::parse_response(&resp)?;

    let mut rejected = Vec::new();
    for (cat, uri, cred) in [
        (Category::Cups, update.cups_uri.as_ref(), update.cups_cred.as_ref()),
        (Category::Tc, update.tc_uri.as_ref(), update.tc_cred.as_ref()),
    ] {
        if uri.is_none() && cred.is_none() {
            continue;
        }
        match apply(conf, cat, uri, cred) {
            Ok(()) => {
                if cat == Category::Tc {
                    // Basic Station restarts its LNS connection after a TC update, so the
                    // new set is used now rather than at the next unrelated disconnect.
                    crate::lns::request_reconnect("new TC URI or credentials from CUPS");
                }
            }
            Err(e) => {
                error!("Not applying the {} update from CUPS, the previous set stays in use: {:#}", cat, e);
                rejected.push(cat.to_string());
            }
        }
    }

    if update.update_data.is_some() || update.signature.is_some() {
        warn!(
            "CUPS sent an update of {} bytes (signature key CRC {}); updates are not supported, ignoring it",
            update.update_data.as_ref().map_or(0, |d| d.len()),
            update
                .sig_key_crc
                .map_or("none".to_string(), |crc| format!("0x{:08x}", crc))
        );
    }

    if !rejected.is_empty() {
        bail!("rejected the {} update from CUPS", rejected.join(" and "));
    }
    Ok(())
}
