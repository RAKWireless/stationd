//! The session tag and the counter base of the `xtime` values stationd reports.
//!
//! An `xtime` is `tag << 48 | counter`. The LNS echoes it back in a `dnmsg`, and a downlink
//! is only valid if its counter is on the same base as the backend's counter now. The base
//! changes whenever the backend's counter resets: a Concentratord or radio restart, or a
//! packet forwarder restart. The tag is how the LNS (and stationd itself) tells bases
//! apart, so a new base always comes with a new tag.
//!
//! The backend's counter is 32 bits of microseconds and wraps every 71.6 minutes. Within a
//! session it is extended to 47 bits, so that `xtime` never goes back; bit 47 is left to the
//! synthesized counters of mesh-relayed uplinks.
//!
//! Tag and counter base live together behind one lock, so a tag is never paired with a
//! counter from another base.

use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use log::{debug, info, warn};

/// Forwarding jitter allowed between the backend's timestamp and stationd's own clock: the
/// time an uplink spends in the backend and in stationd's queues varies by far less.
const RESET_TOLERANCE_US: i64 = 2_000_000;
/// Clock rate difference allowed between the concentrator and the host, in parts per
/// million. Crystals are specified well inside this.
const RESET_TOLERANCE_PPM: i64 = 100;
/// The extended counter stays below bit 47, which marks synthesized counters.
pub(crate) const COUNTER_LIMIT: i64 = 1 << 47;
const WRAP: i64 = 1 << 32;

/// How long after stationd applies a channel plan a Concentratord restart counts as the one
/// that plan caused. Concentratord restarts to apply every configuration, so without this
/// window every connection would see a "reset", reconnect, apply the plan again, and loop.
/// A restart slower than the window loops the same way. The shorter it is, the smaller the
/// chance that an unrelated restart falls inside it and is taken as expected. So it is
/// three times the slowest restart measured on a real Concentratord, kept within 5–30 s:
/// Concentratord 4.7.1 with an SX1302 board over USB took 3.0–3.9 s in ten restarts.
#[cfg_attr(not(feature = "concentratord"), allow(dead_code))]
pub(crate) const EXPECTED_RESTART_WINDOW: Duration = Duration::from_secs(12);

/// A socket reconnect this soon after a counter jump changed the base is the same restart,
/// seen a second way.
pub(crate) const SAME_RESTART_WINDOW: Duration = Duration::from_secs(5);

/// Extends a 32-bit backend counter within one session and detects counter resets.
#[derive(Debug, Default)]
pub(crate) struct TimeBase {
    anchor: Option<Anchor>,
}

/// The latest in-order uplink: its raw counter, its extended counter, and when stationd
/// handled it.
#[derive(Debug, Clone, Copy)]
struct Anchor {
    raw: u32,
    counter: i64,
    at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Observation {
    /// The extended counter: `epoch * 2^32 + raw`, below 2^47.
    Counter(i64),
    /// The counter moved by a different amount than the time that passed.
    Reset { elapsed_us: i64, counter_delta_us: i64 },
    /// The extended counter would reach 2^47, after about 4.46 years in one session.
    Exhausted,
}

fn micros(d: Duration) -> i64 {
    i64::try_from(d.as_micros()).unwrap_or(i64::MAX)
}

/// The tolerance for `elapsed` µs: forwarding jitter plus the clock rate difference.
fn tolerance_us(elapsed: i64) -> i64 {
    RESET_TOLERANCE_US + elapsed.abs() * RESET_TOLERANCE_PPM / 1_000_000
}

impl TimeBase {
    /// Takes the backend's counter for an uplink handled at `now`.
    ///
    /// Wraps are counted from the time that passed since the anchor, not from the raw value
    /// alone, so a gap longer than one wrap period still gives the right counter. A real
    /// reset lands anywhere in the 71.6-minute range of the counter, so about 1 in 1,000
    /// resets falls inside the tolerance and goes unseen here.
    pub(crate) fn observe(&mut self, raw: u32, now: Instant) -> Observation {
        let Some(anchor) = self.anchor else {
            // The first uplink of a session anchors it at epoch 0, so the counter is the raw
            // value, as it always was.
            self.anchor = Some(Anchor {
                raw,
                counter: raw as i64,
                at: now,
            });
            return Observation::Counter(raw as i64);
        };

        let elapsed = micros(now.saturating_duration_since(anchor.at));
        let short = raw.wrapping_sub(anchor.raw) as i32 as i64;
        let wraps = (elapsed - short + WRAP / 2).div_euclid(WRAP);
        let delta = short + wraps * WRAP;

        if (delta - elapsed).abs() > tolerance_us(elapsed) {
            return Observation::Reset {
                elapsed_us: elapsed,
                counter_delta_us: delta,
            };
        }

        let counter = anchor.counter + delta;
        if counter >= COUNTER_LIMIT {
            return Observation::Exhausted;
        }
        if counter < 0 {
            // An uplink older than an anchor that was itself just past a wrap: it gets its
            // raw value, as before the extension.
            return Observation::Counter(raw as i64);
        }
        // The anchor only moves forward. A duplicate or a slightly older uplink, such as
        // one delivered out of order, gets its own counter without moving the base back.
        if delta > 0 {
            self.anchor = Some(Anchor {
                raw,
                counter,
                at: now,
            });
        }
        Observation::Counter(counter)
    }

