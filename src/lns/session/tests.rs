//! The extender, the detector and the session rules, driven with synthetic `Instant`s.
//! Nothing here touches the process-wide state.

use super::*;

const US_PER_HOUR: i64 = 3_600_000_000;

fn at(t0: Instant, us: i64) -> Instant {
    t0 + Duration::from_micros(us as u64)
}

/// The raw 32-bit counter for a true counter value.
fn raw_of(counter: i64) -> u32 {
    (counter as u64 & 0xFFFF_FFFF) as u32
}

fn counter(o: Observation) -> i64 {
    match o {
        Observation::Counter(c) => c,
        other => panic!("expected a counter, got {:?}", other),
    }
}

fn is_reset(o: Observation) -> bool {
    matches!(o, Observation::Reset { .. })
}

/// A time base anchored at `raw` at `t0`.
fn anchored(raw: u32, t0: Instant) -> TimeBase {
    let mut tb = TimeBase::default();
    assert_eq!(tb.observe(raw, t0), Observation::Counter(raw as i64));
    tb
}

// --- The extender ---------------------------------------------------------------------

#[test]
fn extended_counter_keeps_raw_low_bits() {
    let t0 = Instant::now();
    let start = 0xFFFF_0000u32;
    let mut tb = anchored(start, t0);
    for step in 1..=200i64 {
        let us = step * 1_000_000;
        let raw = start.wrapping_add(us as u32);
        let c = counter(tb.observe(raw, at(t0, us)));
        assert_eq!(c & 0xFFFF_FFFF, raw as i64, "step {}", step);
    }
}

#[test]
fn extended_counter_increments_epoch_on_wrap() {
    let t0 = Instant::now();
    let mut tb = anchored(0xFFFF_FFFF - 1_000_000, t0);
    // 2 s later the raw counter has wrapped to 999_999.
    let c = counter(tb.observe(999_999, at(t0, 2_000_000)));
    assert_eq!(c, (1 << 32) + 999_999);
    // And a full period later, it is in epoch 2.
    let c = counter(tb.observe(999_999 + 1_000, at(t0, 2_000_000 + (1 << 32) + 1_000)));
    assert_eq!(c >> 32, 2);
}

#[test]
fn extended_counter_stays_below_synthetic_flag() {
    let t0 = Instant::now();
    let mut tb = TimeBase {
        anchor: Some(Anchor {
            raw: raw_of(COUNTER_LIMIT - 2_000_000),
            counter: COUNTER_LIMIT - 2_000_000,
            at: t0,
        }),
    };
    let ok = tb.observe(raw_of(COUNTER_LIMIT - 1_000_000), at(t0, 1_000_000));
    assert_eq!(ok, Observation::Counter(COUNTER_LIMIT - 1_000_000));
    let over = tb.observe(raw_of(COUNTER_LIMIT), at(t0, 2_000_000));
    assert_eq!(over, Observation::Exhausted);
    assert_eq!(COUNTER_LIMIT, super::super::SYNTHETIC_XTIME_FLAG);
}

#[test]
fn xtime_monotonic_across_wrap() {
    let t0 = Instant::now();
    let start = 0xFC18_0000u32; // wraps 65.5 s later
    let mut tb = anchored(start, t0);
    let mut last = start as i64;
    for step in 1..=30i64 {
        let us = step * 5_000_000;
        let c = counter(tb.observe(start.wrapping_add(us as u32), at(t0, us)));
        assert!(c > last, "step {}: {:#x} after {:#x}", step, c, last);
        last = c;
    }
    assert!(last >> 32 == 1, "the counter crossed the wrap");
}

#[test]
fn xtime_monotonic_across_two_hour_gap() {
    let t0 = Instant::now();
    let start = 123_456u32;
    let mut tb = anchored(start, t0);
    let gap = 2 * US_PER_HOUR;
    let c = counter(tb.observe(raw_of(start as i64 + gap), at(t0, gap)));
    assert_eq!(c, start as i64 + gap, "one wrap and more, resolved from elapsed time");
}

#[test]
fn repeated_timestamp_gives_same_counter() {
    let t0 = Instant::now();
    let mut tb = anchored(1_000, t0);
    let a = counter(tb.observe(5_001_000, at(t0, 5_000_000)));
    let b = counter(tb.observe(5_001_000, at(t0, 5_020_000)));
    assert_eq!(a, b);
}

#[test]
fn out_of_order_uplink_keeps_true_time() {
    let t0 = Instant::now();
    let mut tb = anchored(10_000_000, t0);
    // The later uplink is handled first, then the earlier one.
    let later = counter(tb.observe(15_000_000, at(t0, 5_000_000)));
    let earlier = counter(tb.observe(14_990_000, at(t0, 5_010_000)));
    assert_eq!(earlier, later - 10_000, "its own, slightly smaller counter");
    // The base did not move back: the next in-order uplink continues from the later one.
    let next = counter(tb.observe(16_000_000, at(t0, 6_000_000)));
    assert_eq!(next, later + 1_000_000);
}

