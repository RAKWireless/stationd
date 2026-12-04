//! The EU868 duty cycle, applied where every downlink goes to the backend
//! (`downlink::transmit`), for both backends at once.
//!
//! Before a downlink is sent, `admit` drops each item (RX1, RX2, ...) whose band has no
//! room or that no band allows, and reserves airtime for the rest, in one lock, so that
//! downlinks handled at the same time can't both take the last room in a band. Once the
//! backend has answered, `Admitted::settle` keeps the item it took, releases what it
//! surely didn't send, and keeps every item when the answer leaves that open.
//!
//! stationd never learns when a frame goes on air. Each item therefore gets the range of
//! times it could start, from its timing, and is judged over every hour that can end while
//! it is on air (`crate::dutycycle`):
//! - **Timed from a counter** (`Delay`: Class A, Class C answering an uplink): the backend
//!   starts it when its counter reaches the context's counter plus the delay. That counter
//!   is the uplink's, or the one of the `xtime` the LNS sent, which TTN sets 4 s after the
//!   uplink's. The session's estimate of the counter now gives the start, within its
//!   tolerance.
//! - **Timed by GPS** (Class B, `dnsched`): within 2 s of the GPS time as stationd reads it,
//!   from the latest uplink that carried a GPS time, or else from the host clock.
//! - **Immediately** (Class C with no uplink to answer): both backends put such a frame in
//!   their first free slot. Wherever the frames already queued sit, each can push it back
//!   by at most its own airtime, the new frame's and the guards between them, and a beacon
//!   the backend schedules itself by one beacon slot more.
//!
//! Both backends refuse a frame more than 512 s ahead, which bounds every range.
//!
//! Downlinks relayed by ChirpStack Gateway Mesh pass through unchecked: Gateway Mesh sends
//! its own mesh packet in their place, on a frequency, power and data rate stationd
//! doesn't see, so their duty cycle is Gateway Mesh's and Concentratord's to keep.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chirpstack_api::gw;
use log::{debug, error, info, warn};

use super::downlink::{PlannedDownlink, TxOutcome, Window};
use super::router_config::RouterConfigState;
use crate::airtime::{airtime_us, Modulation};
use crate::backend::NotSent;
use crate::dutycycle::{self, Band, Candidate, ReservationId, Tracker, Verdict};

/// The airtime record of the gateway's radio. It lives as long as the process: a
/// reconnect to the LNS or a new channel plan must not hand the gateway a fresh hour.
static TRACKER: Mutex<Tracker> = Mutex::new(Tracker::new());

/// The GPS time of the latest uplink that carried one, in µs, and when stationd got it.
static LAST_GPS_UPLINK: Mutex<Option<(i64, Instant)>> = Mutex::new(None);

/// The `nodc` last logged, so that a change is logged once.
static LAST_NODC: Mutex<Option<bool>> = Mutex::new(None);

/// When the host clock was last reported off the uplinks' GPS time.
static LAST_CLOCK_WARNING: Mutex<Option<Instant>> = Mutex::new(None);

/// The start of stationd's duty-cycle clock.
static CLOCK: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

