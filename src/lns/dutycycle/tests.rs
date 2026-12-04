//! Admission, settling and start ranges, each test against a tracker of its own, and the
//! on-air replay: downlinks judged as `admit` judges them, sent by a model of the
//! backends, then checked by the C station's rule at the times they really went out.

use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::backend::ReplyTimeout;
use crate::dutycycle::{Window as Ring, MAX_PENDING};
use crate::lns::downlink::{transmit_with, Conn, Window, WindowKind};

const MS: i64 = 1_000;
const SEC: i64 = 1_000_000;
/// The backend's counter, and GPS time, at duty-cycle time 0.
const C0: i64 = 4_000_000_000;
const G0: i64 = 1_400_000_000 * SEC;

fn rc() -> RouterConfigState {
    RouterConfigState {
        drs: vec![(12, 125), (11, 125), (10, 125), (9, 125), (8, 125), (7, 125), (7, 250)],
        net_ids: vec![],
        join_eui_ranges: vec![],
        freq_range: (863_000_000, 870_000_000),
        region: "EU868".to_string(),
        tx_power_dbm: 16,
        nodc: false,
        max_eirp_ddbm: None,
    }
}

fn nodc_rc() -> RouterConfigState {
    RouterConfigState { nodc: true, ..rc() }
}

/// Clocks at duty-cycle time `now`, read exactly.
fn clocks(now: i64) -> Clocks {
    Clocks { now_us: now, counter: Some((C0 + now, 0)), gps_now_us: Some(G0 + now) }
}

/// The context of an uplink received at duty-cycle time `t`: its counter, as both
/// backends write it.
fn ctx_at(t: i64) -> Vec<u8> {
    ((C0 + t) as u32).to_be_bytes().to_vec()
}

fn delay(us: i64) -> gw::Timing {
    gw::Timing {
        parameters: Some(gw::timing::Parameters::Delay(gw::DelayTimingInfo {
            delay: Some(chirpstack_api::pbjson_types::Duration {
                seconds: us / SEC,
                nanos: ((us % SEC) * 1000) as i32,
            }),
        })),
    }
}

fn gps(gps_us: i64) -> gw::Timing {
    gw::Timing {
        parameters: Some(gw::timing::Parameters::GpsEpoch(gw::GpsEpochTimingInfo {
            time_since_gps_epoch: Some(chirpstack_api::pbjson_types::Duration {
                seconds: gps_us / SEC,
                nanos: ((gps_us % SEC) * 1000) as i32,
            }),
        })),
    }
}

fn immediately() -> gw::Timing {
    gw::Timing { parameters: Some(gw::timing::Parameters::Immediately(gw::ImmediatelyTimingInfo {})) }
}

