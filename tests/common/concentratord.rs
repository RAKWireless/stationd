//! A fake ChirpStack Concentratord: the ZMQ event and command API, with configurable
//! acknowledgements, reply delays and restarts.
//!
//! One thread owns both sockets. The event socket is XPUB rather than PUB so the fake can
//! see when the forwarder's SUB socket has subscribed, instead of sleeping and hoping.
//!
//! The command socket is ROUTER rather than the REP that Concentratord uses. The forwarder's
//! REQ socket cannot tell the difference, but a REP socket must answer each request before
//! it can read the next, so a request the fake chooses not to answer would wedge it. A
//! ROUTER socket just leaves that request unanswered and keeps serving the ones after it,
//! including those the forwarder sends on the replacement REQ socket it opens after a
//! timeout. That replacement connects with a new identity, and ROUTER silently drops a
//! reply addressed to an identity that has gone (`ZMQ_ROUTER_MANDATORY` stays off), so a
//! late reply never reaches the new socket: Concentratord's REP would lose it too.

use std::collections::HashMap;
use std::fmt;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use chirpstack_api::{gw, prost::Message};

pub use super::sim::UplinkSpec;
use super::sim::{self, CountUs};

/// How `SendDownlinkFrame` is acknowledged.
#[derive(Debug, Clone)]
pub enum AckPolicy {
    /// The same per-item statuses for every downlink.
    Fixed(Vec<gw::TxAckStatus>),
    /// One status list per downlink, round robin. Resends of a downlink keep its list.
    Cycle(Vec<Vec<gw::TxAckStatus>>),
}

impl Default for AckPolicy {
    fn default() -> Self {
        AckPolicy::Fixed(vec![gw::TxAckStatus::Ok])
    }
}

/// Whether `SetGatewayConfiguration` is answered. `Drop` never answers it, which is how a
/// backend that fails to apply a configuration looks to the forwarder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigReply {
    Ok,
    Drop,
}

/// What caused a restart; it appears in the restart's log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Timer,
    Signal,
    Test,
    Configuration,
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Trigger::Timer => "timer",
            Trigger::Signal => "signal",
            Trigger::Test => "test",
            Trigger::Configuration => "configuration",
        })
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub gateway_id: String,
    /// `ipc:///…`, or `tcp://127.0.0.1:*` for a free port.
    pub event_bind: String,
    pub command_bind: String,
    pub start_count_us: u32,
    /// Stamp uplinks with `time_since_gps_epoch` from the system clock.
    pub gps_time: bool,
    pub ack: AckPolicy,
    pub response_delay: Duration,
    /// `count_us` right after a restart.
    pub restart_start_count_us: u32,
    /// How long the sockets stay closed during a restart.
    pub restart_down: Duration,
    /// Restart after answering every `SetGatewayConfiguration`, as Concentratord does to
    /// apply a new configuration.
    pub restart_on_configuration: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            gateway_id: "0016c001f156d7e5".into(),
            event_bind: "tcp://127.0.0.1:*".into(),
            command_bind: "tcp://127.0.0.1:*".into(),
            start_count_us: 0,
            gps_time: false,
            ack: AckPolicy::default(),
            response_delay: Duration::ZERO,
            restart_start_count_us: 0,
            restart_down: Duration::from_secs(1),
            restart_on_configuration: false,
        }
    }
}

/// A command the fake received, in arrival order.
#[derive(Debug, Clone)]
pub enum Recorded {
    GetGatewayId,
    SetGatewayConfiguration(gw::GatewayConfiguration),
    SendDownlinkFrame {
        frame: gw::DownlinkFrame,
        /// How many times this `downlink_id` has been received, this one included.
        seen: u32,
        statuses: Vec<gw::TxAckStatus>,
    },
    Other(String),
}

enum Control {
    Publish(Vec<u8>),
    Restart(Trigger),
}

struct Shared {
    opts: Options,
    ack: AckPolicy,
    response_delay: Duration,
    config_reply: ConfigReply,
    restart_on_configuration: bool,
    counter: CountUs,
    uplinks: u32,
    recorded: Vec<Recorded>,
    seen: HashMap<u32, u32>,
    cycle_next: usize,
    cycle_assigned: HashMap<u32, usize>,
    last_configuration: Option<gw::GatewayConfiguration>,
    configurations: u32,
    applied: u32,
    restarts: u32,
    subscribed: bool,
    busy: bool,
    last_activity: Instant,
    event_endpoint: String,
    command_endpoint: String,
}

pub struct Handle {
    control: mpsc::Sender<Control>,
    shared: Arc<Mutex<Shared>>,
}