const GPS_EPOCH_UNIX_SECS: i64 = 315_964_800;
/// GPS time runs ahead of UTC by the leap seconds since 1980; none is scheduled.
const GPS_UTC_LEAP_SECONDS: i64 = 18;
/// How far stationd's reading of GPS time may be off.
const GPS_TOLERANCE_US: i64 = 2_000_000;
/// How long an uplink's GPS time stays a better clock than the host's: the two clocks
/// drift apart by 100 ppm at most, 60 ms in this time.
const GPS_UPLINK_MAX_AGE: Duration = Duration::from_secs(600);
/// How long a command can take to reach the backend, which judges times from when it gets
/// it. A few milliseconds usually; a busy gateway can stretch that.
const TRANSIT_US: i64 = 420_000;
/// Both backends refuse a frame further ahead than 512 s from when they get it: three
/// beacon periods and one more (concentratord `jitqueue.rs`, the packet forwarder's
/// `TX_MAX_ADVANCE_DELAY`).
const BACKEND_REACH_US: i64 = 512_000_000 + TRANSIT_US;
/// How far ahead of stationd's clock the first slot a backend tries can be: 80 ms after
/// the command reaches it.
const IMMEDIATE_LEAD_US: i64 = 80_000 + TRANSIT_US;
/// Room on each side of a frame in the backend's queue. A queued frame keeps a frame placed
/// in the first free slot out of its airtime plus the new frame's plus 85 ms of guards,
/// and the packet forwarder then tries 40 ms later still: 125 ms at most in all.
const IMMEDIATE_GUARD_US: i64 = 100_000;
/// How far a beacon the backend schedules itself can push a frame placed in its first
/// free slot, beyond that frame's own airtime: the packet forwarder keeps the 3 s before a
/// beacon and the 2.12 s after it free, plus its guards.
const BEACON_SLOT_US: i64 = 5_300_000;
/// Class B beacons come every 128 s.
const BEACON_PERIOD_US: i64 = 128_000_000;
/// The most frames either backend holds at once (concentratord's queue, the packet
/// forwarder's `JIT_QUEUE_MAX`).
const BACKEND_QUEUE_MAX: usize = 32;

/// The gateway's tracker.
pub(crate) fn tracker() -> &'static Mutex<Tracker> {
    &TRACKER
}

/// Every lock of a tracker goes through here. A task that panicked while holding it
/// leaves at worst a reservation unsettled or a frame unrecorded; refusing every later
/// downlink for it would be worse.
fn lock(tracker: &Mutex<Tracker>) -> MutexGuard<'_, Tracker> {
    tracker.lock().unwrap_or_else(|e| e.into_inner())
}

fn micros(d: Duration) -> i64 {
    i64::try_from(d.as_micros()).unwrap_or(i64::MAX)
}

/// GPS time from the host clock, in µs.
fn host_gps_us() -> Option<i64> {
    let unix = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    Some(micros(unix) - (GPS_EPOCH_UNIX_SECS - GPS_UTC_LEAP_SECONDS) * 1_000_000)
}

/// Records the GPS time of an uplink: the end of the frame, by the backend's GPS. Called
/// for every uplink that carries one.
pub(crate) fn note_uplink_gps(gps_us: i64) {
    *LAST_GPS_UPLINK.lock().unwrap_or_else(|e| e.into_inner()) = Some((gps_us, Instant::now()));
}

/// Logs a change of `nodc`, the LNS's switch for the duty-cycle limit.
pub(crate) fn note_nodc(nodc: bool) {
    let mut last = LAST_NODC.lock().unwrap_or_else(|e| e.into_inner());
    if *last != Some(nodc) {
        if nodc {
            info!("EU868 duty cycle: no limit (nodc); airtime is still recorded");
        } else if last.is_some() {
            info!("EU868 duty cycle: limit on again (nodc off)");
        }
        *last = Some(nodc);
    }
}

/// GPS time now, from a recent uplink when there is one, else from the host clock.
fn gps_now_us(at: Instant) -> Option<i64> {
    let uplink = *LAST_GPS_UPLINK.lock().unwrap_or_else(|e| e.into_inner());
    let from_uplink = uplink_gps_at(uplink, at);
    let from_host = host_gps_us();
    if let (Some(u), Some(h)) = (from_uplink, from_host) {
        warn_if_clocks_differ(&LAST_CLOCK_WARNING, u, h, at);
    }
    from_uplink.or(from_host)
}

/// GPS time at `at` from an uplink's GPS time and when stationd got it, if that was under
/// 10 minutes before. It trails the true time by the uplink's way to stationd, well inside
/// the tolerance.
fn uplink_gps_at(uplink: Option<(i64, Instant)>, at: Instant) -> Option<i64> {
    let (gps, got) = uplink?;
    let age = at.saturating_duration_since(got);
    (age < GPS_UPLINK_MAX_AGE).then(|| gps + micros(age))
}