    /// An estimate of the extended counter at `now`: the anchor's counter plus the time
    /// since it. It trails the true counter by the anchor uplink's forwarding latency, the
    /// anchor being taken when stationd handles an uplink stamped earlier, and drifts with
    /// the clock rate difference, so it can label a message but must never schedule a
    /// transmission. `None` with no anchor, or at the limit.
    pub(crate) fn counter_at(&self, now: Instant) -> Option<i64> {
        let anchor = self.anchor?;
        let counter = anchor.counter + micros(now.saturating_duration_since(anchor.at));
        (counter < COUNTER_LIMIT).then_some(counter)
    }

    /// `counter_at`, with how far it may be off: the forwarding jitter plus the clock rate
    /// difference since the anchor, the same tolerance a counter reset is judged by.
    pub(crate) fn estimate_at(&self, now: Instant) -> Option<(i64, i64)> {
        let anchor = self.anchor?;
        let elapsed = micros(now.saturating_duration_since(anchor.at));
        let counter = anchor.counter + elapsed;
        (counter < COUNTER_LIMIT).then_some((counter, tolerance_us(elapsed)))
    }

    pub(crate) fn clear(&mut self) {
        self.anchor = None;
    }
}

/// The tag after `tag`. Never 0, so an `xtime` of 0, or one with its tag bits cleared,
/// never matches a live session.
pub(crate) fn next_tag(tag: u8) -> u8 {
    if tag == u8::MAX { 1 } else { tag + 1 }
}

/// How a change of counter base was noticed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BaseChange {
    /// The Concentratord event socket disconnected and connected again: the process
    /// restarted, or re-ran to apply a configuration.
    EventSocketReconnected,
    /// An uplink's counter disagrees with the time that passed.
    CounterJump { elapsed_us: i64, counter_delta_us: i64 },
    /// The extended counter reached its limit.
    Exhausted,
}

impl BaseChange {
    fn describe(&self) -> String {
        match self {
            BaseChange::EventSocketReconnected => "event socket reconnected".to_string(),
            BaseChange::CounterJump {
                elapsed_us,
                counter_delta_us,
            } => format!("counter jumped by {} µs in {} µs", counter_delta_us, elapsed_us),
            BaseChange::Exhausted => "counter exhausted".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The restart stationd caused by applying a channel plan: new tag, same connection.
    InPlace { tag: u8 },
    /// Any other reset: new tag, and the LNS connection must be reopened.
    Reconnect { tag: u8 },
    /// A restart already handled, seen a second way.
    SameRestart,
}

/// What to do with an uplink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UplinkTime {
    Forward { tag: u8, counter: i64 },
    /// A reset is waiting for the next connection, or this uplink revealed one.
    Drop,
}

/// What `observe_uplink` decided, and the base change it found, if any, for the caller to
/// act on outside the lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Observed {
    pub(crate) time: UplinkTime,
    pub(crate) change: Option<(BaseChange, Outcome)>,
}

