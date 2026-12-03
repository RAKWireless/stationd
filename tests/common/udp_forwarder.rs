//! A fake Semtech UDP packet forwarder: keeps the forwarder's pull path open, pushes
//! uplinks stamped with a time-based `tmst`, and answers each `PULL_RESP` with a `TX_ACK`
//! chosen by a configurable policy.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine;
use serde_json::{Value, json};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

use super::sim::{CountUs, UplinkSpec};

const PROTOCOL_VERSION: u8 = 0x02;
const PUSH_DATA: u8 = 0x00;
const PUSH_ACK: u8 = 0x01;
const PULL_DATA: u8 = 0x02;
const PULL_RESP: u8 = 0x03;
const PULL_ACK: u8 = 0x04;
const TX_ACK: u8 = 0x05;

/// How each `PULL_RESP` is answered.
#[derive(Debug, Clone)]
pub struct TxAckPolicy {
    /// Per downlink (round robin), per attempt: `"OK"`/`"NONE"` or an error string.
    pub pattern: Vec<Vec<String>>,
    /// Added as `warn`, instead of `error`, to a `TX_ACK` whose error is `NONE`.
    pub warn: Option<String>,
    /// Wait before the first send of every `TX_ACK`.
    pub delay: Duration,
    /// Share of `TX_ACK`s never sent, within `0..=1`.
    pub drop_ratio: f64,
    /// Send each `TX_ACK` again this long after the first send.
    pub duplicate_after: Option<Duration>,
}

impl Default for TxAckPolicy {
    fn default() -> Self {
        TxAckPolicy {
            pattern: vec![vec!["NONE".into()]],
            warn: None,
            delay: Duration::ZERO,
            drop_ratio: 0.0,
            duplicate_after: None,
        }
    }
}

impl TxAckPolicy {
    pub fn new(
        pattern: Vec<Vec<String>>,
        warn: Option<String>,
        delay: Duration,
        drop_ratio: f64,
        duplicate_after: Option<Duration>,
    ) -> Result<TxAckPolicy> {
        if !(0.0..=1.0).contains(&drop_ratio) {
            anyhow::bail!("TX_ACK drop ratio must be within 0..=1, got {}", drop_ratio);
        }
        if pattern.is_empty() || pattern.iter().any(|d| d.is_empty()) {
            anyhow::bail!("TX_ACK pattern has an empty entry");
        }
        Ok(TxAckPolicy {
            pattern,
            warn,
            delay,
            drop_ratio,
            duplicate_after,
        })
    }

    /// Whether a decision needs a random number. Ratios of 0 and 1 are deterministic.
    pub fn needs_roll(&self) -> bool {
        self.drop_ratio > 0.0 && self.drop_ratio < 1.0
    }
}

/// A `TX_ACK` ready to send.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedTxAck {
    /// The whole datagram.
    pub payload: Vec<u8>,
    /// Its JSON part, for logs and assertions.
    pub json: String,
    pub delay: Duration,
    pub duplicate_after: Option<Duration>,
}

/// The `txpk_ack` object for downlink `downlink`, attempt `attempt`.
pub fn tx_ack_json(p: &TxAckPolicy, downlink: usize, attempt: usize) -> String {
    let attempts = &p.pattern[downlink % p.pattern.len()];
    let entry = attempts[attempt.min(attempts.len() - 1)].as_str();
    let error = match entry {
        "OK" | "NONE" => "NONE",
        other => other,
    };
    let ack = match (&p.warn, error) {
        (Some(warn), "NONE") => json!({ "txpk_ack": { "warn": warn } }),
        _ => json!({ "txpk_ack": { "error": error } }),
    };
    ack.to_string()
}

/// Decides the `TX_ACK` for one `PULL_RESP`. `roll` is a uniform random `u32`, used only
/// when the drop ratio is strictly between 0 and 1. `None` means the `TX_ACK` is dropped.
pub fn plan_tx_ack(
    p: &TxAckPolicy,
    downlink: usize,
    attempt: usize,
    token: u16,
    gateway_id: [u8; 8],
    roll: u32,
) -> Option<PlannedTxAck> {
    let dropped = if p.drop_ratio <= 0.0 {
        false
    } else if p.drop_ratio >= 1.0 {
        true
    } else {
        (roll as f64) < p.drop_ratio * 4_294_967_296.0
    };
    if dropped {
        return None;
    }

    let json = tx_ack_json(p, downlink, attempt);
    let mut payload = Vec::with_capacity(12 + json.len());
    payload.push(PROTOCOL_VERSION);
    payload.extend_from_slice(&token.to_le_bytes());
    payload.push(TX_ACK);
    payload.extend_from_slice(&gateway_id);
    payload.extend_from_slice(json.as_bytes());
    Some(PlannedTxAck {
        payload,
        json,
        delay: p.delay,
        duplicate_after: p.duplicate_after,
    })
}

