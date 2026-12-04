// The band table, how a frame is matched to a band, the budgets, the rule that a new
// frame must not push a frame queued ahead of it over its budget, and the test cases
// marked as concentratord's come from ChirpStack Concentratord 4.7.1
// (libconcentratord/src/regulation/), re-implemented here. Its notice:
//
//   The MIT License (MIT)
//
//   Copyright (c) 2022 Orne Brocaar
//
//   Permission is hereby granted, free of charge, to any person obtaining a copy
//   of this software and associated documentation files (the "Software"), to deal
//   in the Software without restriction, including without limitation the rights
//   to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//   copies of the Software, and to permit persons to whom the Software is
//   furnished to do so, subject to the following conditions:
//
//   The above copyright notice and this permission notice shall be included in all
//   copies or substantial portions of the Software.
//
//   THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//   IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//   FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//   AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//   LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//   OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//   SOFTWARE.
//
// The window (`Window`) follows the rule of LoRa Basics Station's src/dutycycle.c in
// xoseperez/basicstation at commit 29c62e0, re-implemented in Rust, so that stationd and
// that C station decide the same way given the same frames.

//! EU868 duty cycle: which ETSI EN 300 220 band a downlink falls in, and how much
//! airtime each band has used in the hour that ends with a frame.
//!
//! **The rule.** A frame belongs to the first band whose range `[min, max)` holds its
//! frequency and whose maximum EIRP is at least the frame's. It may be sent if the
//! airtime already sent in that band, in the hour that ends with the frame, plus its own,
//! is at most the band's budget: its duty cycle times one hour.
//!
//! **Fixed memory.** Each band keeps 61 one-minute slots of airtime, and each frame's
//! airtime is split exactly, in microseconds, across the minutes it spans. The airtime
//! in an hour is the sum of the slots of the minutes the hour touches. That sum is never
//! below the exact airtime, and above it by at most the oldest, partly covered minute, so
//! a band reopens at most one minute later than under the exact rule, never earlier.
//!
//! **Frames not yet on air.** The C station records a frame once it is on air. stationd
//! hands frames to a backend that queues them, possibly out of order, and never says
//! when one starts. So a frame waits in a pending list until it has surely ended, and
//! only then moves into the slots, at the latest time it could have started. While
//! pending, it counts wherever in its range of possible starts it could be. A frame is
//! judged over every hour that can end while it is on air, which is never laxer than
//! the C station's check of the one hour that ends with it, as long as each real start
//! lies in its range.
//!
//! Every time here is microseconds on stationd's monotonic clock, at or after 0, passed
//! in by the caller: nothing in this module reads a clock.

/// One minute, in microseconds.
pub const MINUTE_US: i64 = 60_000_000;
/// One hour, in microseconds.
pub const HOUR_US: i64 = 60 * MINUTE_US;
/// The hour that ends at an arbitrary time touches 61 minutes, so 61 slots keep the
/// oldest, partly covered one.
pub const SLOTS: usize = 61;
/// A guard on the pending list's memory. A frame leaves the list once it can have ended,
/// and while it waits the backend holds it, at most 32 frames at once. The widest ranges,
/// those of frames the backend places in its first free slot, stay under a minute even
/// when such frames come back to back, so one radio stays far below this.
pub const MAX_PENDING: usize = 1024;

/// The bands with an hourly budget, K to Q.
const TRACKED: usize = 6;

/// An ETSI EN 300 220 band, as ERC Recommendation 70-03 names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Band {
    /// 863.0-865.0 MHz, 0.1 %, up to 16 dBm EIRP.
    K,
    /// 865.0-868.0 MHz, 1 %, up to 16 dBm.
    L,
    /// 868.0-868.6 MHz, 1 %, up to 16 dBm.
    M,
    /// 868.7-869.2 MHz, 0.1 %, up to 16 dBm.
    N,
    /// 869.4-869.65 MHz, 10 %, up to 29 dBm.
    P,
    /// 869.7-870.0 MHz, 1 %, up to 16 dBm.
    Q,
    /// 869.7-870.0 MHz up to 9 dBm, with no limit.
    QLow,
}

impl Band {
    /// The band's letter. The low-power 869.7-870 MHz entry is Q too, as in
    /// ETSI EN 300 220-2 (concentratord calls it P).
    pub fn name(self) -> &'static str {
        match self {
            Band::K => "K",
            Band::L => "L",
            Band::M => "M",
            Band::N => "N",
            Band::P => "P",
            Band::Q | Band::QLow => "Q",
        }
    }

    /// The airtime the band allows in one hour; `None` for the entry with no limit.
    pub fn budget_us(self) -> Option<i64> {
        self.index().map(|i| HOUR_US / 1000 * PERMILLE[i])
    }

    /// The row of a band with a budget.
    fn index(self) -> Option<usize> {
        match self {
            Band::K => Some(0),
            Band::L => Some(1),
            Band::M => Some(2),
            Band::N => Some(3),
            Band::P => Some(4),
            Band::Q => Some(5),
            Band::QLow => None,
        }
    }
}

impl std::fmt::Display for Band {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Duty cycle in per mille of the hour, by `Band::index`.
const PERMILLE: [i64; TRACKED] = [1, 10, 10, 1, 100, 10];

struct BandEntry {
    /// Hz, inclusive.
    min_hz: u32,
    /// Hz, exclusive.
    max_hz: u32,
    /// Tenths of dBm.
    max_eirp_ddbm: i32,
    band: Band,
}

/// Order matters: the first match wins. The 869.7-870 MHz entry without a limit only
/// holds frames at 9 dBm or less, so it comes before Q.
const BANDS: [BandEntry; 7] = [
    BandEntry { min_hz: 863_000_000, max_hz: 865_000_000, max_eirp_ddbm: 160, band: Band::K },
    BandEntry { min_hz: 865_000_000, max_hz: 868_000_000, max_eirp_ddbm: 160, band: Band::L },
    BandEntry { min_hz: 868_000_000, max_hz: 868_600_000, max_eirp_ddbm: 160, band: Band::M },
    BandEntry { min_hz: 868_700_000, max_hz: 869_200_000, max_eirp_ddbm: 160, band: Band::N },
    BandEntry { min_hz: 869_400_000, max_hz: 869_650_000, max_eirp_ddbm: 290, band: Band::P },
    BandEntry { min_hz: 869_700_000, max_hz: 870_000_000, max_eirp_ddbm: 90, band: Band::QLow },
    BandEntry { min_hz: 869_700_000, max_hz: 870_000_000, max_eirp_ddbm: 160, band: Band::Q },
];

/// The band of a frame on `freq_hz` at `eirp_ddbm` tenths of dBm; `None` when no band
/// allows it, and the frame must not be sent.
pub fn band(freq_hz: u32, eirp_ddbm: i32) -> Option<Band> {
    BANDS
        .iter()
        .find(|b| freq_hz >= b.min_hz && freq_hz < b.max_hz && eirp_ddbm <= b.max_eirp_ddbm)
        .map(|b| b.band)
}

/// The minute that holds `t`. Callers clamp times below 0 first: they can't hold
/// recorded airtime, and integer division would put them in the wrong minute.
fn minute_of(t: i64) -> i32 {
    (t / MINUTE_US) as i32
}

/// The minute that holds the last microsecond before `end`.
fn last_minute(end: i64) -> i32 {
    minute_of(if end > 0 { end - 1 } else { 0 })
}

/// The length of `[b1, e1) ∩ [b2, e2)`.
fn overlap(b1: i64, e1: i64, b2: i64, e2: i64) -> i64 {
    (e1.min(e2) - b1.max(b2)).max(0)
}

/// The airtime record of one radio, in fixed memory. All bands share the newest minute
/// recorded (`head_min`): their slots hold minutes `head_min - 60 ..= head_min`. A slot
/// holds exact microseconds, and never more than a minute's worth, because one radio
/// sends one frame at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    head_min: i32,
    us: [[u32; SLOTS]; TRACKED],
}

impl Default for Window {
    fn default() -> Self {
        Self::new()
    }
}

impl Window {
    pub const fn new() -> Self {
        Window { head_min: 0, us: [[0; SLOTS]; TRACKED] }
    }

    fn slot(&self, row: usize, minute: i32) -> u32 {
        self.us[row][minute.rem_euclid(SLOTS as i32) as usize]
    }