struct Sockets {
    event: zmq::Socket,
    command: zmq::Socket,
}

fn remove_ipc_file(endpoint: &str) {
    if let Some(path) = endpoint.strip_prefix("ipc://") {
        let _ = std::fs::remove_file(path);
    }
}

fn bind(ctx: &zmq::Context, event: &str, command: &str) -> Result<(Sockets, String, String)> {
    remove_ipc_file(event);
    remove_ipc_file(command);

    let event_sock = ctx.socket(zmq::XPUB)?;
    event_sock.set_linger(0)?;
    event_sock.set_xpub_verbose(true)?;
    event_sock
        .bind(event)
        .with_context(|| format!("bind event socket {}", event))?;

    let command_sock = ctx.socket(zmq::ROUTER)?;
    command_sock.set_linger(0)?;
    command_sock
        .bind(command)
        .with_context(|| format!("bind command socket {}", command))?;

    let resolved = |s: &zmq::Socket| -> Result<String> {
        s.get_last_endpoint()?
            .map_err(|_| anyhow::anyhow!("endpoint is not UTF-8"))
    };
    let event_ep = resolved(&event_sock)?;
    let command_ep = resolved(&command_sock)?;
    Ok((
        Sockets {
            event: event_sock,
            command: command_sock,
        },
        event_ep,
        command_ep,
    ))
}

