//! CUPS update cycles run in-process against `FakeCups`: credential rotation, URI
//! redirection, CRC convergence and token mode, as the server sees them.
//!
//! Each test has its own credentials directory and its own servers, so the tests run in
//! parallel. The log capture is shared by the whole binary: no test clears it, and a log
//! assertion either scans every line or matches only lines of its own.

mod common;

use std::path::Path;

use anyhow::Result;
use common::cups::{self, Deliver, FakeCups, Options, Response};
use common::tls::{Tls, fingerprint};
use common::{logs, pki};
use stationd::config::Configuration;
use stationd::credentials::{self, Category, Mode, Source, store};

const GATEWAY_ID: &str = "0016c001ff10a235";

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(pki::path(name)).unwrap()
}

fn token() -> String {
    String::from_utf8(fixture("token.txt")).unwrap().trim().to_string()
}

async fn server(client_ca: Option<&str>, offer: Response, deliver: Deliver) -> FakeCups {
    FakeCups::start(Options {
        bind: "127.0.0.1:0".parse().unwrap(),
        tls: Some(Tls {
            cert: pki::path("server.pem"),
            key: pki::path("server.key.pem"),
            client_ca: client_ca.map(pki::path),
        }),
        offer,
        deliver,
    })
    .await
    .unwrap()
}

fn uri(fake: &FakeCups) -> String {
    format!("https://{}", fake.addr())
}

/// CUPS enabled, trusting `ca` (in DER) and with no client credentials.
fn conf(dir: &Path, cups_server: &str) -> Configuration {
    let mut conf = Configuration::default();
    conf.cups.enabled = true;
    conf.cups.server = cups_server.to_string();
    conf.cups.ca_cert = pki::path_str("ca.der");
    conf.cups.credentials_dir = dir.display().to_string();
    conf.lns.server = "wss://127.0.0.1:8887".into();
    conf
}

async fn cycle(conf: &Configuration) -> Result<()> {
    stationd::cups::run_update(conf, GATEWAY_ID).await
}

#[tokio::test]
async fn cups_credential_rotation_uses_delivered_cert() {
    logs::install();
    let tmp = tempfile::tempdir().unwrap();
    // A trusts only clients of `ca`; B only clients of `ca-other`, and delivers a `ca`
    // client set plus a redirect to A.
    let a = server(Some("ca.pem"), Response::default(), Deliver::WhenDifferent).await;
    let b = server(
        Some("ca-other.pem"),
        Response {
            cups_uri: Some(uri(&a)),
            cups_cred: Some(cups::cred_set(
                &fixture("ca.der"),
                Some(&fixture("client.der")),
                &fixture("client.key.sec1.der"),
            )),
            ..Default::default()
        },
        Deliver::WhenDifferent,
    )
    .await;

    // The bootstrap set is the `ca-other` client.
    let mut conf = conf(tmp.path(), &uri(&a));
    conf.cups.tls_cert = pki::path_str("client-other.der");
    conf.cups.tls_key = pki::path_str("client-other.key.pkcs8.der");

    // 1. A refuses the bootstrap certificate.
    assert!(cycle(&conf).await.is_err());
    assert!(a.recorded().is_empty(), "A accepted a client it doesn't trust");

    // 2. B accepts it and delivers the `ca` client set.
    conf.cups.server = uri(&b);
    cycle(&conf).await.unwrap();
    let at_b = b.recorded();
    assert_eq!(at_b.len(), 1);
    assert_eq!(at_b[0].client_cert, Some(fingerprint(&fixture("client-other.der"))));
    assert_eq!(at_b[0].delivered, vec!["cups_uri", "cups_cred"]);

    // 3. The next request goes to A, with the delivered certificate.
    cycle(&conf).await.unwrap();
    let at_a = a.recorded();
    assert_eq!(at_a.len(), 1);
    assert_eq!(at_a[0].client_cert, Some(fingerprint(&fixture("client.der"))));
    assert_eq!(at_a[0].body["cupsUri"], uri(&a));
    let set = credentials::effective(&conf, Category::Cups);
    assert_eq!((set.source, set.mode()), (Source::Cups, Mode::Mutual));
}