    fn slot_mut(&mut self, row: usize, minute: i32) -> &mut u32 {
        &mut self.us[row][minute.rem_euclid(SLOTS as i32) as usize]
    }

    /// The airtime of `band` in the minutes that `[begin_us, end_us)` touches, among
    /// those the ring still holds. Minutes after the newest recorded one hold nothing yet.
    pub fn used_between(&self, band: Band, begin_us: i64, end_us: i64) -> i64 {
        let Some(row) = band.index() else { return 0 };
        if end_us <= 0 || end_us <= begin_us {
            return 0;
        }
        let first = minute_of(begin_us.max(0)).max(self.head_min - (SLOTS as i32 - 1));
        let last = last_minute(end_us).min(self.head_min);
        (first..=last).map(|m| self.slot(row, m) as i64).sum()
    }

    /// The airtime of `band` in the hour `[end_us - 1 h, end_us)`, summed over the slots of
    /// the minutes that hour touches. Only correct for an hour that ends in or after the
    /// newest recorded minute, which is why `can_tx` refuses any other.
    pub fn used(&self, band: Band, end_us: i64) -> i64 {
        self.used_between(band, end_us - HOUR_US, end_us)
    }

    /// Whether a frame of `airtime_us` starting at `txtime_us` fits its band's budget.
    pub fn can_tx(&self, band: Band, txtime_us: i64, airtime_us: i64) -> bool {
        let Some(budget) = band.budget_us() else {
            // No limit: on one radio the exact rule can never refuse it.
            return true;
        };
        let end = txtime_us + airtime_us;
        // The ring no longer holds the oldest minute of an hour that ends before the
        // newest recorded minute. Refuse rather than sum short.
        if last_minute(end) < self.head_min {
            return false;
        }
        self.used(band, end) + airtime_us <= budget
    }

    /// Counts a frame. Its airtime is split exactly across the minutes it spans. The
    /// slots of minutes that the newest minute leaves behind are cleared as it advances.
    /// A frame older than the newest minute adds into the slots it falls in.
    pub fn record(&mut self, band: Band, txtime_us: i64, airtime_us: i64) {
        let Some(row) = band.index() else { return };
        if airtime_us <= 0 {
            return;
        }
        let end = txtime_us + airtime_us;
        if end <= 0 {
            return;
        }
        let mut beg = txtime_us.max(0);
        let last = last_minute(end);
        if last > self.head_min {
            // Every slot gets cleared at most once.
            let first = (self.head_min + 1).max(last - (SLOTS as i32 - 1));
            for m in first..=last {
                for r in 0..TRACKED {
                    *self.slot_mut(r, m) = 0;
                }
            }
            self.head_min = last;
        }
        // Minutes older than the ring holds can't be in any hour it answers for.
        let oldest = (self.head_min - (SLOTS as i32 - 1)) as i64 * MINUTE_US;
        beg = beg.max(oldest);
        while beg < end {
            let m = minute_of(beg);
            let e = end.min((m as i64 + 1) * MINUTE_US);
            *self.slot_mut(row, m) += (e - beg) as u32;
            beg = e;
        }
    }

    /// How long after `txtime_us` a frame of `airtime_us` would first be accepted if
    /// nothing else is sent: `Some(0)` if now, `None` if its airtime alone exceeds the
    /// budget.
    ///
    /// With nothing else sent, the sum for a start `t` only falls as `t` grows, and only
    /// when the hour's older end drops a whole minute `m`, at
    /// `t = (m + 1) min + 1 h - airtime`. Before that, the hour must end in the newest
    /// recorded minute or later, which first happens at
    /// `head_min min + 1 µs - airtime`. So the first accepted time is that edge or one of
    /// at most 61 steps after it.
    pub fn frees_in(&self, band: Band, txtime_us: i64, airtime_us: i64) -> Option<i64> {
        let Some(budget) = band.budget_us() else { return Some(0) };
        if airtime_us > budget {
            return None;
        }
        let t0 = (self.head_min as i64 * MINUTE_US + 1 - airtime_us).max(txtime_us);
        if self.can_tx(band, t0, airtime_us) {
            return Some(t0 - txtime_us);
        }
        let first = minute_of((t0 + airtime_us - HOUR_US).max(0));
        for m in first..=self.head_min {
            let t = (m as i64 + 1) * MINUTE_US + HOUR_US - airtime_us;
            if t > t0 && self.can_tx(band, t, airtime_us) {
                return Some(t - txtime_us);
            }
        }
        // Not reached: once the newest minute has left the hour, the band is empty.
        None
    }
}

/// One item of a downlink to judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    /// `None`: no band allows the item's frequency and power.
    pub band: Option<Band>,
    /// The latest time it can start.
    pub start_us: i64,
    /// How much earlier it can start: it starts in `[start_us - slack_us, start_us]`,
    /// never before the time of the check.
    pub slack_us: i64,
    pub airtime_us: i64,
}

impl Candidate {
    fn earliest(&self) -> i64 {
        self.start_us - self.slack_us
    }
}

/// A reserved or accepted item that may not have ended yet.
#[derive(Debug, Clone, Copy)]
struct Pending {
    band: Band,
    start_us: i64,
    slack_us: i64,
    airtime_us: i64,
    reservation: u32,
    /// The backend took it, or may have. Only these move into the window.
    committed: bool,
}

impl Pending {
    fn earliest(&self) -> i64 {
        self.start_us - self.slack_us
    }

    fn latest_end(&self) -> i64 {
        self.start_us + self.airtime_us
    }
}

/// The items of one downlink reserved together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReservationId(u32);

/// Why an item may or may not go out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    /// No band allows its frequency and power.
    NoBand,
    /// Its airtime alone exceeds the band's budget.
    TooLong { airtime_us: i64, budget_us: i64 },
    /// The band's hour has too little left. `frees_in_us`: how long after its latest
    /// start it would fit if nothing else were sent, when it ever would.
    OverBudget { used_us: i64, budget_us: i64, frees_in_us: Option<i64> },
    /// It would push a frame of `band` already queued over its budget.
    QueuedAhead { band: Band },
    /// Its hour ends before the newest recorded minute, which the window can no longer
    /// answer for. The pending list keeps this from happening; it is there to fail safe.
    Stale,
    /// The pending list is full. A guard on memory that one radio can't reach.
    Full,
}

/// The airtime record of the gateway's radio, with the frames that may not have ended.
#[derive(Debug, Clone, Default)]
pub struct Tracker {
    window: Window,
    pending: Vec<Pending>,
    next_reservation: u32,
}

impl Tracker {
    pub const fn new() -> Self {
        Tracker { window: Window::new(), pending: Vec::new(), next_reservation: 0 }
    }

    /// Judges every item of one downlink at `now_us` and reserves those that may go out,
    /// under one id. The items are alternatives (RX1 or RX2), so they aren't counted
    /// against each other. With `nodc` only the band, the window's edge and the list's
    /// size are checked; the items are still reserved and later recorded.
    ///
    /// First, committed frames that have surely ended move into the window, at their
    /// latest start, in order of start.
    pub fn check_and_reserve(
        &mut self,
        now_us: i64,
        items: &[Candidate],
        nodc: bool,
    ) -> (Vec<Verdict>, Option<ReservationId>) {
        self.fold(now_us);
        let mut verdicts = Vec::with_capacity(items.len());
        let mut accepted = 0;
        for c in items {
            let v = self.judge(now_us, c, nodc, accepted);
            if v == Verdict::Ok {
                accepted += 1;
            }
            verdicts.push(v);
        }
        if accepted == 0 {
            return (verdicts, None);
        }
        let id = self.next_reservation;
        self.next_reservation = self.next_reservation.wrapping_add(1);
        for (c, v) in items.iter().zip(&verdicts) {
            if let (Verdict::Ok, Some(band)) = (v, c.band) {
                self.pending.push(Pending {
                    band,
                    start_us: c.start_us,
                    slack_us: c.slack_us,
                    airtime_us: c.airtime_us,
                    reservation: id,
                    committed: false,
                });
            }
        }
        (verdicts, Some(ReservationId(id)))
    }

