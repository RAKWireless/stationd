//! Credential parsing and TLS client configuration, shared by the LNS connection, router
//! discovery and the CUPS client.
//!
//! Certificates and keys may be PEM or DER; the format is told from the content, never
//! from a file name, because a Basic Station provisioned by CUPS stores raw DER under the
//! same names a PEM install uses. Nothing here falls back silently: a file that cannot be
//! parsed is an error naming it, so a bad trust file can't turn into "trust the system
//! roots" without anyone noticing.
//!
//! No error or summary produced here contains credential bytes. Errors from the parsing
//! libraries are reduced to their kind before they are wrapped, since some of them quote
//! the input they choke on.

use std::fmt;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use log::warn;
use rustls::RootCertStore;
use rustls_pki_types::pem::{self, PemObject};
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

/// How an element was encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Pem,
    Der,
}

impl fmt::Display for Encoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Encoding::Pem => "pem",
            Encoding::Der => "der",
        })
    }
}

/// Where the trust anchors come from when no trust file exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    /// The operating system's roots (the LNS, as before).
    SystemRoots,
    /// The roots compiled into the binary (CUPS, as reqwest's own default was).
    BundledRoots,
}

/// One credential element: its bytes and a name for messages (a file path, or a path in
/// the CUPS credential store).
#[derive(Clone, Copy)]
pub struct Elem<'a> {
    pub name: &'a str,
    pub bytes: &'a [u8],
}

/// The elements a TLS client configuration is built from. A key without a certificate is
/// ignored here: in token mode it is not a TLS key.
#[derive(Clone, Copy, Default)]
pub struct Elements<'a> {
    pub trust: Option<Elem<'a>>,
    pub cert: Option<Elem<'a>>,
    pub key: Option<Elem<'a>>,
}

/// A client configuration and a one-line description of what went into it, such as
/// `trust=der (1 cert), cert=der, key=der sec1`.
pub struct Built {
    pub config: rustls::ClientConfig,
    pub summary: String,
}

const DER_SEQUENCE: u8 = 0x30;
const PEM_MARKER: &[u8] = b"-----BEGIN ";

/// Total length (header and content) of the DER element at the start of `data`, if its
/// length is in short, `0x81` or `0x82` form and the element fits in `data`.
///
/// These are the forms a Basic Station reads in a CUPS credential set. Credentials are
/// far below 64 KiB, so a longer form only appears in damaged input.
pub fn der_element_len(data: &[u8]) -> Option<usize> {
    let (header, content) = match *data.get(1)? {
        len if len < 0x80 => (2, len as usize),
        0x81 => (3, *data.get(2)? as usize),
        0x82 => (4, u16::from_be_bytes([*data.get(2)?, *data.get(3)?]) as usize),
        _ => return None,
    };
    let total = header + content;
    (total <= data.len()).then_some(total)
}

/// PEM when the data holds a PEM section header, DER otherwise.
///
/// A PEM file may start with text before its first section, as OpenSSL's PKCS#12 export
/// does with its "Bag Attributes" lines, so the marker is searched for, not expected at
/// the start. Data that already reads as one DER SEQUENCE is DER, whatever bytes it
/// happens to contain.
pub fn detect(data: &[u8]) -> Encoding {
    if data.first() == Some(&DER_SEQUENCE) && der_element_len(data).is_some() {
        return Encoding::Der;
    }
    if data.windows(PEM_MARKER.len()).any(|w| w == PEM_MARKER) {
        Encoding::Pem
    } else {
        Encoding::Der
    }
}

/// A PEM error's kind. Some variants quote the offending line, which may be key material.
fn pem_error_kind(e: &pem::Error) -> &'static str {
    match e {
        pem::Error::MissingSectionEnd { .. } => "a PEM section has no END line",
        pem::Error::IllegalSectionStart { .. } => "a PEM section has a malformed BEGIN line",
        pem::Error::Base64Decode(_) => "a PEM section is not valid base64",
        pem::Error::NoItemsFound => "no PEM section of the expected type",
        _ => "the PEM data could not be read",
    }
}