fn lora(sf: u32, bw_hz: u32, addcrc: bool) -> gw::Modulation {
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

/// One item of `len` bytes at SF `sf`, 125 kHz, without a CRC.
fn item(freq: u32, sf: u32, len: usize, timing: gw::Timing, context: Vec<u8>) -> gw::DownlinkFrameItem {
    gw::DownlinkFrameItem {
        phy_payload: vec![0x60; len],
        tx_info: Some(gw::DownlinkTxInfo {
            frequency: freq,
            power: 0,
            modulation: Some(lora(sf, 125_000, false)),
            timing: Some(timing),
            context,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn kind_of(i: usize, item: &gw::DownlinkFrameItem) -> WindowKind {
    match item.tx_info.as_ref().and_then(|t| t.timing.as_ref()).and_then(|t| t.parameters.as_ref()) {
        Some(gw::timing::Parameters::Delay(_)) if i == 0 => WindowKind::Rx1,
        Some(gw::timing::Parameters::Delay(_)) => WindowKind::Rx2,
        Some(gw::timing::Parameters::GpsEpoch(_)) => WindowKind::ClassB,
        _ => WindowKind::ClassCImmediate,
    }
}

fn planned(diid: u32, items: Vec<gw::DownlinkFrameItem>) -> PlannedDownlink {
    let windows = items
        .iter()
        .enumerate()
        .map(|(i, it)| Window { kind: kind_of(i, it), dr: 0, freq: it.tx_info.as_ref().unwrap().frequency })
        .collect();
    PlannedDownlink {
        frame: gw::DownlinkFrame { downlink_id: diid, items, ..Default::default() },
        windows,
        session: None,
    }
}

/// A Class A downlink decided at `now` for an uplink 300 ms before: RX1 one second after
/// the uplink, RX2 a second later.
fn class_a(diid: u32, now: i64, rx1: u32, rx2: u32, sf: u32, len: usize) -> PlannedDownlink {
    let ctx = ctx_at(now - 300 * MS);
    planned(diid, vec![item(rx1, sf, len, delay(SEC), ctx.clone()), item(rx2, sf, len, delay(2 * SEC), ctx)])
}

fn ack(statuses: &[gw::TxAckStatus]) -> gw::DownlinkTxAck {
    gw::DownlinkTxAck {
        items: statuses.iter().map(|s| gw::DownlinkTxAckItem { status: (*s).into() }).collect(),
        ..Default::default()
    }
}

fn statuses(ack: &gw::DownlinkTxAck) -> Vec<gw::TxAckStatus> {
    ack.items.iter().map(|i| i.status()).collect()
}

/// Admits `p` at `now` and settles it as sent on its first kept item.
fn send(tracker: &'static Mutex<Tracker>, now: i64, p: &PlannedDownlink, rc: &RouterConfigState) -> Admitted {
    let mut a = admit_at(tracker, clocks(now), p, rc);
    if !a.planned.frame.items.is_empty() {
        let n = a.planned.frame.items.len();
        let mut st = vec![gw::TxAckStatus::Ignored; n];
        st[0] = gw::TxAckStatus::Ok;
        a.settle(&TxOutcome::Sent { index: 0, ack: ack(&st) });
    }
    a
}

/// 17 bytes at SF12, 125 kHz, no CRC: 1.155 s.
const SF12_17: i64 = 1_155_146;

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(f)
}

fn open_conn() -> Conn {
    Conn::new(tokio::sync::mpsc::unbounded_channel().0)
}

// -------------------------------------------------------------------------------------
// Admitting
// -------------------------------------------------------------------------------------

#[test]
fn admit_drops_over_budget_rx1_keeps_rx2() {
    let t = test_tracker();
    // Band N (868.9 MHz) allows 3.6 s in the hour: three 1.155 s frames, not a fourth.
    for (i, now) in [10, 20, 30].into_iter().enumerate() {
        let a = send(t, now * SEC, &class_a(i as u32, now * SEC, 868_900_000, 869_525_000, 12, 17), &rc());
        assert_eq!(a.kept, vec![0, 1], "frame {} fits on RX1", i);
    }
    let p = class_a(9, 40 * SEC, 868_900_000, 869_525_000, 12, 17);
    let a = admit_at(t, clocks(40 * SEC), &p, &rc());
    assert_eq!(a.kept, vec![1], "RX1 has no room left in band N; RX2 is in band P");
    assert_eq!(a.planned.windows, vec![p.windows[1]], "windows dropped in lockstep with items");
    assert_eq!(a.planned.frame.items, vec![p.frame.items[1].clone()]);
    assert_eq!(a.planned.frame.downlink_id, 9);
    let c = a.counted[0].unwrap();
    assert_eq!((c.band, c.airtime_us), (Band::P, SF12_17));
}

#[test]
fn admit_uses_planned_eirp_on_direct_path() {
    let judge = |freq: u32, rc: &RouterConfigState| {
        let t = test_tracker();
        let a = admit_at(t, clocks(SEC), &planned(1, vec![item(freq, 7, 10, delay(SEC), ctx_at(0))]), rc);
        a.counted.first().copied().flatten().map(|c| c.band)
    };
    let capped = |ddbm| RouterConfigState { max_eirp_ddbm: Some(ddbm), ..rc() };
    assert_eq!(judge(869_525_000, &rc()), Some(Band::P), "27 dBm is allowed only in P");
    assert_eq!(judge(869_800_000, &rc()), Some(Band::Q), "16 dBm by default");
    assert_eq!(judge(869_800_000, &capped(90)), Some(Band::QLow), "max_eirp 9 dBm: no limit");
    assert_eq!(judge(869_800_000, &capped(0)), Some(Band::QLow), "max_eirp 0 is a value too");
    assert_eq!(judge(867_100_000, &capped(140)), Some(Band::L));
    assert_eq!(judge(869_650_000, &rc()), None, "27 dBm at 869.65 MHz: no band, dropped");
    assert_eq!(judge(870_100_000, &rc()), None, "outside every band");
}

#[test]
fn admit_passes_mesh_relayed_items_through() {
    let t = test_tracker();
    let mesh_ctx = vec![1, 2, 3, 0xf1, 0x0c, 0xab, 0x4e, 0x02, 0x07];
    // At a frequency no band allows, and in a band with no room: kept all the same.
    let p = planned(1, vec![item(869_650_000, 12, 17, delay(SEC), mesh_ctx)]);
    let a = admit_at(t, clocks(SEC), &p, &rc());
    assert_eq!(a.kept, vec![0]);
    assert_eq!(a.counted, vec![None]);
    assert_eq!(a.reservation, None, "nothing reserved");
    drop(a);
    assert_eq!(pending_len(t), 0);
}

#[test]
fn admit_keeps_everything_outside_eu868() {
    let t = test_tracker();
    let us915 = RouterConfigState { region: "US915".to_string(), freq_range: (902_000_000, 928_000_000), ..rc() };
    let p = planned(1, vec![item(923_300_000, 12, 200, delay(SEC), ctx_at(0)), item(869_650_000, 12, 17, delay(SEC), ctx_at(0))]);
    let a = admit(t, &p, &us915);
    assert_eq!(a.kept, vec![0, 1]);
    assert_eq!(a.planned.windows, p.windows);
    assert_eq!(a.reservation, None);
    drop(a);
    assert_eq!(pending_len(t), 0);
}

#[test]
fn airtime_follows_the_items_modulation() {
    let counted_airtime = |addcrc: bool| {
        let t = test_tracker();
        let mut it = item(866_100_000, 12, 17, delay(SEC), ctx_at(0));
        it.tx_info.as_mut().unwrap().modulation = Some(lora(12, 125_000, addcrc));
        admit_at(t, clocks(SEC), &planned(1, vec![it]), &rc()).counted[0].unwrap().airtime_us
    };
    assert_eq!(counted_airtime(false), SF12_17);
    assert_eq!(counted_airtime(true), 1_318_996, "a payload CRC is airtime too");
}

#[test]
fn item_without_computable_airtime_is_dropped() {
    crate::test_log::install();
    let t = test_tracker();
    let mut sf6 = item(866_100_000, 6, 17, delay(SEC), ctx_at(0));
    sf6.tx_info.as_mut().unwrap().modulation = Some(lora(6, 125_000, false));
    let mut narrow = item(866_300_000, 12, 17, delay(SEC), ctx_at(0));
    narrow.tx_info.as_mut().unwrap().modulation = Some(lora(12, 62_500, false));
    let p = planned(4242, vec![sf6, narrow, item(866_500_000, 12, 17, delay(SEC), ctx_at(0))]);
    let a = admit_at(t, clocks(SEC), &p, &rc());
    assert_eq!(a.kept, vec![2]);
    let lines = crate::test_log::lines_with("diid: 4242");
    assert!(lines.iter().any(|l| l.contains("cannot compute airtime for SF6 BW125000")), "{:?}", lines);
    assert!(lines.iter().any(|l| l.contains("cannot compute airtime for SF12 BW62500")), "{:?}", lines);
}

// -------------------------------------------------------------------------------------
// Start ranges
// -------------------------------------------------------------------------------------

#[test]
fn delay_range_from_the_context_counter() {
    let now = 100 * SEC;
    let n = C0 + now;
    // An uplink 300 ms ago, RX1 one second after it: 700 ms from now, plus the tolerance.
    let ctx = (n - 300 * MS) as u32;
    assert_eq!(delay_range(now, ctx, SEC, Some((n, 2 * SEC))), (now + 2_700 * MS, 2_700 * MS));
    // The counter wraps between the uplink and now.
    let n = (1 << 32) + 100 * MS;
    assert_eq!(delay_range(now, (n - 300 * MS) as u32, SEC, Some((n, 0))), (now + 700 * MS, 700 * MS));
    // Due before now: it can start no later than now.
    assert_eq!(delay_range(now, (n - 5 * SEC) as u32, SEC, Some((n, 0))), (now, 0));
    // Beyond what the backend accepts.
    assert_eq!(delay_range(now, n as u32, 600 * SEC, Some((n, 0))), (now + BACKEND_REACH_US, BACKEND_REACH_US));
}

#[test]
fn delay_range_without_counter_estimate_is_the_whole_reach() {
    let now = 100 * SEC;
    assert_eq!(delay_range(now, 12345, SEC, None), (now + BACKEND_REACH_US, BACKEND_REACH_US));
}

#[test]
fn gps_timing_range_is_two_seconds_either_side() {
    let now = 100 * SEC;
    assert_eq!(gps_range(now, G0 + 30 * SEC, G0), (now + 32 * SEC, 4 * SEC));
}

#[test]
fn stale_gps_time_is_checked_from_now() {
    let now = 100 * SEC;
    // A second ago: it can only start between now and a second from now, if at all.
    assert_eq!(gps_range(now, G0 - SEC, G0), (now + SEC, SEC));
}

#[test]
fn gps_time_beyond_reach_uses_whole_reach() {
    let now = 100 * SEC;
    assert_eq!(gps_range(now, G0 + 520 * SEC, G0), (now + BACKEND_REACH_US, BACKEND_REACH_US));
    assert_eq!(gps_range(now, G0 - 10 * SEC, G0), (now + BACKEND_REACH_US, BACKEND_REACH_US));
    // Partly within reach: the part within it.
    assert_eq!(gps_range(now, G0 + 511 * SEC, G0), (now + BACKEND_REACH_US, BACKEND_REACH_US - 509 * SEC));
}

#[test]
fn gps_time_comes_from_a_recent_uplink() {
    let t0 = Instant::now();
    let at = t0 + Duration::from_secs(5);
    assert_eq!(uplink_gps_at(Some((G0, t0)), at), Some(G0 + 5 * SEC));
}

#[test]
fn gps_time_falls_back_to_host_clock_after_ten_minutes() {
    let t0 = Instant::now();
    assert_eq!(uplink_gps_at(Some((G0, t0)), t0 + Duration::from_secs(599)), Some(G0 + 599 * SEC));
    assert_eq!(uplink_gps_at(Some((G0, t0)), t0 + Duration::from_secs(600)), None);
    assert_eq!(uplink_gps_at(None, t0), None);
    // The host clock reads GPS time, ahead of UTC by the leap seconds: past 2026-01-01.
    let jan_2026 = (1_767_225_600 - GPS_EPOCH_UNIX_SECS + GPS_UTC_LEAP_SECONDS) * SEC;
    assert!(host_gps_us().unwrap() > jan_2026);
}

#[test]
fn gps_clocks_disagreeing_warns() {
    crate::test_log::install();
    let last = Mutex::new(None);
    let t0 = Instant::now();
    let after = |s| t0 + Duration::from_secs(s);
    assert!(!warn_if_clocks_differ(&last, G0, G0 + 1_900 * MS, t0), "within 2 s");
    assert!(warn_if_clocks_differ(&last, G0, G0 + 7_300 * MS, t0));
    assert!(!warn_if_clocks_differ(&last, G0, G0 + 7_300 * MS, after(60)), "once per 10 minutes");
    assert!(warn_if_clocks_differ(&last, G0, G0 - 7_300 * MS, after(600)));
    assert_eq!(crate::test_log::lines_with("Host clock is +7.3s off").len(), 1);
    assert_eq!(crate::test_log::lines_with("Host clock is -7.3s off").len(), 1);
}

/// Pending frames in band P, sent at once at `now`, one per airtime.
fn reserve_pending(tracker: &'static Mutex<Tracker>, now: i64, airtimes: &[i64]) {
    let mut t = lock(tracker);
    for &a in airtimes {
        let c = Candidate { band: Some(Band::P), start_us: now + 10 * SEC, slack_us: 10 * SEC, airtime_us: a };
        let (v, id) = t.check_and_reserve(now, &[c], true);
        assert_eq!(v, vec![Verdict::Ok]);
        t.commit(id.unwrap(), 0);
    }
}

#[test]
fn immediate_range_alone_is_one_beacon_slot() {
    let t = test_tracker();
    let now = 100 * SEC;
    let a = 200 * MS;
    let (start, slack) = immediate_range(&lock(t), now, a);
    assert_eq!(start, now + IMMEDIATE_LEAD_US + BEACON_SLOT_US + a);
    assert_eq!(slack, start - now, "it can go out right away");
}

#[test]
fn immediate_range_grows_with_pending_frames() {
    let t = test_tracker();
    let now = 100 * SEC;
    let a = 200 * MS;
    reserve_pending(t, now, &[SEC, 3 * SEC]);
    let (start, _) = immediate_range(&lock(t), now, a);
    let per_frame = a + 2 * IMMEDIATE_GUARD_US;
    assert_eq!(start, now + IMMEDIATE_LEAD_US + 4 * SEC + 2 * per_frame + BEACON_SLOT_US + a);
    // Once they can have ended, they no longer count.
    let (start, _) = immediate_range(&lock(t), now + 13 * SEC, a);
    assert_eq!(start, now + 13 * SEC + IMMEDIATE_LEAD_US + BEACON_SLOT_US + a);
}

#[test]
fn immediate_range_counts_only_what_the_backend_can_hold() {
    let t = test_tracker();
    let now = 100 * SEC;
    let a = 50 * MS;
    // 40 pending frames: the backend holds at most 32, so only the 32 longest can be in
    // the way.
    let airtimes: Vec<i64> = (1..=40).map(|i| i * 10 * MS).collect();
    reserve_pending(t, now, &airtimes);
    let longest: i64 = airtimes[8..].iter().sum();
    let blocked = longest + 32 * (a + 2 * IMMEDIATE_GUARD_US);
    let (start, _) = immediate_range(&lock(t), now, a);
    // 7.8 s of frames in the way, plus a beacon slot: within one beacon period.
    assert_eq!(start, now + IMMEDIATE_LEAD_US + blocked + BEACON_SLOT_US + a);
}

#[test]
fn immediate_range_meets_a_beacon_per_period() {
    let t = test_tracker();
    let now = 100 * SEC;
    let a = 100 * MS;
    // 32 frames of 4 s: over two minutes in the way, so a wait can meet two beacons.
    reserve_pending(t, now, &[4 * SEC; 32]);
    let blocked = 32 * (4 * SEC + a + 2 * IMMEDIATE_GUARD_US);
    let (start, _) = immediate_range(&lock(t), now, a);
    assert_eq!(start, now + IMMEDIATE_LEAD_US + blocked + 2 * (BEACON_SLOT_US + a));
}

// -------------------------------------------------------------------------------------
// Settling and outcomes
// -------------------------------------------------------------------------------------

/// What stays pending after a two-item downlink is settled with `outcome`.
fn pending_after(outcome: TxOutcome) -> usize {
    let t = test_tracker();
    let mut a = admit_at(t, clocks(SEC), &class_a(1, SEC, 866_100_000, 869_525_000, 12, 17), &rc());
    assert_eq!(pending_len(t), 2, "both items reserved");
    a.settle(&outcome);
    drop(a);
    pending_len(t)
}

#[test]
fn settle_commits_on_sent_releases_on_refused_and_empty_keeps_on_failed() {
    use gw::TxAckStatus::*;
    assert_eq!(pending_after(TxOutcome::Sent { index: 1, ack: ack(&[TooLate, Ok]) }), 1, "the item sent only");
    assert_eq!(pending_after(TxOutcome::Refused { ack: ack(&[TooLate, CollisionPacket]) }), 0);
    assert_eq!(pending_after(TxOutcome::Empty), 0);
    assert_eq!(pending_after(TxOutcome::Skipped("session changed")), 0);
    let timeout = ReplyTimeout { command: "down", waited: Duration::from_millis(500) };
    assert_eq!(pending_after(TxOutcome::Failed(anyhow::Error::new(timeout))), 2, "it may have been queued");
    assert_eq!(pending_after(TxOutcome::Failed(anyhow::anyhow!("socket error"))), 2, "it may have been queued");
    let not_sent = NotSent { reason: "no pull address".into() };
    assert_eq!(pending_after(TxOutcome::Failed(anyhow::Error::new(not_sent))), 0, "surely not sent");
    // Wrapped in context, as a backend may return it.
    let not_sent = anyhow::Error::new(NotSent { reason: "begin failed".into() }).context("downlink");
    assert_eq!(pending_after(TxOutcome::Failed(not_sent)), 0);
}

#[test]
fn unsettled_admission_is_kept_on_drop() {
    let t = test_tracker();
    let a = admit_at(t, clocks(SEC), &class_a(1, SEC, 866_100_000, 869_525_000, 12, 17), &rc());
    drop(a);
    assert_eq!(pending_len(t), 2);
    // Kept airtime counts against the next downlink like sent airtime.
    let (start, _) = immediate_range(&lock(t), SEC, 0);
    assert!(start > SEC + IMMEDIATE_LEAD_US + BEACON_SLOT_US + 2 * SF12_17);
}

#[test]
fn poisoned_tracker_still_admits() {
    let t = test_tracker();
    let _ = std::thread::spawn(move || {
        let _held = t.lock().unwrap();
        panic!("a task panicked while holding the tracker");
    })
    .join();
    assert!(t.is_poisoned());
    let a = send(t, SEC, &class_a(1, SEC, 866_100_000, 869_525_000, 12, 17), &rc());
    assert_eq!(a.kept, vec![0, 1]);
    assert_eq!(pending_len(t), 1);
}

#[test]
fn to_caller_maps_index_and_widens_ack_with_duty_cycle_overflow() {
    use gw::TxAckStatus::*;
    let t = test_tracker();
    // Item 1 is at a frequency no band allows; items 0 and 2 are kept.
    let ctx = ctx_at(0);
    let p = planned(
        7,
        vec![
            item(866_100_000, 12, 17, delay(SEC), ctx.clone()),
            item(869_650_000, 12, 17, delay(2 * SEC), ctx.clone()),
            item(869_525_000, 12, 17, delay(2 * SEC), ctx),
        ],
    );
    let a = admit_at(t, clocks(SEC), &p, &rc());
    assert_eq!(a.kept, vec![0, 2]);
    match a.to_caller(TxOutcome::Sent { index: 1, ack: ack(&[TooLate, Ok]) }) {
        TxOutcome::Sent { index, ack } => {
            assert_eq!(index, 2, "the caller's index");
            assert_eq!(statuses(&ack), vec![TooLate, DutyCycleOverflow, Ok]);
            assert_eq!(ack.downlink_id, 0, "the backend's ack, widened");
        }
        other => panic!("{:?}", other),
    }
    match a.to_caller(TxOutcome::Refused { ack: ack(&[TooLate, CollisionPacket]) }) {
        TxOutcome::Refused { ack } => assert_eq!(statuses(&ack), vec![TooLate, DutyCycleOverflow, CollisionPacket]),
        other => panic!("{:?}", other),
    }
    assert!(matches!(a.to_caller(TxOutcome::Empty), TxOutcome::Empty));
}

#[test]
fn nothing_kept_is_refused_with_duty_cycle_overflow() {
    crate::test_log::install();
    let t = test_tracker();
    let p = planned(
        5150,
        vec![
            item(869_650_000, 12, 17, delay(SEC), ctx_at(0)),
            item(870_100_000, 12, 17, delay(2 * SEC), ctx_at(0)),
        ],
    );
    let called = AtomicBool::new(false);
    let outcome = block_on(transmit_with(&p, &open_conn(), &rc(), t, |_| {
        called.store(true, Ordering::SeqCst);
        std::future::ready(Ok(gw::DownlinkTxAck::default()))
    }));
    assert!(!called.load(Ordering::SeqCst), "no backend call");
    match outcome {
        TxOutcome::Refused { ack } => {
            use gw::TxAckStatus::*;
            assert_eq!(statuses(&ack), vec![DutyCycleOverflow, DutyCycleOverflow]);
            assert_eq!(ack.downlink_id, 5150);
        }
        other => panic!("{:?}", other),
    }
    assert_eq!(pending_len(t), 0);
    let lines = crate::test_log::lines_with("No window within the EU868 duty cycle, diid: 5150");
    assert_eq!(lines.len(), 1, "{:?}", lines);
    assert!(lines[0].starts_with("WARN"), "{}", lines[0]);
    // 869.65 MHz is planned at the high-power band's 27 dBm, which ends just below it.
    assert!(lines[0].contains("RX1 869650000 DR0: no EU868 band for this frequency at 27.0 dBm"), "{}", lines[0]);
}

#[test]
fn transmit_settles_and_maps_back_to_the_callers_windows() {
    use gw::TxAckStatus::*;
    let t = test_tracker();
    let p = planned(
        11,
        vec![
            item(869_650_000, 12, 17, delay(SEC), ctx_at(0)),
            item(869_525_000, 12, 17, delay(2 * SEC), ctx_at(0)),
        ],
    );
    let outcome = block_on(transmit_with(&p, &open_conn(), &rc(), t, |frame| {
        assert_eq!(frame.items.len(), 1, "only the kept item goes to the backend");
        assert_eq!(frame.items[0].tx_info.as_ref().unwrap().frequency, 869_525_000);
        std::future::ready(anyhow::Ok(ack(&[Ok])))
    }));
    match outcome {
        TxOutcome::Sent { index, ack } => {
            assert_eq!(index, 1);
            assert_eq!(statuses(&ack), vec![DutyCycleOverflow, Ok]);
        }
        other => panic!("{:?}", other),
    }
    assert_eq!(pending_len(t), 1);
}

#[test]
fn skipped_downlink_reserves_nothing() {
    let t = test_tracker();
    let conn = open_conn();
    conn.close();
    let p = class_a(1, SEC, 866_100_000, 869_525_000, 12, 17);
    let outcome = block_on(transmit_with(&p, &conn, &rc(), t, |_| std::future::ready(Ok(ack(&[])))));
    assert!(matches!(outcome, TxOutcome::Skipped(_)), "{:?}", outcome);
    assert_eq!(pending_len(t), 0);
}

#[test]
fn cancelled_transmit_keeps_reservation() {
    let t = test_tracker();
    let p = class_a(1, SEC, 866_100_000, 869_525_000, 12, 17);
    let (conn, rc) = (open_conn(), rc());
    let cancelled = block_on(async {
        let call = transmit_with(&p, &conn, &rc, t, |_| std::future::pending());
        tokio::time::timeout(Duration::from_millis(20), call).await
    });
    assert!(cancelled.is_err(), "the backend call never returns");
    assert_eq!(pending_len(t), 2, "the backend may have the frame: both items kept");
}

#[test]
fn nodc_changes_are_logged_once() {
    crate::test_log::install();
    note_nodc(true);
    note_nodc(true);
    note_nodc(false);
    note_nodc(false);
    assert!(!crate::test_log::lines_with("EU868 duty cycle: no limit (nodc)").is_empty());
    assert!(!crate::test_log::lines_with("EU868 duty cycle: limit on again").is_empty());
}

// -------------------------------------------------------------------------------------
// The bound on the pending list
// -------------------------------------------------------------------------------------

/// Sends one immediate frame of `len` bytes at SF `sf` per `every` µs for 30 minutes, each
/// sent, with `nodc`, and returns the most entries ever pending. A GPS frame 500 s ahead
/// is added every 400 s when `behind_gps`.
fn immediate_stream(sf: u32, len: usize, every: i64, behind_gps: bool) -> usize {
    let t = test_tracker();
    let mut most = 0;
    let mut now = 10 * SEC;
    let mut next_gps = now;
    let mut diid = 0;
    while now < 10 * SEC + 1800 * SEC {
        if behind_gps && now >= next_gps {
            let p = planned(diid, vec![item(869_525_000, 12, 17, gps(G0 + now + 500 * SEC), vec![])]);
            assert_eq!(send(t, now, &p, &nodc_rc()).kept, vec![0]);
            next_gps += 400 * SEC;
        }
        let p = planned(diid, vec![item(869_525_000, sf, len, immediately(), vec![])]);
        let a = send(t, now, &p, &nodc_rc());
        assert_eq!(a.kept, vec![0], "refused at {} µs with {} pending", now, pending_len(t));
        most = most.max(pending_len(t));
        diid += 1;
        now += every;
    }
    most
}

/// A frame sent at once stays pending for its range: the lead, then the airtime and guards
/// of each frame ahead of it, then a beacon slot. A steady stream of `r` frames a second
/// settles where the pending count `n` is `r` times that stay, which the frames ahead of
/// each one lengthen by `2a + 200 ms` apiece, `a` being one frame's airtime. Below
/// `r (2a + 200 ms) = 1` that settles; above it, only the backend's 32 frames count, and it
/// settles all the same. The limits below are those steady counts with some room; a count
/// that grew with the stream would pass them within minutes.
#[test]
fn immediate_stream_stays_bounded() {
    let air = airtime_us(Modulation::Lora { sf: 8, bw_hz: 125_000 }, 17, false, 0).unwrap();
    assert!((80 * MS..=120 * MS).contains(&air), "{}", air);
    // One a second, 103 ms each: 6.0 s + 0.41 s per frame ahead gives about 10.
    let alone = immediate_stream(8, 17, SEC, false);
    assert!(alone <= 12, "{} pending", alone);
    // With one or two 1.155 s frames 500 s ahead in the way, about 15, and those 2.
    let behind = immediate_stream(8, 17, SEC, true);
    assert!(behind <= 20, "{} pending", behind);
    // The shortest frames, back to back as fast as the backend sends them, 26 ms each
    // every 109 ms: 32 frames ahead make a 13.7 s stay, so about 126. Far from the guard,
    // and nothing refused for it.
    let air = airtime_us(Modulation::Lora { sf: 7, bw_hz: 125_000 }, 1, false, 0).unwrap();
    let flood = immediate_stream(7, 1, air + 83 * MS, false);
    assert!(flood <= 160, "{} pending", flood);
    const { assert!(160 < MAX_PENDING / 4) };
}

// -------------------------------------------------------------------------------------
// The on-air replay
// -------------------------------------------------------------------------------------

struct Rng(u32);

impl Rng {
    fn next(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }
    /// From `lo` to `hi`, both included.
    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.next() as i64) % (hi - lo + 1)
    }
    fn chance(&mut self, percent: u32) -> bool {
        self.next() % 100 < percent
    }
    fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.next() as usize % xs.len()]
    }
}