// --- The detector ---------------------------------------------------------------------

#[test]
fn detects_counter_jump_back() {
    let t0 = Instant::now();
    let mut tb = anchored(50_000_000, t0);
    assert!(is_reset(tb.observe(1_000, at(t0, 10_000_000))));
}

#[test]
fn detects_counter_jump_forward() {
    let t0 = Instant::now();
    let mut tb = anchored(1_000, t0);
    assert!(is_reset(tb.observe(1_000 + 600_000_000, at(t0, 10_000_000))));
}

#[test]
fn jitter_within_tolerance_is_not_a_reset() {
    let t0 = Instant::now();
    for jitter in [-1_500_000i64, -200, 0, 200, 1_500_000] {
        let mut tb = anchored(1_000_000_000, t0);
        let raw = raw_of(1_000_000_000 + 10_000_000 + jitter);
        assert!(!is_reset(tb.observe(raw, at(t0, 10_000_000))), "jitter {}", jitter);
    }
}

#[test]
fn tolerance_boundary() {
    let t0 = Instant::now();
    let start = 2_000_000_000i64;
    for elapsed in [0, US_PER_HOUR] {
        let limit = RESET_TOLERANCE_US + elapsed * RESET_TOLERANCE_PPM / 1_000_000;
        for (sign, what) in [(1, "ahead"), (-1, "behind")] {
            let at_limit = raw_of(start + elapsed + sign * limit);
            let beyond = raw_of(start + elapsed + sign * (limit + 1));
            let mut tb = anchored(start as u32, t0);
            assert!(
                !is_reset(tb.observe(at_limit, at(t0, elapsed))),
                "{} by exactly the tolerance after {} µs",
                what,
                elapsed
            );
            let mut tb = anchored(start as u32, t0);
            assert!(
                is_reset(tb.observe(beyond, at(t0, elapsed))),
                "{} by 1 µs more than the tolerance after {} µs",
                what,
                elapsed
            );
        }
    }
}

#[test]
fn drift_100ppm_over_a_day_is_not_a_reset() {
    let t0 = Instant::now();
    for ppm in [100i64, -100] {
        let start = 3_000_000_000i64;
        let mut tb = anchored(start as u32, t0);
        let mut last = start;
        for hour in 1..=24i64 {
            let elapsed = hour * US_PER_HOUR;
            let truth = start + elapsed + elapsed * ppm / 1_000_000;
            let c = counter(tb.observe(raw_of(truth), at(t0, elapsed)));
            assert_eq!(c, truth, "{} ppm, hour {}", ppm, hour);
            assert!(c > last);
            last = c;
        }
    }
}

#[test]
fn late_then_prompt_uplinks_are_not_a_reset() {
    let t0 = Instant::now();
    let mut tb = anchored(5_000_000, t0);
    // Received 10 s after the anchor, but handled 1.9 s late.
    assert!(!is_reset(tb.observe(15_000_000, at(t0, 11_900_000))));
    // The next one is handled on time.
    assert!(!is_reset(tb.observe(25_000_000, at(t0, 20_000_000))));
}

#[test]
fn gap_of_several_wraps_is_not_a_reset() {
    let t0 = Instant::now();
    let start = 77_777i64;
    let mut tb = anchored(start as u32, t0);
    let gap = 7 * (1i64 << 32) / 2; // 3.5 wrap periods
    let c = counter(tb.observe(raw_of(start + gap), at(t0, gap)));
    assert_eq!(c, start + gap);
}

#[test]
fn reset_matching_elapsed_time_goes_undetected() {
    // The limit of the counter path: a reset whose new counter happens to fall within the
    // tolerance of the time that passed looks like no reset at all. Concentratord restarts
    // are also seen on the event socket.
    let t0 = Instant::now();
    let mut tb = anchored(1_000_000, t0);
    let after_reset = 11_500_000u32;
    assert!(!is_reset(tb.observe(after_reset, at(t0, 10_000_000))));
}

#[test]
fn first_uplink_after_reset_is_not_flagged() {
    let t0 = Instant::now();
    let mut s = SessionState::default();
    s.start_new_session();
    s.observe_uplink(900_000_000, t0);
    let jumped = s.observe_uplink(1_000, at(t0, 10_000_000));
    assert_eq!(jumped.time, UplinkTime::Drop);
    s.start_new_session();
    let first = s.observe_uplink(2_000, at(t0, 11_000_000));
    assert_eq!(first.change, None);
    assert!(matches!(first.time, UplinkTime::Forward { counter: 2_000, .. }));
}