#[derive(Debug, Clone)]
pub struct Options {
    pub gateway_id: String,
    /// Where the forwarder listens.
    pub target: SocketAddr,
    pub start_count_us: u32,
    pub pull_interval: Duration,
    pub tx_ack: TxAckPolicy,
}

#[derive(Debug, Clone)]
pub struct RecordedPullResp {
    pub token: u16,
    pub txpk: Value,
    pub phy_payload: Vec<u8>,
    /// Which downlink (counted from 0 since the policy was set) and which attempt of it.
    pub downlink: usize,
    pub attempt: usize,
    /// The `TX_ACK` JSON sent, or `None` if it was dropped.
    pub tx_ack_sent: Option<String>,
}

struct Shared {
    policy: TxAckPolicy,
    counter: CountUs,
    gateway_eui: [u8; 8],
    token: u16,
    uplinks: u32,
    restarts: u32,
    pull_acks: u32,
    push_acks: u32,
    recorded: Vec<RecordedPullResp>,
    last_data: Option<Vec<u8>>,
    downlinks: usize,
    attempt: usize,
    pending: usize,
    last_activity: Instant,
}

pub struct Handle {
    opts: Options,
    shared: Arc<Mutex<Shared>>,
    socket: Mutex<Arc<UdpSocket>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

fn parse_eui(gateway_id: &str) -> Result<[u8; 8]> {
    let bytes = hex::decode(gateway_id).context("gateway ID is not hex")?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("gateway ID must be 8 bytes"))
}

async fn bind_for(target: SocketAddr) -> Result<UdpSocket> {
    let local = if target.ip().is_loopback() {
        "127.0.0.1:0"
    } else {
        "0.0.0.0:0"
    };
    Ok(UdpSocket::bind(local).await?)
}

impl Handle {
    /// Binds a socket, sends `PULL_DATA` at once and then every `pull_interval`.
    pub async fn spawn(opts: Options) -> Result<Handle> {
        let socket = Arc::new(bind_for(opts.target).await?);
        let shared = Arc::new(Mutex::new(Shared {
            policy: opts.tx_ack.clone(),
            counter: CountUs::new(opts.start_count_us),
            gateway_eui: parse_eui(&opts.gateway_id)?,
            token: 0,
            uplinks: 0,
            restarts: 0,
            pull_acks: 0,
            push_acks: 0,
            recorded: Vec::new(),
            last_data: None,
            downlinks: 0,
            attempt: 0,
            pending: 0,
            last_activity: Instant::now(),
        }));
        let handle = Handle {
            opts,
            shared,
            socket: Mutex::new(socket.clone()),
            tasks: Mutex::new(Vec::new()),
        };
        handle.start_tasks(socket);
        Ok(handle)
    }

    fn state(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    fn start_tasks(&self, socket: Arc<UdpSocket>) {
        let receiver = tokio::spawn(receive_loop(socket.clone(), self.shared.clone()));
        let puller = tokio::spawn(pull_loop(
            socket,
            self.shared.clone(),
            self.opts.target,
            self.opts.pull_interval,
        ));
        *self.tasks.lock().unwrap() = vec![receiver, puller];
    }

    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.socket.lock().unwrap().local_addr().ok()
    }