/// A frame the model's radio sent.
#[derive(Debug, Clone, Copy)]
struct Air {
    start: i64,
    airtime: i64,
    band: Band,
    diid: u32,
}

impl Air {
    fn end(&self) -> i64 {
        self.start + self.airtime
    }
}

/// How the model's timing is given to the backend, for one item.
#[derive(Debug, Clone, Copy)]
enum Real {
    /// Starts at this time, or not at all.
    At(i64),
    /// In the first free slot.
    Immediately,
}

/// The backends' queue, as the packet forwarder's `jitqueue.c` keeps it, with its guards.
/// Concentratord's are no wider.
struct BackendModel {
    sent: Vec<Air>,
    beacon_phase: i64,
}

/// A new frame must end this long before a queued one starts, and start this long after
/// one ends.
const PF_GUARD: i64 = 42_500;
/// Where the backend tries next after a queued frame's end.
const PF_NEXT: i64 = 82_500;
/// The time kept free before and after a beacon, and where the backend tries after one.
const PF_BEACON_BEFORE: i64 = 3_042_500;
const PF_BEACON_AFTER: i64 = 2_162_500;
const PF_BEACON_NEXT: i64 = 2_202_500;
/// The backend's first try for a frame sent at once, after it gets the command.
const PF_ASAP: i64 = 80 * MS;
/// The furthest ahead the backend takes a frame, from when it gets the command.
const PF_REACH: i64 = 512 * SEC;

