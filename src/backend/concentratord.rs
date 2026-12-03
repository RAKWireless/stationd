use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use chirpstack_api::{gw, prost::Message};
use log::{debug, error, info, trace, warn};

use super::Backend as BackendTrait;
use crate::config::Configuration;

pub struct Backend {
    gateway_id: String,
    ctx: zmq::Context,
    cmd_url: String,
    cmd_sock: Mutex<zmq::Socket>,
}

impl Backend {
    pub async fn setup(conf: &Configuration) -> Result<Self> {
        info!("Setting up ChirpStack Concentratord backend");

        let zmq_ctx = zmq::Context::new();

        info!(
            "Connecting to Concentratord event API, event_url: {}",
            conf.backend.concentratord.event_url
        );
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
        event_sock.connect(&conf.backend.concentratord.event_url)?;
        event_sock.set_subscribe("".as_bytes())?;

        info!(
            "Connecting to Concentratord command API, command_url: {}",
            conf.backend.concentratord.command_url
        );
        let cmd_sock = zmq_ctx.socket(zmq::REQ)?;
        cmd_sock.set_sndtimeo(1000)?;
        cmd_sock.connect(&conf.backend.concentratord.command_url)?;

        info!("Reading gateway id");

        // Request Gateway ID.
        let req = gw::Command {
            command: Some(gw::command::Command::GetGatewayId(
                gw::GetGatewayIdRequest {},
            )),
        };
        cmd_sock.send(req.encode_to_vec(), 0)?;

        // set poller so that we can timeout after 100ms
        let mut items = [cmd_sock.as_poll_item(zmq::POLLIN)];
        zmq::poll(&mut items, 100)?;
        if !items[0].is_readable() {
            return Err(anyhow!("Could not read gateway id"));
        }

        // Read response.
        let resp = cmd_sock.recv_bytes(0)?;
        let resp = gw::GetGatewayIdResponse::decode(resp.as_slice())?;
        if resp.gateway_id.len() != 16 {
            return Err(anyhow!(
                "Invalid Gateway ID length, gateway_id: {}",
                resp.gateway_id
            ));
        }
        info!("Received gateway id, gateway_id: {}", resp.gateway_id);

        let forward_crc_ok = conf.backend.filters.forward_crc_ok;
        let forward_crc_invalid = conf.backend.filters.forward_crc_invalid;
        let forward_crc_missing = conf.backend.filters.forward_crc_missing;

        let sockets = Arc::new(Mutex::new(EventSockets {
            event: event_sock,
            monitor,
        }));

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
            gateway_id: resp.gateway_id,
            ctx: zmq_ctx,
            cmd_url: conf.backend.concentratord.command_url.clone(),
            cmd_sock: Mutex::new(cmd_sock),
        })
    }

    fn send_command(&self, cmd: gw::Command) -> Result<Vec<u8>> {
        let cmd_bytes = cmd.encode_to_vec();

        for attempt in 0..3 {
            let res = || -> Result<Vec<u8>> {
                let cmd_sock = self.cmd_sock.lock().unwrap();
                cmd_sock.send(&cmd_bytes, 0)?;

                // set poller so that we can timeout after 100ms
                let mut items = [cmd_sock.as_poll_item(zmq::POLLIN)];
                zmq::poll(&mut items, 100)?;
                if !items[0].is_readable() {
                    return Err(anyhow!("Could not read response"));
                }

                let resp_b = cmd_sock.recv_bytes(0)?;
                Ok(resp_b)
            }();

            match res {
                Ok(resp) => return Ok(resp),
                Err(e) => {
                    error!(
                        "Concentratord command failed (attempt {}): {}",
                        attempt + 1,
                        e
                    );
                    if let Err(re) = self.reconnect_cmd_sock() {
                        error!(
                            "Re-connecting to Concentratord command API error: {}",
                            re
                        );
                    }
                }
            }
        }

        Err(anyhow!("Concentratord command failed after 3 attempts"))
    }

    fn reconnect_cmd_sock(&self) -> Result<()> {
        info!(
            "Re-connecting to Concentratord command API, command_url: {}",
            self.cmd_url
        );
        let mut cmd_sock = self.cmd_sock.lock().unwrap();
        *cmd_sock = self.ctx.socket(zmq::REQ)?;
        cmd_sock.set_sndtimeo(1000)?;
        cmd_sock.connect(&self.cmd_url)?;
        Ok(())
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
        let resp_b = self.send_command(cmd)?;
        let tx_ack = gw::DownlinkTxAck::decode(resp_b.as_slice())?;

        let ack_items: Vec<String> = tx_ack
            .items
            .iter()
            .map(|i| i.status().as_str_name().to_string())
            .collect();

        info!(
            "Received ack, items: {:?}, downlink_id: {}",
            ack_items, downlink_id
        );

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
        match self.send_command(cmd) {
            Ok(_) => {
                info!("Concentratord reconfigured successfully");
                Ok(())
            }
            Err(e) => {
                error!("Failed to reconfigure concentratord: {}", e);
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
