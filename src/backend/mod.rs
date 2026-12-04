use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use chirpstack_api::gw;
use log::info;
use tokio::sync::OnceCell;
use tokio::time::sleep;

use crate::config::{BackendType, Configuration};

#[cfg(feature = "concentratord")]
pub mod concentratord;
#[cfg(feature = "semtech_udp")]
pub mod semtech_udp;

static BACKEND: OnceCell<Box<dyn Backend + Sync + Send>> = OnceCell::const_new();

/// A command went out but no reply came in time, so the backend may still have acted on
/// it: for a downlink, queued the frame. Callers that must stay on the safe side treat
/// every failed send as "may have been queued"; this names the case in logs and tests.
#[derive(Debug)]
pub struct ReplyTimeout {
    pub command: &'static str,
    pub waited: Duration,
}

impl std::fmt::Display for ReplyTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "no reply to {} within {:?}; it may have been queued",
            self.command, self.waited
        )
    }
}

impl std::error::Error for ReplyTimeout {}

/// The backend failed before handing a downlink to the radio, so it was certainly not
/// sent. Every other failed send leaves open whether it was queued.
#[derive(Debug)]
pub struct NotSent {
    pub reason: String,
}

impl std::fmt::Display for NotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; nothing was sent", self.reason)
    }
}

impl std::error::Error for NotSent {}

#[async_trait]
pub trait Backend {
    async fn get_gateway_id(&self) -> Result<String>;
    async fn send_downlink_frame(&self, pl: gw::DownlinkFrame) -> Result<gw::DownlinkTxAck>;
    async fn send_configuration_command(&self, pl: gw::GatewayConfiguration) -> Result<()>;
}

pub async fn setup(conf: &Configuration) -> Result<()> {
    match conf.backend.enabled {
        #[cfg(feature = "semtech_udp")]
        BackendType::SemtechUdp => {
            info!("Setting up Semtech UDP Packet Forwarder backend");
            let b = semtech_udp::Backend::setup(conf).await?;
            BACKEND
                .set(Box::new(b))
                .map_err(|e| anyhow!("OnceCell error: {}", e))?;
        }
        #[cfg(feature = "concentratord")]
        BackendType::Concentratord => {
            info!("Setting up ChirpStack Concentratord backend");
            let b = concentratord::Backend::setup(conf).await?;
            BACKEND
                .set(Box::new(b))
                .map_err(|e| anyhow!("OnceCell error: {}", e))?;
        }
        #[allow(unreachable_patterns)]
        _ => {
            return Err(anyhow!("Backend '{}' not enabled in this build", conf.backend.enabled));
        }
    }

    info!("Waiting for backend to report Gateway ID");

    loop {
        if let Ok(id) = get_gateway_id().await {
            info!("Received Gateway ID from backend, gateway_id: {}", id);
            break;
        }

        sleep(Duration::from_secs(1)).await;
    }

    Ok(())
}

pub async fn get_gateway_id() -> Result<String> {
    if let Some(b) = BACKEND.get() {
        return b.get_gateway_id().await;
    }

    Err(anyhow!("BACKEND is not set"))
}

pub async fn send_downlink_frame(pl: gw::DownlinkFrame) -> Result<gw::DownlinkTxAck> {
    if let Some(b) = BACKEND.get() {
        return b.send_downlink_frame(pl).await;
    }

    Err(anyhow!("BACKEND is not set"))
}

pub async fn send_configuration_command(pl: gw::GatewayConfiguration) -> Result<()> {
    if let Some(b) = BACKEND.get() {
        return b.send_configuration_command(pl).await;
    }

    Err(anyhow!("BACKEND is not set"))
}
