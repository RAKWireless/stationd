use anyhow::Result;
use log::{debug, info};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use crate::config::Configuration;
use crate::credentials::{Category, CredSet, LoadFailure};
use crate::tls;

/// Parsed CUPS update response.
#[derive(Debug, Default)]
pub struct CupsUpdateResponse {
    pub cups_uri: Option<String>,
    pub tc_uri: Option<String>,
    pub cups_cred: Option<Vec<u8>>,
    pub tc_cred: Option<Vec<u8>>,
    pub sig_key_crc: Option<u32>,
    pub signature: Option<Vec<u8>>,
    pub update_data: Option<Vec<u8>>,
}

/// The `update-info` request body. `cups_uri` and `tc_uri` are the URIs in use, which a
/// server compares with the ones it would send.
pub fn update_info_body(
    router: &str,
    cups_uri: &str,
    tc_uri: &str,
    cups_crc: u32,
    tc_crc: u32,
    keys: &[u32],
    package: &str,
) -> serde_json::Value {
    serde_json::json!({
        "router": router,
        "cupsUri": cups_uri,
        "tcUri": tc_uri,
        "cupsCredCrc": cups_crc,
        "tcCredCrc": tc_crc,
        "station": "2.0.6(linux/std)",
        "model": std::env::consts::ARCH,
        "package": package,
        "keys": keys,
    })
}

/// Send CUPS update-info request to the CUPS URI in use, with the CUPS set in use.
pub async fn post_update_info(
    cups: &CredSet,
    router_id6: &str,
    tc_uri: &str,
    cups_cred_crc: u32,
    tc_cred_crc: u32,
    sig_key_crcs: &[u32],
    conf: &Configuration,
) -> Result<Vec<u8>> {
    if cups.uri.is_empty() {
        return Err(anyhow!("No CUPS server URI configured"));
    }
    let url = format!("{}/update-info", cups.uri.trim_end_matches('/'));
    debug!("CUPS POST to {}", url);

    let body = update_info_body(
        router_id6,
        &cups.uri,
        tc_uri,
        cups_cred_crc,
        tc_cred_crc,
        sig_key_crcs,
        &crate::firmware_version(&conf.backend.enabled),
    );

    let client = build_client(cups).map_err(|e| e.context(LoadFailure(Category::Cups)))?;
    let resp = client
        .post(&url)
        .json(&body)
        .send()
        .await?
        .error_for_status()?;

    let bytes = resp.bytes().await?;
    Ok(bytes.to_vec())
}

