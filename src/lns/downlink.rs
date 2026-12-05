use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use chirpstack_api::{gw, pbjson_types};
use log::{debug, error, info, warn};
use tokio::sync::mpsc;

use super::messages::{DnTxedMessage, DownlinkMessage, DownlinkSchedule, ScheduleEntry};
use super::router_config::RouterConfigState;
use super::{dutycycle, session};

/// What a transmit window is, for the LNS and for log lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowKind {
    Rx1,
    Rx2,
    ClassB,
    /// A Class C downlink with no xtime, sent at once on RX2's parameters.
    ClassCImmediate,
    /// A `dnsched` entry.
    Scheduled,
}

impl fmt::Display for WindowKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            WindowKind::Rx1 => "RX1",
            WindowKind::Rx2 => "RX2",
            WindowKind::ClassB => "Class B",
            WindowKind::ClassCImmediate => "Class C",
            WindowKind::Scheduled => "scheduled",
        })
    }
}

/// One transmit window of a downlink. `PlannedDownlink::windows[i]` describes
/// `frame.items[i]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Window {
    pub(crate) kind: WindowKind,
    pub(crate) dr: i32,
    pub(crate) freq: u32,
}

impl fmt::Display for Window {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} DR{}", self.kind, self.freq, self.dr)
    }
}

/// A downlink ready for the backend, with what each of its items means to the LNS.
#[derive(Debug, Clone)]
pub(crate) struct PlannedDownlink {
    pub(crate) frame: gw::DownlinkFrame,
    /// One per item of `frame`, in the same order.
    pub(crate) windows: Vec<Window>,
    /// The session of the xtime the downlink is timed from (Class A, Class C with an
    /// xtime). None when its timing doesn't depend on the counter base: Class B, Class C
    /// without an xtime, and `dnsched` entries.
    pub(crate) session: Option<u8>,
}

/// The LNS connection a downlink came in on. Downlinks are handled in tasks of their own,
/// which can outlive the connection; its `run` closes this on every way out, so a task
/// never sends a frame, or a `dntxed`, for a connection that has gone.
#[derive(Clone)]
pub(crate) struct Conn {
    tx: mpsc::UnboundedSender<String>,
    open: Arc<AtomicBool>,
}