/// Warns, at most every 10 minutes, when the host clock is off the uplinks' GPS time by
/// more than the tolerance: GPS-timed downlinks follow the uplinks, but other software on
/// the gateway may not. True when it warned.
fn warn_if_clocks_differ(last: &Mutex<Option<Instant>>, uplink_gps: i64, host_gps: i64, at: Instant) -> bool {
    if (host_gps - uplink_gps).abs() <= GPS_TOLERANCE_US {
        return false;
    }
    let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|t| at.saturating_duration_since(t) < GPS_UPLINK_MAX_AGE) {
        return false;
    }
    *last = Some(at);
    warn!(
        "Host clock is {:+.1}s off the GPS time of the latest uplink; GPS-timed downlinks follow the uplink",
        (host_gps - uplink_gps) as f64 / 1e6
    );
    true
}

/// The latest start of a frame the backend sends when its counter reaches
/// `ctx_counter + delay_us`, and how much earlier it can start. `estimate` is the counter
/// now and how far that may be off. The frame can't start before now, and the backend
/// refuses one further ahead than its reach.
fn delay_range(now: i64, ctx_counter: u32, delay_us: i64, estimate: Option<(i64, i64)>) -> (i64, i64) {
    let ahead = match estimate {
        Some((counter, tolerance)) => {
            // 32-bit counters wrap; the difference is taken as both backends schedule.
            let due = ctx_counter.wrapping_add(delay_us as u32);
            let diff = due.wrapping_sub(counter as u32) as i32 as i64;
            (diff + tolerance).clamp(0, BACKEND_REACH_US)
        }
        None => BACKEND_REACH_US,
    };
    (now + ahead, ahead)
}

/// The latest start of a frame due at GPS time `gps_time_us`, read as `gps_now_us` now,
/// and how much earlier it can start: within the tolerance of that time, and within the
/// backends' reach. A time outside the reach is judged over all of it.
fn gps_range(now: i64, gps_time_us: i64, gps_now_us: i64) -> (i64, i64) {
    let e = now + (gps_time_us - gps_now_us);
    let mut lo = (e - GPS_TOLERANCE_US).max(now);
    let mut hi = (e + GPS_TOLERANCE_US).min(now + BACKEND_REACH_US);
    if lo > hi {
        lo = now;
        hi = now + BACKEND_REACH_US;
    }
    (hi, hi - lo)
}

/// The latest start of a frame the backend places in its first free slot, and how much
/// earlier it can start.
///
/// The backend tries a slot right ahead, then one after each frame it holds, and takes the
/// first free one. Each frame it holds keeps the new one out of an interval no longer than
/// the two airtimes and the guards, wherever that frame sits. Those frames are among
/// stationd's pending ones, and there are at most `BACKEND_QUEUE_MAX` of them, so the
/// longest pending ones bound them. Each beacon in the way does the same with a beacon
/// slot. The first free slot is at most the sum of these later, whatever order the frames
/// are in and however far off stationd's guess of their places is.
///
/// Frames sent behind stationd's back, by Gateway Mesh, are not in that sum: they are why
/// `ENFORCE_DC` is recommended where Gateway Mesh runs.
fn immediate_range(tracker: &Tracker, now: i64, airtime: i64) -> (i64, i64) {
    let (n, held) = tracker.pending_load(now, BACKEND_QUEUE_MAX);
    let blocked = held + n as i64 * (airtime + 2 * IMMEDIATE_GUARD_US);
    // A wait of length L meets at most L / 128 s + 1 beacons, and each one lengthens it.
    let beacon = BEACON_SLOT_US + airtime;
    let mut beacons = 1;
    while (IMMEDIATE_LEAD_US + blocked + beacons * beacon) / BEACON_PERIOD_US + 1 > beacons {
        beacons += 1;
    }
    let ahead = (IMMEDIATE_LEAD_US + blocked + beacons * beacon).min(BACKEND_REACH_US);
    (now + ahead, ahead)
}

