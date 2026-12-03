use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use chirpstack_api::{gw, prost::Message};
use log::{debug, error, info, trace, warn};

use super::{Backend as BackendTrait, ReplyTimeout};
use crate::config::Configuration;

/// Reply timeout for `SendDownlinkFrame`. The command is never sent again: Concentratord
/// may already have queued the frame, and a second copy would collide with it and push
/// the downlink into its next window, or transmit it twice. This is a compatibility
/// choice, not a measured bound: a slower reply is reported as a failure that may have
/// been queued.
const DOWNLINK_REPLY_TIMEOUT: Duration = Duration::from_millis(500);
/// Reply timeout and attempts for commands that are safe to repeat.
const COMMAND_REPLY_TIMEOUT: Duration = Duration::from_millis(100);
const COMMAND_ATTEMPTS: u32 = 3;
/// How long a send may block when Concentratord isn't there.
const SEND_TIMEOUT_MS: i32 = 1000;

/// The REQ socket of the command API. Every call blocks, so callers run them on the
/// blocking pool.
struct CommandSocket {
    ctx: zmq::Context,
    url: String,
    sock: Mutex<zmq::Socket>,
}

impl CommandSocket {
    fn connect(ctx: zmq::Context, url: &str) -> Result<CommandSocket> {
        let sock = Self::open(&ctx, url)?;
        Ok(CommandSocket {
            ctx,
            url: url.to_string(),
            sock: Mutex::new(sock),
        })
    }

    fn open(ctx: &zmq::Context, url: &str) -> Result<zmq::Socket> {
        let sock = ctx.socket(zmq::REQ)?;
        sock.set_sndtimeo(SEND_TIMEOUT_MS)?;
        // A request left unsent when the socket is replaced is dropped, never delivered
        // later: by then its caller has been told it failed.
        sock.set_linger(0)?;
        sock.connect(url)?;
        Ok(sock)
    }

    /// One request and its reply. On a timeout or an error the REQ socket is replaced
    /// before the lock is released, because a REQ socket that missed its reply can't send
    /// again, and no other caller may use it in between.
    fn exchange(&self, command: &'static str, req: &[u8], timeout: Duration) -> Result<Vec<u8>> {
        let mut sock = self.sock.lock().unwrap_or_else(|e| e.into_inner());
        let result = (|| -> Result<Vec<u8>> {
            sock.send(req, 0)?;
            let mut items = [sock.as_poll_item(zmq::POLLIN)];
            zmq::poll(&mut items, timeout.as_millis() as i64)?;
            if !items[0].is_readable() {
                return Err(ReplyTimeout {
                    command,
                    waited: timeout,
                }
                .into());
            }
            Ok(sock.recv_bytes(0)?)
        })();
        if result.is_err() {
            info!(
                "Re-connecting to Concentratord command API, command_url: {}",
                self.url
            );
            match Self::open(&self.ctx, &self.url) {
                Ok(fresh) => *sock = fresh,
                Err(e) => error!("Re-connecting to Concentratord command API error: {}", e),
            }
        }
        result
    }

    /// Up to `attempts` exchanges, stopping at the first reply. Blocking.
    fn request(
        &self,
        command: &'static str,
        req: &[u8],
        timeout: Duration,
        attempts: u32,
    ) -> Result<Vec<u8>> {
        let mut last = None;
        for attempt in 1..=attempts {
            match self.exchange(command, req, timeout) {
                Ok(resp) => return Ok(resp),
                Err(e) => {
                    error!(
                        "Concentratord command failed (attempt {}/{}): {}",
                        attempt, attempts, e
                    );
                    last = Some(e);
                }
            }
        }
        let e = last.unwrap_or_else(|| anyhow!("{} was not sent", command));
        if attempts > 1 {
            Err(e.context(format!("{} failed after {} attempts", command, attempts)))
        } else {
            Err(e)
        }
    }
}

/// Fails unless the ack answers the downlink that was sent.
fn check_ack_matches(requested_id: u32, ack: &gw::DownlinkTxAck) -> Result<()> {
    if ack.downlink_id == requested_id {
        return Ok(());
    }
    error!(
        "Concentratord ack answers downlink_id {} instead of {}",
        ack.downlink_id, requested_id
    );
    Err(anyhow!(
        "ack for downlink_id {} instead of {}",
        ack.downlink_id,
        requested_id
    ))
}

pub struct Backend {
    gateway_id: String,
    cmd: Arc<CommandSocket>,
}

