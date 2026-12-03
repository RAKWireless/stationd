//! The fake LNS and fake CUPS servers on their own, without a forwarder: TLS handshakes,
//! client certificate checks and the CUPS HTTP exchange, seen from a client the test
//! writes itself.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use common::cups::{self, Deliver, FakeCups, Response};
use common::lns::{self, FakeLns};
use common::{pki, tls};
use rustls_pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const STEP: Duration = Duration::from_secs(5);

fn server_tls(client_ca: Option<&str>) -> tls::Tls {
    tls::Tls {
        cert: pki::path("server.pem"),
        key: pki::path("server.key.pem"),
        client_ca: client_ca.map(pki::path),
    }
}

async fn tls_connect(addr: SocketAddr, config: Arc<rustls::ClientConfig>) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let tcp = TcpStream::connect(addr).await?;
    let name = ServerName::try_from("127.0.0.1").unwrap();
    Ok(tokio_rustls::TlsConnector::from(config).connect(name, tcp).await?)
}

/// Opens a WebSocket over TLS and exchanges one message, so that a refusal that only
/// surfaces after the TLS handshake (as with a TLS 1.3 client certificate) is seen too.
async fn websocket_round_trip(lns: &FakeLns, config: Arc<rustls::ClientConfig>) -> Result<()> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let stream = tls_connect(lns.addr(), config).await?;
    let (mut ws, _) = tokio_tungstenite::client_async(format!("{}/router-info", lns.server_uri()), stream).await?;
    ws.send(Message::Text(r#"{"router":"0016:c001:f156:d7e5"}"#.into())).await?;
    match tokio::time::timeout(STEP, ws.next()).await? {
        Some(Ok(Message::Text(reply))) if reply.contains("uri") => Ok(()),
        other => anyhow::bail!("no discovery reply: {:?}", other),
    }
}

fn client(ca: &str, cert: Option<(&str, &str)>) -> Arc<rustls::ClientConfig> {
    let ca = pki::path(ca);
    let cert = cert.map(|(c, k)| (pki::path(c), pki::path(k)));
    tls::client_config(&ca, cert.as_ref().map(|(c, k)| (c.as_path(), k.as_path()))).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn fake_lns_tls_handshakes() {
    let lns = FakeLns::start(lns::Options {
        tls: Some(server_tls(Some("ca.pem"))),
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(lns.server_uri().starts_with("wss://127.0.0.1:"));

    // A client trusting the CA and presenting a certificate it signed is accepted.
    websocket_round_trip(&lns, client("ca.pem", Some(("client.pem", "client.key.pkcs8.pem"))))
        .await
        .expect("a trusted client certificate is accepted");
    assert_eq!(lns.discoveries(), 1);
    assert_eq!(lns.handshake_failures(), 0);

    // No client certificate, or one from another CA: refused.
    let refused = [
        ("no client certificate", client("ca.pem", None)),
        (
            "a client certificate from another CA",
            client("ca.pem", Some(("client-other.pem", "client-other.key.pkcs8.pem"))),
        ),
        // The client does not trust the server's CA, so it is the client that refuses.
        ("a client not trusting the server's CA", client("ca-other.pem", Some(("client.pem", "client.key.pkcs8.pem")))),
    ];
    for (i, (what, config)) in refused.into_iter().enumerate() {
        let result = websocket_round_trip(&lns, config).await;
        assert!(result.is_err(), "{} was not refused", what);
        // The server sees each failed handshake, whichever side ended it.
        let deadline = tokio::time::Instant::now() + STEP;
        while lns.handshake_failures() < i as u32 + 1 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(lns.handshake_failures(), i as u32 + 1, "{}: the server did not see the failure", what);
    }
    assert_eq!(lns.discoveries(), 1, "no refused client got through to discovery");
}

/// Sends one HTTP/1.1 request, its body in a separate write, and returns the status code,
/// headers and body of the response.
async fn http(addr: SocketAddr, config: Arc<rustls::ClientConfig>, method: &str, path: &str, body: &[u8]) -> Result<(u16, String, Vec<u8>)> {
    let mut stream = tls_connect(addr, config).await?;
    let head = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        method,
        path,
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;
    tokio::time::sleep(Duration::from_millis(20)).await;
    stream.write_all(body).await?;
    stream.flush().await?;

    let mut response = Vec::new();
    tokio::time::timeout(STEP, stream.read_to_end(&mut response)).await??;
    let split = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("no end of headers")?;
    let head = String::from_utf8_lossy(&response[..split]).to_string();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .context("no status code")?;
    Ok((status, head, response[split + 4..].to_vec()))
}

fn fixture(name: &str) -> Vec<u8> {
    cups::load_der(&pki::path(name)).unwrap()
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}

#[tokio::test(flavor = "multi_thread")]
async fn fake_cups_serves_update_info() {
    let offer = Response {
        tc_uri: Some("wss://127.0.0.1:8887".into()),
        tc_cred: Some(cups::cred_set(&fixture("ca.der"), Some(&fixture("client.der")), &fixture("client.key.pkcs8.der"))),
        ..Default::default()
    };
    let fake = FakeCups::start(cups::Options {
        bind: "127.0.0.1:0".parse().unwrap(),
        tls: Some(server_tls(Some("ca.pem"))),
        offer: offer.clone(),
        deliver: Deliver::Always,
    })
    .await
    .unwrap();
    let trusted = client("ca.pem", Some(("client.pem", "client.key.pkcs8.pem")));
    let request = serde_json::json!({
        "router": "0016:c001:f156:d7e5",
        "cupsUri": "https://127.0.0.1:8443",
        "tcUri": "",
        "cupsCredCrc": 0,
        "tcCredCrc": 0,
        "keys": [],
    });

    // The body arrives in a second write; the response is the encoded offer.
    let (status, head, body) = http(fake.addr(), trusted.clone(), "POST", "/update-info", request.to_string().as_bytes())
        .await
        .unwrap();
    assert_eq!(status, 200);
    assert_eq!(header(&head, "content-length"), Some(body.len().to_string().as_str()));
    assert_eq!(header(&head, "connection"), Some("close"));
    assert_eq!(body, cups::encode(&offer).unwrap());
    assert_eq!(fake.requests(), vec![request.clone()]);

    // Any other path is not found.
    let (status, _, body) = http(fake.addr(), trusted.clone(), "GET", "/", b"").await.unwrap();
    assert_eq!(status, 404);
    assert!(body.is_empty());

    // A station already holding what is offered gets "nothing to do".
    fake.set_offer(offer.clone());
    let current = serde_json::json!({
        "router": "0016:c001:f156:d7e5",
        "cupsUri": "https://127.0.0.1:8443",
        "tcUri": "wss://127.0.0.1:8887",
        "cupsCredCrc": 0,
        "tcCredCrc": crc32fast::hash(offer.tc_cred.as_ref().unwrap()),
        "keys": [],
    });
    let when_different = FakeCups::start(cups::Options {
        bind: "127.0.0.1:0".parse().unwrap(),
        tls: Some(server_tls(Some("ca.pem"))),
        offer: offer.clone(),
        deliver: Deliver::WhenDifferent,
    })
    .await
    .unwrap();
    let (status, _, body) = http(when_different.addr(), trusted.clone(), "POST", "/update-info", current.to_string().as_bytes())
        .await
        .unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, vec![0u8; 14]);
    // ...and a station reporting something else gets the offer.
    let (_, _, body) = http(when_different.addr(), trusted, "POST", "/update-info", request.to_string().as_bytes())
        .await
        .unwrap();
    assert_eq!(body, cups::encode(&offer).unwrap());

    // A client without a certificate is refused.
    let refused = http(fake.addr(), client("ca.pem", None), "POST", "/update-info", request.to_string().as_bytes()).await;
    assert!(refused.is_err(), "a client without a certificate was answered: {:?}", refused.map(|r| r.0));
    assert_eq!(fake.requests().len(), 1, "the refused request was not recorded");
}