/// Parses one or more certificates: every `CERTIFICATE` section of a PEM file, or one or
/// more concatenated DER certificates. Zero certificates is an error.
pub fn parse_certs(data: &[u8], what: &str) -> Result<(Vec<CertificateDer<'static>>, Encoding)> {
    let encoding = detect(data);
    let certs = match encoding {
        Encoding::Pem => CertificateDer::pem_slice_iter(data)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| anyhow!("{}: {}", what, pem_error_kind(&e)))?,
        Encoding::Der => {
            let mut certs = Vec::new();
            let mut offset = 0;
            while offset < data.len() {
                let rest = &data[offset..];
                if rest[0] != DER_SEQUENCE {
                    bail!("{}: no DER certificate at offset {}", what, offset);
                }
                let len = der_element_len(rest)
                    .ok_or_else(|| anyhow!("{}: unreadable DER length at offset {}", what, offset))?;
                certs.push(CertificateDer::from(rest[..len].to_vec()));
                offset += len;
            }
            certs
        }
    };
    if certs.is_empty() {
        bail!("{}: no certificate found", what);
    }
    Ok((certs, encoding))
}

/// Parses a private key: PKCS#8, SEC1 or PKCS#1, in PEM or DER.
///
/// A DER key must end exactly where its outer SEQUENCE ends. `PrivateKeyDer::try_from`
/// only looks at the start of the data, and some TLS stacks reject a key buffer with a
/// byte after the structure, so the length is checked here first.
pub fn parse_key(data: &[u8], what: &str) -> Result<(PrivateKeyDer<'static>, Encoding)> {
    let encoding = detect(data);
    let key = match encoding {
        Encoding::Pem => PrivateKeyDer::from_pem_slice(data)
            .map_err(|e| anyhow!("{}: {}", what, pem_error_kind(&e)))?,
        Encoding::Der => {
            if data.first() != Some(&DER_SEQUENCE) {
                bail!("{}: not a PEM or DER private key", what);
            }
            match der_element_len(data) {
                None => bail!("{}: unreadable DER length", what),
                Some(len) if len < data.len() => {
                    bail!("{}: {} bytes after the DER key", what, data.len() - len)
                }
                Some(_) => {}
            }
            PrivateKeyDer::try_from(data.to_vec()).map_err(|e| anyhow!("{}: {}", what, e))?
        }
    };
    Ok((key, encoding))
}

