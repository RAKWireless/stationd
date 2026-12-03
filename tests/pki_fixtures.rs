//! The committed test PKI parses, and each encoding matches the others.

mod common;

use common::pki;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

fn read(name: &str) -> Vec<u8> {
    std::fs::read(pki::path(name)).unwrap_or_else(|e| panic!("read {}: {}", name, e))
}

fn pem_certs(name: &str) -> Vec<Vec<u8>> {
    CertificateDer::pem_slice_iter(&read(name))
        .map(|c| c.unwrap_or_else(|e| panic!("{}: {:?}", name, e)).to_vec())
        .collect()
}

fn pem_key(name: &str) -> Vec<u8> {
    PrivateKeyDer::from_pem_slice(&read(name))
        .unwrap_or_else(|e| panic!("{}: {:?}", name, e))
        .secret_der()
        .to_vec()
}

#[test]
fn fixtures_parse() {
    // Every certificate decodes, and each DER file is its PEM file decoded.
    for name in ["ca", "server", "client", "client-rsa", "client-other"] {
        let pem = pem_certs(&format!("{}.pem", name));
        assert_eq!(pem.len(), 1, "{}.pem holds one certificate", name);
        assert_eq!(pem[0], read(&format!("{}.der", name)), "{}.der matches {}.pem", name, name);
    }
    for name in ["ca-other.pem", "server-other.pem"] {
        assert_eq!(pem_certs(name).len(), 1, "{} holds one certificate", name);
    }

    // The bundles hold both CAs, in PEM and as concatenated DER.
    let bundle = pem_certs("ca-bundle.pem");
    assert_eq!(bundle, vec![pem_certs("ca.pem")[0].clone(), pem_certs("ca-other.pem")[0].clone()]);
    assert_eq!(read("ca-bundle.der"), bundle.concat());

    // Every key encoding loads, and the PEM and DER forms of each are the same key.
    let pairs = [
        ("client.key.pkcs8.pem", "client.key.pkcs8.der", PrivateKeyDer::Pkcs8(read("client.key.pkcs8.der").into())),
        ("client.key.sec1.pem", "client.key.sec1.der", PrivateKeyDer::Sec1(read("client.key.sec1.der").into())),
        ("client-rsa.key.pkcs8.pem", "client-rsa.key.pkcs8.der", PrivateKeyDer::Pkcs8(read("client-rsa.key.pkcs8.der").into())),
        ("client-rsa.key.pkcs1.pem", "client-rsa.key.pkcs1.der", PrivateKeyDer::Pkcs1(read("client-rsa.key.pkcs1.der").into())),
        ("client-other.key.pkcs8.pem", "client-other.key.pkcs8.der", PrivateKeyDer::Pkcs8(read("client-other.key.pkcs8.der").into())),
    ];
    for (pem, der, key) in pairs {
        assert_eq!(pem_key(pem), read(der), "{} matches {}", der, pem);
        rustls::crypto::ring::sign::any_supported_type(&key)
            .unwrap_or_else(|e| panic!("{} does not load: {:?}", der, e));
    }
    for pem in ["server.key.pem", "server-other.key.pem", "ca.key.pem", "ca-other.key.pem"] {
        let key = PrivateKeyDer::from_pem_slice(&read(pem)).unwrap();
        rustls::crypto::ring::sign::any_supported_type(&key)
            .unwrap_or_else(|e| panic!("{} does not load: {:?}", pem, e));
    }

    // The PKCS#8 DER key uses the two-byte length form, and the trailing copy adds a byte.
    let pkcs8 = read("client.key.pkcs8.der");
    assert_eq!(&pkcs8[..3], &[0x30, 0x81, 0x87]);
    let trailing = read("client.key.pkcs8.trailing.der");
    assert_eq!(trailing.len(), pkcs8.len() + 1);
    assert_eq!(&trailing[..pkcs8.len()], &pkcs8[..]);

    // The server certificate and key make a working TLS server configuration.
    let server_certs = CertificateDer::pem_slice_iter(&read("server.pem"))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let server_key = PrivateKeyDer::from_pem_slice(&read("server.key.pem")).unwrap();
    rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(server_certs, server_key)
        .expect("server certificate and key form a ServerConfig");

    assert!(!read("token.txt").is_empty());
}