    /// Pushes one uplink and returns its `tmst`.
    pub async fn push_uplink(&self, up: UplinkSpec) -> Result<u32> {
        let (packet, tmst) = {
            let mut s = self.state();
            let tmst = s.counter.now();
            s.uplinks += 1;
            s.token = s.token.wrapping_add(1);
            let rxpk = json!({
                "rxpk": [{
                    "tmst": tmst,
                    "freq": up.frequency as f64 / 1_000_000.0,
                    "chan": 0,
                    "rfch": 0,
                    "stat": 1,
                    "modu": "LORA",
                    "datr": format!("SF{}BW{}", up.sf, up.bw / 1000),
                    "codr": "4/5",
                    "rssi": -60,
                    "lsnr": 10.0,
                    "size": up.phy_payload.len(),
                    "data": base64::engine::general_purpose::STANDARD.encode(&up.phy_payload),
                }]
            });
            println!("uplink #{} tmst=0x{:08x} freq={}", s.uplinks, tmst, up.frequency);
            (header(PUSH_DATA, s.token, s.gateway_eui, rxpk.to_string().as_bytes()), tmst)
        };
        let socket = self.socket.lock().unwrap().clone();
        socket.send_to(&packet, self.opts.target).await?;
        Ok(tmst)
    }

    /// Pushes a `PUSH_DATA` holding only a `stat` object, with `lati`, `long` and `alti`
    /// when a location is given, as a packet forwarder with a GPS (or `fake_gps`) does.
    pub async fn push_stat(&self, location: Option<(f64, f64, f64)>) -> Result<()> {
        let packet = {
            let mut s = self.state();
            s.token = s.token.wrapping_add(1);
            // The packet forwarder's `stat.time` format.
            let time = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC").to_string();
            let mut stat = json!({
                "time": time,
                "rxnb": s.uplinks,
                "rxok": s.uplinks,
                "rxfw": s.uplinks,
                "ackr": 100.0,
                "dwnb": 0,
                "txnb": 0,
            });
            if let Some((lat, lon, alt)) = location {
                stat["lati"] = json!(lat);
                stat["long"] = json!(lon);
                stat["alti"] = json!(alt);
            }
            println!("stat pushed, location {:?}", location);
            header(PUSH_DATA, s.token, s.gateway_eui, json!({ "stat": stat }).to_string().as_bytes())
        };
        let socket = self.socket.lock().unwrap().clone();
        socket.send_to(&packet, self.opts.target).await?;
        Ok(())
    }

    /// Sends a `PULL_DATA` now, outside the regular interval. A forwarder learns where to
    /// send downlinks from the last `PULL_DATA`, so one sent before it was listening is lost
    /// until the next interval.
    pub async fn pull(&self) -> Result<()> {
        let packet = {
            let mut s = self.state();
            s.token = s.token.wrapping_add(1);
            header(PULL_DATA, s.token, s.gateway_eui, &[])
        };
        let socket = self.socket.lock().unwrap().clone();
        socket.send_to(&packet, self.opts.target).await?;
        Ok(())
    }

    /// Opens a new socket (so a new source port), resets the counter, and starts pulling
    /// again, as a restarted packet forwarder would.
    pub async fn restart(&self, start_count_us: u32) -> Result<()> {
        for task in self.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
        let socket = Arc::new(bind_for(self.opts.target).await?);
        let n = {
            let mut s = self.state();
            s.counter = CountUs::new(start_count_us);
            s.restarts += 1;
            s.restarts
        };
        println!(
            "RESTART #{}: new socket {}, count_us reset to 0x{:08x}",
            n,
            socket.local_addr()?,
            start_count_us
        );
        *self.socket.lock().unwrap() = socket.clone();
        self.start_tasks(socket);
        Ok(())
    }

    pub fn set_tx_ack(&self, p: TxAckPolicy) {
        let mut s = self.state();
        s.policy = p;
        s.downlinks = 0;
        s.attempt = 0;
        s.last_data = None;
    }

    pub fn pull_resps(&self) -> Vec<RecordedPullResp> {
        self.state().recorded.clone()
    }

    pub fn pull_acks(&self) -> u32 {
        self.state().pull_acks
    }

    pub fn restarts(&self) -> u32 {
        self.state().restarts
    }