impl BackendModel {
    fn beacons(&self, from: i64, to: i64) -> impl Iterator<Item = i64> + '_ {
        let first = (from - self.beacon_phase).div_euclid(BEACON_PERIOD_US);
        (first..).map(move |k| self.beacon_phase + k * BEACON_PERIOD_US).take_while(move |&b| b <= to)
    }

    /// The frames the radio is sending or holds at `now`.
    fn busy(&self, now: i64) -> impl Iterator<Item = &Air> {
        self.sent.iter().filter(move |f| f.end() > now)
    }

    fn collides(&self, now: i64, x: i64, a: i64) -> Option<gw::TxAckStatus> {
        if self.busy(now).any(|f| x < f.end() + PF_GUARD && x + a + PF_GUARD > f.start) {
            return Some(gw::TxAckStatus::CollisionPacket);
        }
        if self.beacons(x - 10 * SEC, x + a + 10 * SEC).any(|b| x < b + PF_BEACON_AFTER && x + a + PF_BEACON_BEFORE > b) {
            return Some(gw::TxAckStatus::CollisionBeacon);
        }
        None
    }

    /// Where the backend puts a frame that it got at `now`, or why it refuses it.
    fn place(&self, now: i64, timing: Real, a: i64) -> Result<i64, gw::TxAckStatus> {
        // The queue holds 32 frames, the new one included; the one on air has left it.
        if self.sent.iter().filter(|f| f.start > now).count() >= 31 {
            return Err(gw::TxAckStatus::QueueFull);
        }
        let x = match timing {
            Real::At(x) => {
                if x < now + 10 * MS {
                    return Err(gw::TxAckStatus::TooLate);
                }
                if let Some(status) = self.collides(now, x, a) {
                    return Err(status);
                }
                x
            }
            Real::Immediately => {
                let asap = now + PF_ASAP;
                let mut tries: Vec<i64> = std::iter::once(asap)
                    .chain(self.busy(now).map(|f| f.end() + PF_NEXT))
                    .chain(self.beacons(now - 10 * SEC, now + PF_REACH).map(|b| b + PF_BEACON_NEXT))
                    .filter(|&x| x >= asap)
                    .collect();
                tries.sort_unstable();
                tries.into_iter().find(|&x| self.collides(now, x, a).is_none()).unwrap_or(i64::MAX)
            }
        };
        if x > now + PF_REACH {
            return Err(gw::TxAckStatus::TooEarly);
        }
        Ok(x)
    }
}

