use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use log::{debug, error, info, warn};
use tokio::sync::futures::Notified;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::Message;

use super::messages::{
    DownlinkMessage, DownlinkSchedule, GenericMessage, RouterConfig, TimesyncResponse,
    VersionMessage,
};
use super::downlink::{self, Conn};
use super::{router_config, LAST_MUX_TIME, ROUTER_CONFIG, WS_SENDER};
use crate::config::Configuration;

/// How long a requested close waits for the writer to send the close frame.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Closes a connection's `Conn` when `run` returns, whichever way it does, so that the
/// downlink tasks it spawned send nothing more.
struct CloseOnDrop(Conn);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Run the WebSocket connection to the LNS MUXS server.
///
/// `connector` is the TLS configuration built from the credentials in effect. When
/// `reconnect` fires, the connection is closed with code 1000 and `run` returns `Ok`, so
/// that the connection loop reconnects. `version_sent` is set once the `version` message
/// is out: from then on the attempt counts as a successful connection.
pub async fn run(
    conf: &Configuration,
    muxs_uri: &str,
    gateway_id: &str,
    auth_headers: &[(String, String)],
    connector: Arc<rustls::ClientConfig>,
    mut reconnect: Pin<&mut Notified<'_>>,
    version_sent: &mut bool,
) -> Result<()> {
    let mut request = muxs_uri.into_client_request()?;
    for (name, value) in auth_headers {
        request.headers_mut().insert(
            HeaderName::from_bytes(name.as_bytes())?,
            HeaderValue::from_str(value)?,
        );
    }

    let mut ws_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    ws_config.max_message_size = Some(1_048_576);  // 1 MB
    ws_config.max_frame_size = Some(262_144);      // 256 KB

    let (ws_stream, _resp) = tokio_tungstenite::connect_async_tls_with_config(
        request,
        Some(ws_config),
        false,
        Some(tokio_tungstenite::Connector::Rustls(connector)),
    )
    .await?;

    info!("WebSocket connected to {}", muxs_uri);

    let (mut ws_write, mut ws_read) = ws_stream.split();

    // Create a channel for outgoing messages.
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    // This connection, as the downlink tasks see it. Closed before the writer stops on
    // every way out of here.
    let conn = Conn::new(tx.clone());
    let conn_guard = CloseOnDrop(conn.clone());

    // Store the sender globally.
    {
        let mut sender = WS_SENDER.write().unwrap();
        *sender = Some(tx.clone());
    }

    // Send version message.
    let version_msg = VersionMessage {
        msgtype: "version".to_string(),
        station: "2.0.6(linux/std)".to_string(),
        firmware: crate::firmware_version(&conf.backend.enabled),
        package: String::new(),
        model: std::env::consts::ARCH.to_string(),
        protocol: 2,
        features: super::version_features(),
    };
    let version_json = serde_json::to_string(&version_msg)?;
    debug!("Sending version message: {}", version_json);
    ws_write.send(Message::Text(version_json.into())).await?;
    *version_sent = true;

    // Spawn task to forward outgoing messages. It owns the write half, so it also sends
    // the close frame when a reconnect is requested.
    let (close_tx, mut close_rx) = oneshot::channel::<()>();
    let mut write_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(msg) => {
                        if let Err(e) = ws_write.send(Message::Text(msg.into())).await {
                            error!("WebSocket send error: {}", e);
                            break;
                        }
                    }
                    None => break,
                },
                requested = &mut close_rx => {
                    if requested.is_ok() {
                        let frame = CloseFrame {
                            code: CloseCode::Normal,
                            reason: "".into(),
                        };
                        if let Err(e) = ws_write.send(Message::Close(Some(frame))).await {
                            debug!("Sending the close frame: {}", e);
                        }
                    }
                    break;
                }
            }
        }
    });

    // Read incoming messages.
    let mut close_tx = Some(close_tx);
    loop {
        let msg = tokio::select! {
            msg = ws_read.next() => msg,
            _ = reconnect.as_mut() => {
                let reason = super::take_reconnect_reason()
                    .unwrap_or_else(|| "reconnect requested".to_string());
                warn!("Closing the LNS connection: {}", reason);
                conn_guard.0.close();
                if let Some(tx) = close_tx.take() {
                    let _ = tx.send(());
                }
                if tokio::time::timeout(CLOSE_TIMEOUT, &mut write_handle).await.is_err() {
                    write_handle.abort();
                }
                return Ok(());
            }
        };
        let Some(msg) = msg else {
            break;
        };
        let msg = match msg {
            Ok(m) => m,
            Err(e) => {
                error!("WebSocket read error: {}", e);
                break;
            }
        };

        match msg {
            Message::Text(text) => {
                if let Err(e) =
                    handle_text_message(&text, &conn, gateway_id, conf).await
                {
                    error!("Handle text message error: {}", e);
                }
            }
            Message::Close(_) => {
                info!("WebSocket close received");
                break;
            }
            Message::Ping(data) => {
                // Pong is handled by tungstenite automatically.
                debug!("Ping received (auto-pong), data_len: {}", data.len());
            }
            _ => {
                debug!("Ignoring non-text WebSocket message");
            }
        }
    }

    conn_guard.0.close();
    write_handle.abort();
    Ok(())
}

