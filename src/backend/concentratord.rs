use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use chirpstack_api::{gw, prost::Message};
use log::{debug, error, info, trace, warn};

use super::{Backend as BackendTrait, NotSent, ReplyTimeout};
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
/// The wait before the first retry of the gateway-id read at start, and the longest.
const GATEWAY_ID_RETRY_FIRST: Duration = Duration::from_secs(1);
const GATEWAY_ID_RETRY_MAX: Duration = Duration::from_secs(5);
/// How often a held channel plan checks whether the hold is over.
const HOLD_POLL: Duration = Duration::from_millis(100);

/// Why the hold is in force, for the log.
const HOLD_AT_START: &str =
    "stationd has just started, and Concentratord may still be applying a plan sent before";
const HOLD_AFTER_PLAN: &str = "Concentratord is restarting to apply the channel plan";

/// Keeps commands away from Concentratord while it restarts to apply a channel plan.
///
/// Concentratord answers a plan, stops the radio about half a second later, and answers no
/// command until it is back, 3.0 to 3.9 s after its answer on the boards measured. Sent
/// straight to Concentratord, a command in that gap only times out. Through ChirpStack
/// Gateway Mesh it does lasting harm: the mesh gives up on Concentratord's reply after
/// 100 ms, and Gateway Mesh 4.1.3 and 4.1.4 then pass no command at all, plan or downlink,
/// until the mesh is restarted. So after each plan stationd sends Concentratord nothing for
/// a while: a downlink is refused here, and another plan waits.
///
/// The hold ends when the event socket shows Concentratord back, or when it runs out.
/// Behind Gateway Mesh the event socket is the mesh's, which stays up while Concentratord
/// restarts, so there it always runs out.
///
/// The hold is in force from start too, because a stationd that stopped just after sending
/// a plan leaves Concentratord restarting. The gateway-id read at start can't tell: Gateway
/// Mesh answers it itself.
struct RestartHold {
    length: Duration,
    /// When the hold ends, and why it is in force.
    until: Mutex<Option<(Instant, &'static str)>>,
}

impl RestartHold {
    /// A hold of `length`, in force from `now`. A zero length never holds.
    fn starting(length: Duration, now: Instant) -> RestartHold {
        let hold = RestartHold {
            length,
            until: Mutex::new(None),
        };
        hold.begin(now, HOLD_AT_START);
        hold
    }

    fn until(&self) -> MutexGuard<'_, Option<(Instant, &'static str)>> {
        self.until.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Holds from `now`, for `why`.
    fn begin(&self, now: Instant, why: &'static str) {
        if !self.length.is_zero() {
            *self.until() = Some((now + self.length, why));
        }
    }

    /// Concentratord is back: ends the hold. True if one was in force at `now`.
    fn end(&self, now: Instant) -> bool {
        matches!(self.until().take(), Some((end, _)) if now < end)
    }

    /// What is left of the hold at `now`, and why it is in force; `None` once it is over.
    fn remaining(&self, now: Instant) -> Option<(Duration, &'static str)> {
        let mut until = self.until();
        match *until {
            Some((end, why)) if now < end => Some((end - now, why)),
            _ => {
                *until = None;
                None
            }
        }
    }
}

/// The version stationd gives a channel plan: a CRC of the plan, so the same plan always
/// gets the same one. Concentratord keeps it and reports it in every stats message, which
/// is how stationd can tell that the plan it runs is stationd's.
fn plan_version(plan: &gw::GatewayConfiguration) -> String {
    let unversioned = gw::GatewayConfiguration {
        version: String::new(),
        ..plan.clone()
    };
    format!("stationd-{:08x}", crc32fast::hash(&unversioned.encode_to_vec()))
}

/// The plan version a stats message reports. Concentratord puts it in the metadata as
/// `config_version`; the message's own field is checked too, for a backend that uses it.
/// `None` when neither carries one, as with a backend that doesn't report versions.
fn stats_config_version(stats: &gw::GatewayStats) -> Option<&str> {
    match stats.metadata.get("config_version") {
        Some(v) => Some(v),
        None => (!stats.config_version.is_empty()).then_some(stats.config_version.as_str()),
    }
}

/// What a stats message says about the plan stationd applied.
#[derive(Debug, PartialEq, Eq)]
enum PlanReport {
    /// Concentratord runs it: logged once per plan.
    Running,
    /// Concentratord runs another plan, `expected` being stationd's.
    Other { expected: String },
    /// It still runs the same other plan after stationd applied its own again: reapplying
    /// once more wouldn't help, and each attempt restarts the radio.
    StillOther { expected: String },
}

/// Checks the plan Concentratord reports against the one it acknowledged. Concentratord
/// restarts to apply a plan and keeps it across those restarts, but a restart of any other
/// kind (a crash, a service restart) brings it back on the plan in its own configuration.
/// Straight on Concentratord stationd sees every restart and reconnects; behind ChirpStack
/// Gateway Mesh it sees none, since the event socket is the mesh's, so only the version in
/// Concentratord's stats shows that the plan is gone.
#[derive(Default)]
struct PlanCheck {
    state: Mutex<PlanState>,
}

#[derive(Default)]
struct PlanState {
    /// The plan stationd last applied, and when Concentratord acknowledged it; `None`
    /// before the first plan, after a failed one, and once a mismatch is reported.
    applied: Option<(String, Instant)>,
    running_reported: bool,
    /// What Concentratord ran instead, the last time that made stationd apply its plan again.
    last_other: Option<String>,
}

impl PlanCheck {
    fn state(&self) -> MutexGuard<'_, PlanState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Concentratord acknowledged `version` at `now`; `None` when the plan failed.
    fn applied(&self, version: Option<String>, now: Instant) {
        let mut st = self.state();
        st.applied = version.map(|v| (v, now));
        st.running_reported = false;
    }