impl Conn {
    pub(crate) fn new(tx: mpsc::UnboundedSender<String>) -> Self {
        Conn {
            tx,
            open: Arc::new(AtomicBool::new(true)),
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    pub(crate) fn close(&self) {
        self.open.store(false, Ordering::Release);
    }

    /// Queues a message on this connection. False, and the message dropped, if the
    /// connection has closed. The channel belongs to this connection alone, so a message
    /// can never reach a later one.
    pub(crate) fn send(&self, msg: String) -> bool {
        self.is_open() && self.tx.send(msg).is_ok()
    }
}

/// What happened to a planned downlink.
#[derive(Debug)]
pub(crate) enum TxOutcome {
    /// The backend accepted `windows[index]`.
    Sent { index: usize, ack: gw::DownlinkTxAck },
    /// The backend answered, and accepted no window.
    Refused { ack: gw::DownlinkTxAck },
    /// No usable answer. The backend may still have queued the frame, for example when
    /// its reply came too late (`backend::ReplyTimeout`).
    Failed(anyhow::Error),
    /// Nothing to send: no window could be built.
    Empty,
    /// Not sent, and nothing was asked of the backend: the connection closed, or the
    /// session changed.
    Skipped(&'static str),
}

/// Sends one planned downlink and classifies the result. Every downlink frame, `dnmsg` or
/// `dnsched` entry, reaches the backend through here, at most once.
///
/// The EU868 duty cycle is applied here, after the checks that send nothing and right
/// before the backend: windows without room are dropped, the others reserved, and the
/// reservation settled by the backend's answer. The outcome is in the caller's windows,
/// with the dropped ones reading `DUTY_CYCLE_OVERFLOW`.
pub(crate) async fn transmit(planned: &PlannedDownlink, conn: &Conn, rc: &RouterConfigState) -> TxOutcome {
    transmit_with(planned, conn, rc, dutycycle::tracker(), crate::backend::send_downlink_frame).await
}

/// `transmit`, with the airtime tracker and the backend call given.
pub(crate) async fn transmit_with<F, Fut>(
    planned: &PlannedDownlink,
    conn: &Conn,
    rc: &RouterConfigState,
    tracker: &'static std::sync::Mutex<crate::dutycycle::Tracker>,
    send: F,
) -> TxOutcome
where
    F: FnOnce(gw::DownlinkFrame) -> Fut,
    Fut: std::future::Future<Output = Result<gw::DownlinkTxAck>>,
{
    let diid = planned.frame.downlink_id;
    if !conn.is_open() {
        info!("LNS connection closed, downlink not sent, diid: {}", diid);
        return TxOutcome::Skipped("LNS connection closed");
    }
    // A downlink timed from an xtime is only valid on that xtime's counter base. The
    // backend may have restarted while this one waited its turn.
    if let Some(planned_session) = planned.session {
        let current = session::current();
        if planned_session != current {
            error!(
                "Dropping downlink, the session changed before it was sent, diid: {}, xtime session: {}, current session: {}",
                diid, planned_session, current
            );
            return TxOutcome::Skipped("session changed");
        }
    }
    if planned.frame.items.is_empty() {
        return TxOutcome::Empty;
    }
    // Dropped while the backend call is pending, `admitted` keeps its reservation: the
    // frame may have been queued.
    let mut admitted = dutycycle::admit(tracker, planned, rc);
    if admitted.planned.frame.items.is_empty() {
        let outcome = admitted.refused_by_duty_cycle();
        admitted.settle(&outcome);
        return outcome;
    }
    let outcome = match send(admitted.planned.frame.clone()).await {
        Err(e) => TxOutcome::Failed(e),
        Ok(ack) => match accepted_window(&ack, admitted.planned.frame.items.len()) {
            Some(index) => TxOutcome::Sent { index, ack },
            None => TxOutcome::Refused { ack },
        },
    };
    admitted.settle(&outcome);
    admitted.to_caller(outcome)
}

/// The item the backend accepted: the first with status OK. A status beyond the frame's
/// items answers nothing that was sent, so it doesn't count.
fn accepted_window(ack: &gw::DownlinkTxAck, n_items: usize) -> Option<usize> {
    ack.items
        .iter()
        .take(n_items)
        .position(|item| item.status() == gw::TxAckStatus::Ok)
}

/// The xtime a `dntxed` reports. An LNS may take the session from it (The Things Stack
/// sets its session ID from every `dntxed`), so it is always in the current session, and
/// never 0 on a connection. It is the dnmsg's own xtime when that is in the current
/// session. Otherwise (Class B, Class C without an xtime, or a session that changed while
/// the frame was in flight) it carries the current tag with an estimate of the counter
/// now, both read together so that they share a base, or with 0 before the session's
/// first uplink. The estimate labels the message; it is not the transmit time.
fn dntxed_xtime(echoed: Option<i64>) -> i64 {
    let (tag, counter) = session::now();
    match echoed {
        Some(xtime) if ((xtime >> 48) & 0xFF) as u8 == tag => xtime,
        _ => super::compose_xtime(tag, counter.unwrap_or(0)),
    }
}

/// The `dntxed` for a downlink sent in window `w`.
fn dntxed_json(msg: &DownlinkMessage, diid: i64, dev_eui: &str, w: &Window) -> Result<String> {
    let dntxed = DnTxedMessage {
        msgtype: "dntxed".to_string(),
        seqno: diid,
        diid,
        dr: w.dr,
        freq: w.freq,
        dev_eui: dev_eui.to_string(),
        rctx: msg.rctx.unwrap_or(0),
        xtime: dntxed_xtime(msg.xtime),
        txtime: 0.0,
        gpstime: msg.gpstime.unwrap_or(0),
    };
    Ok(serde_json::to_string(&dntxed)?)
}

/// Each window with the backend's status for it, for a log line.
fn describe_windows(windows: &[Window], ack: Option<&gw::DownlinkTxAck>) -> String {
    let parts: Vec<String> = windows
        .iter()
        .enumerate()
        .map(|(i, w)| match ack {
            Some(ack) => match ack.items.get(i) {
                Some(item) => format!("{}: {}", w, item.status().as_str_name()),
                None => format!("{}: no status", w),
            },
            None => w.to_string(),
        })
        .collect();
    format!("[{}]", parts.join(", "))
}

/// Says why a downlink got no `dntxed`.
fn log_not_sent(
    diid: i64,
    dev_eui: &str,
    windows: &[Window],
    ack: Option<&gw::DownlinkTxAck>,
    err: Option<&anyhow::Error>,
) {
    let windows_text = describe_windows(windows, ack);
    match (err, windows.is_empty()) {
        (Some(e), _) => warn!(
            "Downlink not sent, diid: {}, DevEui: {}, windows: {}, backend error: {:#}",
            diid, dev_eui, windows_text, e
        ),
        (None, true) => warn!(
            "Downlink not sent, diid: {}, DevEui: {}, windows: [], no window could be built",
            diid, dev_eui
        ),
        (None, false) => warn!(
            "Downlink not sent, diid: {}, DevEui: {}, windows: {}",
            diid, dev_eui, windows_text
        ),
    }
    if ack.is_some_and(|ack| {
        ack.items
            .iter()
            .any(|item| item.status() == gw::TxAckStatus::GpsUnlocked)
    }) {
        warn!(
            "Downlink not sent, diid: {}: the backend reports no GPS lock; GPS-timed downlinks need one",
            diid
        );
    }
}

/// Handles a `dnmsg` from the LNS: sends it to the backend, and a `dntxed` on `conn` if
/// the backend accepted one of its windows.
pub(crate) async fn handle_dnmsg(
    msg: DownlinkMessage,
    rc: RouterConfigState,
    conn: Conn,
) -> Result<()> {
    let dc = msg.dc.unwrap_or(0);
    let diid = msg.diid.unwrap_or(0);
    let dev_eui = msg.dev_eui.clone().unwrap_or_default();
    let pdu = msg
        .pdu
        .as_ref()
        .ok_or_else(|| anyhow!("dnmsg missing pdu"))?;
    let phy_payload = hex::decode(pdu)?;

    info!(
        "Received dnmsg, dC: {}, diid: {}, DevEui: {}",
        dc, diid, dev_eui
    );

    // A downlink timed from an uplink's xtime is only valid on that uplink's counter base.
    // After a backend restart the counter started over, so the same value would be a
    // different moment, or one long past: drop it, as Basic Station does, rather than
    // transmit at the wrong time. No backend command and no dntxed follow.
    let session = session::current();
    if let Some(xtime_session) = stale_session(&msg, session) {
        error!(
            "Dropping dnmsg from an earlier session, diid: {}, DevEui: {}, xtime session: {}, current session: {}",
            diid, dev_eui, xtime_session, session
        );
        return Ok(());
    }

    let planned = match dc {
        // Class A
        0 => build_class_a_downlink(&msg, &rc, &phy_payload)?,
        // Class B
        1 => build_class_b_downlink(&msg, &rc, &phy_payload)?,
        // Class C
        2 => build_class_c_downlink(&msg, &rc, &phy_payload)?,
        _ => {
            warn!("Unknown downlink class: {}", dc);
            return Ok(());
        }
    };

    match transmit(&planned, &conn, &rc).await {
        TxOutcome::Sent { index, ack } => {
            let window = planned.windows[index];
            let dntxed = dntxed_json(&msg, diid, &dev_eui, &window)?;
            if conn.send(dntxed) {
                debug!(
                    "Sending dntxed, diid: {}, windows: {}",
                    diid,
                    describe_windows(&planned.windows, Some(&ack))
                );
            } else {
                info!(
                    "LNS connection closed before the result; no dntxed for diid {}",
                    diid
                );
            }
        }
        TxOutcome::Refused { ack } => {
            log_not_sent(diid, &dev_eui, &planned.windows, Some(&ack), None)
        }
        TxOutcome::Failed(e) => log_not_sent(diid, &dev_eui, &planned.windows, None, Some(&e)),
        TxOutcome::Empty => log_not_sent(diid, &dev_eui, &planned.windows, None, None),
        // Already logged by `transmit`.
        TxOutcome::Skipped(reason) => debug!("No dntxed for diid {}: {}", diid, reason),
    }
    Ok(())
}

/// The session of a `dnmsg`'s xtime, if the dnmsg is timed from it (Class A, or Class C
/// with an xtime) and that session isn't `current`. Mesh-synthetic xtimes carry the tag in
/// the same bits, so they follow the same rule.
fn stale_session(msg: &DownlinkMessage, current: u8) -> Option<u8> {
    let tag = timed_session(msg)?;
    (tag != current).then_some(tag)
}

/// The session of the xtime a `dnmsg` is timed from: Class A, or Class C with an xtime.
fn timed_session(msg: &DownlinkMessage) -> Option<u8> {
    let timed_by_xtime = match msg.dc.unwrap_or(0) {
        0 => true,
        2 => msg.xtime.is_some(),
        _ => false,
    };
    let xtime = msg.xtime?;
    timed_by_xtime.then_some(((xtime >> 48) & 0xFF) as u8)
}

/// The RX1 delay in seconds, and whether `RxDelay` was missing. LoRaWAN has no 0 s delay:
/// `RxDelay` 0 means 1 s, as does a missing one (Basic Station warns about that case).
fn rx_delay_secs(rx_delay: Option<u8>) -> (u32, bool) {
    match rx_delay {
        None => (1, true),
        Some(0) => (1, false),
        Some(n) => (n as u32, false),
    }
}

fn rx_delay_of(msg: &DownlinkMessage) -> u32 {
    let (secs, missing) = rx_delay_secs(msg.rx_delay);
    if missing {
        warn!(
            "dnmsg has no RxDelay, using 1 s, diid: {}",
            msg.diid.unwrap_or(0)
        );
    }
    secs
}

/// Handles a `dnsched` from the LNS (multicast and beacon schedules). Each entry is sent on
/// its own, in order; one that can't be built or isn't accepted is logged, and the rest
/// are still sent. Scheduled downlinks have no DevEUI, so they never get a `dntxed`.
pub(crate) async fn handle_dnsched(msg: DownlinkSchedule, rc: RouterConfigState, conn: Conn) {
    for (index, entry) in msg.schedule.iter().enumerate() {
        let planned = match build_scheduled_downlink(entry, &rc) {
            Ok(planned) => planned,
            Err(e) => {
                warn!("dnsched entry {} skipped: {:#}", index, e);
                continue;
            }
        };
        let dr = entry.dr.unwrap_or(0);
        let freq = entry.freq.unwrap_or(0);
        let gpstime = entry.gpstime.unwrap_or(0);

        debug!("Sending scheduled downlink, freq: {}, DR: {}", freq, dr);
        match transmit(&planned, &conn, &rc).await {
            TxOutcome::Sent { .. } => {
                debug!("dnsched entry {} accepted, Freq: {}, DR: {}", index, freq, dr)
            }
            TxOutcome::Refused { ack } => warn!(
                "dnsched entry not sent, Freq: {}, DR: {}, gpstime: {}, status: {}",
                freq,
                dr,
                gpstime,
                ack.items
                    .first()
                    .map_or("none", |item| item.status().as_str_name())
            ),
            TxOutcome::Failed(e) => warn!(
                "dnsched entry not sent, Freq: {}, DR: {}, gpstime: {}, error: {:#}",
                freq, dr, gpstime, e
            ),
            TxOutcome::Empty => warn!(
                "dnsched entry not sent, Freq: {}, DR: {}, gpstime: {}, nothing to send",
                freq, dr, gpstime
            ),
            // The connection or the session is gone, and with it the rest of the schedule.
            TxOutcome::Skipped(reason) => {
                debug!("dnsched stopped at entry {}: {}", index, reason);
                break;
            }
        }
    }
}

/// One `dnsched` entry as a one-item downlink, timed by GPS time.
fn build_scheduled_downlink(entry: &ScheduleEntry, rc: &RouterConfigState) -> Result<PlannedDownlink> {
    let pdu = entry.pdu.as_ref().ok_or_else(|| anyhow!("no pdu"))?;
    let pdu = hex::decode(pdu).map_err(|e| anyhow!("bad pdu: {}", e))?;
    let dr = entry.dr.unwrap_or(0);
    let freq = entry.freq.unwrap_or(0);
    let gpstime = entry.gpstime.unwrap_or(0);

    let (sf, bw_hz) = rc
        .dr_to_sf_bw(dr)
        .ok_or_else(|| anyhow!("unknown DR: {}", dr))?;
    if sf == 0 {
        return Err(anyhow!("DR {} is FSK, which scheduled downlinks don't support", dr));
    }

    let item = gw::DownlinkFrameItem {
        phy_payload: pdu,
        tx_info: Some(gw::DownlinkTxInfo {
            frequency: freq,
            power: rc.tx_power_dbm(freq),
            modulation: Some(downlink_lora(sf, bw_hz, entry.addcrc)),
            timing: Some(gps_timing(gpstime)),
            ..Default::default()
        }),
        ..Default::default()
    };

    Ok(PlannedDownlink {
        frame: gw::DownlinkFrame {
            downlink_id: 0,
            items: vec![item],
            ..Default::default()
        },
        windows: vec![Window {
            kind: WindowKind::Scheduled,
            dr,
            freq,
        }],
        session: None,
    })
}

/// Timing at a GPS time given in microseconds.
fn gps_timing(gpstime: i64) -> gw::Timing {
    gw::Timing {
        parameters: Some(gw::timing::Parameters::GpsEpoch(gw::GpsEpochTimingInfo {
            time_since_gps_epoch: Some(pbjson_types::Duration {
                seconds: gpstime / 1_000_000,
                nanos: ((gpstime % 1_000_000) * 1000) as i32,
            }),
        })),
    }
}

/// TX power (dBm) for a downlink item on `freq_hz`.
///
/// Every item carries the EIRP Basic Station plans for its frequency, so the radio doesn't
/// fall back to the lowest entry of its gain table. A downlink whose context shows that
/// ChirpStack Gateway Mesh relays it is raised to the lowest power the border gateway's
/// table accepts, since it refuses anything below.
fn downlink_power(rc: &RouterConfigState, freq_hz: u32, context: &[u8]) -> i32 {
    if super::is_mesh_context(context) {
        rc.mesh_tx_power_dbm(freq_hz)
    } else {
        rc.tx_power_dbm(freq_hz)
    }
}

/// Largest whole-second offset probed between the uplink `xtime` and the one echoed by
/// the LNS. LoRaWAN caps RxDelay at 15 s, so no legitimate offset exceeds this.
const MAX_XTIME_OFFSET_SECS: i64 = 15;

/// Outcome of matching a downlink back to the uplink that caused it.
struct ResolvedContext {
    /// Context to attach: the cached blob on a hit, else the legacy 4-byte count_us.
    context: Vec<u8>,
    /// Whole seconds the LNS added to the uplink `xtime`. `0` on a verbatim echo and on
    /// a miss. Must be added to `RxDelay` to get the true RX1 delay.
    offset_secs: i64,
}

/// Resolve the concentrator context for a downlink referencing `xtime`.
///
/// Not every LNS echoes the uplink `xtime` verbatim. ChirpStack does, and puts the whole
/// window in `RxDelay`. TTN instead returns `uplink_xtime + 4s` alongside `RxDelay: 1`,
/// so the *sum* is the RX1 delay -- which is what the reference station computes
/// (`s2e.c:1487`: `txjob->xtime += rxdelay * 1000000`).
///
/// So the lookup probes whole-second offsets. The matched offset is returned because it is
/// also needed for scheduling: transmitting at `RxDelay` alone would be 4 s early on TTN.
///
/// If more than one cached uplink matches a candidate offset the match is **refused**:
/// restoring the wrong relay context (and scheduling against the wrong uplink) is worse
/// than falling back, because it misroutes silently instead of failing visibly.
fn resolve_context(xtime: i64, count_us: u32, rx_delay: u32, class: &str) -> ResolvedContext {
    let fallback = ResolvedContext {
        context: count_us.to_be_bytes().to_vec(),
        offset_secs: 0,
    };

    // Offsets that could still yield a legal total window, smallest first.
    let max_offset = MAX_XTIME_OFFSET_SECS.saturating_sub(rx_delay as i64).max(0);
    let mut matches: Vec<(i64, Vec<u8>)> = Vec::new();
    for offset in 0..=max_offset {
        let candidate = xtime - offset * 1_000_000;
        if let Some(context) = super::get_cached_context(candidate) {
            matches.push((offset, context));
        }
    }

    match matches.len() {
        0 => fallback,
        1 => {
            let (offset_secs, context) = matches.into_iter().next().unwrap();
            debug!(
                "Class {} downlink, context cache hit, xtime: {}, offset: {}s, rx_delay: {}s, context: {}, len: {}",
                class,
                xtime,
                offset_secs,
                rx_delay,
                hex::encode(&context),
                context.len()
            );
            ResolvedContext {
                context,
                offset_secs,
            }
        }
        n => {
            // Two uplinks fell inside the probe window; we cannot tell which caused this
            // downlink. Decline rather than guess.
            warn!(
                "Class {} downlink, context cache ambiguous ({} candidates), xtime: {}, falling back",
                class, n, xtime
            );
            fallback
        }
    }
}

fn build_class_a_downlink(
    msg: &DownlinkMessage,
    rc: &RouterConfigState,
    phy_payload: &[u8],
) -> Result<PlannedDownlink> {
    let rx_delay = rx_delay_of(msg);

    // Extract concentrator counter from xtime (bits 47-0 contain count_us).
    // BasicStation protocol uses xtime for timing, not rctx.
    let xtime = msg
        .xtime
        .ok_or_else(|| anyhow!("Class A dnmsg missing xtime"))?;
    let count_us = (xtime & 0x0000_FFFF_FFFF_FFFF) as u32;

    debug!(
        "Class A downlink, xtime: {}, count_us: {}, rx_delay: {}, rctx: {:?}",
        xtime, count_us, rx_delay, msg.rctx
    );

    let resolved = resolve_context(xtime, count_us, rx_delay, "A");
    let context = resolved.context;
    // True RX1 delay = whatever the LNS folded into xtime + the RxDelay it sent.
    let rx1_delay = rx_delay as i64 + resolved.offset_secs;

    let mut items = Vec::new();
    let mut windows = Vec::new();

    // RX1 window.
    if let (Some(rx1_dr), Some(rx1_freq)) = (msg.rx1_dr, msg.rx1_freq)
        && let Some((sf, bw_hz)) = rc.dr_to_sf_bw(rx1_dr) {
            windows.push(Window { kind: WindowKind::Rx1, dr: rx1_dr, freq: rx1_freq });
            items.push(build_downlink_item(
                phy_payload,
                rx1_freq,
                downlink_lora(sf, bw_hz, msg.addcrc),
                gw::Timing {
                    parameters: Some(gw::timing::Parameters::Delay(gw::DelayTimingInfo {
                        delay: Some(pbjson_types::Duration {
                            seconds: rx1_delay,
                            nanos: 0,
                        }),
                    })),
                },
                context.clone(),
                downlink_power(rc, rx1_freq, &context),
            ));
        }

    // RX2 window.
    if let (Some(rx2_dr), Some(rx2_freq)) = (msg.rx2_dr, msg.rx2_freq)
        && let Some((sf, bw_hz)) = rc.dr_to_sf_bw(rx2_dr) {
            windows.push(Window { kind: WindowKind::Rx2, dr: rx2_dr, freq: rx2_freq });
            items.push(build_downlink_item(
                phy_payload,
                rx2_freq,
                downlink_lora(sf, bw_hz, msg.addcrc),
                gw::Timing {
                    parameters: Some(gw::timing::Parameters::Delay(gw::DelayTimingInfo {
                        delay: Some(pbjson_types::Duration {
                            seconds: rx1_delay + 1,
                            nanos: 0,
                        }),
                    })),
                },
                context.clone(),
                downlink_power(rc, rx2_freq, &context),
            ));
        }

    Ok(PlannedDownlink {
        frame: gw::DownlinkFrame {
            downlink_id: msg.diid.unwrap_or(0) as u32,
            items,
            ..Default::default()
        },
        windows,
        session: timed_session(msg),
    })
}

fn build_class_b_downlink(
    msg: &DownlinkMessage,
    rc: &RouterConfigState,
    phy_payload: &[u8],
) -> Result<PlannedDownlink> {
    let dr = msg.dr.unwrap_or(0);
    let freq = msg.freq.unwrap_or(0);
    let gpstime = msg.gpstime.unwrap_or(0);

    let (sf, bw_hz) = rc
        .dr_to_sf_bw(dr)
        .ok_or_else(|| anyhow!("Unknown DR: {}", dr))?;

    let items = vec![gw::DownlinkFrameItem {
        phy_payload: phy_payload.to_vec(),
        tx_info: Some(gw::DownlinkTxInfo {
            frequency: freq,
            power: rc.tx_power_dbm(freq),
            modulation: Some(downlink_lora(sf, bw_hz, msg.addcrc)),
            timing: Some(gps_timing(gpstime)),
            ..Default::default()
        }),
        ..Default::default()
    }];

    Ok(PlannedDownlink {
        frame: gw::DownlinkFrame {
            downlink_id: msg.diid.unwrap_or(0) as u32,
            items,
            ..Default::default()
        },
        windows: vec![Window {
            kind: WindowKind::ClassB,
            dr,
            freq,
        }],
        session: None,
    })
}

fn build_class_c_downlink(
    msg: &DownlinkMessage,
    rc: &RouterConfigState,
    phy_payload: &[u8],
) -> Result<PlannedDownlink> {
    let mut items = Vec::new();
    let mut windows = Vec::new();

    // If xtime is present, this is a Class C response to an uplink (schedule like Class A).
    if let Some(xtime) = msg.xtime {
        let count_us = (xtime & 0x0000_FFFF_FFFF_FFFF) as u32;
        let rx_delay = rx_delay_of(msg);

        debug!(
            "Class C downlink, xtime: {}, count_us: {}, rx_delay: {}, rctx: {:?}",
            xtime, count_us, rx_delay, msg.rctx
        );

        let resolved = resolve_context(xtime, count_us, rx_delay, "C");
        let context = resolved.context;
        let rx1_delay = rx_delay as i64 + resolved.offset_secs;

        // RX1 window.
        if let (Some(rx1_dr), Some(rx1_freq)) = (msg.rx1_dr, msg.rx1_freq)
            && let Some((sf, bw_hz)) = rc.dr_to_sf_bw(rx1_dr) {
                windows.push(Window { kind: WindowKind::Rx1, dr: rx1_dr, freq: rx1_freq });
                items.push(build_downlink_item(
                    phy_payload,
                    rx1_freq,
                    downlink_lora(sf, bw_hz, msg.addcrc),
                    gw::Timing {
                        parameters: Some(gw::timing::Parameters::Delay(gw::DelayTimingInfo {
                            delay: Some(pbjson_types::Duration {
                                seconds: rx1_delay,
                                nanos: 0,
                            }),
                        })),
                    },
                    context.clone(),
                    downlink_power(rc, rx1_freq, &context),
                ));
            }

        // RX2 window.
        if let (Some(rx2_dr), Some(rx2_freq)) = (msg.rx2_dr, msg.rx2_freq)
            && let Some((sf, bw_hz)) = rc.dr_to_sf_bw(rx2_dr) {
                windows.push(Window { kind: WindowKind::Rx2, dr: rx2_dr, freq: rx2_freq });
                items.push(build_downlink_item(
                    phy_payload,
                    rx2_freq,
                    downlink_lora(sf, bw_hz, msg.addcrc),
                    gw::Timing {
                        parameters: Some(gw::timing::Parameters::Delay(gw::DelayTimingInfo {
                            delay: Some(pbjson_types::Duration {
                                seconds: rx1_delay + 1,
                                nanos: 0,
                            }),
                        })),
                    },
                    context.clone(),
                    downlink_power(rc, rx2_freq, &context),
                ));
            }
    } else {
        // Unsolicited Class C: immediate transmission on RX2.
        if let (Some(rx2_dr), Some(rx2_freq)) = (msg.rx2_dr, msg.rx2_freq)
            && let Some((sf, bw_hz)) = rc.dr_to_sf_bw(rx2_dr) {
                windows.push(Window {
                    kind: WindowKind::ClassCImmediate,
                    dr: rx2_dr,
                    freq: rx2_freq,
                });
                items.push(gw::DownlinkFrameItem {
                    phy_payload: phy_payload.to_vec(),
                    tx_info: Some(gw::DownlinkTxInfo {
                        frequency: rx2_freq,
                        power: rc.tx_power_dbm(rx2_freq),
                        modulation: Some(downlink_lora(sf, bw_hz, msg.addcrc)),
                        timing: Some(gw::Timing {
                            parameters: Some(gw::timing::Parameters::Immediately(
                                gw::ImmediatelyTimingInfo {},
                            )),
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
            }
    }

    Ok(PlannedDownlink {
        frame: gw::DownlinkFrame {
            downlink_id: msg.diid.unwrap_or(0) as u32,
            items,
            ..Default::default()
        },
        windows,
        session: timed_session(msg),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lns::router_config::RouterConfigState;

    // EU868-like DR table: DR0=SF12/125kHz … DR5=SF7/125kHz, DR6=SF7/250kHz.
    fn eu868_rc() -> RouterConfigState {
        RouterConfigState {
            // (SF, BW_kHz) — dr_to_sf_bw() multiplies BW by 1000.
            drs: vec![
                (12, 125),
                (11, 125),
                (10, 125),
                (9, 125),
                (8, 125),
                (7, 125),
                (7, 250),
            ],
            net_ids: vec![],
            join_eui_ranges: vec![],
            freq_range: (863_000_000, 870_000_000),
            region: "EU868".to_string(),
            nodc: false,
            max_eirp_ddbm: None,
        }
    }

    fn make_class_a_msg(xtime: i64) -> DownlinkMessage {
        serde_json::from_str(&format!(
            r#"{{
                "msgtype": "dnmsg",
                "DevEui": "0101010101010101",
                "dC": 0,
                "diid": 1,
                "pdu": "DEADBEEF",
                "RxDelay": 1,
                "RX1DR": 0,
                "RX1Freq": 868100000,
                "RX2DR": 0,
                "RX2Freq": 869525000,
                "xtime": {}
            }}"#,
            xtime
        ))
        .unwrap()
    }

    fn make_class_c_msg_with_xtime(xtime: i64) -> DownlinkMessage {
        serde_json::from_str(&format!(
            r#"{{
                "msgtype": "dnmsg",
                "DevEui": "0101010101010101",
                "dC": 2,
                "diid": 2,
                "pdu": "DEADBEEF",
                "RxDelay": 1,
                "RX1DR": 0,
                "RX1Freq": 868100000,
                "RX2DR": 0,
                "RX2Freq": 869525000,
                "xtime": {}
            }}"#,
            xtime
        ))
        .unwrap()
    }

    fn rx1_delay_secs(frame: &gw::DownlinkFrame) -> i64 {
        match frame.items[0].tx_info.as_ref().unwrap().timing.as_ref().unwrap().parameters {
            Some(gw::timing::Parameters::Delay(ref d)) => d.delay.as_ref().unwrap().seconds,
            ref other => panic!("not delay timing: {:?}", other),
        }
    }

    // -----------------------------------------------------------------------
    // The decision point: windows, the accepted one, dntxed
    // -----------------------------------------------------------------------

    fn ack_of(statuses: &[gw::TxAckStatus]) -> gw::DownlinkTxAck {
        gw::DownlinkTxAck {
            items: statuses
                .iter()
                .map(|s| gw::DownlinkTxAckItem { status: (*s).into() })
                .collect(),
            ..Default::default()
        }
    }

    /// Runs `f` on a runtime of its own, so that a test can hold a std lock around it.
    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn open_conn() -> (Conn, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Conn::new(tx), rx)
    }

    #[test]
    fn accepted_window_is_first_ok() {
        use gw::TxAckStatus::*;
        assert_eq!(accepted_window(&ack_of(&[Ok, Ignored]), 2), Some(0));
        assert_eq!(accepted_window(&ack_of(&[TooLate, Ok]), 2), Some(1));
        assert_eq!(accepted_window(&ack_of(&[TooLate, Ok, Ok]), 3), Some(1));
    }

    #[test]
    fn accepted_window_none_without_ok() {
        use gw::TxAckStatus::*;
        assert_eq!(accepted_window(&ack_of(&[TooLate, CollisionPacket]), 2), None);
        assert_eq!(accepted_window(&ack_of(&[GpsUnlocked]), 1), None);
        assert_eq!(accepted_window(&ack_of(&[]), 2), None, "an empty ack accepts nothing");
    }

    #[test]
    fn accepted_window_ignores_items_beyond_frame() {
        use gw::TxAckStatus::*;
        // A status for an item that wasn't sent answers nothing.
        assert_eq!(accepted_window(&ack_of(&[TooLate, Ok]), 1), None);
    }

    #[test]
    fn planned_windows_match_items() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        let rc = eu868_rc();
        let pdu = [0xDE, 0xAD];
        let lockstep = |p: &PlannedDownlink| {
            assert_eq!(p.windows.len(), p.frame.items.len());
            for (w, item) in p.windows.iter().zip(&p.frame.items) {
                assert_eq!(w.freq, item.tx_info.as_ref().unwrap().frequency, "{:?}", w);
            }
        };

        let xtime = (3 << 48) | 0x0001_0000;
        let a = build_class_a_downlink(&make_class_a_msg(xtime), &rc, &pdu).unwrap();
        lockstep(&a);
        assert_eq!(
            a.windows,
            vec![
                Window { kind: WindowKind::Rx1, dr: 0, freq: 868_100_000 },
                Window { kind: WindowKind::Rx2, dr: 0, freq: 869_525_000 },
            ]
        );
        assert_eq!(a.session, Some(3));

        let mut rx1_only = make_class_a_msg(xtime);
        rx1_only.rx2_dr = None;
        let a1 = build_class_a_downlink(&rx1_only, &rc, &pdu).unwrap();
        lockstep(&a1);
        assert_eq!(a1.windows.iter().map(|w| w.kind).collect::<Vec<_>>(), vec![WindowKind::Rx1]);

        let class_b: DownlinkMessage = serde_json::from_str(
            r#"{"msgtype":"dnmsg","dC":1,"diid":5,"pdu":"DEAD","DR":3,"Freq":869525000,"gpstime":1400000000000000}"#,
        )
        .unwrap();
        let b = build_class_b_downlink(&class_b, &rc, &pdu).unwrap();
        lockstep(&b);
        assert_eq!(b.windows, vec![Window { kind: WindowKind::ClassB, dr: 3, freq: 869_525_000 }]);
        assert_eq!(b.session, None, "GPS-timed: no counter base");

        let c = build_class_c_downlink(&make_class_c_msg_with_xtime(xtime), &rc, &pdu).unwrap();
        lockstep(&c);
        assert_eq!(c.windows.iter().map(|w| w.kind).collect::<Vec<_>>(), vec![WindowKind::Rx1, WindowKind::Rx2]);
        assert_eq!(c.session, Some(3));

        let mut immediate = make_class_c_msg_with_xtime(xtime);
        immediate.xtime = None;
        let ci = build_class_c_downlink(&immediate, &rc, &pdu).unwrap();
        lockstep(&ci);
        assert_eq!(ci.windows, vec![Window { kind: WindowKind::ClassCImmediate, dr: 0, freq: 869_525_000 }]);
        assert_eq!(ci.session, None, "sent at once: no counter base");
    }

    #[test]
    fn dntxed_carries_dr_freq_seqno_of_used_window() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        let tag = session::start_new_session();
        let mut msg = make_class_a_msg(((tag as i64) << 48) | 0x0001_0000);
        msg.rctx = Some(2);
        msg.gpstime = Some(0);
        let rx2 = Window { kind: WindowKind::Rx2, dr: 0, freq: 869_525_000 };
        let json: serde_json::Value =
            serde_json::from_str(&dntxed_json(&msg, 1, "01-01-01-01-01-01-01-01", &rx2).unwrap()).unwrap();
        assert_eq!(json["msgtype"], "dntxed");
        assert_eq!(json["diid"], 1);
        assert_eq!(json["seqno"], 1);
        assert_eq!(json["DR"], 0);
        assert_eq!(json["Freq"], 869_525_000);
        assert_eq!(json["DevEui"], "01-01-01-01-01-01-01-01");
        assert_eq!(json["rctx"], 2);
        assert_eq!(json["xtime"], ((tag as i64) << 48) | 0x0001_0000);
    }

    #[test]
    fn dntxed_xtime_echoes_current_session() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        let tag = session::start_new_session();
        let echoed = ((tag as i64) << 48) | 0x0123_4567;
        assert_eq!(dntxed_xtime(Some(echoed)), echoed);
    }

    #[test]
    fn dntxed_xtime_without_echo_is_current_session_and_never_zero() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        let tag = session::start_new_session();
        // No uplink yet in this session: the counter is 0, the tag still current.
        let x = dntxed_xtime(None);
        assert_eq!(x, (tag as i64) << 48);
        assert_ne!(x, 0);
        // After an uplink, the counter is an estimate from it, never below it.
        let crate::lns::session::UplinkTime::Forward { counter, .. } = session::observe_uplink(5_000_000)
        else {
            panic!("the uplink was dropped");
        };
        let x = dntxed_xtime(None);
        assert_eq!(((x >> 48) & 0xFF) as u8, tag);
        assert!(x & 0x0000_FFFF_FFFF_FFFF >= counter, "{:#x} below {:#x}", x, counter);
    }

    #[test]
    fn dntxed_xtime_replaces_echo_from_old_session() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        let old = session::start_new_session();
        let echoed = ((old as i64) << 48) | 0x0123_4567;
        let tag = session::start_new_session();
        let x = dntxed_xtime(Some(echoed));
        assert_eq!(((x >> 48) & 0xFF) as u8, tag);
        assert_ne!(x, echoed);
    }

    #[test]
    fn downlink_for_closed_connection_is_not_sent() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        let planned = build_class_c_downlink(&{
            let mut m = make_class_c_msg_with_xtime(0);
            m.xtime = None;
            m
        }, &eu868_rc(), &[0xDE, 0xAD])
        .unwrap();
        let (conn, mut rx) = open_conn();
        conn.close();
        // No backend is installed in unit tests, so reaching it would give Failed.
        let outcome = block_on(transmit(&planned, &conn, &eu868_rc()));
        assert!(matches!(outcome, TxOutcome::Skipped("LNS connection closed")), "{:?}", outcome);
        assert!(!conn.send("dntxed".into()), "a closed connection takes no message");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn session_rechecked_before_send() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        let current = session::start_new_session();
        let mut planned =
            build_class_a_downlink(&make_class_a_msg(((current as i64) << 48) | 1_000), &eu868_rc(), &[0xDE])
                .unwrap();
        let (conn, _rx) = open_conn();

        planned.session = Some(current.wrapping_add(1));
        let outcome = block_on(transmit(&planned, &conn, &eu868_rc()));
        assert!(matches!(outcome, TxOutcome::Skipped("session changed")), "{:?}", outcome);

        // In the current session it goes on to the backend (absent here, so it fails).
        planned.session = Some(current);
        let outcome = block_on(transmit(&planned, &conn, &eu868_rc()));
        assert!(matches!(outcome, TxOutcome::Failed(_)), "{:?}", outcome);
    }