#[derive(Debug)]
pub(crate) struct SessionState {
    /// 0 only before the first connection.
    tag: u8,
    time_base: TimeBase,
    /// The base changed and a reconnect is pending: uplinks are dropped until the next
    /// connection starts its session.
    suspended: bool,
    /// Set when stationd applies a channel plan: one restart before then is expected.
    expected_restart_until: Option<Instant>,
    /// When a counter jump last changed the base.
    last_jump_change: Option<Instant>,
    /// For log lines.
    backend: String,
}

impl Default for SessionState {
    fn default() -> Self {
        SessionState {
            tag: 0,
            time_base: TimeBase::default(),
            suspended: false,
            expected_restart_until: None,
            last_jump_change: None,
            backend: "backend".to_string(),
        }
    }
}

impl SessionState {
    pub(crate) fn tag(&self) -> u8 {
        self.tag
    }

    pub(crate) fn suspended(&self) -> bool {
        self.suspended
    }

    /// A new connection: a new tag and a fresh counter base.
    pub(crate) fn start_new_session(&mut self) -> u8 {
        self.tag = next_tag(self.tag);
        self.time_base.clear();
        self.suspended = false;
        self.tag
    }

    /// Takes an uplink's raw counter.
    pub(crate) fn observe_uplink(&mut self, raw: u32, now: Instant) -> Observed {
        if self.suspended {
            return Observed {
                time: UplinkTime::Drop,
                change: None,
            };
        }
        let change = match self.time_base.observe(raw, now) {
            Observation::Counter(counter) => {
                return Observed {
                    time: UplinkTime::Forward {
                        tag: self.tag,
                        counter,
                    },
                    change: None,
                };
            }
            Observation::Reset {
                elapsed_us,
                counter_delta_us,
            } => BaseChange::CounterJump {
                elapsed_us,
                counter_delta_us,
            },
            Observation::Exhausted => BaseChange::Exhausted,
        };
        let outcome = self.base_changed(change, now);
        let time = match outcome {
            // The connection stays open, so the uplink anchors the new base and goes out
            // with the new tag.
            Outcome::InPlace { .. } => match self.time_base.observe(raw, now) {
                Observation::Counter(counter) => UplinkTime::Forward {
                    tag: self.tag,
                    counter,
                },
                _ => UplinkTime::Drop,
            },
            // Its downlink could only arrive on a connection that is about to close.
            Outcome::Reconnect { .. } | Outcome::SameRestart => UplinkTime::Drop,
        };
        Observed {
            time,
            change: Some((change, outcome)),
        }
    }

    /// The counter base changed: decides whether the session switches in place or by
    /// reconnecting.
    pub(crate) fn base_changed(&mut self, change: BaseChange, now: Instant) -> Outcome {
        let recent_jump = self
            .last_jump_change
            .is_some_and(|at| now.saturating_duration_since(at) <= SAME_RESTART_WINDOW);
        if change == BaseChange::EventSocketReconnected && recent_jump {
            self.last_jump_change = None;
            return Outcome::SameRestart;
        }
        self.last_jump_change = match change {
            BaseChange::CounterJump { .. } => Some(now),
            _ => None,
        };

        self.tag = next_tag(self.tag);
        self.time_base.clear();
        let expected = self.expected_restart_until.is_some_and(|until| now < until);
        if expected && change != BaseChange::Exhausted {
            self.expected_restart_until = None;
            return Outcome::InPlace { tag: self.tag };
        }
        self.suspended = true;
        Outcome::Reconnect { tag: self.tag }
    }

    /// stationd is applying a channel plan, which makes Concentratord restart.
    #[cfg_attr(not(feature = "concentratord"), allow(dead_code))]
    pub(crate) fn expect_restart(&mut self, now: Instant) {
        self.expected_restart_until = Some(now + EXPECTED_RESTART_WINDOW);
    }