    fn judge(&self, now: i64, c: &Candidate, nodc: bool, accepted: usize) -> Verdict {
        let Some(band) = c.band else { return Verdict::NoBand };
        if self.pending.len() + accepted >= MAX_PENDING {
            return Verdict::Full;
        }
        let end = c.start_us + c.airtime_us;
        if last_minute(end) < self.window.head_min {
            return Verdict::Stale;
        }
        let Some(budget) = band.budget_us() else { return Verdict::Ok };
        if nodc {
            return Verdict::Ok;
        }
        if c.airtime_us > budget {
            return Verdict::TooLong { airtime_us: c.airtime_us, budget_us: budget };
        }
        let (begin, end) = span(now, c.start_us, c.slack_us, c.airtime_us);
        let used = self.count(band, begin, end, None);
        if used + c.airtime_us > budget {
            return Verdict::OverBudget {
                used_us: used,
                budget_us: budget,
                frees_in_us: self.frees_in(band, c.start_us, c.airtime_us),
            };
        }
        // A frame already queued must still fit with this one, wherever this one goes.
        for f in self.pending.iter().filter(|f| f.band == band) {
            let (f_begin, f_end) = span(now, f.start_us, f.slack_us, f.airtime_us);
            let extra =
                c.airtime_us.min(overlap(c.earliest(), c.start_us + c.airtime_us, f_begin, f_end));
            if extra == 0 {
                continue;
            }
            let others = self.count(band, f_begin, f_end, Some(f.reservation));
            if others + extra + f.airtime_us > budget {
                return Verdict::QueuedAhead { band };
            }
        }
        Verdict::Ok
    }

    /// The airtime of `band` that can fall in `[begin, end)`: the window's slots, plus
    /// each pending frame wherever in its range it could be, except those of `except`.
    fn count(&self, band: Band, begin: i64, end: i64, except: Option<u32>) -> i64 {
        let pending: i64 = self
            .pending
            .iter()
            .filter(|p| p.band == band && Some(p.reservation) != except)
            .map(|p| p.airtime_us.min(overlap(p.earliest(), p.latest_end(), begin, end)))
            .sum();
        self.window.used_between(band, begin, end) + pending
    }

    /// When a frame would first fit if nothing else were sent, with the pending frames
    /// counted at their latest starts. For log lines only.
    fn frees_in(&self, band: Band, start_us: i64, airtime_us: i64) -> Option<i64> {
        let mut w = self.window;
        let mut pending = self.pending.clone();
        pending.sort_by_key(|p| p.start_us);
        for p in &pending {
            w.record(p.band, p.start_us, p.airtime_us);
        }
        w.frees_in(band, start_us, airtime_us)
    }

    /// Moves committed frames that have surely ended into the window.
    fn fold(&mut self, now: i64) {
        let mut due = Vec::new();
        self.pending.retain(|p| {
            if p.committed && p.latest_end() <= now {
                due.push(*p);
                false
            } else {
                true
            }
        });
        due.sort_by_key(|p| p.start_us);
        for p in due {
            self.window.record(p.band, p.start_us, p.airtime_us);
        }
    }

    /// The item at `index` among those reserved under `id` was taken: keep it, and drop
    /// the others, which were alternatives to it. An index the reservation doesn't have
    /// keeps them all.
    pub fn commit(&mut self, id: ReservationId, index: usize) {
        let positions: Vec<usize> = self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, p)| p.reservation == id.0)
            .map(|(i, _)| i)
            .collect();
        let Some(&keep) = positions.get(index) else {
            self.keep(id);
            return;
        };
        let mut i = 0;
        self.pending.retain(|p| {
            let here = i;
            i += 1;
            p.reservation != id.0 || here == keep
        });
        for p in self.pending.iter_mut().filter(|p| p.reservation == id.0) {
            p.committed = true;
        }
    }

    /// Nothing reserved under `id` was sent.
    pub fn release(&mut self, id: ReservationId) {
        self.pending.retain(|p| p.reservation != id.0);
    }

    /// Any item reserved under `id` may have been sent: keep them all.
    pub fn keep(&mut self, id: ReservationId) {
        for p in self.pending.iter_mut().filter(|p| p.reservation == id.0) {
            p.committed = true;
        }
    }

    /// The `at_most` longest pending frames that may not have ended by `now_us`: how many,
    /// and their airtime in all. A backend that holds at most `at_most` frames can hold no
    /// more of them than that, whichever they are.
    pub fn pending_load(&self, now_us: i64, at_most: usize) -> (usize, i64) {
        let mut airtimes: Vec<i64> =
            self.pending.iter().filter(|p| p.latest_end() > now_us).map(|p| p.airtime_us).collect();
        airtimes.sort_unstable_by(|a, b| b.cmp(a));
        airtimes.truncate(at_most);
        (airtimes.len(), airtimes.iter().sum())
    }

    /// The airtime of `band` that can fall in the hour ending at `end_us`, for log lines.
    pub fn used_now(&self, band: Band, end_us: i64) -> i64 {
        self.count(band, end_us - HOUR_US, end_us, None)
    }

    /// How many frames are pending.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

