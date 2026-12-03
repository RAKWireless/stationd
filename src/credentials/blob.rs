//! The CUPS credential blob: its split into elements, the token header line it may carry,
//! and the CRC a station reports for a set.
//!
//! A blob is the trust certificate, then the client certificate or 4 zero bytes (token
//! mode), then the client key or the token's HTTP header line. Each certificate and key is
//! a DER SEQUENCE that gives its own length, so the blob has no other framing.

use anyhow::{Result, bail};

use crate::tls::der_element_len;

const DER_SEQUENCE: u8 = 0x30;
/// Stands in for a missing element, both in a token-mode blob (the certificate) and in the
/// CRC of a set.
pub const ABSENT: [u8; 4] = [0, 0, 0, 0];

/// A blob split into its elements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Split {
    pub trust: Vec<u8>,
    pub cert: Option<Vec<u8>>,
    pub key: Option<Vec<u8>>,
    /// Bytes after a DER key, which are dropped.
    pub ignored_tail: usize,
}

/// Splits a credential blob the way a Basic Station does.
///
/// Every length is checked against what is left of the blob before anything is taken from
/// it, so a blob that is cut short or has a length this reader can't follow is refused as a
/// whole, and nothing of it is stored. Short-form, `0x81` and `0x82` lengths are read; a
/// reader that took every long form as two bytes would misread a PKCS#8 P-256 key
/// (`30 81 87 …`) and refuse a valid set.
pub fn split(blob: &[u8]) -> Result<Split> {
    let len = blob.len();

    // Trust.
    if blob.first() != Some(&DER_SEQUENCE) {
        bail!("trust at offset 0: not a DER SEQUENCE");
    }
    let tl = match der_element_len(blob) {
        Some(n) => n,
        None => bail!("trust at offset 0: unreadable length or longer than the set"),
    };

    // Client certificate, or the 4-byte marker of token mode. A set that ends right after
    // the trust reads as the marker, and then fails the bounds check below.
    let co = tl;
    let (cert, ko) = match blob.get(co) {
        None | Some(0x00) => (None, co + ABSENT.len()),
        Some(&DER_SEQUENCE) => match der_element_len(&blob[co..]) {
            Some(cl) => (Some(blob[co..co + cl].to_vec()), co + cl),
            None => bail!("cert at offset {}: unreadable length or longer than the set", co),
        },
        Some(_) => bail!("cert at offset {}: not a DER SEQUENCE or the token-mode marker", co),
    };
    if ko > len {
        bail!("key at offset {}: expecting more data (the set is {} bytes)", ko, len);
    }

    // Key: a DER SEQUENCE, nothing, or token text to the end.
    let (key, ignored_tail) = match blob.get(ko) {
        None => (None, 0),
        Some(0x00) => (None, len - ko),
        Some(&DER_SEQUENCE) => match der_element_len(&blob[ko..]) {
            Some(kl) => (Some(blob[ko..ko + kl].to_vec()), len - ko - kl),
            None => bail!("key at offset {}: unreadable length or longer than the set", ko),
        },
        Some(_) => (Some(blob[ko..].to_vec()), 0),
    };

    Ok(Split {
        trust: blob[..tl].to_vec(),
        cert,
        key,
        ignored_tail,
    })
}

/// The HTTP header in a token-mode key: `Name: Value`, with surrounding whitespace and the
/// line end removed.
pub fn token_header(key: &[u8]) -> Option<(String, String)> {
    let line = std::str::from_utf8(key).ok()?.trim();
    let (name, value) = line.split_once(": ")?;
    let (name, value) = (name.trim(), value.trim());
    if name.is_empty() {
        return None;
    }
    Some((name.to_string(), value.to_string()))
}