const RX1_FREQS: [u32; 5] = [864_100_000, 866_100_000, 868_100_000, 868_900_000, 869_850_000];
const ANY_FREQS: [u32; 7] = [864_100_000, 866_100_000, 868_100_000, 868_900_000, 869_525_000, 869_850_000, 869_650_000];

/// One downlink of the model: the items stationd gets, and when each would really start.
fn model_downlink(rng: &mut Rng, diid: u32, now: i64, burst: bool) -> (PlannedDownlink, Vec<Real>) {
    let sf = rng.range(7, 12) as u32;
    let len = rng.range(1, 64) as usize;
    let kind = if burst { 2 } else { rng.range(0, 3) };
    match kind {
        // Class A, or Class C answering an uplink. The LNS may have moved the xtime on.
        0 | 1 => {
            let uplink = now - rng.range(50 * MS, 900 * MS);
            let any = rng.range(0, 14) * SEC;
            let offset = rng.pick(&[0, 0, 4 * SEC, any]);
            let d = rng.range(1, (15 - offset / SEC).max(1)) * SEC;
            let ctx = ctx_at(uplink + offset);
            let rx1 = rng.pick(&RX1_FREQS);
            let rx2 = rng.pick(&[869_525_000, 869_525_000, 868_900_000]);
            let p = planned(diid, vec![item(rx1, sf, len, delay(d), ctx.clone()), item(rx2, sf, len, delay(d + SEC), ctx)]);
            (p, vec![Real::At(uplink + offset + d), Real::At(uplink + offset + d + SEC)])
        }
        // Class B or `dnsched`: a GPS time, sometimes beyond what the backend takes.
        2 if !burst => {
            let ahead = rng.range(500 * MS, 600 * SEC);
            let p = planned(diid, vec![item(rng.pick(&ANY_FREQS), sf, len, gps(G0 + now + ahead), vec![])]);
            (p, vec![Real::At(now + ahead)])
        }
        // Class C with no uplink to answer.
        _ => {
            let freq = if burst { rng.pick(&[869_525_000, 869_850_000]) } else { rng.pick(&ANY_FREQS) };
            (planned(diid, vec![item(freq, sf.min(9), len, immediately(), vec![])]), vec![Real::Immediately])
        }
    }
}