/// Parse the binary CUPS response.
/// Format (little-endian):
///   1 byte:  cupsUriLen, N bytes: cupsUri
///   1 byte:  tcUriLen,   N bytes: tcUri
///   2 bytes: cupsCredLen, N bytes: cupsCred
///   2 bytes: tcCredLen,   N bytes: tcCred
///   4 bytes: sigLen (if > 0: 4 bytes keyCRC + (sigLen-4) bytes sig)
///   4 bytes: updLen, N bytes: updData
pub fn parse_response(data: &[u8]) -> Result<CupsUpdateResponse> {
    let mut resp = CupsUpdateResponse::default();
    let mut pos = 0;

    if data.len() < 14 {
        // Minimum: 1+1+2+2+4+4 = 14 bytes (all zero-length segments).
        return Err(anyhow!(
            "CUPS response too short: {} bytes (minimum 14)",
            data.len()
        ));
    }

    // CUPS URI (1-byte length prefix).
    let cups_uri_len = data[pos] as usize;
    pos += 1;
    if cups_uri_len > 0 {
        if pos + cups_uri_len > data.len() {
            return Err(anyhow!("CUPS response truncated at cupsUri"));
        }
        resp.cups_uri = Some(String::from_utf8_lossy(&data[pos..pos + cups_uri_len]).to_string());
        pos += cups_uri_len;
    }

    // TC URI (1-byte length prefix).
    let tc_uri_len = data[pos] as usize;
    pos += 1;
    if tc_uri_len > 0 {
        if pos + tc_uri_len > data.len() {
            return Err(anyhow!("CUPS response truncated at tcUri"));
        }
        resp.tc_uri = Some(String::from_utf8_lossy(&data[pos..pos + tc_uri_len]).to_string());
        pos += tc_uri_len;
    }

    // CUPS credentials (2-byte length prefix, little-endian).
    if pos + 2 > data.len() {
        return Err(anyhow!("CUPS response truncated at cupsCredLen"));
    }
    let cups_cred_len = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
    pos += 2;
    if cups_cred_len > 0 {
        if pos + cups_cred_len > data.len() {
            return Err(anyhow!("CUPS response truncated at cupsCred"));
        }
        resp.cups_cred = Some(data[pos..pos + cups_cred_len].to_vec());
        pos += cups_cred_len;
    }

    // TC credentials (2-byte length prefix, little-endian).
    if pos + 2 > data.len() {
        return Err(anyhow!("CUPS response truncated at tcCredLen"));
    }
    let tc_cred_len = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
    pos += 2;
    if tc_cred_len > 0 {
        if pos + tc_cred_len > data.len() {
            return Err(anyhow!("CUPS response truncated at tcCred"));
        }
        resp.tc_cred = Some(data[pos..pos + tc_cred_len].to_vec());
        pos += tc_cred_len;
    }

    // Signature (4-byte length prefix, includes keyCRC).
    if pos + 4 > data.len() {
        return Err(anyhow!("CUPS response truncated at sigLen"));
    }
    let sig_len = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
        as usize;
    pos += 4;
    if sig_len > 0 {
        if sig_len < 4 || pos + sig_len > data.len() {
            return Err(anyhow!("CUPS response truncated at sig"));
        }
        let key_crc =
            u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        resp.sig_key_crc = Some(key_crc);
        pos += 4;
        resp.signature = Some(data[pos..pos + sig_len - 4].to_vec());
        pos += sig_len - 4;
    }

    // Update data (4-byte length prefix).
    if pos + 4 > data.len() {
        return Err(anyhow!("CUPS response truncated at updLen"));
    }
    let upd_len = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
        as usize;
    pos += 4;
    if upd_len > 0 {
        if pos + upd_len > data.len() {
            return Err(anyhow!("CUPS response truncated at updData"));
        }
        resp.update_data = Some(data[pos..pos + upd_len].to_vec());
    }

    Ok(resp)
}