    // -----------------------------------------------------------------------
    // RxDelay and the session check
    // -----------------------------------------------------------------------

    #[test]
    fn rx_delay_zero_maps_to_one() {
        assert_eq!(rx_delay_secs(Some(0)), (1, false));
        assert_eq!(rx_delay_secs(Some(1)), (1, false));
        assert_eq!(rx_delay_secs(Some(5)), (5, false));

        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        let rc = eu868_rc();
        let mut msg = make_class_a_msg((1 << 48) | 0x0001_0000);
        msg.rx_delay = Some(0);
        let frame = build_class_a_downlink(&msg, &rc, &[0xDE, 0xAD]).unwrap().frame;
        assert_eq!(rx1_delay_secs(&frame), 1, "Class A RX1 is 1 s, not at the uplink's own time");
        let mut msg = make_class_c_msg_with_xtime((1 << 48) | 0x0001_0000);
        msg.rx_delay = Some(0);
        let frame = build_class_c_downlink(&msg, &rc, &[0xDE, 0xAD]).unwrap().frame;
        assert_eq!(rx1_delay_secs(&frame), 1, "Class C with xtime likewise");
    }

    #[test]
    fn rx_delay_absent_maps_to_one_with_warning() {
        assert_eq!(rx_delay_secs(None), (1, true), "1 s, and flagged for the warning");
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        let mut msg = make_class_a_msg((1 << 48) | 0x0002_0000);
        msg.rx_delay = None;
        let frame = build_class_a_downlink(&msg, &eu868_rc(), &[0xDE, 0xAD]).unwrap().frame;
        assert_eq!(rx1_delay_secs(&frame), 1);
    }