struct Replay {
    sent: Vec<Air>,
    dropped: usize,
    refused_by_backend: usize,
    kept_unknown: usize,
    pushed_past_a_beacon: usize,
}

/// Downlinks for `hours`, judged by `admit_at` with the clocks off by as much as they may
/// be, sent by the backend model, and settled a little later, as replies come.
fn run_model(seed: u32, hours: i64) -> Replay {
    let mut rng = Rng(seed);
    let tracker = test_tracker();
    let mut backend = BackendModel { sent: Vec::new(), beacon_phase: rng.range(0, BEACON_PERIOD_US - 1) };
    let mut replay = Replay { sent: vec![], dropped: 0, refused_by_backend: 0, kept_unknown: 0, pushed_past_a_beacon: 0 };
    let mut unsettled: Vec<(i64, Admitted, TxOutcome)> = Vec::new();
    let mut now = 10 * SEC;
    let mut burst = 0;
    let mut diid = 0u32;
    while now < hours * 3600 * SEC {
        // Replies that came in by now.
        unsettled.sort_by_key(|u| u.0);
        while unsettled.first().is_some_and(|u| u.0 <= now) {
            let (_, mut a, outcome) = unsettled.remove(0);
            a.settle(&outcome);
        }

        diid += 1;
        let (p, real) = model_downlink(&mut rng, diid, now, burst > 0);
        // The session's estimate trails the counter by the uplink's way to stationd, and
        // drifts; the GPS reading is off by up to 1.9 s either way.
        let estimate = C0 + now - rng.range(0, 300 * MS) + rng.range(-1_500 * MS, 1_500 * MS);
        let clocks = Clocks {
            now_us: now,
            counter: Some((estimate, 2 * SEC)),
            gps_now_us: Some(G0 + now + rng.range(-1_900 * MS, 1_900 * MS)),
        };
        let a = admit_at(tracker, clocks, &p, &rc());
        replay.dropped += p.frame.items.len() - a.kept.len();

        if a.planned.frame.items.is_empty() {
            let mut a = a;
            let outcome = a.refused_by_duty_cycle();
            a.settle(&outcome);
        } else {
            // The backend gets the frame a little later, and takes the first item it can.
            let got = now + rng.range(0, 300 * MS);
            let mut st = Vec::new();
            let mut taken = None;
            for (k, &i) in a.kept.iter().enumerate() {
                if taken.is_some() {
                    st.push(gw::TxAckStatus::Ignored);
                    continue;
                }
                let c = a.counted[k].expect("every kept item is reserved");
                match backend.place(got, real[i], c.airtime_us) {
                    Ok(x) => {
                        // The range stationd judged holds the real start.
                        assert!(
                            c.start_us - c.slack_us <= x && x <= c.start_us,
                            "seed {:#x}, diid {}: starts at {} µs, outside [{}, {}] ({:?})",
                            seed, diid, x, c.start_us - c.slack_us, c.start_us, real[i]
                        );
                        if matches!(real[i], Real::Immediately) && backend.beacons(got, x).next().is_some() {
                            replay.pushed_past_a_beacon += 1;
                        }
                        taken = Some((k, Air { start: x, airtime: c.airtime_us, band: c.band, diid }));
                        st.push(gw::TxAckStatus::Ok);
                    }
                    Err(status) => st.push(status),
                }
            }
            let outcome = match taken {
                None => {
                    replay.refused_by_backend += 1;
                    TxOutcome::Refused { ack: ack(&st) }
                }
                Some((k, air)) => match rng.range(0, 9) {
                    0 => {
                        // No reply in time: the frame goes out, or not.
                        replay.kept_unknown += 1;
                        if rng.chance(50) {
                            backend.sent.push(air);
                        }
                        let timeout = ReplyTimeout { command: "down", waited: Duration::from_millis(700) };
                        TxOutcome::Failed(anyhow::Error::new(timeout))
                    }
                    1 => TxOutcome::Failed(anyhow::Error::new(NotSent { reason: "socket error".into() })),
                    _ => {
                        backend.sent.push(air);
                        TxOutcome::Sent { index: k, ack: ack(&st) }
                    }
                },
            };
            unsettled.push((now + rng.range(0, 800 * MS), a, outcome));
        }

        // Bursts of Class C frames come close together; other downlinks seconds apart.
        if burst > 0 {
            burst -= 1;
            now += rng.range(0, 500 * MS);
        } else {
            if rng.chance(3) {
                burst = rng.range(5, 40);
            }
            now += rng.range(0, 20 * SEC);
        }
    }
    for (_, mut a, outcome) in unsettled {
        a.settle(&outcome);
    }
    replay.sent = backend.sent;
    replay
}