/// CRC32 chained over trust, certificate and key, with 4 zero bytes for any element that
/// is missing or empty. A Basic Station computes its reported CRCs this way over the files
/// it stores, so a set stored from a blob has the CRC of the blob itself.
pub fn crc_elements(elems: [Option<&[u8]>; 3]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    for elem in elems {
        match elem {
            Some(bytes) if !bytes.is_empty() => hasher.update(bytes),
            _ => hasher.update(&ABSENT),
        }
    }
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let path = format!("{}/tests/fixtures/pki/{}", env!("CARGO_MANIFEST_DIR"), name);
        std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {}", path, e))
    }

    fn blob(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    fn token_line() -> Vec<u8> {
        let token = String::from_utf8(fixture("token.txt")).unwrap();
        format!("Authorization: Bearer {}\r\n", token.trim()).into_bytes()
    }

    #[test]
    fn split_x509_blob() {
        let (trust, cert, key) = (fixture("ca.der"), fixture("client.der"), fixture("client.key.sec1.der"));
        let s = split(&blob(&[&trust, &cert, &key])).unwrap();
        assert_eq!(s.trust, trust);
        assert_eq!(s.cert.as_deref(), Some(cert.as_slice()));
        assert_eq!(s.key.as_deref(), Some(key.as_slice()));
        assert_eq!(s.ignored_tail, 0);
    }

    #[test]
    fn split_token_blob() {
        let (trust, token) = (fixture("ca.der"), token_line());
        let s = split(&blob(&[&trust, &ABSENT, &token])).unwrap();
        assert_eq!(s.trust, trust);
        assert_eq!(s.cert, None);
        assert_eq!(s.key.as_deref(), Some(token.as_slice()));
        assert_eq!(s.ignored_tail, 0);
    }

    #[test]
    fn split_accepts_0x81_length() {
        let key = fixture("client.key.pkcs8.der");
        assert_eq!(&key[..2], &[0x30, 0x81]);
        let (trust, cert) = (fixture("ca.der"), fixture("client.der"));
        let s = split(&blob(&[&trust, &cert, &key])).unwrap();
        assert_eq!(s.key.as_deref(), Some(key.as_slice()));
    }

    #[test]
    fn split_rejects_truncated_blob() {
        let (trust, cert, key) = (fixture("ca.der"), fixture("client.der"), fixture("client.key.sec1.der"));
        let full = blob(&[&trust, &cert, &key]);
        // Cut inside the trust, inside the certificate, and inside the key.
        for cut in [trust.len() - 1, trust.len() + 10, trust.len() + cert.len() + 5] {
            assert!(split(&full[..cut]).is_err(), "a blob cut at {} was accepted", cut);
        }
        // A token-mode marker with nothing after the trust.
        assert!(split(&trust).is_err());
        assert!(split(&blob(&[&trust, &[0, 0]])).is_err());
        assert!(split(&[]).is_err());
    }

    #[test]
    fn split_rejects_unsupported_length_form() {
        let trust = fixture("ca.der");
        let cert = fixture("client.der");
        // A three-byte length form, and the indefinite form, in each position.
        let long83: &[u8] = &[0x30, 0x83, 0x00, 0x00, 0x04, 1, 2, 3, 4];
        let indefinite: &[u8] = &[0x30, 0x80, 1, 2, 0, 0];
        for bad in [long83, indefinite] {
            assert!(split(bad).is_err());
            assert!(split(&blob(&[&trust, bad])).is_err());
            assert!(split(&blob(&[&trust, &cert, bad])).is_err());
        }
    }

    #[test]
    fn split_counts_bytes_after_key() {
        let (trust, cert) = (fixture("ca.der"), fixture("client.der"));
        let key = fixture("client.key.pkcs8.trailing.der");
        let s = split(&blob(&[&trust, &cert, &key])).unwrap();
        assert_eq!(s.key.as_deref(), Some(&key[..key.len() - 1]));
        assert_eq!(s.ignored_tail, 1);
    }

    #[test]
    fn crc_substitutes_zeros_for_missing_cert() {
        let (trust, key) = (fixture("ca.der"), token_line());
        let expected = crc32fast::hash(&blob(&[&trust, &ABSENT, &key]));
        assert_eq!(crc_elements([Some(&trust), None, Some(&key)]), expected);
        assert_eq!(crc_elements([Some(&trust), Some(&[]), Some(&key)]), expected);
        // Every element missing.
        assert_eq!(crc_elements([None, None, None]), crc32fast::hash(&[0u8; 12]));
    }

    #[test]
    fn crc_token_mode_matches_upstream() {
        // Basic Station's rule, worked by hand: CRC32 over trust "\x30\x00", the 4 zero
        // bytes of the missing certificate, and the key "Authorization: Bearer t\r\n".
        // zlib.crc32(b"\x30\x00" + b"\0\0\0\0" + b"Authorization: Bearer t\r\n")
        let trust: &[u8] = &[0x30, 0x00];
        let key: &[u8] = b"Authorization: Bearer t\r\n";
        assert_eq!(crc_elements([Some(trust), None, Some(key)]), 0x638F_A570);
    }

    #[test]
    fn crc_of_split_set_equals_blob_crc() {
        let (trust, cert, key) = (fixture("ca.der"), fixture("client.der"), fixture("client.key.pkcs8.der"));
        let x509 = blob(&[&trust, &cert, &key]);
        let s = split(&x509).unwrap();
        assert_eq!(
            crc_elements([Some(&s.trust), s.cert.as_deref(), s.key.as_deref()]),
            crc32fast::hash(&x509)
        );
        let token = blob(&[&trust, &ABSENT, &token_line()]);
        let s = split(&token).unwrap();
        assert_eq!(
            crc_elements([Some(&s.trust), s.cert.as_deref(), s.key.as_deref()]),
            crc32fast::hash(&token)
        );
    }

    #[test]
    fn cups_token_blob_header_unchanged() {
        // The same blob and the same header as 0.4.0's parser produced.
        let blob = blob(&[&fixture("ca.der"), &ABSENT, b"Authorization: Bearer NNSXS.abc\r\n"]);
        let s = split(&blob).unwrap();
        assert_eq!(
            token_header(s.key.as_deref().unwrap()),
            Some(("Authorization".to_string(), "Bearer NNSXS.abc".to_string()))
        );
        assert_eq!(token_header(b"no separator"), None);
        assert_eq!(token_header(&[0xFF, 0xFE]), None);
    }
}