impl Handle {
    pub fn spawn(opts: Options) -> Result<Handle> {
        let shared = Arc::new(Mutex::new(Shared {
            ack: opts.ack.clone(),
            response_delay: opts.response_delay,
            config_reply: ConfigReply::Ok,
            restart_on_configuration: opts.restart_on_configuration,
            counter: CountUs::new(opts.start_count_us),
            uplinks: 0,
            recorded: Vec::new(),
            seen: HashMap::new(),
            cycle_next: 0,
            cycle_assigned: HashMap::new(),
            last_configuration: None,
            configurations: 0,
            applied: 0,
            restarts: 0,
            subscribed: false,
            busy: false,
            last_activity: Instant::now(),
            event_endpoint: String::new(),
            command_endpoint: String::new(),
            opts: opts.clone(),
        }));

        let (control_tx, control_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        thread::Builder::new()
            .name("fake-concentratord".into())
            .spawn({
                let shared = shared.clone();
                move || {
                    let ctx = zmq::Context::new();
                    let sockets = match bind(&ctx, &opts.event_bind, &opts.command_bind) {
                        Ok((sockets, event_ep, command_ep)) => {
                            let mut s = shared.lock().unwrap();
                            s.event_endpoint = event_ep;
                            s.command_endpoint = command_ep;
                            drop(s);
                            let _ = ready_tx.send(Ok(()));
                            sockets
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };
                    engine(ctx, sockets, shared, control_rx);
                }
            })?;
        ready_rx
            .recv()
            .context("fake Concentratord thread exited before binding")??;

        Ok(Handle {
            control: control_tx,
            shared,
        })
    }

    fn state(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    fn wait_until(&self, timeout: Duration, what: &str, cond: impl Fn(&Shared) -> bool) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            if cond(&self.state()) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                anyhow::bail!("fake Concentratord: {} not seen within {:?}", what, timeout);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The event endpoint actually bound, with a wildcard port resolved.
    pub fn event_endpoint(&self) -> String {
        self.state().event_endpoint.clone()
    }

    pub fn command_endpoint(&self) -> String {
        self.state().command_endpoint.clone()
    }

    /// Waits until a SUB socket has subscribed to the current event socket.
    pub fn wait_subscriber(&self, timeout: Duration) -> Result<()> {
        self.wait_until(timeout, "a subscriber", |s| s.subscribed)
    }

    /// Waits until no request has arrived and no reply has been owed for `quiet`.
    pub fn wait_idle(&self, quiet: Duration, timeout: Duration) -> Result<()> {
        self.wait_until(timeout, "an idle command socket", |s| {
            !s.busy && s.last_activity.elapsed() >= quiet
        })
    }

    /// Waits until the running total of restarts reaches `n`.
    pub fn wait_restarts(&self, n: u32, timeout: Duration) -> Result<()> {
        self.wait_until(timeout, "the restart", |s| s.restarts >= n)
    }

    /// Waits until `n` configurations have been answered and applied in total.
    pub fn wait_applied(&self, n: u32, timeout: Duration) -> Result<()> {
        self.wait_until(timeout, "the configuration", |s| s.applied >= n)
    }

    /// Publishes one uplink and returns the `count_us` it carries.
    pub fn publish_uplink(&self, up: UplinkSpec) -> u32 {
        let (bytes, count_us) = {
            let mut s = self.state();
            let count_us = s.counter.now();
            s.uplinks += 1;
            let gps = s.opts.gps_time.then(SystemTime::now);
            let frame = sim::uplink_frame(&up, count_us, s.uplinks, gps);
            println!(
                "uplink #{} count_us=0x{:08x} freq={} gps={}",
                s.uplinks,
                count_us,
                up.frequency,
                if gps.is_some() { "on" } else { "off" }
            );
            let event = gw::Event {
                event: Some(gw::event::Event::UplinkFrame(frame)),
            };
            (event.encode_to_vec(), count_us)
        };
        let _ = self.control.send(Control::Publish(bytes));
        count_us
    }

    pub fn publish_stats(&self) {
        self.publish_stats_inner(None);
    }

    /// Publishes gateway stats carrying a location with source GPS, as Concentratord does
    /// with a GPS fix, and also with static coordinates from its configuration.
    pub fn publish_stats_with_location(&self, lat: f64, lon: f64, alt: f64) {
        self.publish_stats_inner(Some(chirpstack_api::common::Location {
            latitude: lat,
            longitude: lon,
            altitude: alt,
            source: chirpstack_api::common::LocationSource::Gps.into(),
            accuracy: 0.0,
        }));
    }

    /// Stats carry the version of the configuration applied, in the metadata as
    /// `config_version`, empty with none, as Concentratord's do.
    fn publish_stats_inner(&self, location: Option<chirpstack_api::common::Location>) {
        let (gateway_id, config_version) = {
            let s = self.state();
            let version = s.last_configuration.as_ref().map(|c| c.version.clone());
            (s.opts.gateway_id.clone(), version.unwrap_or_default())
        };
        match &location {
            Some(l) => println!(
                "gateway stats published, config_version {:?}, location {} {} {} (GPS)",
                config_version, l.latitude, l.longitude, l.altitude
            ),
            None => println!("gateway stats published, config_version {:?}", config_version),
        }
        let event = gw::Event {
            event: Some(gw::event::Event::GatewayStats(gw::GatewayStats {
                gateway_id,
                location,
                metadata: HashMap::from([("config_version".to_string(), config_version)]),
                ..Default::default()
            })),
        };
        let _ = self.control.send(Control::Publish(event.encode_to_vec()));
    }

    /// Drops the applied configuration with no restart the forwarder can see: Concentratord
    /// behind Gateway Mesh after it restarted on its own and came back on its file plan.
    pub fn forget_configuration(&self) {
        self.state().last_configuration = None;
    }

    /// Restarts as a test asked; see `restart_by`.
    pub fn restart(&self) {
        self.restart_by(Trigger::Test);
    }

    /// Closes both sockets, waits `restart_down`, rebinds the same endpoints, resets the
    /// counter and forgets the stored configuration. Returns at once; `wait_restarts`
    /// waits for it.
    pub fn restart_by(&self, trigger: Trigger) {
        let _ = self.control.send(Control::Restart(trigger));
    }

    pub fn set_ack(&self, p: AckPolicy) {
        let mut s = self.state();
        s.ack = p;
        s.cycle_next = 0;
        s.cycle_assigned.clear();
    }

    pub fn set_response_delay(&self, d: Duration) {
        self.state().response_delay = d;
    }

    pub fn set_config_reply(&self, r: ConfigReply) {
        self.state().config_reply = r;
    }

    pub fn set_restart_on_configuration(&self, on: bool) {
        self.state().restart_on_configuration = on;
    }

    /// Back to the options given to `spawn`: ack policy, response delay, configuration
    /// reply and restart on configuration.
    pub fn restore_defaults(&self) {
        let mut s = self.state();
        s.ack = s.opts.ack.clone();
        s.response_delay = s.opts.response_delay;
        s.config_reply = ConfigReply::Ok;
        s.restart_on_configuration = s.opts.restart_on_configuration;
        s.cycle_next = 0;
        s.cycle_assigned.clear();
    }

    pub fn commands(&self) -> Vec<Recorded> {
        self.state().recorded.clone()
    }

    /// The downlinks received since the last `clear`, with their `seen` counts and the
    /// statuses they were acknowledged with.
    pub fn downlinks(&self) -> Vec<(gw::DownlinkFrame, u32, Vec<gw::TxAckStatus>)> {
        self.commands()
            .into_iter()
            .filter_map(|c| match c {
                Recorded::SendDownlinkFrame {
                    frame,
                    seen,
                    statuses,
                } => Some((frame, seen, statuses)),
                _ => None,
            })
            .collect()
    }

    /// The configuration currently applied, if any. A plain restart forgets it.
    pub fn last_configuration(&self) -> Option<gw::GatewayConfiguration> {
        self.state().last_configuration.clone()
    }

    /// Running total of `SetGatewayConfiguration` requests received.
    pub fn configurations(&self) -> u32 {
        self.state().configurations
    }

    /// Running total of configurations answered and applied.
    pub fn applied(&self) -> u32 {
        self.state().applied
    }

    /// Running total of restarts; `clear` leaves it.
    pub fn restarts(&self) -> u32 {
        self.state().restarts
    }

    /// Clears the recorded commands and the per-downlink `seen` counts.
    pub fn clear(&self) {
        let mut s = self.state();
        s.recorded.clear();
        s.seen.clear();
    }
}

fn engine(
    ctx: zmq::Context,
    mut sockets: Sockets,
    shared: Arc<Mutex<Shared>>,
    control: mpsc::Receiver<Control>,
) {
    loop {
        loop {
            match control.try_recv() {
                Ok(Control::Publish(bytes)) => {
                    let _ = sockets.event.send(bytes, 0);
                }
                Ok(Control::Restart(trigger)) => {
                    sockets = restart(&ctx, sockets, &shared, trigger);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }

        let (command_ready, event_ready) = {
            let mut items = [
                sockets.command.as_poll_item(zmq::POLLIN),
                sockets.event.as_poll_item(zmq::POLLIN),
            ];
            if zmq::poll(&mut items, 10).is_err() {
                continue;
            }
            (items[0].is_readable(), items[1].is_readable())
        };

        if event_ready {
            while let Ok(msg) = sockets.event.recv_bytes(zmq::DONTWAIT) {
                if msg.first() == Some(&1) {
                    shared.lock().unwrap().subscribed = true;
                }
            }
        }

        if command_ready
            && let Ok(frames) = sockets.command.recv_multipart(zmq::DONTWAIT)
            && handle_command(&sockets, &shared, frames)
        {
            sockets = restart(&ctx, sockets, &shared, Trigger::Configuration);
        }
    }
}

fn reply(sockets: &Sockets, identity: &[u8], body: &[u8]) {
    let _ = sockets
        .command
        .send_multipart([identity, &[][..], body], 0);
}

/// Handles one request. Returns true when a restart on configuration is due.
fn handle_command(sockets: &Sockets, shared: &Arc<Mutex<Shared>>, frames: Vec<Vec<u8>>) -> bool {
    // A request from a REQ socket arrives as: identity, empty delimiter, body.
    if frames.len() != 3 || !frames[1].is_empty() {
        return false;
    }
    let identity = &frames[0];
    let body = &frames[2];
    {
        let mut s = shared.lock().unwrap();
        s.busy = true;
        s.last_activity = Instant::now();
    }

    let restart = match gw::Command::decode(body.as_slice()).map(|c| c.command) {
        Ok(Some(gw::command::Command::GetGatewayId(_))) => {
            let gateway_id = {
                let mut s = shared.lock().unwrap();
                s.recorded.push(Recorded::GetGatewayId);
                s.opts.gateway_id.clone()
            };
            println!("GetGatewayId -> {}", gateway_id);
            reply(
                sockets,
                identity,
                &gw::GetGatewayIdResponse { gateway_id }.encode_to_vec(),
            );
            false
        }
        Ok(Some(gw::command::Command::SetGatewayConfiguration(cfg))) => {
            log_configuration(&cfg);
            let (answer, restart) = {
                let mut s = shared.lock().unwrap();
                s.configurations += 1;
                s.recorded.push(Recorded::SetGatewayConfiguration(cfg.clone()));
                let answer = s.config_reply == ConfigReply::Ok;
                if answer {
                    s.applied += 1;
                    s.last_configuration = Some(cfg);
                }
                (answer, answer && s.restart_on_configuration)
            };
            if answer {
                reply(sockets, identity, &[]);
            } else {
                println!("SetGatewayConfiguration left unanswered");
            }
            restart
        }
        Ok(Some(gw::command::Command::SendDownlinkFrame(frame))) => {
            let (ack, delay) = {
                let mut s = shared.lock().unwrap();
                let id = frame.downlink_id;
                let seen = {
                    let n = s.seen.entry(id).or_insert(0);
                    *n += 1;
                    *n
                };
                let statuses = statuses_for(&mut s, id);
                let items = sim::ack_items(&statuses, frame.items.len());
                let delay = s.response_delay;
                let names: Vec<&str> = items.iter().map(|i| i.status().as_str_name()).collect();
                println!(
                    "SendDownlinkFrame downlink_id={} seen={} items={} statuses=[{}] delay_ms={}",
                    id,
                    seen,
                    frame.items.len(),
                    names.join(","),
                    delay.as_millis()
                );
                let ack = gw::DownlinkTxAck {
                    gateway_id: s.opts.gateway_id.clone(),
                    downlink_id: id,
                    items: items.clone(),
                    ..Default::default()
                };
                s.recorded.push(Recorded::SendDownlinkFrame {
                    frame,
                    seen,
                    statuses: items.iter().map(|i| i.status()).collect(),
                });
                (ack, delay)
            };
            // Concentratord handles commands one at a time, so a slow reply holds up
            // whatever arrives behind it.
            if !delay.is_zero() {
                thread::sleep(delay);
            }
            reply(sockets, identity, &ack.encode_to_vec());
            false
        }
        Ok(other) => {
            let name = format!("{:?}", other);
            println!("Unhandled command: {}", name);
            shared.lock().unwrap().recorded.push(Recorded::Other(name));
            reply(sockets, identity, &[]);
            false
        }
        Err(e) => {
            println!("Undecodable command: {}", e);
            reply(sockets, identity, &[]);
            false
        }
    };

    let mut s = shared.lock().unwrap();
    s.busy = false;
    s.last_activity = Instant::now();
    restart
}

fn statuses_for(s: &mut Shared, downlink_id: u32) -> Vec<gw::TxAckStatus> {
    match &s.ack {
        AckPolicy::Fixed(statuses) => statuses.clone(),
        AckPolicy::Cycle(lists) if lists.is_empty() => vec![gw::TxAckStatus::Ok],
        AckPolicy::Cycle(lists) => {
            let lists = lists.clone();
            let index = match s.cycle_assigned.get(&downlink_id) {
                Some(i) => *i,
                None => {
                    let i = s.cycle_next % lists.len();
                    s.cycle_next += 1;
                    s.cycle_assigned.insert(downlink_id, i);
                    i
                }
            };
            lists[index].clone()
        }
    }
}

fn log_configuration(cfg: &gw::GatewayConfiguration) {
    println!("SetGatewayConfiguration channels={}", cfg.channels.len());
    for (i, ch) in cfg.channels.iter().enumerate() {
        match &ch.modulation_config {
            Some(gw::channel_configuration::ModulationConfig::LoraModulationConfig(l)) => {
                let sfs: Vec<String> = l.spreading_factors.iter().map(|s| s.to_string()).collect();
                println!(
                    "  ch{} board={} freq={} LORA bw={} sf=[{}]",
                    i,
                    ch.board,
                    ch.frequency,
                    l.bandwidth,
                    sfs.join(",")
                );
            }
            Some(gw::channel_configuration::ModulationConfig::FskModulationConfig(f)) => {
                println!(
                    "  ch{} board={} freq={} FSK bw={} bitrate={}",
                    i, ch.board, ch.frequency, f.bandwidth, f.bitrate
                );
            }
            None => println!("  ch{} board={} freq={} no modulation", i, ch.board, ch.frequency),
        }
    }
}

fn restart(ctx: &zmq::Context, sockets: Sockets, shared: &Arc<Mutex<Shared>>, trigger: Trigger) -> Sockets {
    let (event_ep, command_ep, down) = {
        let s = shared.lock().unwrap();
        (s.event_endpoint.clone(), s.command_endpoint.clone(), s.opts.restart_down)
    };
    drop(sockets);
    thread::sleep(down);

    // The old sockets close asynchronously in ZMQ's I/O thread, so the first rebind of a
    // TCP port can still find it taken.
    let deadline = Instant::now() + Duration::from_secs(5);
    let sockets = loop {
        match bind(ctx, &event_ep, &command_ep) {
            Ok((sockets, _, _)) => break sockets,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("fake Concentratord could not rebind after a restart: {:#}", e),
        }
    };

    let mut s = shared.lock().unwrap();
    s.counter = CountUs::new(s.opts.restart_start_count_us);
    s.restarts += 1;
    s.subscribed = false;
    // A process restart comes back with the file configuration, not what the forwarder
    // pushed. A restart to apply a configuration keeps the one it applies.
    let kept = trigger == Trigger::Configuration;
    if !kept {
        s.last_configuration = None;
    }
    println!(
        "RESTART #{} ({}): sockets rebound, count_us reset to 0x{:08x}, gateway configuration {}",
        s.restarts,
        trigger,
        s.opts.restart_start_count_us,
        if kept { "applied" } else { "forgotten" }
    );
    sockets
}
