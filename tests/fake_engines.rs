//! The fakes' pure logic: TX_ACK decisions, the dntxed report, and the CUPS response
//! encoding, checked against stationd's own parser.

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::cups::{self, Response};
use common::report::{Reconciled, reconcile};
use common::udp_forwarder::{TxAckPolicy, plan_tx_ack, tx_ack_json};
use common::pki;

#[test]
fn report_reconciles_by_diid() {
    let acked: BTreeSet<i64> = [1, 2, 3, 5].into();
    let dntxed: BTreeSet<i64> = [2, 3, 4, 6].into();
    assert_eq!(
        reconcile(&acked, &dntxed),
        Reconciled {
            dntxed_without_ok: vec![4, 6],
            ok_without_dntxed: vec![1, 5],
        }
    );
    assert_eq!(reconcile(&acked, &acked), Reconciled::default());
    assert_eq!(reconcile(&BTreeSet::new(), &BTreeSet::new()), Reconciled::default());
}

fn pattern(p: &[&[&str]]) -> Vec<Vec<String>> {
    p.iter().map(|d| d.iter().map(|s| s.to_string()).collect()).collect()
}

#[test]
fn tx_ack_policy_matrix() {
    const EUI: [u8; 8] = [0x00, 0x16, 0xc0, 0x01, 0xf1, 0x56, 0xd7, 0xe5];
    let none = r#"{"txpk_ack":{"error":"NONE"}}"#;
    let too_late = r#"{"txpk_ack":{"error":"TOO_LATE"}}"#;

    // Default: error NONE, at once, never dropped, the token echoed.
    let p = TxAckPolicy::default();
    let ack = plan_tx_ack(&p, 0, 0, 0x1234, EUI, u32::MAX).unwrap();
    assert_eq!(ack.json, none);
    assert_eq!(&ack.payload[..4], &[0x02, 0x34, 0x12, 0x05]);
    assert_eq!(&ack.payload[4..12], &EUI);
    assert_eq!(&ack.payload[12..], none.as_bytes());
    assert_eq!((ack.delay, ack.duplicate_after), (Duration::ZERO, None));

    // Pattern: per downlink round robin, per attempt, the last entry repeating.
    let p = TxAckPolicy::new(
        pattern(&[&["OK"], &["TOO_LATE", "OK"], &["TOO_LATE", "TOO_LATE"]]),
        None,
        Duration::ZERO,
        0.0,
        None,
    )
    .unwrap();
    assert_eq!(tx_ack_json(&p, 0, 0), none);
    assert_eq!(tx_ack_json(&p, 1, 0), too_late);
    assert_eq!(tx_ack_json(&p, 1, 1), none);
    assert_eq!(tx_ack_json(&p, 2, 0), too_late);
    assert_eq!(tx_ack_json(&p, 2, 1), too_late);
    assert_eq!(tx_ack_json(&p, 2, 5), too_late);
    assert_eq!(tx_ack_json(&p, 3, 0), none, "the pattern wraps");
    assert_eq!(tx_ack_json(&p, 0, 3), none, "attempts past the end repeat the last entry");

    // Warn replaces the error only when the error is NONE.
    let p = TxAckPolicy::new(pattern(&[&["NONE", "TX_FREQ"]]), Some("TX_POWER".into()), Duration::ZERO, 0.0, None).unwrap();
    assert_eq!(tx_ack_json(&p, 0, 0), r#"{"txpk_ack":{"warn":"TX_POWER"}}"#);
    assert_eq!(tx_ack_json(&p, 0, 1), r#"{"txpk_ack":{"error":"TX_FREQ"}}"#);

    // Delay and duplicate are carried through.
    let p = TxAckPolicy::new(
        pattern(&[&["OK"]]),
        None,
        Duration::from_millis(500),
        0.0,
        Some(Duration::from_millis(300)),
    )
    .unwrap();
    let ack = plan_tx_ack(&p, 0, 0, 1, EUI, 0).unwrap();
    assert_eq!(ack.delay, Duration::from_millis(500));
    assert_eq!(ack.duplicate_after, Some(Duration::from_millis(300)));

    // Ratios 0 and 1 decide without a random number; whatever roll is passed is ignored.
    let keep = TxAckPolicy::new(pattern(&[&["OK"]]), None, Duration::ZERO, 0.0, None).unwrap();
    let drop = TxAckPolicy::new(pattern(&[&["OK"]]), None, Duration::ZERO, 1.0, None).unwrap();
    assert!(!keep.needs_roll() && !drop.needs_roll());
    for roll in [0, 1 << 31, u32::MAX] {
        assert!(plan_tx_ack(&keep, 0, 0, 1, EUI, roll).is_some());
        assert!(plan_tx_ack(&drop, 0, 0, 1, EUI, roll).is_none());
    }

    // In between, a roll below ratio × 2^32 drops.
    let half = TxAckPolicy::new(pattern(&[&["OK"]]), None, Duration::ZERO, 0.5, None).unwrap();
    assert!(half.needs_roll());
    assert!(plan_tx_ack(&half, 0, 0, 1, EUI, (1 << 31) - 1).is_none());
    assert!(plan_tx_ack(&half, 0, 0, 1, EUI, 1 << 31).is_some());

    // Out-of-range ratios and empty patterns are refused.
    for ratio in [-0.1, 1.5, f64::NAN] {
        assert!(TxAckPolicy::new(pattern(&[&["OK"]]), None, Duration::ZERO, ratio, None).is_err(), "ratio {}", ratio);
    }
    assert!(TxAckPolicy::new(vec![], None, Duration::ZERO, 0.0, None).is_err());
    assert!(TxAckPolicy::new(vec![vec![]], None, Duration::ZERO, 0.0, None).is_err());
}

fn fixture(name: &str) -> Vec<u8> {
    cups::load_der(&pki::path(name)).unwrap()
}

#[test]
fn cups_response_round_trips_through_stationd_parser() {
    // PEM input is decoded to the same DER as the DER files.
    assert_eq!(fixture("ca.pem"), std::fs::read(pki::path("ca.der")).unwrap());
    assert_eq!(fixture("client.key.pkcs8.pem"), std::fs::read(pki::path("client.key.pkcs8.der")).unwrap());

    let tc_cert_set = cups::cred_set(&fixture("ca.der"), Some(&fixture("client.der")), &fixture("client.key.pkcs8.der"));
    let token = std::fs::read(pki::path("token.txt")).unwrap();
    let cups_token_set = cups::cred_set(&fixture("ca.pem"), None, &cups::token_header(&token));

    let cases = [
        Response::default(),
        Response {
            cups_uri: Some("https://127.0.0.1:8443".into()),
            tc_uri: Some("wss://127.0.0.1:8887".into()),
            ..Default::default()
        },
        Response {
            tc_cred: Some(tc_cert_set.clone()),
            ..Default::default()
        },
        Response {
            cups_cred: Some(cups_token_set.clone()),
            ..Default::default()
        },
        Response {
            cups_uri: Some("https://127.0.0.1:8443".into()),
            tc_uri: Some("wss://127.0.0.1:8887".into()),
            cups_cred: Some(cups_token_set),
            tc_cred: Some(tc_cert_set),
            sig: Some((0xDEAD_BEEF, vec![1, 2, 3, 4, 5, 6, 7, 8])),
            update: Some(vec![0x5A; 1000]),
        },
    ];

    let empty = cups::encode(&cases[0]).unwrap();
    assert_eq!(empty, vec![0u8; 14], "nothing to send is 14 zero bytes");

    for (i, case) in cases.iter().enumerate() {
        let bytes = cups::encode(case).unwrap();
        let parsed = stationd::cups::client::parse_response(&bytes)
            .unwrap_or_else(|e| panic!("case {}: stationd rejects the response: {}", i, e));
        assert_eq!(parsed.cups_uri, case.cups_uri, "case {}: cups_uri", i);
        assert_eq!(parsed.tc_uri, case.tc_uri, "case {}: tc_uri", i);
        assert_eq!(parsed.cups_cred, case.cups_cred, "case {}: cups_cred", i);
        assert_eq!(parsed.tc_cred, case.tc_cred, "case {}: tc_cred", i);
        assert_eq!(parsed.sig_key_crc, case.sig.as_ref().map(|s| s.0), "case {}: sig key CRC", i);
        assert_eq!(parsed.signature, case.sig.as_ref().map(|s| s.1.clone()), "case {}: signature", i);
        assert_eq!(parsed.update_data, case.update, "case {}: update", i);
    }
}

#[test]
fn cred_crc_is_crc32_of_the_blob() {
    let trust = fixture("ca.der");
    let cert = fixture("client.der");
    let key = fixture("client.key.pkcs8.der");
    let token = cups::token_header(b"stationd-test-token");

    for (cert, key) in [(Some(cert.as_slice()), key.as_slice()), (None, token.as_slice())] {
        let blob = cups::cred_set(&trust, cert, key);
        assert_eq!(cups::cred_crc(&trust, cert, key), crc32fast::hash(&blob));
    }
    // Token mode puts 4 zero bytes where the certificate would be.
    assert_eq!(&cups::cred_set(&trust, None, &token)[trust.len()..trust.len() + 4], &[0, 0, 0, 0]);
}