/// What `admit` reads of the clocks, once.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Clocks {
    /// stationd's duty-cycle clock, in µs.
    pub(crate) now_us: i64,
    /// The backend's counter now, and how far that may be off.
    pub(crate) counter: Option<(i64, i64)>,
    /// GPS time now, in µs.
    pub(crate) gps_now_us: Option<i64>,
}

/// When an item can start, from its timing: its latest start, and how much earlier it can
/// start.
pub(crate) fn start_range(
    tx: &gw::DownlinkTxInfo,
    airtime_us: i64,
    clocks: &Clocks,
    tracker: &Tracker,
) -> (i64, i64) {
    let now = clocks.now_us;
    let micros_of = |d: &chirpstack_api::pbjson_types::Duration| d.seconds * 1_000_000 + d.nanos as i64 / 1000;
    match tx.timing.as_ref().and_then(|t| t.parameters.as_ref()) {
        Some(gw::timing::Parameters::Delay(d)) => {
            let delay = d.delay.as_ref().map_or(0, micros_of);
            // Both backends read the counter from the context's first 4 bytes.
            let ctx = tx.context.get(..4).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
            delay_range(now, ctx, delay, clocks.counter)
        }
        Some(gw::timing::Parameters::GpsEpoch(g)) => {
            let gps = g.time_since_gps_epoch.as_ref().map_or(0, micros_of);
            match clocks.gps_now_us {
                Some(gps_now) => gps_range(now, gps, gps_now),
                None => (now + BACKEND_REACH_US, BACKEND_REACH_US),
            }
        }
        _ => immediate_range(tracker, now, airtime_us),
    }
}

/// What became of one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Judged {
    /// Relayed by Gateway Mesh: kept, unchecked.
    Mesh,
    /// No airtime can be computed for its modulation.
    NoAirtime { sf: u32, bw_hz: u32 },
    /// Judged by the tracker.
    Verdict { verdict: Verdict, band: Option<Band>, eirp_ddbm: i32, airtime_us: i64, start_us: i64, slack_us: i64 },
}

impl Judged {
    fn kept(&self) -> bool {
        matches!(self, Judged::Mesh | Judged::Verdict { verdict: Verdict::Ok, .. })
    }
}

/// Why an item may not go out, for a log line.
fn reason(j: &Judged, tracker: &Tracker) -> String {
    let secs = |us: i64| format!("{:.3}s", us as f64 / 1e6);
    match *j {
        Judged::Mesh => "mesh-relayed, its duty cycle is Gateway Mesh's and Concentratord's".into(),
        Judged::NoAirtime { sf, bw_hz } => format!("cannot compute airtime for SF{} BW{}", sf, bw_hz),
        Judged::Verdict { verdict, band, eirp_ddbm, airtime_us, start_us, .. } => match (verdict, band) {
            (Verdict::Ok, _) => "within the duty cycle".into(),
            (Verdict::NoBand, _) => {
                format!("no EU868 band for this frequency at {:.1} dBm", eirp_ddbm as f64 / 10.0)
            }
            (Verdict::TooLong { airtime_us, budget_us }, Some(b)) => format!(
                "band {} duty cycle: needs {}, more than the {} allowed in the hour",
                b,
                secs(airtime_us),
                secs(budget_us)
            ),
            (Verdict::OverBudget { used_us, budget_us, frees_in_us }, Some(b)) => format!(
                "band {} duty cycle: {} used, {} allowed in the hour, frees in {}",
                b,
                secs(used_us),
                secs(budget_us),
                frees_in_us.map_or_else(|| "never".to_string(), secs)
            ),
            (Verdict::QueuedAhead { band: b }, _) => format!(
                "band {} duty cycle: would push a queued frame over the {} allowed in the hour",
                b,
                secs(b.budget_us().unwrap_or(0))
            ),
            (Verdict::Stale, _) => "duty cycle: window ends before the newest recorded minute".into(),
            (Verdict::Full, _) => format!(
                "duty cycle: {} frames already pending, no room to track another",
                tracker.pending_len()
            ),
            (_, b) => format!(
                "duty cycle: {:?} in band {:?}, {} used in the hour of its latest start",
                verdict,
                b,
                b.map_or(0, |b| tracker.used_now(b, start_us + airtime_us))
            ),
        },
    }
}