impl Backend {
    pub async fn setup(conf: &Configuration) -> Result<Self> {
        info!("Setting up ChirpStack Concentratord backend");

        let event_url = conf.backend.concentratord.event_url.clone();
        let command_url = conf.backend.concentratord.command_url.clone();
        // Every ZMQ call blocks, so the sockets are set up on the blocking pool.
        let (sockets, cmd, gateway_id) = tokio::task::spawn_blocking(move || {
            Self::connect(&event_url, &command_url)
        })
        .await??;

        let forward_crc_ok = conf.backend.filters.forward_crc_ok;
        let forward_crc_invalid = conf.backend.filters.forward_crc_invalid;
        let forward_crc_missing = conf.backend.filters.forward_crc_missing;

        let sockets = Arc::new(Mutex::new(sockets));

        tokio::spawn({
            let sockets = sockets.clone();
            async move {
                event_loop(
                    sockets,
                    forward_crc_ok,
                    forward_crc_invalid,
                    forward_crc_missing,
                )
                .await;
            }
        });

        Ok(Backend {
            gateway_id,
            cmd: Arc::new(cmd),
        })
    }

    /// Connects the event and command sockets and reads the gateway ID. Blocking.
    fn connect(event_url: &str, command_url: &str) -> Result<(EventSockets, CommandSocket, String)> {
        let zmq_ctx = zmq::Context::new();

        info!("Connecting to Concentratord event API, event_url: {}", event_url);
        let event_sock = zmq_ctx.socket(zmq::SUB)?;
        // Concentratord rebinds its event socket whenever it restarts, including the
        // restart it does to apply a configuration. The socket monitor reports that as a
        // disconnect followed by a connect, even when no uplink arrives to show the
        // counter reset. Set up before `connect`, so the first connect is seen too.
        event_sock.monitor(
            EVENT_MONITOR_ENDPOINT,
            (zmq::SocketEvent::CONNECTED.to_raw() | zmq::SocketEvent::DISCONNECTED.to_raw()) as i32,
        )?;
        let monitor = zmq_ctx.socket(zmq::PAIR)?;
        monitor.connect(EVENT_MONITOR_ENDPOINT)?;
        event_sock.connect(event_url)?;
        event_sock.set_subscribe("".as_bytes())?;

        info!("Connecting to Concentratord command API, command_url: {}", command_url);
        let cmd = CommandSocket::connect(zmq_ctx, command_url)?;

        info!("Reading gateway id");
        let req = gw::Command {
            command: Some(gw::command::Command::GetGatewayId(
                gw::GetGatewayIdRequest {},
            )),
        };
        let resp = cmd
            .request(
                "GetGatewayId",
                &req.encode_to_vec(),
                COMMAND_REPLY_TIMEOUT,
                COMMAND_ATTEMPTS,
            )
            .map_err(|e| e.context("Could not read gateway id"))?;
        let resp = gw::GetGatewayIdResponse::decode(resp.as_slice())?;
        if resp.gateway_id.len() != 16 {
            return Err(anyhow!(
                "Invalid Gateway ID length, gateway_id: {}",
                resp.gateway_id
            ));
        }
        info!("Received gateway id, gateway_id: {}", resp.gateway_id);

        Ok((
            EventSockets {
                event: event_sock,
                monitor,
            },
            cmd,
            resp.gateway_id,
        ))
    }

    /// Sends a command on the blocking pool, up to `attempts` times.
    async fn request(
        &self,
        command: &'static str,
        cmd: gw::Command,
        timeout: Duration,
        attempts: u32,
    ) -> Result<Vec<u8>> {
        let sock = self.cmd.clone();
        let req = cmd.encode_to_vec();
        tokio::task::spawn_blocking(move || sock.request(command, &req, timeout, attempts)).await?
    }
}

#[async_trait]
impl BackendTrait for Backend {
    async fn get_gateway_id(&self) -> Result<String> {
        Ok(self.gateway_id.clone())
    }

    async fn send_downlink_frame(&self, pl: gw::DownlinkFrame) -> Result<gw::DownlinkTxAck> {
        info!("Sending downlink frame, downlink_id: {}", pl.downlink_id);
        let downlink_id = pl.downlink_id;

        let cmd = gw::Command {
            command: Some(gw::command::Command::SendDownlinkFrame(pl)),
        };
        // Sent once: see DOWNLINK_REPLY_TIMEOUT.
        let resp_b = self
            .request("SendDownlinkFrame", cmd, DOWNLINK_REPLY_TIMEOUT, 1)
            .await?;
        let tx_ack = gw::DownlinkTxAck::decode(resp_b.as_slice())?;

        let ack_items: Vec<String> = tx_ack
            .items
            .iter()
            .map(|i| i.status().as_str_name().to_string())
            .collect();

        info!(
            "Received ack, items: {:?}, downlink_id: {}",
            ack_items, tx_ack.downlink_id
        );
        check_ack_matches(downlink_id, &tx_ack)?;

        Ok(tx_ack)
    }