    /// Takes the version a stats message reports at `now`. Stats sent before the restart
    /// that applies the plan still carry the plan before it, so for the restart window
    /// after the acknowledgement they don't count.
    fn report(&self, running: &str, now: Instant) -> Option<PlanReport> {
        let mut st = self.state();
        let (expected, at) = st.applied.clone()?;
        if now.saturating_duration_since(at) < crate::lns::session::EXPECTED_RESTART_WINDOW {
            return None;
        }
        if running == expected {
            st.last_other = None;
            if st.running_reported {
                return None;
            }
            st.running_reported = true;
            return Some(PlanReport::Running);
        }
        st.applied = None;
        if st.last_other.as_deref() == Some(running) {
            return Some(PlanReport::StillOther { expected });
        }
        st.last_other = Some(running.to_string());
        Some(PlanReport::Other { expected })
    }
}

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

/// Reads the gateway ID. Blocking.
fn read_gateway_id(cmd: &CommandSocket) -> Result<String> {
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
    Ok(resp.gateway_id)
}

/// Reads the gateway ID, trying again until Concentratord answers. It answers no command
/// while it restarts, which takes about 3 s, for example to apply a plan a stationd that
/// has just stopped sent; and at boot it may not be running yet. Each failure is logged:
/// exiting instead would leave the reason on stderr, which the OpenWrt service doesn't
/// keep, and the radio deaf for another 5 s until the service manager starts stationd
/// again. The wait doubles up to `GATEWAY_ID_RETRY_MAX`, to keep the log readable when
/// Concentratord stays away.
async fn wait_for_gateway_id(cmd: &Arc<CommandSocket>) -> String {
    let mut wait = GATEWAY_ID_RETRY_FIRST;
    loop {
        let sock = cmd.clone();
        let result = match tokio::task::spawn_blocking(move || read_gateway_id(&sock)).await {
            Ok(r) => r,
            Err(e) => Err(e.into()),
        };
        match result {
            Ok(gateway_id) => return gateway_id,
            Err(e) => warn!("{:#}; trying again in {:?}", e, wait),
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(GATEWAY_ID_RETRY_MAX);
    }
}

pub struct Backend {
    gateway_id: String,
    cmd: Arc<CommandSocket>,
    hold: Arc<RestartHold>,
    plan: Arc<PlanCheck>,
}

impl Backend {
    pub async fn setup(conf: &Configuration) -> Result<Self> {
        info!("Setting up ChirpStack Concentratord backend");
        let hold = Arc::new(RestartHold::starting(
            conf.backend.concentratord.restart_hold,
            Instant::now(),
        ));

        let event_url = conf.backend.concentratord.event_url.clone();
        let command_url = conf.backend.concentratord.command_url.clone();
        // Every ZMQ call blocks, so the sockets are set up on the blocking pool.
        let (sockets, cmd) = tokio::task::spawn_blocking(move || {
            Self::connect(&event_url, &command_url)
        })
        .await??;
        let cmd = Arc::new(cmd);

        let forward_crc_ok = conf.backend.filters.forward_crc_ok;
        let forward_crc_invalid = conf.backend.filters.forward_crc_invalid;
        let forward_crc_missing = conf.backend.filters.forward_crc_missing;

        let sockets = Arc::new(Mutex::new(sockets));
        let plan = Arc::new(PlanCheck::default());

        tokio::spawn({
            let sockets = sockets.clone();
            let hold = hold.clone();
            let plan = plan.clone();
            async move {
                event_loop(
                    sockets,
                    hold,
                    plan,
                    forward_crc_ok,
                    forward_crc_invalid,
                    forward_crc_missing,
                )
                .await;
            }
        });

        let gateway_id = wait_for_gateway_id(&cmd).await;
        Ok(Backend {
            gateway_id,
            cmd,
            hold,
            plan,
        })
    }

    /// Connects the event and command sockets. Blocking.
    fn connect(event_url: &str, command_url: &str) -> Result<(EventSockets, CommandSocket)> {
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

        Ok((
            EventSockets {
                event: event_sock,
                monitor,
            },
            cmd,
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

    /// Waits until the restart hold is over.
    async fn wait_for_hold(&self) {
        let mut logged = false;
        while let Some((left, why)) = self.hold.remaining(Instant::now()) {
            if !logged {
                info!(
                    "Holding the channel plan for up to {:.1}s: {}",
                    left.as_secs_f64(),
                    why
                );
                logged = true;
            }
            tokio::time::sleep(left.min(HOLD_POLL)).await;
        }
    }
}

#[async_trait]
impl BackendTrait for Backend {
    async fn get_gateway_id(&self) -> Result<String> {
        Ok(self.gateway_id.clone())
    }

    async fn send_downlink_frame(&self, pl: gw::DownlinkFrame) -> Result<gw::DownlinkTxAck> {
        // Refused rather than held: a downlink's window is long gone by the time the hold
        // ends, and the radio is off while Concentratord restarts.
        if let Some((left, why)) = self.hold.remaining(Instant::now()) {
            return Err(NotSent {
                reason: format!("{} (hold ends within {:.1}s)", why, left.as_secs_f64()),
            }
            .into());
        }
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

    async fn send_configuration_command(&self, mut pl: gw::GatewayConfiguration) -> Result<()> {
        self.wait_for_hold().await;
        pl.version = plan_version(&pl);
        let version = pl.version.clone();
        info!("Sending configuration command, version: {}", version);

        // Concentratord answers, then restarts to apply the configuration. Mark that
        // restart as expected before sending: it must also cover a reply that times out
        // and a command that is sent again.
        crate::lns::session::expect_backend_restart();

        let cmd = gw::Command {
            command: Some(gw::command::Command::SetGatewayConfiguration(pl)),
        };
        let result = self
            .request(
                "SetGatewayConfiguration",
                cmd,
                COMMAND_REPLY_TIMEOUT,
                COMMAND_ATTEMPTS,
            )
            .await;
        // Held whatever the answer: an attempt whose reply never came may still have been
        // applied, and then Concentratord is restarting too. Begun once the answer is in:
        // Concentratord answers before it restarts, so the restart that ends the hold
        // comes after.
        self.hold.begin(Instant::now(), HOLD_AFTER_PLAN);
        match result {
            Ok(_) => {
                self.plan.applied(Some(version), Instant::now());
                info!("Concentratord reconfigured successfully");
                Ok(())
            }
            Err(e) => {
                self.plan.applied(None, Instant::now());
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
    hold: Arc<RestartHold>,
    plan: Arc<PlanCheck>,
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
                    // Concentratord binds its command socket right after its event socket,
                    // and this socket only notices at its next reconnect attempt, 120 to
                    // 210 ms later on the bench: commands are taken again by then.
                    if hold.end(Instant::now()) {
                        debug!("Concentratord is back; the restart hold is over");
                        // The restart the hold was waiting for, so an expected one. After a
                        // plan, the session expects it already. At start it is the restart
                        // for a plan sent before this stationd started: nothing has been
                        // forwarded yet, so the LNS connection, which may have just opened,
                        // needn't be reopened.
                        crate::lns::session::expect_backend_restart();
                    }
                    crate::lns::session::backend_restarted();
                }
            }
            Ok(Polled::Event(v)) => {
                if let Err(err) = handle_event_msg(
                    *v,
                    &plan,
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

/// Acts on what a stats message says about stationd's plan.
fn check_plan(plan: &PlanCheck, running: &str, now: Instant) {
    match plan.report(running, now) {
        None => {}
        Some(PlanReport::Running) => {
            info!("Concentratord runs the channel plan stationd applied, version: {}", running);
        }
        Some(PlanReport::Other { expected }) => {
            warn!(
                "Concentratord runs channel plan version {:?}, not {}, the one stationd applied: it may have restarted on its own; reconnecting to the LNS to apply the plan again",
                running, expected
            );
            crate::lns::request_reconnect("Concentratord runs another channel plan");
        }
        Some(PlanReport::StillOther { expected }) => {
            error!(
                "Concentratord still runs channel plan version {:?}, not {}, after stationd applied its plan again; not reapplying it until the next plan. Does another client configure this Concentratord?",
                running, expected
            );
        }
    }
}

async fn handle_event_msg(
    event: gw::Event,
    plan: &PlanCheck,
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

            crate::lns::send_uplink(&v).await?;
        }
        Some(gw::event::Event::GatewayStats(v)) => {
            // BasicStation protocol does not have a stats message.
            // Stats are tracked internally by the LNS.
            trace!("Received gateway stats (not forwarded in BasicStation protocol)");
            if v.location.as_ref().is_some_and(crate::lns::is_gps_location) {
                crate::lns::note_backend_gps("location");
            }
            if let Some(running) = stats_config_version(&v) {
                check_plan(plan, running, Instant::now());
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
            hold: Arc::new(RestartHold::starting(Duration::ZERO, Instant::now())),
            plan: Arc::new(PlanCheck::default()),
        };
        let frame = gw::DownlinkFrame {
            downlink_id: 41,
            items: vec![gw::DownlinkFrameItem::default()],
            ..Default::default()
        };
        let e = backend.send_downlink_frame(frame).await.unwrap_err().to_string();
        assert!(e.contains("42 instead of 41"), "{}", e);
    }

    /// A command API peer that leaves the first `ignored` requests unanswered, as
    /// Concentratord does while it restarts, then answers each with the gateway ID. Returns
    /// its endpoint and the count of requests it got.
    fn late_gateway_id_peer(
        ctx: &zmq::Context,
        ignored: u32,
    ) -> (String, Arc<std::sync::atomic::AtomicU32>) {
        use std::sync::atomic::{AtomicU32, Ordering};
        let router = ctx.socket(zmq::ROUTER).unwrap();
        router.set_linger(0).unwrap();
        router.bind("tcp://127.0.0.1:*").unwrap();
        let endpoint = router.get_last_endpoint().unwrap().unwrap();
        let seen = Arc::new(AtomicU32::new(0));
        let counter = seen.clone();
        std::thread::spawn(move || {
            while let Ok(parts) = router.recv_multipart(0) {
                let [identity, empty, _body] = parts.as_slice() else {
                    continue;
                };
                if counter.fetch_add(1, Ordering::SeqCst) < ignored {
                    continue;
                }
                let reply = gw::GetGatewayIdResponse {
                    gateway_id: "0016c001f156d7e5".into(),
                }
                .encode_to_vec();
                let _ = router.send_multipart([identity.as_slice(), empty, &reply], 0);
            }
        });
        (endpoint, seen)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setup_waits_for_the_gateway_id() {
        let ctx = zmq::Context::new();
        let (command_url, seen) = late_gateway_id_peer(&ctx, COMMAND_ATTEMPTS);
        let events = ctx.socket(zmq::PUB).unwrap();
        events.bind("tcp://127.0.0.1:*").unwrap();
        let mut conf = Configuration::default();
        conf.backend.concentratord.event_url = events.get_last_endpoint().unwrap().unwrap();
        conf.backend.concentratord.command_url = command_url;

        let backend = Backend::setup(&conf).await.expect("waits instead of failing");
        assert_eq!(backend.get_gateway_id().await.unwrap(), "0016c001f156d7e5");
        assert_eq!(
            seen.load(std::sync::atomic::Ordering::SeqCst),
            COMMAND_ATTEMPTS + 1,
            "one unanswered round, then the read that was answered"
        );
    }

    fn channel(frequency: u32) -> gw::ChannelConfiguration {
        gw::ChannelConfiguration {
            frequency,
            ..Default::default()
        }
    }

    #[test]
    fn plan_version_follows_the_plan() {
        let plan = |freqs: &[u32]| gw::GatewayConfiguration {
            channels: freqs.iter().copied().map(channel).collect(),
            ..Default::default()
        };
        let a = plan_version(&plan(&[868_100_000, 868_300_000]));
        assert!(a.starts_with("stationd-") && a.len() == "stationd-".len() + 8, "{}", a);
        assert_eq!(a, plan_version(&plan(&[868_100_000, 868_300_000])), "same plan, same version");
        assert_ne!(a, plan_version(&plan(&[868_100_000, 868_500_000])));
        let versioned = gw::GatewayConfiguration {
            version: a.clone(),
            ..plan(&[868_100_000, 868_300_000])
        };
        assert_eq!(plan_version(&versioned), a, "a version already set doesn't change it");
    }

    #[test]
    fn stats_version_from_metadata_or_field() {
        let mut stats = gw::GatewayStats::default();
        assert_eq!(stats_config_version(&stats), None, "a backend that reports none");
        stats.config_version = "v-field".into();
        assert_eq!(stats_config_version(&stats), Some("v-field"));
        stats.metadata.insert("config_version".into(), String::new());
        assert_eq!(
            stats_config_version(&stats),
            Some(""),
            "Concentratord's metadata wins, empty after it restarted on its own plan"
        );
    }

    #[test]
    fn plan_check_reports_once_and_reapplies_once() {
        let t0 = Instant::now();
        let window = crate::lns::session::EXPECTED_RESTART_WINDOW;
        let check = PlanCheck::default();
        assert_eq!(check.report("", t0), None, "no plan applied yet");

        check.applied(Some("stationd-a".into()), t0);
        assert_eq!(check.report("", t0 + SECOND), None, "stats from before the restart");
        assert_eq!(check.report("stationd-a", t0 + window), Some(PlanReport::Running));
        assert_eq!(check.report("stationd-a", t0 + 2 * window), None, "logged once");

        // Concentratord came back on its own plan: reapply once.
        assert_eq!(
            check.report("", t0 + 3 * window),
            Some(PlanReport::Other {
                expected: "stationd-a".into()
            })
        );
        assert_eq!(check.report("", t0 + 3 * window), None, "reported once");

        // Applied again, and still the other plan: no second reapply.
        let t1 = t0 + 4 * window;
        check.applied(Some("stationd-a".into()), t1);
        assert_eq!(
            check.report("", t1 + window),
            Some(PlanReport::StillOther {
                expected: "stationd-a".into()
            })
        );

        // Once it runs stationd's plan again, the next loss reapplies again.
        let t2 = t1 + 2 * window;
        check.applied(Some("stationd-a".into()), t2);
        assert_eq!(check.report("stationd-a", t2 + window), Some(PlanReport::Running));
        assert_eq!(
            check.report("", t2 + 2 * window),
            Some(PlanReport::Other {
                expected: "stationd-a".into()
            })
        );

        check.applied(None, t2 + 3 * window);
        assert_eq!(check.report("", t2 + 5 * window), None, "a failed plan has nothing to check");
    }

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn hold_is_in_force_from_start_and_runs_out() {
        let t0 = Instant::now();
        let hold = RestartHold::starting(5 * SECOND, t0);
        assert_eq!(hold.remaining(t0), Some((5 * SECOND, HOLD_AT_START)));
        assert_eq!(hold.remaining(t0 + 4 * SECOND), Some((SECOND, HOLD_AT_START)));
        assert_eq!(hold.remaining(t0 + 5 * SECOND), None);
        assert!(!hold.end(t0 + 6 * SECOND), "nothing left to end");
    }

    #[test]
    fn hold_after_a_plan_ends_when_concentratord_is_back() {
        let t0 = Instant::now();
        let hold = RestartHold::starting(5 * SECOND, t0);
        hold.begin(t0 + 6 * SECOND, HOLD_AFTER_PLAN);
        assert_eq!(hold.remaining(t0 + 7 * SECOND), Some((4 * SECOND, HOLD_AFTER_PLAN)));
        assert!(hold.end(t0 + 9 * SECOND));
        assert_eq!(hold.remaining(t0 + 9 * SECOND), None);
        assert!(!hold.end(t0 + 9 * SECOND), "ended once");
    }

    #[test]
    fn zero_hold_never_holds() {
        let t0 = Instant::now();
        let hold = RestartHold::starting(Duration::ZERO, t0);
        assert_eq!(hold.remaining(t0), None);
        hold.begin(t0, HOLD_AFTER_PLAN);
        assert_eq!(hold.remaining(t0), None);
    }
}