#[tokio::test]
async fn cups_uri_redirect_persists() {
    logs::install();
    let tmp = tempfile::tempdir().unwrap();
    let b = server(None, Response::default(), Deliver::WhenDifferent).await;
    let a = server(
        None,
        Response {
            cups_uri: Some(uri(&b)),
            ..Default::default()
        },
        Deliver::WhenDifferent,
    )
    .await;
    let conf = conf(tmp.path(), &uri(&a));

    cycle(&conf).await.unwrap();
    cycle(&conf).await.unwrap();
    assert_eq!(a.recorded().len(), 1);
    assert_eq!(b.recorded().len(), 1);
    assert_eq!(b.recorded()[0].body["cupsUri"], uri(&b));

    // The store holds it, and a fresh read returns it.
    let generation = store::current(tmp.path(), Category::Cups).expect("a current CUPS generation");
    let stored = std::fs::read_to_string(generation.dir.join("cups.uri")).unwrap();
    assert_eq!(stored, uri(&b));
    let set = credentials::effective(&conf, Category::Cups);
    assert_eq!((set.uri, set.uri_source), (uri(&b), Source::Cups));
}

#[tokio::test]
async fn crc_converges_after_delivery() {
    logs::install();
    let tmp = tempfile::tempdir().unwrap();
    let (trust, cert, key) = (fixture("ca.der"), fixture("client.der"), fixture("client.key.pkcs8.der"));
    let cups_token = cups::token_header(token().as_bytes());
    let c = server(
        None,
        Response {
            tc_cred: Some(cups::cred_set(&trust, Some(&cert), &key)),
            cups_cred: Some(cups::cred_set(&trust, None, &cups_token)),
            ..Default::default()
        },
        Deliver::WhenDifferent,
    )
    .await;
    let conf = conf(tmp.path(), &uri(&c));
    let bootstrap_cups = cups::cred_crc(&trust, None, &[]);

    for _ in 0..5 {
        cycle(&conf).await.unwrap();
    }
    let recorded = c.recorded();
    assert_eq!(recorded.len(), 5);
    assert_eq!(recorded[0].body["cupsCredCrc"], bootstrap_cups);
    assert_eq!(recorded[0].delivered, vec!["cups_cred", "tc_cred"]);
    let delivered_cups = cups::cred_crc(&trust, None, &cups_token);
    let delivered_tc = cups::cred_crc(&trust, Some(&cert), &key);
    for (i, r) in recorded.iter().enumerate().skip(1) {
        assert_eq!(r.body["cupsCredCrc"], delivered_cups, "request {}", i + 1);
        assert_eq!(r.body["tcCredCrc"], delivered_tc, "request {}", i + 1);
        assert!(r.delivered.is_empty(), "request {} got {:?}", i + 1, r.delivered);
    }
}

#[tokio::test]
async fn cups_tc_token_rotation() {
    logs::install();
    let tmp = tempfile::tempdir().unwrap();
    let c = server(
        None,
        Response {
            tc_cred: Some(cups::cred_set(&fixture("ca.der"), None, &cups::token_header(token().as_bytes()))),
            ..Default::default()
        },
        Deliver::WhenDifferent,
    )
    .await;
    let conf = conf(tmp.path(), &uri(&c));
    cycle(&conf).await.unwrap();

    let set = credentials::effective(&conf, Category::Tc);
    assert_eq!((set.source, set.mode()), (Source::Cups, Mode::Token));
    // The header 0.4.0 built from the same blob.
    assert_eq!(
        set.token_headers().unwrap(),
        vec![("Authorization".to_string(), format!("Bearer {}", token()))]
    );
}