// --- Sessions -------------------------------------------------------------------------

#[test]
fn session_counter_skips_zero() {
    assert_eq!(next_tag(0), 1);
    assert_eq!(next_tag(254), 255);
    assert_eq!(next_tag(255), 1);
    let mut s = SessionState::default();
    for _ in 0..300 {
        assert_ne!(s.start_new_session(), 0);
    }
}

#[test]
fn reconnect_starts_new_session() {
    let t0 = Instant::now();
    let mut s = SessionState::default();
    let first = s.start_new_session();
    s.observe_uplink(1_000, t0);
    let second = s.start_new_session();
    assert_ne!(first, second);
    assert_eq!(s.now(t0).1, None, "the counter base starts over");
}

#[test]
fn expected_restart_switches_session_in_place() {
    let t0 = Instant::now();
    let mut s = SessionState::default();
    let tag = s.start_new_session();
    s.observe_uplink(4_000_000_000, t0);
    s.expect_restart(at(t0, 1_000_000));
    let outcome = s.base_changed(BaseChange::EventSocketReconnected, at(t0, 3_000_000));
    assert_eq!(outcome, Outcome::InPlace { tag: next_tag(tag) });
    assert!(!s.suspended());
    // The next uplink anchors the new base with the new tag.
    let up = s.observe_uplink(500, at(t0, 4_000_000));
    assert_eq!(
        up.time,
        UplinkTime::Forward {
            tag: next_tag(tag),
            counter: 500
        }
    );

    // Found by a counter jump instead: the revealing uplink goes out with the new tag.
    let mut s = SessionState::default();
    let tag = s.start_new_session();
    s.observe_uplink(4_000_000_000, t0);
    s.expect_restart(at(t0, 1_000_000));
    let up = s.observe_uplink(700, at(t0, 3_000_000));
    assert!(matches!(up.change, Some((BaseChange::CounterJump { .. }, Outcome::InPlace { .. }))));
    assert_eq!(
        up.time,
        UplinkTime::Forward {
            tag: next_tag(tag),
            counter: 700
        }
    );
}

#[test]
fn restart_outside_window_requests_reconnect() {
    let t0 = Instant::now();
    let mut s = SessionState::default();
    let tag = s.start_new_session();
    s.expect_restart(t0);
    let late = at(t0, (EXPECTED_RESTART_WINDOW + Duration::from_secs(1)).as_micros() as i64);
    let outcome = s.base_changed(BaseChange::EventSocketReconnected, late);
    assert_eq!(outcome, Outcome::Reconnect { tag: next_tag(tag) });
    assert!(s.suspended());

    // And with no channel plan applied at all.
    let mut s = SessionState::default();
    s.start_new_session();
    assert!(matches!(
        s.base_changed(BaseChange::EventSocketReconnected, t0),
        Outcome::Reconnect { .. }
    ));
}

#[test]
fn second_restart_in_window_requests_reconnect() {
    let t0 = Instant::now();
    let mut s = SessionState::default();
    s.start_new_session();
    s.expect_restart(t0);
    assert!(matches!(
        s.base_changed(BaseChange::EventSocketReconnected, at(t0, 2_000_000)),
        Outcome::InPlace { .. }
    ));
    assert!(matches!(
        s.base_changed(BaseChange::EventSocketReconnected, at(t0, 4_000_000)),
        Outcome::Reconnect { .. }
    ));
    // An exhausted counter never switches in place.
    let mut s = SessionState::default();
    s.start_new_session();
    s.expect_restart(t0);
    assert!(matches!(s.base_changed(BaseChange::Exhausted, t0), Outcome::Reconnect { .. }));
}

