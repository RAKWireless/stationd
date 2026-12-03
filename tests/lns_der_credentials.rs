//! The harness over `wss://` with mutual TLS, every credential file in DER.

mod common;

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::ensure;
use common::tls::{Tls, fingerprint};
use common::{Harness, Setup, pki};

static H: LazyLock<Harness> = LazyLock::new(|| {
    Harness::start(
        Setup::concentratord()
            .lns_tls(
                Tls {
                    cert: pki::path("server.pem"),
                    key: pki::path("server.key.pem"),
                    client_ca: Some(pki::path("ca.pem")),
                },
                true,
            )
            .tweak(|conf| {
                conf.lns.ca_cert = pki::path_str("ca.der");
                conf.lns.tls_cert = pki::path_str("client.der");
                conf.lns.tls_key = pki::path_str("client.key.sec1.der");
            }),
    )
});

#[test]
fn lns_mtls_with_der_client_credentials() {
    H.run(async |h| {
        let expected = fingerprint(&std::fs::read(pki::path("client.der"))?);
        let presented = h.lns.client_certs();
        ensure!(
            presented.iter().any(|c| c.as_deref() == Some(expected.as_str())),
            "the LNS saw {:?}",
            presented
        );
        ensure!(h.lns.handshake_failures() == 0, "a TLS handshake failed");

        // The harness clears its log before each test, so reconnect to see the source line.
        h.lns.close().await?;
        h.lns.wait_version(Duration::from_secs(10)).await?;
        h.logs
            .wait_for(
                "LNS credentials from config: trust=der (1 cert), cert=der, key=der sec1",
                Duration::from_secs(5),
            )
            .await?;
        Ok(())
    });
}