#[test]
fn real_starts_pass_the_fork_rule_on_air() {
    crate::test_log::install();
    let mut totals = (0, 0, 0, 0, 0);
    let mut per_band = std::collections::BTreeMap::new();
    for seed in 0..12u32 {
        let seed = 0x5EED_0006u32.wrapping_add(seed.wrapping_mul(0x9E37_79B9));
        let mut r = run_model(seed, 4);
        r.sent.sort_by_key(|f| (f.start, f.diid));
        let mut ring = Ring::new();
        for f in &r.sent {
            assert!(
                ring.can_tx(f.band, f.start, f.airtime),
                "seed {:#x}, diid {}: {} µs in band {} at {} µs, {} µs used in the hour before its end",
                seed,
                f.diid,
                f.airtime,
                f.band,
                f.start,
                ring.used(f.band, f.end())
            );
            ring.record(f.band, f.start, f.airtime);
            *per_band.entry(f.band.name()).or_insert(0) += 1;
        }
        totals.0 += r.sent.len();
        totals.1 += r.dropped;
        totals.2 += r.refused_by_backend;
        totals.3 += r.kept_unknown;
        totals.4 += r.pushed_past_a_beacon;
    }
    let (sent, dropped, refused, unknown, pushed) = totals;
    // The model must have reached every path it is there to check.
    assert!(sent > 10_000, "{} frames on air", sent);
    assert!(dropped > 1_000, "{} items dropped for the duty cycle", dropped);
    assert!(refused > 100, "{} downlinks refused by the backend", refused);
    assert!(unknown > 500, "{} downlinks with no reply", unknown);
    assert!(pushed > 10, "{} immediate frames pushed past a beacon", pushed);
    for band in ["K", "L", "M", "N", "P", "Q"] {
        assert!(per_band.get(band).copied().unwrap_or(0) > 100, "band {}: {:?}", band, per_band);
    }
    assert!(
        crate::test_log::lines_with("window ends before the newest recorded minute").is_empty(),
        "no Stale verdict"
    );
}