    /// The tag, and an estimate of the counter now, from one lock.
    pub(crate) fn now(&self, now: Instant) -> (u8, Option<i64>) {
        (self.tag, self.time_base.counter_at(now))
    }

    pub(crate) fn counter_estimate(&self, now: Instant) -> Option<(i64, i64)> {
        self.time_base.estimate_at(now)
    }
}

static STATE: LazyLock<Mutex<SessionState>> = LazyLock::new(|| Mutex::new(SessionState::default()));

fn state() -> std::sync::MutexGuard<'static, SessionState> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The current session tag.
pub fn current() -> u8 {
    state().tag()
}

/// A reset was detected and the connection that will start the next session hasn't yet.
pub(crate) fn suspended() -> bool {
    state().suspended()
}

/// The backend's name, for log lines.
pub(crate) fn set_backend(name: String) {
    state().backend = name;
}

/// Starts the session of a new LNS connection.
pub(crate) fn start_new_session() -> u8 {
    let tag = state().start_new_session();
    super::purge_context_cache(tag);
    debug!("New session {} for the LNS connection", tag);
    tag
}

/// Acts on a change of base, outside the session lock: logs it, purges cached contexts of
/// the old session, and asks for a reconnect when one is needed.
fn act_on(change: BaseChange, outcome: Outcome) {
    let backend = state().backend.clone();
    match outcome {
        Outcome::InPlace { tag } => {
            info!(
                "{} restarted to apply the channel plan ({}); new session {} on the same connection",
                backend,
                change.describe(),
                tag
            );
            super::purge_context_cache(tag);
        }
        Outcome::Reconnect { tag } => {
            // Logged here, so the line appears even when no connection is open to take
            // the request.
            warn!(
                "{} counter reset detected ({}); reconnecting to the LNS to start a new session (tag {} until then)",
                backend,
                change.describe(),
                tag
            );
            super::purge_context_cache(tag);
            super::request_reconnect("backend counter reset");
        }
        Outcome::SameRestart => {
            debug!(
                "{} {} just after a counter jump: the same restart, already handled",
                backend,
                change.describe()
            );
        }
    }
}

/// Takes an uplink's raw counter: the tag and extended counter to report, or `Drop`.
pub(crate) fn observe_uplink(raw: u32) -> UplinkTime {
    let observed = state().observe_uplink(raw, Instant::now());
    if let Some((change, outcome)) = observed.change {
        act_on(change, outcome);
    }
    observed.time
}

/// The Concentratord event socket connected again after a disconnect.
#[cfg_attr(not(feature = "concentratord"), allow(dead_code))]
pub(crate) fn backend_restarted() {
    let outcome = state().base_changed(BaseChange::EventSocketReconnected, Instant::now());
    act_on(BaseChange::EventSocketReconnected, outcome);
}

/// stationd is about to apply a channel plan; Concentratord restarts to apply it.
#[cfg_attr(not(feature = "concentratord"), allow(dead_code))]
pub(crate) fn expect_backend_restart() {
    state().expect_restart(Instant::now());
}

/// The tag and an estimate of the counter now, read together so that they share a base,
/// for messages that need an `xtime` of the current session but have no uplink to echo.
/// Never use the counter to schedule a transmission.
pub fn now() -> (u8, Option<i64>) {
    state().now(Instant::now())
}

/// An estimate of the counter now; see `now()`.
pub fn counter_now() -> Option<i64> {
    now().1
}

/// An estimate of the backend's counter at `at`, and how far it may be off: it trails the
/// true counter by the latest uplink's way to stationd, and drifts with the clocks. The
/// duty cycle bounds with it when a frame timed from a counter can start; like `now()`, it
/// must never schedule one. `None` before the session's first uplink.
pub(crate) fn counter_estimate(at: Instant) -> Option<(i64, i64)> {
    state().counter_estimate(at)
}

#[cfg(test)]
mod tests;