/// The times whose hours a frame must fit: every hour that can end while it is on air,
/// `[s + a - k - 1 h, s + a]`, but never before an hour ago, since no frame can start
/// before `now`.
fn span(now: i64, start: i64, slack: i64, airtime: i64) -> (i64, i64) {
    let end = start + airtime;
    ((end - slack - HOUR_US).max(now - HOUR_US), end)
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(x: i64) -> i64 {
        x * 1000
    }
    const fn sec(x: i64) -> i64 {
        x * 1_000_000
    }
    const MINUTE: i64 = MINUTE_US;
    const HOUR: i64 = HOUR_US;

    // ---------------------------------------------------------------------------------
    // The exact reference: every frame, summed by its overlap with the hour, as
    // concentratord keeps them. Time starts at 0.
    // ---------------------------------------------------------------------------------

    #[derive(Default)]
    struct Hist {
        frames: Vec<(i64, i64)>,
        last_end: i64,
    }

    impl Hist {
        fn used(&self, end: i64) -> i64 {
            let wbeg = (end - HOUR).max(0);
            self.frames.iter().map(|&(b, a)| overlap(b, b + a, wbeg, end)).sum()
        }

        fn fits(&self, band: Band, txtime: i64, airtime: i64) -> bool {
            self.used(txtime + airtime) + airtime <= band.budget_us().unwrap()
        }
    }

    /// A window and its exact reference, recorded together.
    #[derive(Default)]
    struct Both {
        w: Window,
        h: Hist,
    }

    impl Both {
        fn rec(&mut self, band: Band, beg: i64, air: i64) {
            self.w.record(band, beg, air);
            self.h.frames.push((beg, air));
            self.h.last_end = self.h.last_end.max(beg + air);
        }

        /// The content of the oldest slot `used` includes for an hour ending at `end`.
        fn oldest_slot(&self, band: Band, end: i64) -> i64 {
            let m = minute_of((end - HOUR).max(0)).max(self.w.head_min - (SLOTS as i32 - 1));
            self.w.slot(band.index().unwrap(), m) as i64
        }

        fn max_slot(&self) -> u32 {
            self.w.us.iter().flatten().copied().max().unwrap()
        }

        /// Never below the exact sum, and above it by at most the oldest slot included.
        fn check_bounds(&self, band: Band, end: i64) {
            let used = self.w.used(band, end);
            let exact = self.h.used(end);
            assert!(used >= exact, "{} below the exact {} at {}", used, exact, end);
            assert!(used - exact <= self.oldest_slot(band, end), "{} vs {} at {}", used, exact, end);
            assert!(self.max_slot() <= 60_000_000);
        }

        /// `frees_in` gives the earliest time the window accepts: it accepts then and
        /// refuses a microsecond before. Where the exact rule is monotone, once every
        /// recorded frame has ended, that time is not before the exact rule's earliest
        /// fit, and at most one minute after. Returns the delay found.
        fn check_frees_in(&self, band: Band, txtime: i64, airtime: i64) -> Option<i64> {
            let d = self.w.frees_in(band, txtime, airtime);
            if airtime > band.budget_us().unwrap() {
                assert_eq!(d, None);
                return d;
            }
            let d = d.expect("a frame within the budget fits some day");
            assert!(d >= 0);
            let tb = txtime + d;
            assert!(self.w.can_tx(band, tb, airtime));
            if d > 0 {
                assert!(!self.w.can_tx(band, tb - 1, airtime));
            }
            assert!(self.h.fits(band, tb, airtime));
            if txtime >= self.h.last_end {
                let (mut lo, mut hi) = (txtime, tb);
                if !self.h.fits(band, lo, airtime) {
                    while hi - lo > 1 {
                        let mid = lo + (hi - lo) / 2;
                        if self.h.fits(band, mid, airtime) {
                            hi = mid;
                        } else {
                            lo = mid;
                        }
                    }
                    lo = hi;
                }
                assert!(lo <= tb);
                assert!(tb - lo <= MINUTE, "{} us after the exact fit", tb - lo);
            }
            Some(d)
        }
    }

    /// xorshift32: the same sequence on every target.
    struct Rng(u32);

    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0
        }

        /// In `[lo, hi]`.
        fn range(&mut self, lo: i64, hi: i64) -> i64 {
            let r = ((self.next() as u64) << 32) | self.next() as u64;
            lo + (r % (hi - lo + 1) as u64) as i64
        }
    }

    // ---------------------------------------------------------------------------------
    // Bands
    // ---------------------------------------------------------------------------------

    fn dbm(x: i32) -> i32 {
        x * 10
    }

    #[test]
    fn band_table_range_edges() {
        // Every range edge at 16 dBm, and the last hertz below it.
        let cases: &[(u32, Option<Band>)] = &[
            (862_999_999, None),
            (863_000_000, Some(Band::K)),
            (864_999_999, Some(Band::K)),
            (865_000_000, Some(Band::L)),
            (867_100_000, Some(Band::L)),
            (867_999_999, Some(Band::L)),
            (868_000_000, Some(Band::M)),
            (868_599_999, Some(Band::M)),
            (868_600_000, None),
            (868_650_000, None),
            (868_699_999, None),
            (868_700_000, Some(Band::N)),
            (868_900_000, Some(Band::N)),
            (869_199_999, Some(Band::N)),
            (869_200_000, None),
            (869_399_999, None),
            (869_400_000, Some(Band::P)),
            (869_649_999, Some(Band::P)),
            (869_650_000, None),
            (869_699_999, None),
            (869_700_000, Some(Band::Q)),
            (869_999_999, Some(Band::Q)),
            (870_000_000, None),
        ];
        for &(freq, expected) in cases {
            assert_eq!(band(freq, dbm(16)), expected, "{} Hz", freq);
        }
    }

    #[test]
    fn band_table_power_edges() {
        // 9/10 and 16/17 dBm at 869.8 MHz, 29/30 dBm at 869.525 MHz.
        let cases: &[(u32, i32, Option<Band>)] = &[
            (869_800_000, dbm(9), Some(Band::QLow)),
            (869_800_000, 91, Some(Band::Q)),
            (869_800_000, dbm(10), Some(Band::Q)),
            (869_800_000, dbm(16), Some(Band::Q)),
            (869_800_000, 161, None),
            (869_800_000, dbm(17), None),
            (869_700_000, dbm(9), Some(Band::QLow)),
            (869_700_000, dbm(0), Some(Band::QLow)),
            (869_525_000, dbm(27), Some(Band::P)),
            (869_525_000, dbm(29), Some(Band::P)),
            (869_525_000, dbm(30), None),
            (868_100_000, 161, None),
        ];
        for &(freq, eirp, expected) in cases {
            assert_eq!(band(freq, eirp), expected, "{} Hz at {}", freq, eirp);
        }
        assert_eq!(Band::QLow.name(), "Q");
        assert_eq!(Band::K.budget_us(), Some(ms(3600)));
        assert_eq!(Band::L.budget_us(), Some(sec(36)));
        assert_eq!(Band::M.budget_us(), Some(sec(36)));
        assert_eq!(Band::N.budget_us(), Some(ms(3600)));
        assert_eq!(Band::P.budget_us(), Some(sec(360)));
        assert_eq!(Band::Q.budget_us(), Some(sec(36)));
        assert_eq!(Band::QLow.budget_us(), None);
    }

    /// Concentratord's test_get_band.
    #[test]
    fn concentratord_get_band_case() {
        assert_eq!(band(868_100_000, dbm(16)), Some(Band::M));
    }

    /// Concentratord's tracker test_etsi_en_300_220: each case starts empty, and every
    /// item of an accepted case is accepted, in order.
    #[test]
    fn concentratord_etsi_cases() {
        type Item = (u32, i32, i64, i64);
        let cases: &[(bool, &[Item])] = &[
            (true, &[(863_000_000, 16, ms(0), ms(3600))]),
            (false, &[(863_000_000, 16, ms(0), ms(3601))]),
            (true, &[(868_000_000, 16, ms(0), ms(36000))]),
            (false, &[(868_000_000, 16, ms(0), ms(36001))]),
            (true, &[(865_000_000, 16, ms(0), ms(36000)), (868_000_000, 16, ms(36000), ms(72000))]),
            (false, &[(920_000_000, 16, ms(0), ms(1))]),
            (false, &[(863_000_000, 17, ms(0), ms(3600))]),
            (true, &[(863_000_000, 12, ms(0), ms(3600))]),
        ];
        for (i, &(ok, items)) in cases.iter().enumerate() {
            let mut w = Window::new();
            let mut all = true;
            for &(freq, eirp, beg, end) in items {
                match band(freq, dbm(eirp)) {
                    Some(b) if w.can_tx(b, beg, end - beg) => w.record(b, beg, end - beg),
                    _ => all = false,
                }
            }
            assert_eq!(all, ok, "case {}", i);
        }
    }

    // ---------------------------------------------------------------------------------
    // Concentratord's tracker cases
    // ---------------------------------------------------------------------------------

    fn try_insert(w: &mut Window, band: Band, beg: i64, end: i64) -> bool {
        if !w.can_tx(band, beg, end - beg) {
            return false;
        }
        w.record(band, beg, end - beg);
        true
    }

    /// Concentratord's dutycycle test_tracker_try_insert with a 36 s budget (band L).
    /// Its cases with frames queued ahead are `queued_ahead_frame_is_protected`.
    #[test]
    fn concentratord_try_insert_cases() {
        let l = Band::L;
        let mut w = Window::new(); // a: empty, fits exactly
        assert!(try_insert(&mut w, l, sec(0), sec(36)));
        let mut w = Window::new(); // b: empty, exceeds
        assert!(!try_insert(&mut w, l, sec(0), sec(37)));
        let mut w = Window::new(); // c: 24 s tracked, fits
        w.record(l, sec(0), sec(12));
        w.record(l, sec(20), sec(12));
        assert!(try_insert(&mut w, l, sec(40), sec(52)));
        assert!(!try_insert(&mut w, l, sec(60), sec(61))); // d: 36 s tracked, full
        assert!(!try_insert(&mut w, l, sec(3600), sec(3613))); // f: 13 s don't fit
        // e: [3600 s, 3612 s) fits in concentratord, where [0 s, 12 s) has left the hour.
        // Here all three frames share minute 0, which stays in the hour until the frame
        // ends at 3660 s or later: stricter, by less than a minute.
        assert!(!try_insert(&mut w, l, sec(3600), sec(3612)));
        assert!(!try_insert(&mut w, l, sec(3648) - 1, sec(3660) - 1));
        assert!(try_insert(&mut w, l, sec(3648), sec(3660)));
    }

    /// Concentratord's test_tracker_tracked_duration: an item [3564 s, 3600 s).
    #[test]
    fn concentratord_tracked_duration_cases() {
        let l = Band::L;
        let mut w = Window::new();
        w.record(l, sec(3564), sec(36));
        assert_eq!(w.used(l, sec(3600)), sec(36)); // a: the whole item
        // b and c cut the item in half. The window keeps or drops whole minutes, so the
        // whole item counts: an over-count within one minute.
        assert_eq!(w.used(l, sec(3600 - 18)), sec(36));
        assert_eq!(w.used(l, sec(3582 + 3600)), sec(36));
        assert_eq!(w.used(l, sec(3600 + 3600)), 0); // the minute has left
    }

    // ---------------------------------------------------------------------------------
    // The window
    // ---------------------------------------------------------------------------------

    /// Fills a band exactly to its budget in `n` frames, each accepted, then refuses the
    /// next frame of 1 µs.
    fn fill(b: &mut Both, band: Band, start: i64, n: i64) {
        let air = band.budget_us().unwrap() / n;
        assert_eq!(air * n, band.budget_us().unwrap());
        let mut t = start;
        for _ in 0..n {
            assert!(b.w.can_tx(band, t, air));
            b.rec(band, t, air);
            t += air + ms(10);
        }
        assert_eq!(b.w.used(band, t), band.budget_us().unwrap());
        assert!(!b.w.can_tx(band, t, 1));
    }

    #[test]
    fn fill_to_budget_then_refuse_by_one_microsecond() {
        fill(&mut Both::default(), Band::K, sec(10), 3);
        fill(&mut Both::default(), Band::L, sec(10), 18);
        let mut b = Both::default();
        fill(&mut b, Band::P, sec(10), 10); // 36 s frames, across minutes
        b.check_bounds(Band::P, b.h.last_end);
        b.check_frees_in(Band::P, b.h.last_end, 1);
    }

    /// 36 s in L between 10 s and 46 s, all in minute 0. The exact rule takes a 2 s frame
    /// once [10 s, 12 s) has left the hour, at 1 h + 10 s. The slots wait for all of
    /// minute 0 to leave, a minute later.
    #[test]
    fn ages_out_at_most_one_bucket_late() {
        let mut b = Both::default();
        for i in 0..18 {
            b.rec(Band::L, sec(10 + 2 * i), sec(2));
        }
        assert!(!b.w.can_tx(Band::L, HOUR + sec(58) - 1, sec(2)));
        assert!(b.w.can_tx(Band::L, HOUR + sec(58), sec(2)));
        assert!(b.h.fits(Band::L, HOUR + sec(10), sec(2)));
        assert!(!b.h.fits(Band::L, HOUR + sec(10) - 1, sec(2)));
        assert_eq!(b.w.frees_in(Band::L, HOUR, sec(2)), Some(sec(58)));
        assert_eq!(b.check_frees_in(Band::L, sec(50), sec(2)), Some(HOUR + sec(8)));
    }

    #[test]
    fn bands_keep_separate_budgets() {
        let mut b = Both::default();
        fill(&mut b, Band::L, sec(10), 2);
        assert!(b.w.can_tx(Band::M, sec(100), sec(36)));
        assert!(b.w.can_tx(Band::K, sec(100), ms(3600)));
        assert!(b.w.can_tx(Band::N, sec(100), ms(3600)));
        assert!(b.w.can_tx(Band::P, sec(100), sec(360)));
        assert!(b.w.can_tx(Band::Q, sec(100), sec(36)));
        b.w.record(Band::Q, sec(100), sec(36));
        assert!(!b.w.can_tx(Band::Q, sec(200), 1));
    }

    #[test]
    fn unlimited_q_entry_is_never_checked() {
        let mut w = Window::new();
        w.record(Band::Q, sec(100), sec(36));
        assert!(w.can_tx(Band::QLow, sec(200), sec(600)));
        assert_eq!(w.frees_in(Band::QLow, sec(200), sec(600)), Some(0));
        w.record(Band::QLow, sec(200), sec(600)); // nothing to track
        assert_eq!(w.used(Band::QLow, sec(900)), 0);
        assert_eq!(w.used(Band::Q, sec(900)), sec(36));
    }

    #[test]
    fn frame_split_across_minute_edges() {
        let mut b = Both::default();
        let m = Band::M.index().unwrap();
        b.rec(Band::M, sec(59) + ms(500), sec(1));
        assert_eq!(b.w.us[m][0], 500_000);
        assert_eq!(b.w.us[m][1], 500_000);
        assert_eq!(b.w.head_min, 1);
        // ... and across several
        b.rec(Band::M, sec(119), sec(122));
        assert_eq!(b.w.us[m][1], 1_500_000);
        assert_eq!(b.w.us[m][2], 60_000_000);
        assert_eq!(b.w.us[m][3], 60_000_000);
        assert_eq!(b.w.us[m][4], 1_000_000);
        assert_eq!(b.w.head_min, 4);
        assert_eq!(b.w.used(Band::M, sec(241)), sec(123));
    }

    #[test]
    fn frame_starting_before_window_counts() {
        let mut b = Both::default();
        b.rec(Band::P, sec(50), sec(20)); // [50 s, 70 s)
        assert_eq!(b.h.used(HOUR + sec(65)), sec(5));
        assert_eq!(b.w.used(Band::P, HOUR + sec(65)), sec(10)); // minute 1's share
        b.check_bounds(Band::P, HOUR + sec(65));
        b.check_bounds(Band::P, HOUR + sec(55)); // both minutes
    }

    #[test]
    fn wide_sums_do_not_overflow() {
        let mut w = Window::new();
        w.head_min = 100;
        for s in 0..SLOTS {
            w.us[Band::P.index().unwrap()][s] = 60_000_000;
        }
        assert_eq!(w.used(Band::P, 100 * MINUTE + sec(30)), 3_660_000_000);
        assert!(!w.can_tx(Band::P, 100 * MINUTE + sec(30), 1));
    }

    /// The ring holds minutes head_min - 60 ..= head_min. An hour ending before head_min's
    /// minute may need minute head_min - 61, so it is refused.
    #[test]
    fn window_ending_before_newest_minute_is_refused() {
        let mut b = Both::default();
        b.rec(Band::L, 10 * MINUTE + sec(5), sec(1));
        assert_eq!(b.w.head_min, 10);
        assert!(!b.w.can_tx(Band::L, 9 * MINUTE, sec(1)));
        assert!(!b.w.can_tx(Band::L, 10 * MINUTE - sec(1), sec(1)));
        assert!(b.w.can_tx(Band::L, 10 * MINUTE + 1 - sec(1), sec(1)));
        // From before the edge, the first accepted time is the edge itself.
        let d = b.check_frees_in(Band::L, 9 * MINUTE, sec(1)).unwrap();
        assert_eq!(9 * MINUTE + d, 10 * MINUTE + 1 - sec(1));

        // Full in minute 10: past the edge the band stays full until minute 10 leaves.
        let mut b = Both::default();
        b.rec(Band::L, 10 * MINUTE, sec(36));
        let d = b.check_frees_in(Band::L, 9 * MINUTE, sec(1)).unwrap();
        assert_eq!(9 * MINUTE + d, 11 * MINUTE + HOUR - sec(1));
        let mut t = 10 * MINUTE + 1 - sec(1);
        while t < 9 * MINUTE + d {
            assert!(!b.w.can_tx(Band::L, t, sec(1)));
            t += sec(37);
        }
        assert!(b.h.fits(Band::L, 10 * MINUTE + HOUR, sec(1)));
        assert!(!b.h.fits(Band::L, 10 * MINUTE + HOUR - 1, sec(1)));
        assert!(9 * MINUTE + d - (10 * MINUTE + HOUR) <= MINUTE);
    }

    #[test]
    fn frees_in_is_earliest_accepted_time() {
        // Full in the first minute, then the earliest fit.
        let mut b = Both::default();
        b.rec(Band::L, 0, sec(36));
        assert_eq!(b.check_frees_in(Band::L, 2 * MINUTE, sec(1)), Some(HOUR + sec(59) - 2 * MINUTE));
        // A frame longer than the budget never fits.
        assert_eq!(b.w.frees_in(Band::L, 2 * MINUTE, sec(37)), None);
    }

    #[test]
    fn older_frame_records_into_existing_slots() {
        let mut w = Window::new();
        w.record(Band::L, 5 * MINUTE, sec(1));
        assert_eq!(w.head_min, 5);
        // A frame that started earlier, recorded later, adds into its own minute.
        w.record(Band::L, 3 * MINUTE + sec(10), sec(2));
        assert_eq!(w.head_min, 5);
        assert_eq!(w.us[Band::L.index().unwrap()][3], 2_000_000);
        assert_eq!(w.used(Band::L, 5 * MINUTE + sec(2)), sec(3));
        // One older than the ring holds is dropped.
        w.record(Band::L, 70 * MINUTE, sec(1));
        w.record(Band::L, 5 * MINUTE + sec(30), sec(1));
        assert_eq!(w.used(Band::L, 70 * MINUTE + sec(1)), sec(1));
    }

    /// stationd's clock starts near zero, so the first hour's windows start before time
    /// 0. They must give the exact sum, with no negative minute or slot index.
    #[test]
    fn early_uptime_windows_are_exact() {
        let mut b = Both::default();
        assert_eq!(b.w.used(Band::L, 0), 0);
        assert!(b.w.can_tx(Band::L, 0, 0));
        b.w.record(Band::L, 0, 0); // zero airtime records nothing
        assert_eq!(b.w.head_min, 0);
        assert_eq!(b.max_slot(), 0);
        let ends: &[(i64, i64)] = &[
            (1, 1),
            (59_999_999, 59_999_999),
            (60_000_000, 60_000_000), // the minute 0/1 edge
            (60_000_001, 60_000_001),
            (30 * MINUTE, 30 * MINUTE),
            (HOUR - 1, HOUR - 1),
            (HOUR - 1, HOUR),
        ];
        for &(frame_end, end) in ends {
            if frame_end > b.h.last_end {
                b.rec(Band::L, frame_end - 1, 1);
            }
            assert_eq!(b.w.used(Band::L, end), b.h.used(end));
            b.check_bounds(Band::L, end);
        }
        assert_eq!(b.w.used(Band::L, HOUR), 6);
        // Past the first hour the frame at [0, 1 µs) has left, but its minute hasn't.
        assert_eq!(b.h.used(HOUR + 1), 5);
        assert_eq!(b.w.used(Band::L, HOUR + 1), 6);
        b.check_bounds(Band::L, HOUR + 1);
    }

    #[test]
    fn nodc_history_is_judged_once_it_is_off() {
        // Four 20-byte SF12 frames in N, recorded under nodc, are 5.3 s, past its 3.6 s.
        let air = crate::airtime::airtime_us(
            crate::airtime::Modulation::Lora { sf: 12, bw_hz: 125_000 },
            20,
            false,
            0,
        )
        .unwrap();
        assert_eq!(air, 1_318_996);
        let mut b = Both::default();
        for i in 0..4 {
            b.rec(Band::N, sec(10) + i * sec(5), air);
        }
        assert!(!b.w.can_tx(Band::N, sec(40), air));
        assert_eq!(b.check_frees_in(Band::N, sec(40), air), Some(HOUR + MINUTE - sec(40) - air));
        assert_eq!(b.check_frees_in(Band::N, sec(40), sec(9) + ms(200)), None);
    }

    #[test]
    fn window_is_1468_bytes() {
        assert_eq!(std::mem::size_of::<Window>(), 1468);
    }

    // ---------------------------------------------------------------------------------
    // Against the reference, at scale
    // ---------------------------------------------------------------------------------

    /// Exact airtime of periodic frames `[i p, i p + air)`, `i < n`, in the hour ending
    /// at `end`.
    fn periodic_ref(period: i64, air: i64, n: i64, end: i64) -> i64 {
        let wbeg = (end - HOUR).max(0);
        let mut i = ((wbeg - air) / period).max(0);
        let mut sum = 0;
        while i < n && i * period < end {
            sum += overlap(i * period, i * period + air, wbeg, end);
            i += 1;
        }
        sum
    }

    /// Two hours of frames with a fixed gap, from time 0, recorded whatever the budget,
    /// as under nodc. At the end of every minute, and 37 s past it, the slots are checked
    /// against the exact sum.
    fn stress(air: i64, gap: i64, band: Band) {
        let mut w = Window::new();
        let period = air + gap;
        let mut n = 0;
        let row = band.index().unwrap();
        for k in 1..=120 {
            for phase in 0..2 {
                let end = k * MINUTE + if phase == 1 { sec(37) } else { 0 };
                while n * period + air <= end {
                    w.record(band, n * period, air);
                    n += 1;
                }
                let used = w.used(band, end);
                let exact = periodic_ref(period, air, n, end);
                let m = minute_of((end - HOUR).max(0)).max(w.head_min - (SLOTS as i32 - 1));
                assert!(used >= exact);
                assert!(used - exact <= w.slot(row, m) as i64);
                assert!(w.us.iter().flatten().all(|&s| s <= 60_000_000));
            }
        }
        if gap == 0 {
            assert_eq!(w.us.iter().flatten().copied().max(), Some(60_000_000));
        }
    }

    #[test]
    fn stress_against_exact_reference() {
        use crate::airtime::{airtime_us, Modulation};
        let sf7 = airtime_us(Modulation::Lora { sf: 7, bw_hz: 125_000 }, 8, false, 0).unwrap();
        let fsk = airtime_us(Modulation::Fsk, 12, false, 0).unwrap();
        let sf12 = airtime_us(Modulation::Lora { sf: 12, bw_hz: 125_000 }, 51, false, 0).unwrap();
        stress(sf7, ms(10), Band::M);
        stress(fsk, ms(10), Band::M);
        stress(sf12, 0, Band::P);
    }

    /// Random histories over two to three hours: short and long frames, frames starting
    /// or ending on a minute edge, back to back or far apart. Queries start once the last
    /// frame has ended, and their hour starts on the edges of frames and minutes, where
    /// the oldest slot is most likely to stick out. The same seed as the C self-test.
    #[test]
    fn random_histories_against_exact_reference() {
        let bands = [Band::N, Band::L, Band::P];
        let mut rnd = Rng(0x5EED_0005);
        for h in 0..150 {
            let band = bands[h % 3];
            let mut b = Both::default();
            let mut t = if rnd.next() % 4 == 0 { 0 } else { rnd.range(0, 3 * HOUR) };
            let nframes = 5 + rnd.next() % 40;
            for _ in 0..nframes {
                let air = match rnd.next() % 4 {
                    0 => rnd.range(1, ms(5)),
                    1 => rnd.range(ms(36), sec(3)),
                    2 => rnd.range(sec(55), sec(65)),
                    _ => rnd.range(sec(1), sec(200)),
                };
                match rnd.next() % 4 {
                    0 => t = (t / MINUTE + 1) * MINUTE,
                    1 => t = (t / MINUTE + 1 + (rnd.next() % 3) as i64) * MINUTE - air,
                    2 => {}
                    _ => t += rnd.range(ms(10), 20 * MINUTE),
                }
                t = t.max(b.h.last_end);
                b.rec(band, t, air);
                t += air;
            }
            for _ in 0..12 {
                let (fb, fa) = b.h.frames[(rnd.next() as usize) % b.h.frames.len()];
                let mut wbeg = match rnd.next() % 5 {
                    0 => fb,
                    1 => fb + fa,
                    2 => (fb / MINUTE) * MINUTE,
                    3 => (fb / MINUTE + 1) * MINUTE,
                    _ => rnd.range(0, b.h.last_end),
                };
                wbeg += (rnd.next() % 3) as i64 - 1;
                let air = if rnd.next() % 2 == 1 {
                    rnd.range(1, ms(50))
                } else {
                    rnd.range(1, band.budget_us().unwrap())
                };
                let mut txtime = wbeg + HOUR - air;
                if txtime < b.h.last_end {
                    txtime = b.h.last_end + rnd.range(0, MINUTE);
                }
                b.check_bounds(band, txtime + air);
                b.check_frees_in(band, txtime, air);
            }
            assert_eq!(b.check_frees_in(band, b.h.last_end, band.budget_us().unwrap() + 1), None);
        }
    }

    // ---------------------------------------------------------------------------------
    // The tracker: pending frames, spans and reservations
    // ---------------------------------------------------------------------------------

    fn cand(band: Band, start: i64, slack: i64, air: i64) -> Candidate {
        Candidate { band: Some(band), start_us: start, slack_us: slack, airtime_us: air }
    }

    /// Judges one item at `now`, and commits it if it may go out.
    fn send(t: &mut Tracker, now: i64, c: Candidate) -> Verdict {
        let (v, id) = t.check_and_reserve(now, &[c], false);
        if let Some(id) = id {
            t.commit(id, 0);
        }
        v[0]
    }

    #[test]
    fn queued_frame_counts_before_it_is_on_air() {
        let mut t = Tracker::new();
        // 30 s queued at 100 s, decided at 10 s.
        assert_eq!(send(&mut t, sec(10), cand(Band::L, sec(100), 0, sec(30))), Verdict::Ok);
        // A frame decided at 11 s for 200 s: the queued frame already counts.
        let v = send(&mut t, sec(11), cand(Band::L, sec(200), 0, sec(7)));
        assert!(matches!(v, Verdict::OverBudget { used_us, .. } if used_us == sec(30)), "{:?}", v);
        assert_eq!(send(&mut t, sec(11), cand(Band::L, sec(200), 0, sec(6))), Verdict::Ok);
    }

    /// Concentratord's try_insert cases with a frame queued ahead, with each earlier
    /// frame in a minute of its own, so that the slots don't decide them: a new frame
    /// that starts before a queued one must not push the queued one over its budget.
    #[test]
    fn queued_ahead_frame_is_protected() {
        let l = Band::L;
        // 12 s at the start of minutes 0, 1 and 2: the band is full.
        let base = |t: &mut Tracker| {
            for s in [0, 60, 120] {
                assert_eq!(send(t, sec(s), cand(l, sec(s), 0, sec(12))), Verdict::Ok);
            }
        };
        // g: a frame queued at 3660 s, whose hour still holds minutes 1 and 2. A frame
        // decided later for [3648 s, 3660 s) fits its own hour, but not the queued one's.
        let mut t = Tracker::new();
        base(&mut t);
        assert_eq!(send(&mut t, sec(3600), cand(l, sec(3660), 0, sec(12))), Verdict::Ok);
        assert_eq!(
            send(&mut t, sec(3601), cand(l, sec(3648), 0, sec(12))),
            Verdict::QueuedAhead { band: l }
        );
        // h: queued at 3720 s instead, where minute 1 has left its hour: both fit.
        let mut t = Tracker::new();
        base(&mut t);
        assert_eq!(send(&mut t, sec(3600), cand(l, sec(3720), 0, sec(12))), Verdict::Ok);
        assert_eq!(send(&mut t, sec(3601), cand(l, sec(3648), 0, sec(12))), Verdict::Ok);
    }

    #[test]
    fn slack_widens_span_only_backwards() {
        // A frame at 100 s with 10 s of slack is judged over the hours ending from
        // 91 s to 101 s.
        assert_eq!(span(sec(90), sec(100), sec(10), sec(1)), (sec(91) - HOUR, sec(101)));
        // 30 s in minute 120. A 7 s frame ending at 3 h + 65 s has an hour that starts in
        // minute 121, so it fits; with 10 s of slack the hour may start in minute 120.
        let mut t = Tracker::new();
        assert_eq!(send(&mut t, 2 * HOUR, cand(Band::L, 2 * HOUR + sec(5), 0, sec(30))), Verdict::Ok);
        let s = 3 * HOUR + sec(58);
        let now = s - sec(10);
        let exact = t.clone().check_and_reserve(now, &[cand(Band::L, s, 0, sec(7))], false).0[0];
        let slack = t.clone().check_and_reserve(now, &[cand(Band::L, s, sec(10), sec(7))], false).0[0];
        assert_eq!(exact, Verdict::Ok);
        assert!(matches!(slack, Verdict::OverBudget { .. }), "{:?}", slack);
    }

    #[test]
    fn uncertain_pending_frame_counts_wherever_it_could_be() {
        let mut t = Tracker::new();
        // A 30 s frame that starts somewhere in [10 s, 3610 s].
        assert_eq!(send(&mut t, sec(10), cand(Band::L, sec(3610), sec(3600), sec(30))), Verdict::Ok);
        // A candidate whose hours end inside that range: the frame may lie wholly in
        // them, though its latest start is after them.
        let v = t.clone().check_and_reserve(sec(11), &[cand(Band::L, sec(2990), 0, sec(7))], false).0[0];
        assert!(matches!(v, Verdict::OverBudget { used_us, .. } if used_us == sec(30)), "{:?}", v);
        // Near the start of its range, only the part of the range inside the hour counts.
        assert_eq!(t.used_now(Band::L, sec(20)), sec(10));
    }

    #[test]
    fn span_never_begins_before_an_hour_ago() {
        assert_eq!(span(sec(5000), sec(5000), sec(4000), sec(1)).0, sec(5000) - HOUR);
        // A pending frame from long ago that hasn't folded yet doesn't reach further back.
        let mut t = Tracker::new();
        assert_eq!(send(&mut t, 0, cand(Band::L, sec(10), sec(10), sec(30))), Verdict::Ok);
        assert_eq!(t.check_and_reserve(2 * HOUR, &[cand(Band::L, 2 * HOUR, 0, sec(36))], false).0[0], Verdict::Ok);
    }

    #[test]
    fn reservation_blocks_a_second_check() {
        let mut t = Tracker::new();
        for i in 0..30 {
            assert_eq!(send(&mut t, sec(i * 2), cand(Band::L, sec(i * 2), 0, sec(1))), Verdict::Ok);
        }
        // Room for 6 s. Two downlinks of 5 s checked before either is settled.
        let (v1, id1) = t.check_and_reserve(sec(100), &[cand(Band::L, sec(101), sec(1), sec(5))], false);
        let (v2, id2) = t.check_and_reserve(sec(100), &[cand(Band::L, sec(102), sec(2), sec(5))], false);
        assert_eq!(v1[0], Verdict::Ok);
        assert!(matches!(v2[0], Verdict::OverBudget { .. }), "{:?}", v2);
        assert!(id2.is_none());
        t.release(id1.unwrap());
        let (v3, _) = t.check_and_reserve(sec(100), &[cand(Band::L, sec(102), sec(2), sec(5))], false);
        assert_eq!(v3[0], Verdict::Ok);
    }

    #[test]
    fn sibling_items_do_not_count_against_each_other() {
        let mut t = Tracker::new();
        // RX1 and RX2 of one downlink, both 20 s in L: alternatives, both reserved.
        let (v, id) = t.check_and_reserve(
            sec(10),
            &[cand(Band::L, sec(11), sec(1), sec(20)), cand(Band::L, sec(12), sec(2), sec(20))],
            false,
        );
        assert_eq!(v, vec![Verdict::Ok, Verdict::Ok]);
        assert_eq!(t.pending_len(), 2);
        // Until settled, both count for anyone else.
        assert_eq!(t.used_now(Band::L, sec(60)), sec(40));
        t.commit(id.unwrap(), 1);
        assert_eq!(t.pending_len(), 1);
        assert_eq!(t.used_now(Band::L, sec(60)), sec(20));
    }

    #[test]
    fn commit_keeps_one_item_and_drops_siblings() {
        let mut t = Tracker::new();
        let (_, id) = t.check_and_reserve(
            sec(10),
            &[cand(Band::L, sec(11), sec(1), sec(5)), cand(Band::P, sec(12), sec(2), sec(5))],
            false,
        );
        t.commit(id.unwrap(), 0);
        assert_eq!(t.used_now(Band::L, sec(20)), sec(5));
        assert_eq!(t.used_now(Band::P, sec(20)), 0);
        // Once it has surely ended, it moves into the window.
        t.check_and_reserve(sec(17), &[], false);
        assert_eq!(t.pending_len(), 0);
        assert_eq!(t.window.used(Band::L, sec(20)), sec(5));
    }

    #[test]
    fn release_frees_the_budget() {
        let mut t = Tracker::new();
        let (_, id) = t.check_and_reserve(sec(10), &[cand(Band::L, sec(11), sec(1), sec(36))], false);
        assert!(matches!(
            t.clone().check_and_reserve(sec(10), &[cand(Band::L, sec(60), 0, sec(1))], false).0[0],
            Verdict::OverBudget { .. }
        ));
        t.release(id.unwrap());
        assert_eq!(t.pending_len(), 0);
        assert_eq!(t.check_and_reserve(sec(10), &[cand(Band::L, sec(60), 0, sec(1))], false).0[0], Verdict::Ok);
    }

    #[test]
    fn keep_counts_every_reserved_item() {
        let mut t = Tracker::new();
        let (_, id) = t.check_and_reserve(
            sec(10),
            &[cand(Band::L, sec(11), sec(1), sec(5)), cand(Band::L, sec(12), sec(2), sec(5))],
            false,
        );
        t.keep(id.unwrap());
        // Both stay, and both move into the window once they have surely ended.
        t.check_and_reserve(sec(20), &[], false);
        assert_eq!(t.pending_len(), 0);
        assert_eq!(t.window.used(Band::L, sec(20)), sec(10));
    }

    #[test]
    fn uncommitted_reservation_never_folds_into_window() {
        let mut t = Tracker::new();
        let (_, id) = t.check_and_reserve(sec(10), &[cand(Band::L, sec(11), sec(1), sec(5))], false);
        t.check_and_reserve(HOUR, &[], false);
        assert_eq!(t.pending_len(), 1, "a late answer can still release it");
        assert_eq!(t.window.used(Band::L, sec(20)), 0);
        t.release(id.unwrap());
        assert_eq!(t.pending_len(), 0);
    }

    #[test]
    fn nodc_skips_budget_but_records_and_refuses_no_band() {
        let mut t = Tracker::new();
        for i in 0..40 {
            let (v, id) = t.check_and_reserve(sec(i * 2), &[cand(Band::L, sec(i * 2), 0, sec(1))], true);
            assert_eq!(v[0], Verdict::Ok);
            t.commit(id.unwrap(), 0);
        }
        let no_band = Candidate { band: None, ..cand(Band::L, sec(100), 0, sec(1)) };
        assert_eq!(t.check_and_reserve(sec(100), &[no_band], true).0[0], Verdict::NoBand);
        // 40 s recorded, over L's 36 s.
        t.check_and_reserve(sec(200), &[], true);
        assert_eq!(t.window.used(Band::L, sec(200)), sec(40));
    }

    #[test]
    fn nodc_off_again_judges_the_recorded_hour() {
        let mut t = Tracker::new();
        for i in 0..36 {
            let (_, id) = t.check_and_reserve(sec(i * 2), &[cand(Band::L, sec(i * 2), 0, sec(1))], true);
            t.commit(id.unwrap(), 0);
        }
        let v = t.check_and_reserve(sec(100), &[cand(Band::L, sec(100), 0, sec(1))], false).0[0];
        assert!(matches!(v, Verdict::OverBudget { used_us, .. } if used_us == sec(36)), "{:?}", v);
    }

    #[test]
    fn pending_list_is_bounded() {
        let mut t = Tracker::new();
        // The entry with no limit keeps this quick: nothing is summed.
        for i in 0..MAX_PENDING as i64 {
            let (v, _) = t.check_and_reserve(0, &[cand(Band::QLow, sec(10) + i, i, 1)], false);
            assert_eq!(v[0], Verdict::Ok);
        }
        assert_eq!(t.check_and_reserve(0, &[cand(Band::P, sec(20), 0, 1)], false).0[0], Verdict::Full);
        assert_eq!(t.check_and_reserve(0, &[cand(Band::P, sec(20), 0, 1)], true).0[0], Verdict::Full);
    }

    #[test]
    fn too_long_frame_is_refused_alone() {
        let mut t = Tracker::new();
        assert_eq!(
            t.check_and_reserve(0, &[cand(Band::N, sec(1), 0, ms(3601))], false).0[0],
            Verdict::TooLong { airtime_us: ms(3601), budget_us: ms(3600) }
        );
    }

    // ---------------------------------------------------------------------------------
    // Parity with the C station
    // ---------------------------------------------------------------------------------

    /// One row of the parity case list.
    struct ParityRow {
        line: usize,
        scenario: String,
        decide: i64,
        start: i64,
        freq: u32,
        eirp: i32,
        sf: u32,
        bw_hz: u32,
        len: usize,
        nodc: bool,
        air: i64,
        fork: char,
        fork_at: String,
        stationd: char,
    }

    fn parity_rows() -> Vec<ParityRow> {
        let list = include_str!("../tests/fixtures/dutycycle/parity.tsv");
        let mut rows = Vec::new();
        for (i, line) in list.lines().enumerate() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let c: Vec<&str> = line.split('\t').collect();
            assert_eq!(c.len(), 13, "line {}: {}", i + 1, line);
            let ch = |s: &str| s.chars().next().unwrap();
            rows.push(ParityRow {
                line: i + 1,
                scenario: c[0].to_string(),
                decide: c[1].parse().unwrap(),
                start: c[2].parse().unwrap(),
                freq: c[3].parse().unwrap(),
                eirp: c[4].parse().unwrap(),
                sf: c[5].parse().unwrap(),
                bw_hz: c[6].parse().unwrap(),
                len: c[7].parse().unwrap(),
                nodc: c[8] == "1",
                air: c[9].parse().unwrap(),
                fork: ch(c[10]),
                fork_at: c[11].to_string(),
                stationd: ch(c[12]),
            });
        }
        rows
    }

    /// stationd's decision for every row: each scenario from an empty tracker, its rows
    /// in order of decision, each with an exact start, and sent at once when accepted.
    fn stationd_decisions(rows: &[ParityRow]) -> Vec<char> {
        let mut trackers: std::collections::HashMap<&str, Tracker> = Default::default();
        rows.iter()
            .map(|r| {
                let t = trackers.entry(r.scenario.as_str()).or_default();
                let c = Candidate {
                    band: band(r.freq, r.eirp),
                    start_us: r.start,
                    slack_us: 0,
                    airtime_us: r.air,
                };
                let (v, id) = t.check_and_reserve(r.decide, &[c], r.nodc);
                match (v[0], id) {
                    (Verdict::Ok, Some(id)) => {
                        t.commit(id, 0);
                        'A'
                    }
                    (Verdict::NoBand, _) => 'N',
                    _ => 'D',
                }
            })
            .collect()
    }

    /// The shared case list: the same frames through the C station's code (the fork
    /// driver fills `air_us`, `fork` and `fork_at`) and through this tracker.
    ///
    /// Decisions are equal up to a scenario's first difference. That difference can
    /// only come from counting a queued frame before it is on air, and must be one of:
    /// - a frame decided while an earlier accepted one is still queued, which stationd
    ///   refuses and the C station sends;
    /// - a queued frame stationd keeps and the C station refuses when it is due, because
    ///   a frame decided after it but starting before it went out first there, while
    ///   stationd refused that frame to protect the queued one.
    ///
    /// What follows a difference is checked by replaying stationd's frames through the C
    /// station's rule on air (the driver's replay mode).
    #[test]
    fn parity_case_list() {
        use crate::airtime::{airtime_us, Modulation};
        let rows = parity_rows();
        assert!(rows.len() > 200, "{} rows", rows.len());
        let decisions = stationd_decisions(&rows);

        for r in &rows {
            let m = if r.sf == 0 { Modulation::Fsk } else { Modulation::Lora { sf: r.sf, bw_hz: r.bw_hz } };
            assert_eq!(airtime_us(m, r.len, false, 0), Some(r.air), "line {}", r.line);
            assert!(r.decide <= r.start && r.start - r.decide <= 512_000_000, "line {}", r.line);
        }
        let wrong: Vec<String> = rows
            .iter()
            .zip(&decisions)
            .filter(|(r, d)| r.stationd != **d)
            .map(|(r, d)| format!("line {}: {} is {}", r.line, r.stationd, d))
            .collect();
        assert!(wrong.is_empty(), "stationd column differs:\n{}", wrong.join("\n"));

        let mut scenarios: Vec<&str> = rows.iter().map(|r| r.scenario.as_str()).collect();
        scenarios.dedup();
        for scenario in scenarios {
            let rs: Vec<&ParityRow> = rows.iter().filter(|r| r.scenario == scenario).collect();
            assert!(rs.windows(2).all(|w| w[0].decide <= w[1].decide), "{}: rows out of order", scenario);
            // One radio: no two frames sent by one side overlap.
            for side in [|r: &ParityRow| r.fork, |r: &ParityRow| r.stationd] {
                let mut sent: Vec<(i64, i64)> =
                    rs.iter().filter(|r| side(r) == 'A').map(|r| (r.start, r.start + r.air)).collect();
                sent.sort_unstable();
                assert!(sent.windows(2).all(|w| w[0].1 <= w[1].0), "{}: frames overlap", scenario);
            }
            let Some(i) = rs.iter().position(|r| r.fork != r.stationd) else { continue };
            let r = rs[i];
            let queued = rs[..i].iter().any(|e| e.stationd == 'A' && r.decide < e.start);
            let later_first = rs[i + 1..]
                .iter()
                .any(|e| e.start < r.start && e.fork == 'A' && e.stationd == 'D');
            let refused_later = queued && r.fork == 'A' && r.stationd == 'D';
            let protected = r.fork == 'D' && r.fork_at == "start" && r.stationd == 'A' && later_first;
            assert!(
                refused_later || protected,
                "{}: first difference at line {} is neither kind",
                scenario,
                r.line
            );
        }
    }

    #[test]
    fn pending_load_counts_frames_that_may_not_have_ended() {
        let mut t = Tracker::new();
        assert_eq!(t.pending_load(0, 32), (0, 0));
        send(&mut t, 0, cand(Band::P, sec(5), sec(5), sec(1)));
        send(&mut t, 0, cand(Band::P, sec(10), 0, ms(200)));
        send(&mut t, 0, cand(Band::P, sec(12), 0, ms(300)));
        assert_eq!(t.pending_load(sec(1), 32), (3, sec(1) + ms(500)));
        // Only the longest count when the backend can't hold them all.
        assert_eq!(t.pending_load(sec(1), 2), (2, sec(1) + ms(300)));
        // At 6 s the first has surely ended.
        assert_eq!(t.pending_load(sec(6), 32), (2, ms(500)));
    }
}