    async fn send_configuration_command(&self, pl: gw::GatewayConfiguration) -> Result<()> {
        info!("Sending configuration command");

        // Concentratord answers, then restarts to apply the configuration. Mark that
        // restart as expected before sending: it must also cover a reply that times out
        // and a command that is sent again.
        crate::lns::session::expect_backend_restart();

        let cmd = gw::Command {
            command: Some(gw::command::Command::SetGatewayConfiguration(pl)),
        };
        match self
            .request(
                "SetGatewayConfiguration",
                cmd,
                COMMAND_REPLY_TIMEOUT,
                COMMAND_ATTEMPTS,
            )
            .await
        {
            Ok(_) => {
                info!("Concentratord reconfigured successfully");
                Ok(())
            }
            Err(e) => {
                error!("Failed to reconfigure concentratord: {:#}", e);
                Err(e)
            }
        }
    }
}

/// Where the event socket's monitor publishes; an `inproc://` endpoint of the same context.
const EVENT_MONITOR_ENDPOINT: &str = "inproc://stationd-event-monitor";

/// The event socket, and the PAIR socket its monitor publishes on.
struct EventSockets {
    event: zmq::Socket,
    monitor: zmq::Socket,
}

/// What one poll of the event sockets found.
enum Polled {
    Nothing,
    /// A monitor event: its code, from the first two bytes of the first frame.
    Monitor(u16),
    Event(Box<gw::Event>),
}

/// Reads one monitor event. `SocketEvent::from_raw` is avoided on purpose: it panics on
/// event codes it doesn't know, and the code is only compared here.
fn read_monitor_event(monitor: &zmq::Socket) -> Result<u16> {
    let frame = monitor.recv_bytes(0)?;
    if monitor.get_rcvmore()? {
        // The second frame is the endpoint address.
        let _ = monitor.recv_bytes(0)?;
    }
    if frame.len() < 2 {
        return Err(anyhow!("short socket monitor event"));
    }
    Ok(u16::from_ne_bytes([frame[0], frame[1]]))
}

/// Connection state of the event socket, as its monitor reports it.
#[derive(Default)]
struct EventSocketWatch {
    connected_once: bool,
    disconnected: bool,
}

impl EventSocketWatch {
    /// Takes a monitor event; true when it shows Concentratord came back after a
    /// disconnect, that is, restarted.
    fn on_event(&mut self, code: u16) -> bool {
        if code == zmq::SocketEvent::DISCONNECTED.to_raw() {
            if !self.disconnected {
                warn!("Concentratord event API disconnected");
            }
            self.disconnected = true;
            false
        } else if code == zmq::SocketEvent::CONNECTED.to_raw() {
            if !self.connected_once {
                self.connected_once = true;
                info!("Connected to Concentratord event API");
                false
            } else if self.disconnected {
                self.disconnected = false;
                info!("Concentratord event API connected again");
                true
            } else {
                false
            }
        } else {
            debug!("Concentratord event socket monitor event {}", code);
            false
        }
    }
}

async fn event_loop(
    sockets: Arc<Mutex<EventSockets>>,
    forward_crc_ok: bool,
    forward_crc_invalid: bool,
    forward_crc_missing: bool,
) {
    trace!("Starting event loop");
    let mut watch = EventSocketWatch::default();

    loop {
        let polled = tokio::task::spawn_blocking({
            let sockets = sockets.clone();

            move || -> Result<Polled> {
                let sockets = sockets.lock().unwrap();

                // set poller so that we can timeout after 100ms
                let mut items = [
                    sockets.event.as_poll_item(zmq::POLLIN),
                    sockets.monitor.as_poll_item(zmq::POLLIN),
                ];
                zmq::poll(&mut items, 100)?;
                // The monitor goes first when both are ready, so a restart is usually seen
                // before the first uplink of the new counter. ZMQ doesn't promise that
                // order across two sockets, so the counter check on uplinks stays on too.
                if items[1].is_readable() {
                    return Ok(Polled::Monitor(read_monitor_event(&sockets.monitor)?));
                }
                if !items[0].is_readable() {
                    return Ok(Polled::Nothing);
                }

                let msg = sockets.event.recv_bytes(0)?;
                Ok(Polled::Event(Box::new(gw::Event::decode(msg.as_slice())?)))
            }
        })
        .await;

        let polled = match polled {
            Ok(v) => v,
            Err(e) => {
                error!("Task error: {}", e);
                continue;
            }
        };

        match polled {
            Ok(Polled::Monitor(code)) => {
                if watch.on_event(code) {
                    crate::lns::session::backend_restarted();
                }
            }
            Ok(Polled::Event(v)) => {
                if let Err(err) = handle_event_msg(
                    *v,
                    forward_crc_ok,
                    forward_crc_invalid,
                    forward_crc_missing,
                )
                .await
                {
                    error!("Handle event error: {}", err);
                    continue;
                }
            }
            Ok(Polled::Nothing) => continue,
            Err(e) => {
                error!("Error reading event, error: {}", e);
                continue;
            }
        }
    }
}