/// What was reserved for one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Counted {
    band: Band,
    airtime_us: i64,
    /// The latest start, and how much earlier the item can start.
    start_us: i64,
    slack_us: i64,
}

/// The kept part of a planned downlink, and the airtime reserved for it.
pub(crate) struct Admitted {
    /// The kept items and their windows, in the caller's order.
    pub(crate) planned: PlannedDownlink,
    /// The caller's index of each kept item.
    kept: Vec<usize>,
    /// For each kept item, its index among the reserved ones; `None` when unchecked.
    reserved: Vec<Option<usize>>,
    /// For each kept item, what was reserved for it, if anything.
    counted: Vec<Option<Counted>>,
    /// The caller's item count.
    n_items: usize,
    /// `None` outside EU868, or when nothing was reserved.
    reservation: Option<ReservationId>,
    tracker: &'static Mutex<Tracker>,
}

/// Drops the items of `planned`, and their windows, that no band allows or whose band has
/// no room, and reserves airtime in `tracker` for the rest, under one lock. Outside EU868
/// every item is kept and nothing reserved.
pub(crate) fn admit(tracker: &'static Mutex<Tracker>, planned: &PlannedDownlink, rc: &RouterConfigState) -> Admitted {
    if !rc.is_eu868() {
        return Admitted::everything(planned, tracker);
    }
    let at = Instant::now();
    let clocks = Clocks {
        now_us: micros(at.saturating_duration_since(*CLOCK)),
        counter: super::session::counter_estimate(at),
        gps_now_us: gps_now_us(at),
    };
    admit_at(tracker, clocks, planned, rc)
}