/// `pkcs8`, `sec1` or `pkcs1`, for summaries.
pub fn key_kind(key: &PrivateKeyDer<'_>) -> &'static str {
    match key {
        PrivateKeyDer::Pkcs1(_) => "pkcs1",
        PrivateKeyDer::Sec1(_) => "sec1",
        PrivateKeyDer::Pkcs8(_) => "pkcs8",
        _ => "unknown",
    }
}

/// The trust anchors: exactly `trust` when given, otherwise the fallback roots. Also
/// returns a description for the summary.
///
/// A configured or provisioned trust file is the only anchor, as in Basic Station. Adding
/// it to the system roots instead would let any public CA vouch for a server the operator
/// pinned to a private one.
pub fn root_store(
    trust: Option<&[CertificateDer<'static>]>,
    fallback: Fallback,
) -> Result<(RootCertStore, String)> {
    let mut store = RootCertStore::empty();
    match trust {
        Some(certs) => {
            for (i, cert) in certs.iter().enumerate() {
                store
                    .add(cert.clone())
                    .map_err(|e| anyhow!("trust certificate {} is not a usable anchor: {}", i + 1, e))?;
            }
            let n = store.len();
            Ok((store, format!("{} cert{}", n, if n == 1 { "" } else { "s" })))
        }
        None => match fallback {
            Fallback::SystemRoots => {
                let native = rustls_native_certs::load_native_certs();
                for e in &native.errors {
                    warn!("Loading system root certificates: {}", e);
                }
                let (added, ignored) = store.add_parsable_certificates(native.certs);
                if ignored > 0 {
                    warn!("Ignored {} unusable system root certificates", ignored);
                }
                Ok((store, format!("system roots: {}", added)))
            }
            Fallback::BundledRoots => {
                store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                let n = store.len();
                Ok((store, format!("bundled roots: {}", n)))
            }
        },
    }
}

/// Builds a client configuration on the ring provider. With `client`, the connection
/// presents that certificate and key.
///
/// The provider is named rather than taken from the process default, so the result never
/// depends on which crypto features other crates happened to enable.
pub fn build(
    trust: Option<Vec<CertificateDer<'static>>>,
    client: Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>,
    fallback: Fallback,
) -> Result<(rustls::ClientConfig, String)> {
    let (roots, description) = root_store(trust.as_deref(), fallback)?;
    let builder = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| anyhow!("TLS protocol versions: {}", e))?
    .with_root_certificates(roots);
    let config = match client {
        Some((certs, key)) => builder
            .with_client_auth_cert(certs, key)
            .map_err(|e| anyhow!("client certificate and key rejected: {}", e))?,
        None => builder.with_no_client_auth(),
    };
    Ok((config, description))
}

/// Parses `elems` and builds the client configuration from them.
pub fn client_config(elems: &Elements<'_>, fallback: Fallback) -> Result<Built> {
    let mut summary = Vec::new();

    let trust = match elems.trust {
        Some(e) => {
            let (certs, enc) = parse_certs(e.bytes, e.name)?;
            Some((certs, enc))
        }
        None => None,
    };

    let client = match (elems.cert, elems.key) {
        (Some(cert), Some(key)) => {
            let (certs, cert_enc) = parse_certs(cert.bytes, cert.name)?;
            let (key, key_enc) = parse_key(key.bytes, key.name)?;
            Some((certs, cert_enc, key, key_enc))
        }
        (Some(cert), None) => {
            warn!(
                "{}: client certificate without a key; connecting without a client certificate",
                cert.name
            );
            None
        }
        _ => None,
    };

    let trust_enc = trust.as_ref().map(|(_, enc)| *enc);
    let client_desc = client
        .as_ref()
        .map(|(_, cert_enc, key, key_enc)| format!("cert={}, key={} {}", cert_enc, key_enc, key_kind(key)));

    let (config, roots) = build(
        trust.map(|(certs, _)| certs),
        client.map(|(certs, _, key, _)| (certs, key)),
        fallback,
    )?;

    summary.push(match trust_enc {
        Some(enc) => format!("trust={} ({})", enc, roots),
        None => format!("trust=none ({})", roots),
    });
    summary.push(client_desc.unwrap_or_else(|| "no client certificate".to_string()));

    Ok(Built {
        config,
        summary: summary.join(", "),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let path = format!("{}/tests/fixtures/pki/{}", env!("CARGO_MANIFEST_DIR"), name);
        std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {}", path, e))
    }

    #[test]
    fn loads_pem_bundle() {
        let (certs, enc) = parse_certs(&fixture("ca-bundle.pem"), "ca-bundle.pem").unwrap();
        assert_eq!(enc, Encoding::Pem);
        assert_eq!(certs.len(), 2);
    }

    #[test]
    fn loads_single_der_cert() {
        let der = fixture("ca.der");
        let (certs, enc) = parse_certs(&der, "ca.der").unwrap();
        assert_eq!(enc, Encoding::Der);
        assert_eq!(certs.len(), 1);
        assert_eq!(certs[0].as_ref(), der.as_slice());
    }

    #[test]
    fn loads_concatenated_der_certs() {
        let (certs, enc) = parse_certs(&fixture("ca-bundle.der"), "ca-bundle.der").unwrap();
        assert_eq!(enc, Encoding::Der);
        assert_eq!(certs.len(), 2);
        // The PEM and DER bundles hold the same certificates, in the same order.
        let (pem, _) = parse_certs(&fixture("ca-bundle.pem"), "ca-bundle.pem").unwrap();
        assert_eq!(certs, pem);
    }

    #[test]
    fn loads_der_key_each_format() {
        for (name, kind) in [
            ("client.key.pkcs8.der", "pkcs8"),
            ("client.key.sec1.der", "sec1"),
            ("client-rsa.key.pkcs1.der", "pkcs1"),
            ("client-rsa.key.pkcs8.der", "pkcs8"),
        ] {
            let (key, enc) = parse_key(&fixture(name), name).unwrap_or_else(|e| panic!("{}: {}", name, e));
            assert_eq!(enc, Encoding::Der, "{}", name);
            assert_eq!(key_kind(&key), kind, "{}", name);
        }
    }

    #[test]
    fn loads_pem_key_each_format() {
        for (name, kind) in [
            ("client.key.pkcs8.pem", "pkcs8"),
            ("client.key.sec1.pem", "sec1"),
            ("client-rsa.key.pkcs1.pem", "pkcs1"),
            ("client-rsa.key.pkcs8.pem", "pkcs8"),
        ] {
            let (key, enc) = parse_key(&fixture(name), name).unwrap_or_else(|e| panic!("{}: {}", name, e));
            assert_eq!(enc, Encoding::Pem, "{}", name);
            assert_eq!(key_kind(&key), kind, "{}", name);
        }
    }

    #[test]
    fn der_key_with_trailing_byte_is_rejected() {
        let err = parse_key(&fixture("client.key.pkcs8.trailing.der"), "client.key.pkcs8.trailing.der")
            .unwrap_err()
            .to_string();
        assert!(err.contains("client.key.pkcs8.trailing.der"), "{}", err);
        assert!(err.contains("1 bytes after the DER key"), "{}", err);
    }

    #[test]
    fn ca_file_without_certs_is_error() {
        // A PEM file holding only a key has no CERTIFICATE section.
        let err = parse_certs(&fixture("client.key.pkcs8.pem"), "only-a-key.pem").unwrap_err().to_string();
        assert!(err.contains("only-a-key.pem"), "{}", err);
        // Text without any PEM section or DER structure.
        let err = parse_certs(b"not a certificate\n", "garbage.pem").unwrap_err().to_string();
        assert!(err.contains("garbage.pem"), "{}", err);
    }

    #[test]
    fn malformed_pem_block_is_error() {
        let mut pem = fixture("ca.pem");
        // Drop the END line: the section never ends.
        let text = String::from_utf8(pem.clone()).unwrap();
        let cut = text.find("-----END").unwrap();
        pem.truncate(cut);
        let err = parse_certs(&pem, "ca-truncated.pem").unwrap_err().to_string();
        assert!(err.contains("ca-truncated.pem"), "{}", err);
        assert!(err.contains("no END line"), "{}", err);

        // A bundle whose second section is broken fails as a whole; the first
        // certificate is not used on its own.
        let bundle = String::from_utf8(fixture("ca-bundle.pem")).unwrap();
        let second = bundle.rfind("-----BEGIN CERTIFICATE-----").unwrap();
        let mut broken = bundle.clone();
        broken.insert_str(second + "-----BEGIN CERTIFICATE-----\n".len(), "!!!!\n");
        assert!(parse_certs(broken.as_bytes(), "broken-bundle.pem").is_err());
    }

    #[test]
    fn root_store_is_trust_file_only() {
        let (certs, _) = parse_certs(&fixture("ca.pem"), "ca.pem").unwrap();
        let (store, desc) = root_store(Some(&certs), Fallback::SystemRoots).unwrap();
        assert_eq!(store.len(), 1);
        assert_eq!(desc, "1 cert");

        // A server certificate from another CA does not verify against it.
        use rustls::client::WebPkiServerVerifier;
        use rustls::client::danger::ServerCertVerifier;
        let verifier = WebPkiServerVerifier::builder_with_provider(
            Arc::new(store),
            Arc::new(rustls::crypto::ring::default_provider()),
        )
        .build()
        .unwrap();
        let name = rustls_pki_types::ServerName::try_from("localhost").unwrap();
        let now = rustls_pki_types::UnixTime::now();
        let (ours, _) = parse_certs(&fixture("server.pem"), "server.pem").unwrap();
        let (other, _) = parse_certs(&fixture("server-other.pem"), "server-other.pem").unwrap();
        assert!(verifier.verify_server_cert(&ours[0], &[], &name, &[], now).is_ok());
        assert!(verifier.verify_server_cert(&other[0], &[], &name, &[], now).is_err());
    }

    #[test]
    fn root_store_uses_system_roots_without_trust_file() {
        let native = rustls_native_certs::load_native_certs().certs.len();
        let (store, desc) = root_store(None, Fallback::SystemRoots).unwrap();
        assert!(store.len() <= native);
        assert!(native == 0 || !store.is_empty(), "no system root was usable");
        assert_eq!(desc, format!("system roots: {}", store.len()));

        let (store, desc) = root_store(None, Fallback::BundledRoots).unwrap();
        assert_eq!(store.len(), webpki_roots::TLS_SERVER_ROOTS.len());
        assert_eq!(desc, format!("bundled roots: {}", store.len()));
    }

    #[test]
    fn der_element_len_forms() {
        assert_eq!(der_element_len(&[0x30, 0x02, 0xAA, 0xBB]), Some(4));
        assert_eq!(der_element_len(&[0x30, 0x02, 0xAA, 0xBB, 0xCC]), Some(4));
        let mut long81 = vec![0x30, 0x81, 0x80];
        long81.extend(std::iter::repeat_n(0u8, 0x80));
        assert_eq!(der_element_len(&long81), Some(3 + 0x80));
        let mut long82 = vec![0x30, 0x82, 0x01, 0x00];
        long82.extend(std::iter::repeat_n(0u8, 0x100));
        assert_eq!(der_element_len(&long82), Some(4 + 0x100));
        // Indefinite length and the three-byte form are refused.
        assert_eq!(der_element_len(&[0x30, 0x80, 0x00, 0x00]), None);
        assert_eq!(der_element_len(&[0x30, 0x83, 0x00, 0x00, 0x01, 0x00]), None);
        // Overruns, including a header cut short.
        assert_eq!(der_element_len(&[0x30, 0x05, 0x00]), None);
        assert_eq!(der_element_len(&[0x30, 0x81]), None);
        assert_eq!(der_element_len(&[0x30, 0x82, 0x01]), None);
        assert_eq!(der_element_len(&[0x30]), None);
        // The fixture key uses the 0x81 form.
        let key = fixture("client.key.pkcs8.der");
        assert_eq!(&key[..3], &[0x30, 0x81, 0x87]);
        assert_eq!(der_element_len(&key), Some(key.len()));
    }

    #[test]
    fn detects_pem_after_text_header() {
        let mut data = b"Bag Attributes\n    localKeyID: 01 02 03\nsubject=CN = test\n".to_vec();
        data.extend(fixture("client.pem"));
        assert_eq!(detect(&data), Encoding::Pem);
        let (certs, _) = parse_certs(&data, "with-header.pem").unwrap();
        assert_eq!(certs.len(), 1);
        assert_eq!(detect(&fixture("client.der")), Encoding::Der);
    }

    #[test]
    fn parse_errors_carry_no_key_bytes() {
        // A PEM key with a corrupted body line.
        let pem = String::from_utf8(fixture("client.key.pkcs8.pem")).unwrap();
        let body: Vec<&str> = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        let corrupted = pem.replacen(body[0], &format!("{}!", &body[0][..body[0].len() - 1]), 1);
        let err = parse_key(corrupted.as_bytes(), "bad.key.pem").unwrap_err().to_string();
        assert!(err.contains("bad.key.pem"), "{}", err);
        for line in &body {
            assert!(!err.contains(line), "the error quotes key material: {}", err);
        }
        // A BEGIN line that quotes nothing useful but is malformed.
        let err = parse_key(b"-----BEGIN PRIVATE KEY\nMIGH\n", "bad-begin.pem").unwrap_err().to_string();
        assert!(!err.contains("MIGH"), "{}", err);

        // A truncated DER key.
        let der = fixture("client.key.pkcs8.der");
        let err = parse_key(&der[..der.len() - 10], "short.key.der").unwrap_err().to_string();
        assert!(err.contains("short.key.der"), "{}", err);
        assert!(!err.contains(&hex::encode(&der[20..36])), "{}", err);
        assert!(!err.contains(&format!("{:?}", &der[20..28])), "{}", err);
    }

    #[test]
    fn client_config_summary_names_encodings() {
        let trust = fixture("ca.der");
        let cert = fixture("client.der");
        let key = fixture("client.key.sec1.der");
        let built = client_config(
            &Elements {
                trust: Some(Elem { name: "ca.der", bytes: &trust }),
                cert: Some(Elem { name: "client.der", bytes: &cert }),
                key: Some(Elem { name: "client.key.sec1.der", bytes: &key }),
            },
            Fallback::SystemRoots,
        )
        .unwrap();
        assert_eq!(built.summary, "trust=der (1 cert), cert=der, key=der sec1");

        let built = client_config(&Elements::default(), Fallback::BundledRoots).unwrap();
        assert!(built.summary.starts_with("trust=none (bundled roots: "), "{}", built.summary);
        assert!(built.summary.ends_with("no client certificate"), "{}", built.summary);
    }

    #[test]
    fn mismatched_key_is_rejected() {
        let cert = fixture("client.der");
        let key = fixture("client-other.key.pkcs8.der");
        let result = client_config(
            &Elements {
                trust: None,
                cert: Some(Elem { name: "client.der", bytes: &cert }),
                key: Some(Elem { name: "client-other.key.pkcs8.der", bytes: &key }),
            },
            Fallback::BundledRoots,
        );
        // rustls checks that the key matches the certificate's public key.
        assert!(result.is_err());
    }
}