async fn handle_text_message(
    text: &str,
    conn: &Conn,
    _gateway_id: &str,
    _conf: &Configuration,
) -> Result<()> {
    // Raw-payload logging. Deliberately commented out: `logging::setup()` applies a
    // single global `log::set_max_level`, so enabling `trace` here would also enable
    // trace for tokio/rustls/tungstenite. It also emits the DevEui and the pdu.
    // Uncomment for bench debugging only -- do not ship enabled. Re-enabling it safely
    // needs per-module filtering in logging.rs first.
    // trace!("LNS -> {}", text);

    let generic: GenericMessage = serde_json::from_str(text)?;
    debug!("Received message, msgtype: {}", generic.msgtype);

    match generic.msgtype.as_str() {
        "router_config" => {
            let rc: RouterConfig = serde_json::from_str(text)?;
            info!(
                "Received router_config, region: {}, channels: {}",
                rc.region,
                rc.sx1301_conf.len()
            );

            // Store MuxTime if present.
            if let Some(mt) = rc.mux_time {
                let mut mux_time = LAST_MUX_TIME.write().unwrap();
                *mux_time = Some(mt);
            }

            // Build and store router config state.
            let state = router_config::RouterConfigState::from_router_config(&rc);
            {
                let mut config_state = ROUTER_CONFIG.write().unwrap();
                *config_state = Some(state);
            }

            // Translate to Concentratord configuration and apply.
            let gw_config = router_config::to_gateway_configuration(&rc)?;
            if let Err(e) = crate::backend::send_configuration_command(gw_config).await {
                error!("Failed to send configuration to concentratord: {}", e);
            }
        }

        "dnmsg" => {
            let msg: DownlinkMessage = serde_json::from_str(text)?;

            // Store MuxTime if present.
            if let Some(mt) = msg.mux_time {
                let mut mux_time = LAST_MUX_TIME.write().unwrap();
                *mux_time = Some(mt);
            }

            let rc = {
                let rc = ROUTER_CONFIG.read().unwrap();
                rc.clone()
            };

            let rc = match rc {
                Some(rc) => rc,
                None => {
                    warn!("No router_config, dropping dnmsg");
                    return Ok(());
                }
            };

            // In a task of its own, so that a backend slow to answer doesn't hold up the
            // messages behind this one. The task reads the session in force when it runs,
            // not when the connection opened: the backend may have restarted since.
            let conn = conn.clone();
            tokio::spawn(async move {
                if let Err(e) = downlink::handle_dnmsg(msg, rc, conn).await {
                    error!("Handle dnmsg error: {}", e);
                }
            });
        }

        "dnsched" => {
            let msg: DownlinkSchedule = serde_json::from_str(text)?;

            if let Some(mt) = msg.mux_time {
                let mut mux_time = LAST_MUX_TIME.write().unwrap();
                *mux_time = Some(mt);
            }

            let rc = {
                let rc = ROUTER_CONFIG.read().unwrap();
                rc.clone()
            };

            let rc = match rc {
                Some(rc) => rc,
                None => {
                    warn!("No router_config, dropping dnsched");
                    return Ok(());
                }
            };

            tokio::spawn(downlink::handle_dnsched(msg, rc, conn.clone()));
        }

        "timesync" => {
            let msg: TimesyncResponse = serde_json::from_str(text)?;

            if let Some(mt) = msg.mux_time {
                let mut mux_time = LAST_MUX_TIME.write().unwrap();
                *mux_time = Some(mt);
            }

            // stationd sends no timesync requests and keeps no GPS offset: Class B timing
            // goes to the backend as GPS time, and the backend's own GPS handles it.
            debug!(
                "Ignoring timesync response, xtime: {:?}, gpstime: {:?}",
                msg.xtime, msg.gpstime
            );
        }

        "error" => {
            if let Some(msg) = generic.extra.get("error") {
                error!("LNS error: {}", msg);
            } else {
                error!("LNS error (no detail)");
            }
        }

        other => {
            debug!("Unhandled message type: {}", other);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timesync_response_is_ignored() {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let conf = Configuration::default();
        let response = r#"{"msgtype":"timesync","txtime":1000,"gpstime":1356000000000000,"xtime":281474976710656,"MuxTime":1700000000.5}"#;
        handle_text_message(response, &Conn::new(tx), "0016c001ff10a235", &conf)
            .await
            .unwrap();
        assert!(rx.try_recv().is_err(), "nothing is sent back");
        // Its MuxTime is still kept for the RefTime echo; nothing else is stored.
        assert_eq!(*LAST_MUX_TIME.read().unwrap(), Some(1700000000.5));
        *LAST_MUX_TIME.write().unwrap() = None;
    }
}