/// `admit` at given clocks, against a given tracker.
pub(crate) fn admit_at(
    tracker: &'static Mutex<Tracker>,
    clocks: Clocks,
    planned: &PlannedDownlink,
    rc: &RouterConfigState,
) -> Admitted {
    let now = clocks.now_us;
    let diid = planned.frame.downlink_id;
    let mut t = lock(tracker);

    // Build a candidate for every item that needs judging.
    let mut judged: Vec<Option<Judged>> = Vec::with_capacity(planned.frame.items.len());
    let mut candidates = Vec::new();
    let mut of_candidate = Vec::new();
    for (i, item) in planned.frame.items.iter().enumerate() {
        let Some(tx) = item.tx_info.as_ref() else {
            judged.push(Some(Judged::NoAirtime { sf: 0, bw_hz: 0 }));
            continue;
        };
        if super::is_mesh_context(&tx.context) {
            judged.push(Some(Judged::Mesh));
            continue;
        }
        let (modulation, crc, preamble, sf, bw_hz) = match tx.modulation.as_ref().and_then(|m| m.parameters.as_ref()) {
            Some(gw::modulation::Parameters::Lora(l)) => (
                Modulation::Lora { sf: l.spreading_factor, bw_hz: l.bandwidth },
                !l.no_crc,
                l.preamble.min(u16::MAX as u32) as u16,
                l.spreading_factor,
                l.bandwidth,
            ),
            Some(gw::modulation::Parameters::Fsk(_)) => (Modulation::Fsk, true, 0, 0, 0),
            _ => {
                judged.push(Some(Judged::NoAirtime { sf: 0, bw_hz: 0 }));
                continue;
            }
        };
        let Some(airtime) = airtime_us(modulation, item.phy_payload.len(), crc, preamble) else {
            judged.push(Some(Judged::NoAirtime { sf, bw_hz }));
            continue;
        };
        let eirp_ddbm = rc.planned_eirp_ddbm(tx.frequency);
        let band = dutycycle::band(tx.frequency, eirp_ddbm);
        let (start_us, slack_us) = start_range(tx, airtime, &clocks, &t);
        judged.push(None);
        of_candidate.push((i, eirp_ddbm));
        candidates.push(Candidate { band, start_us, slack_us, airtime_us: airtime });
    }

    let (verdicts, reservation) = t.check_and_reserve(now, &candidates, rc.nodc);
    for ((&(i, eirp_ddbm), c), v) in of_candidate.iter().zip(&candidates).zip(&verdicts) {
        judged[i] = Some(Judged::Verdict {
            verdict: *v,
            band: c.band,
            eirp_ddbm,
            airtime_us: c.airtime_us,
            start_us: c.start_us,
            slack_us: c.slack_us,
        });
    }
    let judged: Vec<Judged> = judged.into_iter().map(|j| j.expect("every item judged")).collect();

    let mut kept_planned = PlannedDownlink {
        frame: gw::DownlinkFrame { items: Vec::new(), ..planned.frame.clone() },
        windows: Vec::new(),
        session: planned.session,
    };
    let mut kept = Vec::new();
    let mut reserved = Vec::new();
    let mut counted = Vec::new();
    let mut next_reserved = 0;
    for (i, j) in judged.iter().enumerate() {
        let window = planned.windows.get(i).copied();
        if !j.kept() {
            match j {
                Judged::Verdict { verdict: Verdict::Stale, .. } | Judged::Verdict { verdict: Verdict::Full, .. } => error!(
                    "Duty cycle, diid: {}, {}: {}",
                    diid,
                    describe(window),
                    reason(j, &t)
                ),
                _ => debug!("Duty cycle, diid: {}, {}: {}", diid, describe(window), reason(j, &t)),
            }
            continue;
        }
        if let Judged::Mesh = j {
            debug!("Duty cycle, diid: {}, {}: {}", diid, describe(window), reason(j, &t));
        }
        kept.push(i);
        kept_planned.frame.items.push(planned.frame.items[i].clone());
        if let Some(w) = window {
            kept_planned.windows.push(w);
        }
        match j {
            Judged::Verdict { band: Some(band), airtime_us, start_us, slack_us, .. } => {
                reserved.push(Some(next_reserved));
                counted.push(Some(Counted {
                    band: *band,
                    airtime_us: *airtime_us,
                    start_us: *start_us,
                    slack_us: *slack_us,
                }));
                next_reserved += 1;
            }
            _ => {
                reserved.push(None);
                counted.push(None);
            }
        }
    }

    if kept.is_empty() && !judged.is_empty() {
        let parts: Vec<String> = judged
            .iter()
            .enumerate()
            .map(|(i, j)| format!("{}: {}", describe(planned.windows.get(i).copied()), reason(j, &t)))
            .collect();
        warn!("No window within the EU868 duty cycle, diid: {}: [{}]", diid, parts.join(", "));
    }

    Admitted {
        planned: kept_planned,
        kept,
        reserved,
        counted,
        n_items: planned.frame.items.len(),
        reservation,
        tracker,
    }
}

/// A window for a log line; items without one are named by position.
fn describe(window: Option<Window>) -> String {
    window.map_or_else(|| "item".to_string(), |w| w.to_string())
}

impl Admitted {
    /// Every item kept, nothing reserved.
    fn everything(planned: &PlannedDownlink, tracker: &'static Mutex<Tracker>) -> Self {
        let n = planned.frame.items.len();
        Admitted {
            planned: planned.clone(),
            kept: (0..n).collect(),
            reserved: vec![None; n],
            counted: vec![None; n],
            n_items: n,
            reservation: None,
            tracker,
        }
    }