    #[test]
    fn session_check_covers_synthetic_xtime() {
        let synthetic = |tag: u8| ((tag as i64) << 48) | crate::lns::SYNTHETIC_XTIME_FLAG | 12_345;
        let msg = make_class_a_msg(synthetic(3));
        assert_eq!(stale_session(&msg, 4), Some(3), "an old tag is refused");
        assert_eq!(stale_session(&msg, 3), None, "the current tag is accepted");

        // Plain xtimes and Class C with xtime follow the same rule.
        assert_eq!(stale_session(&make_class_a_msg((7 << 48) | 99), 8), Some(7));
        assert_eq!(stale_session(&make_class_c_msg_with_xtime((7 << 48) | 99), 8), Some(7));
        assert_eq!(stale_session(&make_class_c_msg_with_xtime((8 << 48) | 99), 8), None);

        // Class B is timed by GPS time, and Class C without xtime is sent at once: neither
        // depends on the counter base.
        let mut class_b = make_class_a_msg((7 << 48) | 99);
        class_b.dc = Some(1);
        assert_eq!(stale_session(&class_b, 8), None);
        let mut class_c = make_class_c_msg_with_xtime(0);
        class_c.xtime = None;
        assert_eq!(stale_session(&class_c, 8), None);
    }

    // -----------------------------------------------------------------------
    // Class A
    // -----------------------------------------------------------------------