#[tokio::test]
async fn cups_failures_classified_from_real_errors() {
    logs::install();
    let tmp = tempfile::tempdir().unwrap();

    // Nothing listens on the port.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let conf_refused = conf(tmp.path(), &format!("https://127.0.0.1:{}", port));
    let err = cycle(&conf_refused).await.unwrap_err();
    assert!(!credentials::tls_or_auth_failure(&err), "a refused connection counted: {:#}", err);

    // The server refuses the client certificate.
    let a = server(Some("ca.pem"), Response::default(), Deliver::WhenDifferent).await;
    let mut conf = conf(tmp.path(), &uri(&a));
    conf.cups.tls_cert = pki::path_str("client-other.der");
    conf.cups.tls_key = pki::path_str("client-other.key.pkcs8.der");
    let err = cycle(&conf).await.unwrap_err();
    assert!(credentials::tls_or_auth_failure(&err), "a refused certificate didn't count: {:#}", err);
}

/// Each of `windows` in lower- and upper-case hex, and as the inside of a `{:?}` byte list.
fn byte_forms(bytes: &[u8]) -> Vec<String> {
    let mid = bytes.len() / 2;
    let window = &bytes[mid - 8..mid + 8];
    let debug = format!("{:?}", window);
    vec![
        hex::encode(window),
        hex::encode_upper(window),
        debug.trim_start_matches('[').trim_end_matches(']').to_string(),
    ]
}

#[tokio::test]
async fn credential_secrets_never_logged() {
    use base64::Engine;
    let capture = logs::install();
    let tmp = tempfile::tempdir().unwrap();

    // A token delivery for TC, then an mTLS cycle with DER keys for CUPS.
    let token_line = cups::token_header(token().as_bytes());
    let c = server(
        None,
        Response {
            tc_cred: Some(cups::cred_set(&fixture("ca.der"), None, &token_line)),
            ..Default::default()
        },
        Deliver::WhenDifferent,
    )
    .await;
    let conf_token = conf(tmp.path(), &uri(&c));
    cycle(&conf_token).await.unwrap();
    credentials::effective(&conf_token, Category::Tc).token_headers().unwrap();

    let tmp2 = tempfile::tempdir().unwrap();
    let d = server(
        Some("ca.pem"),
        Response {
            cups_cred: Some(cups::cred_set(
                &fixture("ca.der"),
                Some(&fixture("client.der")),
                &fixture("client.key.sec1.der"),
            )),
            ..Default::default()
        },
        Deliver::WhenDifferent,
    )
    .await;
    let mut conf_mtls = conf(tmp2.path(), &uri(&d));
    conf_mtls.cups.tls_cert = pki::path_str("client.der");
    conf_mtls.cups.tls_key = pki::path_str("client.key.pkcs8.der");
    cycle(&conf_mtls).await.unwrap();
    cycle(&conf_mtls).await.unwrap();

    let mut secrets = vec![token(), String::from_utf8(token_line).unwrap().trim().to_string()];
    for (der, pem) in [
        ("client.key.pkcs8.der", "client.key.pkcs8.pem"),
        ("client.key.sec1.der", "client.key.sec1.pem"),
        ("client-other.key.pkcs8.der", "client-other.key.pkcs8.pem"),
    ] {
        let der = fixture(der);
        let pem = String::from_utf8(fixture(pem)).unwrap();
        secrets.extend(pem.lines().filter(|l| !l.starts_with("-----")).map(str::to_string));
        secrets.push(base64::engine::general_purpose::STANDARD.encode(&der));
        secrets.extend(byte_forms(&der));
    }

    let lines = capture.lines();
    assert!(
        lines.iter().any(|l| l.contains("CUPS credentials from config: trust=der (1 cert), cert=der, key=der pkcs8")),
        "the mTLS cycle left no source line"
    );
    for line in &lines {
        for secret in &secrets {
            assert!(!line.contains(secret.as_str()), "a log line carries credential material: {}", line);
        }
    }
}