    /// The answer when no item was kept: refused, every item `DUTY_CYCLE_OVERFLOW`, as
    /// concentratord answers a frame it refuses for its duty cycle.
    pub(crate) fn refused_by_duty_cycle(&self) -> TxOutcome {
        TxOutcome::Refused {
            ack: gw::DownlinkTxAck {
                downlink_id: self.planned.frame.downlink_id,
                items: vec![overflow(); self.n_items],
                ..Default::default()
            },
        }
    }

    /// Keeps the airtime of the item the backend took, and releases what it surely didn't
    /// send. When the answer leaves open whether, or which, an item was queued, every
    /// reserved item is kept.
    pub(crate) fn settle(&mut self, outcome: &TxOutcome) {
        let Some(id) = self.reservation.take() else { return };
        let diid = self.planned.frame.downlink_id;
        let mut t = lock(self.tracker);
        match outcome {
            TxOutcome::Sent { index, .. } => match self.reserved.get(*index).copied().flatten() {
                Some(k) => {
                    t.commit(id, k);
                    if let Some(c) = self.counted[*index] {
                        let freq = self.planned.windows.get(*index).map_or(0, |w| w.freq);
                        debug!(
                            "Duty cycle band {}: {:.3}s used in the hour after {:.3}s at {}, diid: {}",
                            c.band,
                            t.used_now(c.band, c.start_us + c.airtime_us) as f64 / 1e6,
                            c.airtime_us as f64 / 1e6,
                            freq,
                            diid
                        );
                    }
                }
                // The item sent wasn't reserved; the reserved ones were its alternatives.
                None => t.release(id),
            },
            TxOutcome::Failed(e) if e.downcast_ref::<NotSent>().is_some() => {
                t.release(id);
                debug!("Duty cycle: reservation of diid {} released, nothing was sent", diid);
            }
            TxOutcome::Failed(_) => {
                t.keep(id);
                debug!("Duty cycle: reservation of diid {} kept, backend outcome unknown", diid);
            }
            TxOutcome::Refused { .. } | TxOutcome::Empty | TxOutcome::Skipped(_) => t.release(id),
        }
    }

    /// The same outcome in the caller's items: the index of the item sent, and one status
    /// per item, with `DUTY_CYCLE_OVERFLOW` for those dropped here.
    pub(crate) fn to_caller(&self, outcome: TxOutcome) -> TxOutcome {
        match outcome {
            TxOutcome::Sent { index, ack } => TxOutcome::Sent {
                index: self.kept.get(index).copied().unwrap_or(index),
                ack: self.widen(ack),
            },
            TxOutcome::Refused { ack } => TxOutcome::Refused { ack: self.widen(ack) },
            other => other,
        }
    }

    fn widen(&self, ack: gw::DownlinkTxAck) -> gw::DownlinkTxAck {
        let mut items = vec![overflow(); self.n_items];
        for (k, &i) in self.kept.iter().enumerate() {
            items[i] = ack.items.get(k).cloned().unwrap_or_default();
        }
        gw::DownlinkTxAck { items, ..ack }
    }
}

impl Drop for Admitted {
    /// Not settled: the task ended, or its `transmit` was dropped, while the backend may
    /// have taken the frame. Keep everything, on the safe side.
    fn drop(&mut self) {
        if let Some(id) = self.reservation.take() {
            lock(self.tracker).keep(id);
            debug!(
                "Duty cycle: reservation of diid {} kept, the downlink ended without an outcome",
                self.planned.frame.downlink_id
            );
        }
    }
}

fn overflow() -> gw::DownlinkTxAckItem {
    gw::DownlinkTxAckItem {
        status: gw::TxAckStatus::DutyCycleOverflow.into(),
    }
}

/// A tracker of its own, for a test.
#[cfg(test)]
pub(crate) fn test_tracker() -> &'static Mutex<Tracker> {
    Box::leak(Box::new(Mutex::new(Tracker::new())))
}

/// How many entries `tracker` holds pending, for a test.
#[cfg(test)]
pub(crate) fn pending_len(tracker: &Mutex<Tracker>) -> usize {
    lock(tracker).pending_len()
}

#[cfg(test)]
mod tests;