    #[test]
    fn test_class_a_uses_cached_context() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        crate::lns::CONTEXT_CACHING_ENABLED
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let session: u8 = 0x01;
        let count_us: u32 = 0x0000_1234;
        let xtime = ((session as i64) << 48) | count_us as i64;
        let full_ctx = vec![0x00, 0x00, 0x12, 0x34, 0xAA, 0xBB, 0xCC, 0xDD];
        super::super::cache_context(xtime, full_ctx.clone());

        let msg = make_class_a_msg(xtime);
        let rc = eu868_rc();
        let frame = build_class_a_downlink(&msg, &rc, &[0xDE, 0xAD, 0xBE, 0xEF]).unwrap().frame;

        for item in &frame.items {
            let ctx = item.tx_info.as_ref().unwrap().context.clone();
            assert_eq!(ctx, full_ctx, "expected full cached context in tx_info");
        }
    }

    #[test]
    fn test_class_a_falls_back_to_count_us_on_cache_miss() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        crate::lns::CONTEXT_CACHING_ENABLED
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let session: u8 = 0x02;
        let count_us: u32 = 0x0000_5678;
        let xtime = ((session as i64) << 48) | count_us as i64;
        // No cache entry for this xtime.

        let msg = make_class_a_msg(xtime);
        let rc = eu868_rc();
        let frame = build_class_a_downlink(&msg, &rc, &[0xDE, 0xAD, 0xBE, 0xEF]).unwrap().frame;

        let expected_fallback = count_us.to_be_bytes().to_vec();
        for item in &frame.items {
            let ctx = item.tx_info.as_ref().unwrap().context.clone();
            assert_eq!(ctx, expected_fallback, "expected 4-byte count_us fallback");
        }
    }

    // -----------------------------------------------------------------------
    // Class C (with xtime)
    // -----------------------------------------------------------------------

    #[test]
    fn test_class_c_uses_cached_context() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        crate::lns::CONTEXT_CACHING_ENABLED
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let session: u8 = 0x03;
        let count_us: u32 = 0x0000_ABCD;
        let xtime = ((session as i64) << 48) | count_us as i64;
        let full_ctx = vec![0x00, 0x00, 0xAB, 0xCD, 0x11, 0x22, 0x33, 0x44];
        super::super::cache_context(xtime, full_ctx.clone());

        let msg = make_class_c_msg_with_xtime(xtime);
        let rc = eu868_rc();
        let frame = build_class_c_downlink(&msg, &rc, &[0xDE, 0xAD, 0xBE, 0xEF]).unwrap().frame;

        for item in &frame.items {
            let ctx = item.tx_info.as_ref().unwrap().context.clone();
            assert_eq!(ctx, full_ctx, "expected full cached context in tx_info");
        }
    }

    #[test]
    fn test_class_c_falls_back_to_count_us_on_cache_miss() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        crate::lns::CONTEXT_CACHING_ENABLED
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let session: u8 = 0x04;
        let count_us: u32 = 0x0000_EF01;
        let xtime = ((session as i64) << 48) | count_us as i64;

        let msg = make_class_c_msg_with_xtime(xtime);
        let rc = eu868_rc();
        let frame = build_class_c_downlink(&msg, &rc, &[0xDE, 0xAD, 0xBE, 0xEF]).unwrap().frame;

        let expected_fallback = count_us.to_be_bytes().to_vec();
        for item in &frame.items {
            let ctx = item.tx_info.as_ref().unwrap().context.clone();
            assert_eq!(ctx, expected_fallback, "expected 4-byte count_us fallback");
        }
    }

    // -----------------------------------------------------------------------
    // What the duty cycle reads of the builders
    // -----------------------------------------------------------------------

    fn no_crc(item: &gw::DownlinkFrameItem) -> bool {
        match item.tx_info.as_ref().unwrap().modulation.as_ref().unwrap().parameters {
            Some(gw::modulation::Parameters::Lora(ref l)) => l.no_crc,
            ref other => panic!("not LoRa: {:?}", other),
        }
    }

    fn schedule_entry(freq: u32, addcrc: bool) -> ScheduleEntry {
        ScheduleEntry {
            pdu: Some("DEAD".into()),
            dr: Some(3),
            freq: Some(freq),
            priority: None,
            gpstime: Some(1_400_000_000_000_000),
            rctx: None,
            addcrc,
        }
    }

    #[test]
    fn every_downlink_builder_sets_no_crc_unless_addcrc() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        let rc = eu868_rc();
        let pdu = [0xDE, 0xAD];
        for addcrc in [false, true] {
            let mut a = make_class_a_msg((1 << 48) | 0x0001_0000);
            a.addcrc = addcrc;
            let mut b: DownlinkMessage = serde_json::from_str(
                r#"{"msgtype":"dnmsg","dC":1,"diid":5,"pdu":"DEAD","DR":3,"Freq":869525000,"gpstime":1400000000000000}"#,
            )
            .unwrap();
            b.addcrc = addcrc;
            let mut c = make_class_c_msg_with_xtime((1 << 48) | 0x0001_0000);
            c.addcrc = addcrc;
            let mut immediate = make_class_c_msg_with_xtime(0);
            immediate.xtime = None;
            immediate.addcrc = addcrc;
            let frames = [
                ("Class A", build_class_a_downlink(&a, &rc, &pdu).unwrap().frame),
                ("Class B", build_class_b_downlink(&b, &rc, &pdu).unwrap().frame),
                ("Class C", build_class_c_downlink(&c, &rc, &pdu).unwrap().frame),
                ("Class C immediate", build_class_c_downlink(&immediate, &rc, &pdu).unwrap().frame),
                ("dnsched", build_scheduled_downlink(&schedule_entry(869_525_000, addcrc), &rc).unwrap().frame),
            ];
            for (what, frame) in &frames {
                assert!(!frame.items.is_empty(), "{}", what);
                for item in &frame.items {
                    assert_eq!(no_crc(item), !addcrc, "{} with addcrc {}", what, addcrc);
                }
            }
        }
    }

    /// When the RX1 item of `planned` can start by the duty cycle's reckoning, with stationd
    /// at time 0 and the counter estimated exactly at `counter_now`: the latest start, and
    /// how much earlier it can be.
    fn rx1_range(planned: &PlannedDownlink, counter_now: Option<i64>) -> (i64, i64) {
        let clocks = dutycycle::Clocks { now_us: 0, counter: counter_now.map(|c| (c, 0)), gps_now_us: None };
        let tx = planned.frame.items[0].tx_info.as_ref().unwrap();
        dutycycle::start_range(tx, 0, &clocks, &crate::dutycycle::Tracker::new())
    }

    /// The uplink's counter in these tests; stationd decides 300 ms after it.
    const UPLINK: i64 = 0x0001_0000;

    #[test]
    fn delay_range_on_a_verbatim_xtime() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        // ChirpStack echoes the uplink's xtime, RxDelay 1: RX1 a second after the uplink.
        let p = build_class_a_downlink(&make_class_a_msg((1 << 48) | UPLINK), &eu868_rc(), &[0xDE]).unwrap();
        assert_eq!(rx1_range(&p, Some(UPLINK + 300_000)), (700_000, 700_000));
    }

    #[test]
    fn delay_range_follows_an_advanced_xtime_without_cache() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        // TTN sends the uplink's xtime plus 4 s with RxDelay 1. Nothing cached: the
        // context is that later counter, and RX1 comes 5 s after the uplink.
        let p = build_class_a_downlink(&make_class_a_msg((1 << 48) | (UPLINK + 4_000_000)), &eu868_rc(), &[0xDE])
            .unwrap();
        assert_eq!(rx1_delay_secs(&p.frame), 1);
        assert_eq!(rx1_range(&p, Some(UPLINK + 300_000)), (4_700_000, 4_700_000));
    }

    #[test]
    fn delay_range_on_a_cache_hit_with_offset() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        crate::lns::CONTEXT_CACHING_ENABLED.store(true, Ordering::Relaxed);
        // The same with the uplink's context cached: the context is the uplink's counter,
        // and the 4 s move into the delay. The start is the same.
        crate::lns::cache_context((1 << 48) | UPLINK, (UPLINK as u32).to_be_bytes().to_vec());
        let p = build_class_a_downlink(&make_class_a_msg((1 << 48) | (UPLINK + 4_000_000)), &eu868_rc(), &[0xDE])
            .unwrap();
        crate::lns::CONTEXT_CACHING_ENABLED.store(false, Ordering::Relaxed);
        assert_eq!(p.frame.items[0].tx_info.as_ref().unwrap().context, (UPLINK as u32).to_be_bytes().to_vec());
        assert_eq!(rx1_delay_secs(&p.frame), 5);
        assert_eq!(rx1_range(&p, Some(UPLINK + 300_000)), (4_700_000, 4_700_000));
    }

    #[test]
    fn delay_range_without_counter_estimate_is_the_whole_reach() {
        let _g = crate::lns::CACHE_TEST_LOCK.lock().unwrap();
        crate::lns::clear_context_cache();
        let p = build_class_a_downlink(&make_class_a_msg((1 << 48) | UPLINK), &eu868_rc(), &[0xDE]).unwrap();
        let (start, slack) = rx1_range(&p, None);
        assert_eq!(start, slack, "from now");
        assert!(start >= 512_000_000, "as far as a backend takes a frame: {}", start);
    }

    #[test]
    fn scheduled_entry_goes_through_admit() {
        use gw::TxAckStatus::*;
        let rc = eu868_rc();
        let (conn, _rx) = open_conn();

        // 869.65 MHz: no band allows it, so the backend never sees it.
        let tracker = dutycycle::test_tracker();
        let planned = build_scheduled_downlink(&schedule_entry(869_650_000, false), &rc).unwrap();
        let outcome = block_on(transmit_with(&planned, &conn, &rc, tracker, |_| -> std::future::Ready<Result<gw::DownlinkTxAck>> {
            panic!("no backend call for an entry no band allows")
        }));
        match outcome {
            TxOutcome::Refused { ack } => {
                assert_eq!(ack.items.iter().map(|i| i.status()).collect::<Vec<_>>(), vec![DutyCycleOverflow])
            }
            other => panic!("{:?}", other),
        }
        assert_eq!(dutycycle::pending_len(tracker), 0);

        // 869.525 MHz: band P; sent, and its airtime counted.
        let planned = build_scheduled_downlink(&schedule_entry(869_525_000, false), &rc).unwrap();
        let outcome =
            block_on(transmit_with(&planned, &conn, &rc, tracker, |_| std::future::ready(anyhow::Ok(ack_of(&[Ok])))));
        assert!(matches!(outcome, TxOutcome::Sent { index: 0, .. }), "{:?}", outcome);
        assert_eq!(dutycycle::pending_len(tracker), 1);
    }
}