async fn handle_event_msg(
    event: gw::Event,
    forward_crc_ok: bool,
    forward_crc_invalid: bool,
    forward_crc_missing: bool,
) -> Result<()> {
    match event.event {
        Some(gw::event::Event::UplinkFrame(v)) => {
            if let Some(rx_info) = &v.rx_info
                && !((rx_info.crc_status() == gw::CrcStatus::CrcOk && forward_crc_ok)
                    || (rx_info.crc_status() == gw::CrcStatus::BadCrc && forward_crc_invalid)
                    || (rx_info.crc_status() == gw::CrcStatus::NoCrc && forward_crc_missing))
            {
                trace!(
                    "Ignoring uplink frame because of forward_crc_ flags, uplink_id: {}",
                    v.rx_info.as_ref().map(|v| v.uplink_id).unwrap_or_default(),
                );
                return Ok(());
            }

            info!(
                "Received uplink frame, uplink_id: {}",
                v.rx_info.as_ref().map(|v| v.uplink_id).unwrap_or_default(),
            );
            crate::lns::send_uplink(&v).await?;
        }
        Some(gw::event::Event::GatewayStats(v)) => {
            // BasicStation protocol does not have a stats message.
            // Stats are tracked internally by the LNS.
            trace!("Received gateway stats (not forwarded in BasicStation protocol)");
            if v.location.as_ref().is_some_and(crate::lns::is_gps_location) {
                crate::lns::note_backend_gps("location");
            }
        }
        Some(gw::event::Event::Mesh(_v)) => {
            trace!("Received mesh event (not supported in BasicStation protocol)");
        }
        None => {}
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ack(downlink_id: u32) -> gw::DownlinkTxAck {
        gw::DownlinkTxAck {
            downlink_id,
            items: vec![gw::DownlinkTxAckItem {
                status: gw::TxAckStatus::Ok.into(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn ack_with_wrong_downlink_id_is_failure() {
        assert!(check_ack_matches(7, &ack(7)).is_ok());
        let e = check_ack_matches(7, &ack(8)).unwrap_err().to_string();
        assert!(e.contains('7') && e.contains('8'), "{}", e);
        // An empty reply decodes to the all-default ack, which answers downlink 0.
        let empty = gw::DownlinkTxAck::decode(&[][..]).unwrap();
        let e = check_ack_matches(7, &empty).unwrap_err().to_string();
        assert!(e.contains("downlink_id 0 instead of 7"), "{}", e);
    }

    /// A command API peer that acks every downlink as OK, for the downlink after the one
    /// it was asked to send.
    fn wrong_id_peer(ctx: &zmq::Context) -> String {
        let router = ctx.socket(zmq::ROUTER).unwrap();
        router.set_linger(0).unwrap();
        router.bind("tcp://127.0.0.1:*").unwrap();
        let endpoint = router.get_last_endpoint().unwrap().unwrap();
        std::thread::spawn(move || {
            while let Ok(parts) = router.recv_multipart(0) {
                let [identity, empty, body] = parts.as_slice() else {
                    continue;
                };
                let Ok(gw::Command {
                    command: Some(gw::command::Command::SendDownlinkFrame(frame)),
                }) = gw::Command::decode(body.as_slice())
                else {
                    continue;
                };
                let reply = ack(frame.downlink_id + 1).encode_to_vec();
                let _ = router.send_multipart([identity.as_slice(), empty, &reply], 0);
            }
        });
        endpoint
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wrong_ack_id_fails_the_downlink() {
        let ctx = zmq::Context::new();
        let endpoint = wrong_id_peer(&ctx);
        let backend = Backend {
            gateway_id: "0016c001f156d7e5".into(),
            cmd: Arc::new(CommandSocket::connect(ctx, &endpoint).unwrap()),
        };
        let frame = gw::DownlinkFrame {
            downlink_id: 41,
            items: vec![gw::DownlinkFrameItem::default()],
            ..Default::default()
        };
        let e = backend.send_downlink_frame(frame).await.unwrap_err().to_string();
        assert!(e.contains("42 instead of 41"), "{}", e);
    }
}