/// A client for the CUPS set in use: its trust file as the only anchor (the bundled roots
/// without one), its client certificate, or its token header.
pub fn build_client(cups: &CredSet) -> Result<reqwest::Client> {
    let headers = cups.token_headers()?;
    let built = tls::client_config(&cups.tls_elements()?, tls::Fallback::BundledRoots)?;
    info!("CUPS credentials {}", cups.summary(&built.summary));

    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        // reqwest accepts only a `rustls::ClientConfig` by value, of the same rustls
        // version it links; anything else fails every request at runtime.
        .use_preconfigured_tls(built.config);

    if !headers.is_empty() {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| anyhow!("token header: invalid header name"))?;
            let value = HeaderValue::from_str(&value).map_err(|_| anyhow!("token header: invalid header value"))?;
            map.insert(name, value);
        }
        builder = builder.default_headers(map);
    }

    Ok(builder.build()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::{self, Category, blob, store};

    fn fixture_path(name: &str) -> String {
        format!("{}/tests/fixtures/pki/{}", env!("CARGO_MANIFEST_DIR"), name)
    }

    fn conf(dir: &std::path::Path) -> Configuration {
        let mut conf = Configuration::default();
        conf.cups.enabled = true;
        conf.cups.credentials_dir = dir.display().to_string();
        conf.cups.server = "https://configured-cups:8443".into();
        conf.lns.server = "wss://configured-lns:8887".into();
        conf
    }

    fn body_uris(conf: &Configuration) -> (String, String) {
        let cups = credentials::effective(conf, Category::Cups);
        let tc = credentials::effective(conf, Category::Tc);
        let body = update_info_body("0016:c001:ff10:a235", &cups.uri, &tc.uri, cups.crc(), tc.crc(), &[], "p");
        (
            body["cupsUri"].as_str().unwrap().to_string(),
            body["tcUri"].as_str().unwrap().to_string(),
        )
    }

    #[test]
    fn update_info_reports_effective_uris() {
        let tmp = tempfile::tempdir().unwrap();
        let conf = conf(tmp.path());
        assert_eq!(
            body_uris(&conf),
            ("https://configured-cups:8443".to_string(), "wss://configured-lns:8887".to_string())
        );
        for (cat, uri) in [(Category::Cups, "https://from-cups:8443"), (Category::Tc, "wss://from-cups:8887")] {
            let update = store::Update { uri: Some(uri.into()), cred: None };
            store::commit(tmp.path(), cat, &update).unwrap();
        }
        assert_eq!(
            body_uris(&conf),
            ("https://from-cups:8443".to_string(), "wss://from-cups:8887".to_string())
        );
        let body = update_info_body("r", "c", "t", 1, 2, &[3, 4], "pkg");
        assert_eq!(body["cupsCredCrc"], 1);
        assert_eq!(body["tcCredCrc"], 2);
        assert_eq!(body["keys"], serde_json::json!([3, 4]));
        assert_eq!(body["package"], "pkg");
    }

    #[test]
    fn cups_client_accepts_built_config() {
        let tmp = tempfile::tempdir().unwrap();
        let mut conf = conf(tmp.path());
        conf.cups.ca_cert = fixture_path("ca.der");
        conf.cups.tls_cert = fixture_path("client.der");
        conf.cups.tls_key = fixture_path("client.key.pkcs8.der");
        assert!(build_client(&credentials::effective(&conf, Category::Cups)).is_ok());

        // No trust file: the bundled roots.
        conf.cups.ca_cert = String::new();
        assert!(build_client(&credentials::effective(&conf, Category::Cups)).is_ok());

        // A CUPS-provided token set.
        let token = std::fs::read_to_string(fixture_path("token.txt")).unwrap();
        let set = [
            std::fs::read(fixture_path("ca.der")).unwrap(),
            blob::ABSENT.to_vec(),
            format!("Authorization: Bearer {}\r\n", token.trim()).into_bytes(),
        ]
        .concat();
        let update = store::Update { uri: None, cred: Some(blob::split(&set).unwrap()) };
        store::commit(tmp.path(), Category::Cups, &update).unwrap();
        assert!(build_client(&credentials::effective(&conf, Category::Cups)).is_ok());
    }

    #[test]
    fn test_parse_empty_response() {
        // 14 zero bytes = no updates.
        let data = vec![0u8; 14];
        let resp = parse_response(&data).unwrap();
        assert!(resp.cups_uri.is_none());
        assert!(resp.tc_uri.is_none());
        assert!(resp.cups_cred.is_none());
        assert!(resp.tc_cred.is_none());
        assert!(resp.signature.is_none());
        assert!(resp.update_data.is_none());
    }

    #[test]
    fn test_parse_response_with_uris() {
        let mut data = Vec::new();
        // CUPS URI: "https://a"
        let cups_uri = b"https://a";
        data.push(cups_uri.len() as u8);
        data.extend_from_slice(cups_uri);
        // TC URI: "wss://b"
        let tc_uri = b"wss://b";
        data.push(tc_uri.len() as u8);
        data.extend_from_slice(tc_uri);
        // No credentials (2+2 bytes).
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(&[0, 0]);
        // No signature (4 bytes).
        data.extend_from_slice(&[0, 0, 0, 0]);
        // No update data (4 bytes).
        data.extend_from_slice(&[0, 0, 0, 0]);

        let resp = parse_response(&data).unwrap();
        assert_eq!(resp.cups_uri.as_deref(), Some("https://a"));
        assert_eq!(resp.tc_uri.as_deref(), Some("wss://b"));
    }
}