/// The modulation of every LoRa downlink: CR 4/5 and inverted polarity, as LoRaWAN
/// specifies, and no payload CRC unless the LNS asks for one with `addcrc`, as Basic
/// Station does. A CRC would add 2 bytes of airtime to every frame for nothing: LoRaWAN
/// downlinks carry none. Every builder goes through here, so that none can drift.
fn downlink_lora(sf: u32, bw_hz: u32, addcrc: bool) -> gw::Modulation {
    gw::Modulation {
        parameters: Some(gw::modulation::Parameters::Lora(gw::LoraModulationInfo {
            bandwidth: bw_hz,
            spreading_factor: sf,
            code_rate: gw::CodeRate::Cr45.into(),
            polarization_inversion: true,
            no_crc: !addcrc,
            ..Default::default()
        })),
    }
}

fn build_downlink_item(
    phy_payload: &[u8],
    frequency: u32,
    modulation: gw::Modulation,
    timing: gw::Timing,
    context: Vec<u8>,
    power: i32,
) -> gw::DownlinkFrameItem {
    gw::DownlinkFrameItem {
        phy_payload: phy_payload.to_vec(),
        tx_info: Some(gw::DownlinkTxInfo {
            frequency,
            power,
            modulation: Some(modulation),
            timing: Some(timing),
            context,
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[cfg(test)]
mod power_tests {
    use super::*;
    use crate::lns::router_config::RouterConfigState;
    use crate::lns::{cache_context, clear_context_cache, CACHE_TEST_LOCK, CONTEXT_CACHING_ENABLED};
    use std::sync::atomic::Ordering;

    /// A band L frequency and EU868's RX2 frequency, in band P.
    const L: u32 = 867_100_000;
    const P: u32 = 869_525_000;
    const XTIME: i64 = (1 << 48) | 0x0001_0000;

    fn rc(region: &str, max_eirp: Option<f64>) -> RouterConfigState {
        let mut v = serde_json::json!({
            "msgtype": "router_config",
            "region": region,
            "DRs": [[12, 125, 0], [11, 125, 0], [10, 125, 0], [9, 125, 0], [8, 125, 0], [7, 125, 0]],
        });
        if let Some(m) = max_eirp {
            v["max_eirp"] = serde_json::json!(m);
        }
        RouterConfigState::from_router_config(&serde_json::from_value(v).unwrap())
    }

    fn dnmsg(class: u8, xtime: Option<i64>, rx1: u32, rx2: u32) -> DownlinkMessage {
        let mut v = serde_json::json!({
            "msgtype": "dnmsg", "DevEui": "0101010101010101", "dC": class, "diid": 1,
            "pdu": "DEAD", "RxDelay": 1, "RX1DR": 5, "RX1Freq": rx1, "RX2DR": 0, "RX2Freq": rx2,
        });
        if let Some(x) = xtime {
            v["xtime"] = serde_json::json!(x);
        }
        serde_json::from_value(v).unwrap()
    }

    /// A context as ChirpStack Gateway Mesh puts on a relayed uplink:
    /// `[1,2,3] + relay_id(4) + uplink_id(2)`.
    fn mesh_ctx() -> Vec<u8> {
        vec![1, 2, 3, 0xf1, 0x0c, 0xab, 0x4e, 0x02, 0xee]
    }

    fn powers(p: &PlannedDownlink) -> Vec<i32> {
        p.frame.items.iter().map(|i| i.tx_info.as_ref().unwrap().power).collect()
    }

    /// Runs `f` with the context cache holding `context` for the uplink at `XTIME`, or
    /// with caching off, and puts the cache back as it was.
    fn with_context<T>(context: Option<Vec<u8>>, f: impl FnOnce() -> T) -> T {
        let _g = CACHE_TEST_LOCK.lock().unwrap();
        clear_context_cache();
        let was = CONTEXT_CACHING_ENABLED.swap(context.is_some(), Ordering::Relaxed);
        if let Some(c) = context {
            cache_context(XTIME, c);
        }
        let out = f();
        clear_context_cache();
        CONTEXT_CACHING_ENABLED.store(was, Ordering::Relaxed);
        out
    }

    /// The items' powers of a Class A and a Class C downlink answering the uplink at
    /// `XTIME`, with RX1 on `rx1` and RX2 on `rx2`.
    fn delayed(rc: &RouterConfigState, context: Option<Vec<u8>>, rx1: u32, rx2: u32) -> [Vec<i32>; 2] {
        with_context(context, || {
            let a = build_class_a_downlink(&dnmsg(0, Some(XTIME), rx1, rx2), rc, &[0xDE]).unwrap();
            let c = build_class_c_downlink(&dnmsg(2, Some(XTIME), rx1, rx2), rc, &[0xDE]).unwrap();
            [powers(&a), powers(&c)]
        })
    }

    /// The powers of a Class B downlink, a Class C downlink sent at once and a `dnsched`
    /// entry, each on `freq`.
    fn untimed(rc: &RouterConfigState, freq: u32) -> [Vec<i32>; 3] {
        let b: DownlinkMessage = serde_json::from_value(serde_json::json!({
            "msgtype": "dnmsg", "dC": 1, "diid": 5, "pdu": "DEAD", "DR": 3, "Freq": freq,
            "gpstime": 1_400_000_000_000_000i64,
        }))
        .unwrap();
        let entry: ScheduleEntry = serde_json::from_value(serde_json::json!({
            "pdu": "DEAD", "DR": 3, "Freq": freq, "gpstime": 1_400_000_000_000_000i64,
        }))
        .unwrap();
        [
            powers(&build_class_b_downlink(&b, rc, &[0xDE]).unwrap()),
            powers(&build_class_c_downlink(&dnmsg(2, None, L, freq), rc, &[0xDE]).unwrap()),
            powers(&build_scheduled_downlink(&entry, rc).unwrap()),
        ]
    }

    #[test]
    fn each_window_carries_the_power_of_its_own_frequency() {
        let eu868 = rc("EU868", None);
        assert_eq!(delayed(&eu868, None, L, P), [vec![16, 27], vec![16, 27]]);
        assert_eq!(untimed(&eu868, P), [vec![27], vec![27], vec![27]]);
        assert_eq!(untimed(&eu868, L), [vec![16], vec![16], vec![16]]);
    }

    #[test]
    fn max_eirp_lowers_every_window() {
        assert_eq!(delayed(&rc("EU868", Some(14.0)), None, L, P), [vec![14, 14], vec![14, 14]]);
        assert_eq!(delayed(&rc("EU868", Some(0.0)), None, L, P), [vec![0, 0], vec![0, 0]]);
        assert_eq!(untimed(&rc("EU868", Some(0.0)), P), [vec![0], vec![0], vec![0]]);
    }

    #[test]
    fn other_regions_carry_their_basic_station_power() {
        let us915 = rc("US915", None);
        assert_eq!(delayed(&us915, None, 902_300_000, 923_300_000), [vec![26, 26], vec![26, 26]]);
        assert_eq!(untimed(&us915, 923_300_000), [vec![26], vec![26], vec![26]]);
    }

    /// A downlink relayed through Gateway Mesh carries the same power, raised to the
    /// border gateway's 12 dBm floor.
    #[test]
    fn mesh_relayed_windows_are_raised_to_the_floor() {
        assert_eq!(delayed(&rc("EU868", None), Some(mesh_ctx()), L, P), [vec![16, 27], vec![16, 27]]);
        assert_eq!(delayed(&rc("EU868", Some(5.0)), Some(mesh_ctx()), L, P), [vec![12, 12], vec![12, 12]]);
        assert_eq!(delayed(&rc("EU868", Some(0.0)), Some(mesh_ctx()), L, P), [vec![12, 12], vec![12, 12]]);
        // The same plan without the mesh context: this gateway sends at the planned power.
        assert_eq!(delayed(&rc("EU868", Some(5.0)), None, L, P), [vec![5, 5], vec![5, 5]]);
    }

    /// Every item carries the EIRP its duty-cycle band is chosen from, rounded down to
    /// whole dBm, and never more. Planned values within the power bounds only.
    #[test]
    fn power_sent_is_the_planned_eirp_rounded_down() {
        let plans = [
            ("EU868", None),
            ("EU868", Some(14.5)),
            ("EU868", Some(9.5)),
            ("EU868", Some(-0.5)),
            ("US915", Some(21.7)),
            ("AS923", None),
        ];
        for (region, max_eirp) in plans {
            let rc = rc(region, max_eirp);
            for (rx1, rx2) in [(L, P), (868_100_000, 869_800_000)] {
                let built = with_context(None, || {
                    let a = build_class_a_downlink(&dnmsg(0, Some(XTIME), rx1, rx2), &rc, &[0xDE]).unwrap();
                    let c = build_class_c_downlink(&dnmsg(2, Some(XTIME), rx1, rx2), &rc, &[0xDE]).unwrap();
                    let ci = build_class_c_downlink(&dnmsg(2, None, rx1, rx2), &rc, &[0xDE]).unwrap();
                    [a, c, ci]
                });
                for item in built.iter().flat_map(|p| &p.frame.items) {
                    let tx = item.tx_info.as_ref().unwrap();
                    let planned = rc.planned_eirp_ddbm(tx.frequency);
                    assert!(
                        tx.power * 10 <= planned && planned < tx.power * 10 + 10,
                        "{region} {max_eirp:?} at {}: power {} for planned {planned}",
                        tx.frequency,
                        tx.power
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod offset_tests {
    use super::*;
    use crate::lns::{cache_context, clear_context_cache, CACHE_TEST_LOCK};
    use std::sync::atomic::Ordering;

    fn setup() -> std::sync::MutexGuard<'static, ()> {
        let g = CACHE_TEST_LOCK.lock().unwrap();
        clear_context_cache();
        crate::lns::CONTEXT_CACHING_ENABLED.store(true, Ordering::Relaxed);
        g
    }

    fn ctx(tag: u8) -> Vec<u8> {
        vec![1, 2, 3, 0xf1, 0x0c, 0xab, 0x4e, 0x02, tag]
    }

    /// ChirpStack: verbatim echo, whole window in RxDelay.
    #[test]
    fn test_verbatim_echo_resolves_with_zero_offset() {
        let _g = setup();
        let uplink = 1_000_000_000i64;
        cache_context(uplink, ctx(0xaa));
        let r = resolve_context(uplink, 0, 5, "A");
        assert_eq!(r.context, ctx(0xaa));
        assert_eq!(r.offset_secs, 0);
        // RX1 delay stays 5s -- unchanged from pre-fix behaviour.
        assert_eq!(5 + r.offset_secs, 5);
    }

    /// TTN: xtime offset by +4s, RxDelay 1 -> the sum is the real 5s join window.
    #[test]
    fn test_offset_echo_resolves_and_restores_timing() {
        let _g = setup();
        let uplink = 2_000_000_000i64;
        cache_context(uplink, ctx(0xbb));
        let echoed = uplink + 4 * 1_000_000;
        let r = resolve_context(echoed, 0, 1, "A");
        assert_eq!(r.context, ctx(0xbb), "must find the uplink 4s back");
        assert_eq!(r.offset_secs, 4);
        // Without this the downlink would go out at 1s -- 4s before the device listens.
        assert_eq!(1 + r.offset_secs, 5, "reconstructed JOIN_ACCEPT_DELAY1");
    }

    #[test]
    fn test_miss_falls_back_to_count_us_and_zero_offset() {
        let _g = setup();
        let r = resolve_context(9_999_999_999, 0x0102_0304, 1, "A");
        assert_eq!(r.context, 0x0102_0304u32.to_be_bytes().to_vec());
        assert_eq!(r.offset_secs, 0, "fallback must not shift timing");
    }

    /// Two uplinks inside the probe window: refuse rather than misroute.
    #[test]
    fn test_ambiguous_match_is_refused() {
        let _g = setup();
        let a = 3_000_000_000i64;
        cache_context(a, ctx(0xcc));
        cache_context(a + 3 * 1_000_000, ctx(0xdd)); // 3s later
        // A downlink echoed 4s after `a` also sits 1s after the second uplink.
        let r = resolve_context(a + 4 * 1_000_000, 0x0102_0304, 1, "A");
        assert_eq!(
            r.context,
            0x0102_0304u32.to_be_bytes().to_vec(),
            "ambiguous match must fall back, never pick one arbitrarily"
        );
        assert_eq!(r.offset_secs, 0);
    }

    #[test]
    fn test_probe_window_bounded_by_rx_delay() {
        let _g = setup();
        let uplink = 4_000_000_000i64;
        cache_context(uplink, ctx(0xee));
        // offset 15 with RxDelay 1 would imply a 16s window -- beyond LoRaWAN's max.
        let r = resolve_context(uplink + 15 * 1_000_000, 0x0102_0304, 1, "A");
        assert_eq!(r.context, 0x0102_0304u32.to_be_bytes().to_vec());
    }
}