    pub async fn wait_pull_ack(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        while self.pull_acks() == 0 {
            if Instant::now() >= deadline {
                anyhow::bail!("fake packet forwarder: no PULL_ACK within {:?}", timeout);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    /// Waits until no `TX_ACK`, delayed or duplicate, is still scheduled, and nothing has
    /// happened for `quiet`.
    pub async fn wait_idle(&self, quiet: Duration, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            {
                let s = self.state();
                if s.pending == 0 && s.last_activity.elapsed() >= quiet {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                anyhow::bail!("fake packet forwarder: still busy after {:?}", timeout);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub fn clear(&self) {
        let mut s = self.state();
        s.recorded.clear();
        s.last_data = None;
    }
}

fn header(kind: u8, token: u16, eui: [u8; 8], body: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(12 + body.len());
    packet.push(PROTOCOL_VERSION);
    packet.extend_from_slice(&token.to_le_bytes());
    packet.push(kind);
    packet.extend_from_slice(&eui);
    packet.extend_from_slice(body);
    packet
}

async fn pull_loop(socket: Arc<UdpSocket>, shared: Arc<Mutex<Shared>>, target: SocketAddr, every: Duration) {
    let mut ticker = tokio::time::interval(every);
    loop {
        ticker.tick().await;
        let packet = {
            let mut s = shared.lock().unwrap();
            s.token = s.token.wrapping_add(1);
            header(PULL_DATA, s.token, s.gateway_eui, &[])
        };
        let _ = socket.send_to(&packet, target).await;
    }
}

async fn receive_loop(socket: Arc<UdpSocket>, shared: Arc<Mutex<Shared>>) {
    let mut buf = vec![0u8; 65535];
    loop {
        let (size, remote) = match socket.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(_) => continue,
        };
        if size < 4 || buf[0] != PROTOCOL_VERSION {
            continue;
        }
        match buf[3] {
            PUSH_ACK => shared.lock().unwrap().push_acks += 1,
            PULL_ACK => shared.lock().unwrap().pull_acks += 1,
            PULL_RESP => {
                let token = u16::from_le_bytes([buf[1], buf[2]]);
                handle_pull_resp(&socket, &shared, token, &buf[4..size], remote);
            }
            _ => {}
        }
    }
}

fn handle_pull_resp(socket: &Arc<UdpSocket>, shared: &Arc<Mutex<Shared>>, token: u16, body: &[u8], remote: SocketAddr) {
    let txpk = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("txpk").cloned())
        .unwrap_or(Value::Null);
    let phy_payload = txpk
        .get("data")
        .and_then(|d| d.as_str())
        .and_then(|d| base64::engine::general_purpose::STANDARD.decode(d).ok())
        .unwrap_or_default();

    let needs_roll = shared.lock().unwrap().policy.needs_roll();
    let roll = if needs_roll { getrandom::u32().unwrap_or(0) } else { 0 };

    let planned = {
        let mut s = shared.lock().unwrap();
        // The forwarder sends the next item of a downlink after a failed TX_ACK. Its frame
        // is the same, so an identical payload means the next attempt, anything else a new
        // downlink.
        if s.last_data.as_deref() == Some(phy_payload.as_slice()) {
            s.attempt += 1;
        } else {
            if s.last_data.is_some() {
                s.downlinks += 1;
            }
            s.attempt = 0;
            s.last_data = Some(phy_payload.clone());
        }
        let (downlink, attempt) = (s.downlinks, s.attempt);
        let planned = plan_tx_ack(&s.policy, downlink, attempt, token, s.gateway_eui, roll);
        println!(
            "PULL_RESP token={} downlink={} attempt={} freq={} size={} -> {}",
            token,
            downlink,
            attempt,
            txpk.get("freq").cloned().unwrap_or(Value::Null),
            phy_payload.len(),
            planned.as_ref().map(|p| p.json.as_str()).unwrap_or("TX_ACK dropped")
        );
        s.recorded.push(RecordedPullResp {
            token,
            txpk,
            phy_payload,
            downlink,
            attempt,
            tx_ack_sent: planned.as_ref().map(|p| p.json.clone()),
        });
        s.last_activity = Instant::now();
        if planned.is_some() {
            s.pending += 1;
        }
        planned
    };

    if let Some(p) = planned {
        let socket = socket.clone();
        let shared = shared.clone();
        tokio::spawn(async move {
            tokio::time::sleep(p.delay).await;
            let _ = socket.send_to(&p.payload, remote).await;
            println!("TX_ACK token={} sent {}", token, p.json);
            if let Some(after) = p.duplicate_after {
                tokio::time::sleep(after).await;
                let _ = socket.send_to(&p.payload, remote).await;
                println!("TX_ACK token={} sent again", token);
            }
            let mut s = shared.lock().unwrap();
            s.pending -= 1;
            s.last_activity = Instant::now();
        });
    }
}