#[test]
fn socket_reconnect_after_counter_jump_is_same_restart() {
    let t0 = Instant::now();
    // Unexpected: the jump reconnects; the socket event a moment later changes nothing.
    let mut s = SessionState::default();
    s.start_new_session();
    s.observe_uplink(900_000_000, t0);
    let up = s.observe_uplink(1_000, at(t0, 10_000_000));
    let Some((_, Outcome::Reconnect { tag })) = up.change else {
        panic!("expected a reconnect, got {:?}", up.change);
    };
    let again = s.base_changed(BaseChange::EventSocketReconnected, at(t0, 11_000_000));
    assert_eq!(again, Outcome::SameRestart);
    assert_eq!(s.tag(), tag, "the tag moved once");

    // Expected: the jump switches in place, and the socket event doesn't reconnect.
    let mut s = SessionState::default();
    s.start_new_session();
    s.observe_uplink(900_000_000, t0);
    s.expect_restart(at(t0, 9_000_000));
    let up = s.observe_uplink(1_000, at(t0, 10_000_000));
    assert!(matches!(up.change, Some((_, Outcome::InPlace { .. }))));
    let tag = s.tag();
    assert_eq!(
        s.base_changed(BaseChange::EventSocketReconnected, at(t0, 12_000_000)),
        Outcome::SameRestart
    );
    assert_eq!(s.tag(), tag);
    assert!(!s.suspended());

    // Beyond the window, a socket reconnect is a restart of its own.
    let mut s = SessionState::default();
    s.start_new_session();
    s.observe_uplink(900_000_000, t0);
    s.observe_uplink(1_000, at(t0, 10_000_000));
    let late = 10_000_000 + (SAME_RESTART_WINDOW + Duration::from_secs(1)).as_micros() as i64;
    assert!(matches!(
        s.base_changed(BaseChange::EventSocketReconnected, at(t0, late)),
        Outcome::Reconnect { .. }
    ));
}

#[test]
fn counter_jump_after_socket_reconnect_is_not_a_reset() {
    let t0 = Instant::now();
    let mut s = SessionState::default();
    s.start_new_session();
    s.observe_uplink(900_000_000, t0);
    s.expect_restart(at(t0, 1_000_000));
    let outcome = s.base_changed(BaseChange::EventSocketReconnected, at(t0, 2_000_000));
    let Outcome::InPlace { tag } = outcome else {
        panic!("expected an in-place switch, got {:?}", outcome);
    };
    // The socket event cleared the base, so the restarted counter anchors it.
    let up = s.observe_uplink(1_000, at(t0, 3_000_000));
    assert_eq!(up.change, None);
    assert_eq!(up.time, UplinkTime::Forward { tag, counter: 1_000 });
}

#[test]
fn suspended_session_drops_uplinks() {
    let t0 = Instant::now();
    let mut s = SessionState::default();
    s.start_new_session();
    s.base_changed(BaseChange::EventSocketReconnected, t0);
    assert!(s.suspended());
    for i in 0..3 {
        let up = s.observe_uplink(1_000 + i, at(t0, i as i64 * 1_000_000));
        assert_eq!(up, Observed { time: UplinkTime::Drop, change: None });
    }
}

#[test]
fn suspended_clears_on_new_session() {
    let t0 = Instant::now();
    let mut s = SessionState::default();
    s.start_new_session();
    s.base_changed(BaseChange::EventSocketReconnected, t0);
    let tag = s.start_new_session();
    assert!(!s.suspended());
    assert_eq!(
        s.observe_uplink(42, at(t0, 1_000_000)).time,
        UplinkTime::Forward { tag, counter: 42 }
    );
}

#[test]
fn counter_now_extrapolates_from_last_uplink() {
    let t0 = Instant::now();
    let mut tb = TimeBase::default();
    assert_eq!(tb.counter_at(t0), None, "no uplink yet");
    tb.observe(7_000_000, t0);
    assert_eq!(tb.counter_at(at(t0, 1_500_000)), Some(7_000_000 + 1_500_000));
    tb.clear();
    assert_eq!(tb.counter_at(at(t0, 1_500_000)), None);

    let near_limit = TimeBase {
        anchor: Some(Anchor {
            raw: raw_of(COUNTER_LIMIT - 1_000),
            counter: COUNTER_LIMIT - 1_000,
            at: t0,
        }),
    };
    assert_eq!(near_limit.counter_at(at(t0, 999)), Some(COUNTER_LIMIT - 1));
    assert_eq!(near_limit.counter_at(at(t0, 1_000)), None);

    // `now()` pairs the tag with the estimate of the same base.
    let mut s = SessionState::default();
    let tag = s.start_new_session();
    s.observe_uplink(100, t0);
    assert_eq!(s.now(at(t0, 50)), (tag, Some(150)));
}

#[test]
fn counter_estimate_tolerance_grows_with_anchor_age() {
    let t0 = Instant::now();
    assert_eq!(TimeBase::default().estimate_at(t0), None, "no anchor, no estimate");
    let base = anchored(5_000_000, t0);
    assert_eq!(base.estimate_at(t0), Some((5_000_000, RESET_TOLERANCE_US)));
    // An hour later: the counter has moved on with the clock, and the tolerance has grown
    // by 100 ppm of that hour, 360 ms.
    let hour = 3_600_000_000;
    assert_eq!(
        base.estimate_at(at(t0, hour)),
        Some((5_000_000 + hour, RESET_TOLERANCE_US + 360_000))
    );
    assert_eq!(base.estimate_at(at(t0, 1_000)).map(|e| e.0), base.counter_at(at(t0, 1_000)));
}
