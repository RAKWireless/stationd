//! Tests of the credential store, the set in effect and the failure streak. Every store
//! test works in its own temporary directory, so they run in parallel; `STORE_LOCK`
//! serialises the store operations themselves. The tests show the protocol's states under
//! injected failures, not what a power cut does to a real filesystem.

use std::fs;
use std::path::{Path, PathBuf};

use super::store::{self, Import, Step, Update};
use super::*;
use crate::test_log;

fn fixture(name: &str) -> Vec<u8> {
    fs::read(fixture_path(name)).unwrap()
}

fn fixture_path(name: &str) -> String {
    format!("{}/tests/fixtures/pki/{}", env!("CARGO_MANIFEST_DIR"), name)
}

fn token_line() -> Vec<u8> {
    let token = String::from_utf8(fixture("token.txt")).unwrap();
    format!("Authorization: Bearer {}\r\n", token.trim()).into_bytes()
}

/// Set A: the `ca` client with its SEC1 key.
fn set_a() -> Vec<u8> {
    [fixture("ca.der"), fixture("client.der"), fixture("client.key.sec1.der")].concat()
}

/// The `ca-other` certificate as DER; the fixtures only hold it as PEM.
fn ca_other_der() -> Vec<u8> {
    let (certs, _) = tls::parse_certs(&fixture("ca-other.pem"), "ca-other.pem").unwrap();
    certs[0].to_vec()
}

/// Set B: the `ca-other` client, trusting `ca-other`.
fn set_b() -> Vec<u8> {
    [ca_other_der(), fixture("client-other.der"), fixture("client-other.key.pkcs8.der")].concat()
}

fn token_set() -> Vec<u8> {
    [fixture("ca.der"), blob::ABSENT.to_vec(), token_line()].concat()
}

fn update(blob: &[u8], uri: &str) -> Update {
    Update {
        uri: Some(uri.to_string()),
        cred: Some(blob::split(blob).unwrap()),
    }
}

/// A store directory that doesn't exist yet, so that the store creates it.
fn store_dir(tmp: &tempfile::TempDir) -> PathBuf {
    tmp.path().join("creds")
}

fn conf(dir: &Path) -> Configuration {
    let mut conf = Configuration::default();
    conf.cups.enabled = true;
    conf.cups.credentials_dir = dir.to_string_lossy().into_owned();
    conf.lns.server = "wss://configured:8887".into();
    conf.lns.ca_cert = fixture_path("ca.pem");
    conf.lns.tls_cert = fixture_path("client.pem");
    conf.lns.tls_key = fixture_path("client.key.pkcs8.pem");
    conf
}

fn current_number(dir: &Path) -> Option<u32> {
    store::current(dir, Category::Tc).map(|g| g.number)
}

fn folders(dir: &Path) -> Vec<u32> {
    let mut numbers: Vec<u32> = match fs::read_dir(store::generations_dir(dir, Category::Tc)) {
        Ok(entries) => entries
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .collect(),
        Err(_) => Vec::new(),
    };
    numbers.sort_unstable();
    numbers
}

fn pointer(dir: &Path) -> PathBuf {
    store::pointer_path(dir, Category::Tc)
}

fn tmp_pointer(dir: &Path) -> PathBuf {
    dir.join("tc.current.tmp")
}

/// Commits with the directory sync failing, so that nothing is pruned.
fn commit_keeping_all(dir: &Path, blob: &[u8], uri: &str) -> u32 {
    store::fail_at(Some(Step::SyncDir));
    let g = store::commit(dir, Category::Tc, &update(blob, uri));
    store::fail_at(None);
    g.unwrap().number
}

fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    fn walk(p: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in fs::read_dir(p).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.push((path.clone(), Vec::new()));
                walk(&path, out);
            } else {
                out.push((path.clone(), fs::read(&path).unwrap()));
            }
        }
    }
    walk(dir, &mut out);
    out.sort();
    out
}

#[test]
fn commit_replaces_all_elements() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    let g1 = store::commit(&dir, Category::Tc, &update(&set_a(), "wss://a")).unwrap();
    assert_eq!(g1.number, 1);
    let g2 = store::commit(&dir, Category::Tc, &update(&set_b(), "wss://b")).unwrap();
    assert_eq!(g2.number, 2);

    let set = effective(&conf(&dir), Category::Tc);
    assert_eq!(set.source, Source::Cups);
    assert_eq!(set.generation, Some(2));
    assert_eq!(set.trust.unwrap().bytes, ca_other_der());
    assert_eq!(set.cert.unwrap().bytes, fixture("client-other.der"));
    assert_eq!(set.key.unwrap().bytes, fixture("client-other.key.pkcs8.der"));
    assert_eq!(set.uri, "wss://b");

    // A URI-only update carries the credentials over; a credential-only one the URI.
    store::commit(&dir, Category::Tc, &Update { uri: Some("wss://c".into()), cred: None }).unwrap();
    let set = effective(&conf(&dir), Category::Tc);
    assert_eq!((set.generation, set.uri.as_str()), (Some(3), "wss://c"));
    assert_eq!(set.cert.unwrap().bytes, fixture("client-other.der"));
    store::commit(&dir, Category::Tc, &Update { uri: None, cred: Some(blob::split(&set_a()).unwrap()) }).unwrap();
    let set = effective(&conf(&dir), Category::Tc);
    assert_eq!((set.generation, set.uri.as_str()), (Some(4), "wss://c"));
    assert_eq!(set.cert.unwrap().bytes, fixture("client.der"));
}

#[test]
fn failed_commit_keeps_previous_set() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    store::commit(&dir, Category::Tc, &update(&set_a(), "wss://a")).unwrap();
    let before = snapshot(&dir);

    let mut steps = vec![Step::CreateFolder];
    for i in 0..4 {
        steps.push(Step::WriteElement(i));
        steps.push(Step::SyncElement(i));
    }
    steps.extend([
        Step::SyncFolder,
        Step::SyncGenerations,
        Step::WritePointer,
        Step::SyncPointer,
        Step::Rename,
    ]);
    for step in steps {
        store::fail_at(Some(step));
        let result = store::commit(&dir, Category::Tc, &update(&set_b(), "wss://b"));
        store::fail_at(None);
        assert!(result.is_err(), "{:?}: the commit succeeded", step);
        assert_eq!(current_number(&dir), Some(1), "{:?}", step);
        assert_eq!(snapshot(&dir), before, "{:?}: the store changed", step);
        assert!(!tmp_pointer(&dir).exists(), "{:?}", step);
        let set = effective(&conf(&dir), Category::Tc);
        assert_eq!(set.cert.unwrap().bytes, fixture("client.der"), "{:?}", step);
        assert_eq!(set.uri, "wss://a", "{:?}", step);
    }
}

#[test]
fn failed_dir_sync_after_rename_keeps_new_set() {
    test_log::install();
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    commit_keeping_all(&dir, &set_a(), "wss://1");
    store::commit(&dir, Category::Tc, &update(&set_a(), "wss://2")).unwrap();
    assert_eq!(folders(&dir), vec![1, 2]);

    let n = commit_keeping_all(&dir, &set_b(), "wss://3");
    assert_eq!(n, 3);
    assert_eq!(current_number(&dir), Some(3));
    assert_eq!(effective(&conf(&dir), Category::Tc).uri, "wss://3");
    // Either pointer may survive a power cut, so every folder stays.
    assert_eq!(folders(&dir), vec![1, 2, 3]);
    let warnings = test_log::lines_with(&dir.display().to_string());
    assert!(
        warnings.iter().any(|l| l.starts_with("WARN") && l.contains("previous generation may be current again")),
        "{:?}",
        warnings
    );
}

#[test]
fn failed_prune_keeps_new_set() {
    test_log::install();
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    store::commit(&dir, Category::Tc, &update(&set_a(), "wss://1")).unwrap();
    store::commit(&dir, Category::Tc, &update(&set_a(), "wss://2")).unwrap();
    store::fail_at(Some(Step::Prune));
    let g = store::commit(&dir, Category::Tc, &update(&set_b(), "wss://3"));
    store::fail_at(None);
    assert_eq!(g.unwrap().number, 3);
    assert_eq!(current_number(&dir), Some(3));
    assert_eq!(folders(&dir), vec![1, 2, 3]);
    let gens = store::generations_dir(&dir, Category::Tc).display().to_string();
    assert!(test_log::lines_with(&gens).iter().any(|l| l.starts_with("WARN")));

    // The next commit prunes again.
    store::commit(&dir, Category::Tc, &update(&set_a(), "wss://4")).unwrap();
    assert_eq!(folders(&dir), vec![3, 4]);
}

/// Writes a complete generation folder by hand, as a commit interrupted before its rename
/// leaves it.
fn write_folder(dir: &Path, n: u32, elements: usize) {
    let folder = store::generations_dir(dir, Category::Tc).join(n.to_string());
    fs::create_dir_all(&folder).unwrap();
    for name in store::element_files(Category::Tc).iter().take(elements) {
        fs::write(folder.join(name), b"x").unwrap();
    }
}

#[test]
fn recover_after_crash_before_pointer() {
    for case in ["partial folder", "folder and tmp pointer", "folder alone"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = store_dir(&tmp);
        store::commit(&dir, Category::Tc, &update(&set_a(), "wss://a")).unwrap();
        let committed = snapshot(&dir);
        match case {
            "partial folder" => write_folder(&dir, 2, 1),
            "folder and tmp pointer" => {
                write_folder(&dir, 2, 4);
                fs::write(tmp_pointer(&dir), b"2\n").unwrap();
            }
            _ => write_folder(&dir, 2, 4),
        }
        for _ in 0..2 {
            store::recover(&dir, Category::Tc).unwrap();
            assert_eq!(current_number(&dir), Some(1), "{}", case);
            assert_eq!(snapshot(&dir), committed, "{}", case);
        }
    }
}

#[test]
fn recover_after_crash_after_pointer() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    for uri in ["wss://1", "wss://2", "wss://3"] {
        commit_keeping_all(&dir, &set_a(), uri);
    }
    assert_eq!(folders(&dir), vec![1, 2, 3]);

    // Until the directory is synced, the pointer read may not be the durable one.
    store::fail_at(Some(Step::SyncDir));
    store::recover(&dir, Category::Tc).unwrap();
    store::fail_at(None);
    assert_eq!(folders(&dir), vec![1, 2, 3]);

    store::recover(&dir, Category::Tc).unwrap();
    assert_eq!(current_number(&dir), Some(3));
    assert_eq!(folders(&dir), vec![2, 3]);
    store::recover(&dir, Category::Tc).unwrap();
    assert_eq!(folders(&dir), vec![2, 3]);
}

#[test]
fn recover_leaves_folders_when_pointer_damaged() {
    test_log::install();
    for content in ["garbage\n", "9\n"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = store_dir(&tmp);
        for uri in ["wss://1", "wss://2", "wss://3"] {
            commit_keeping_all(&dir, &set_a(), uri);
        }
        fs::write(pointer(&dir), content).unwrap();
        fs::write(tmp_pointer(&dir), b"4\n").unwrap();
        store::recover(&dir, Category::Tc).unwrap();
        assert!(!tmp_pointer(&dir).exists());
        assert_eq!(folders(&dir), vec![1, 2, 3], "pointer {:?}", content);
        assert_eq!(fs::read_to_string(pointer(&dir)).unwrap(), content);
        let errors = test_log::lines_with(&pointer(&dir).display().to_string());
        assert!(errors.iter().any(|l| l.starts_with("ERROR")), "{:?}", errors);
    }
}

#[test]
fn damaged_pointer_falls_back_to_config() {
    test_log::install();
    for content in ["garbage\n", "7\n", "01\n", ""] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = store_dir(&tmp);
        store::commit(&dir, Category::Tc, &update(&set_a(), "wss://a")).unwrap();
        fs::write(pointer(&dir), content).unwrap();
        let set = effective(&conf(&dir), Category::Tc);
        assert_eq!(set.source, Source::Config, "pointer {:?}", content);
        assert_eq!(set.uri, "wss://configured:8887");
        let errors = test_log::lines_with(&pointer(&dir).display().to_string());
        assert!(errors.iter().any(|l| l.starts_with("ERROR")), "{:?}", errors);
    }
}

#[test]
fn commit_keeps_previous_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    store::commit(&dir, Category::Tc, &update(&set_a(), "wss://a")).unwrap();
    store::commit(&dir, Category::Tc, &update(&set_b(), "wss://b")).unwrap();
    store::commit(&dir, Category::Tc, &update(&set_b(), "wss://c")).unwrap();
    assert_eq!(folders(&dir), vec![2, 3]);
    assert_eq!(store::previous(&dir, Category::Tc).map(|g| g.number), Some(2));
    let set = effective(&conf(&dir), Category::Tc);
    assert_eq!((set.generation, set.previous), (Some(3), Some(2)));
}

#[test]
fn restore_by_pointer() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    store::commit(&dir, Category::Tc, &update(&set_a(), "wss://a")).unwrap();
    store::commit(&dir, Category::Tc, &update(&set_b(), "wss://b")).unwrap();
    // What the documented restore command does.
    fs::write(pointer(&dir), b"1\n").unwrap();
    let set = effective(&conf(&dir), Category::Tc);
    assert_eq!(set.generation, Some(1));
    assert_eq!(set.cert.unwrap().bytes, fixture("client.der"));
    assert_eq!(set.uri, "wss://a");
}

#[cfg(unix)]
#[test]
fn store_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    store::commit(&dir, Category::Tc, &update(&set_a(), "wss://a")).unwrap();
    fs::write(dir.join("cups.cred"), token_set()).unwrap();
    assert_eq!(store::import_legacy(&dir, Category::Cups).unwrap(), Import::Imported);

    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    let mut checked = 0;
    for (path, _) in snapshot(&dir) {
        if path.to_string_lossy().ends_with(".imported") {
            continue; // the operator's own file, renamed
        }
        let expected = if path.is_dir() { 0o700 } else { 0o600 };
        assert_eq!(mode(&path), expected, "{}", path.display());
        checked += 1;
    }
    assert!(checked >= 12, "only {} entries checked", checked);
}

#[test]
fn legacy_blob_is_imported() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("tc.cred"), set_a()).unwrap();
    fs::write(dir.join("tc.uri"), "wss://legacy:8887\n").unwrap();
    fs::write(dir.join("cups.cred"), token_set()).unwrap();

    assert_eq!(store::import_legacy(dir, Category::Tc).unwrap(), Import::Imported);
    assert_eq!(store::import_legacy(dir, Category::Cups).unwrap(), Import::Imported);
    for name in ["tc.cred", "tc.uri", "cups.cred"] {
        assert!(!dir.join(name).exists(), "{}", name);
        assert!(dir.join(format!("{}.imported", name)).exists(), "{}", name);
    }

    let set = effective(&conf(dir), Category::Tc);
    assert_eq!((set.source, set.generation), (Source::Cups, Some(1)));
    assert_eq!(set.cert.as_ref().unwrap().bytes, fixture("client.der"));
    assert_eq!(set.uri, "wss://legacy:8887");
    // The CRC is the legacy blob's, so the server sees the set it delivered.
    assert_eq!(set.crc(), crc32fast::hash(&set_a()));

    let cups = effective(&conf(dir), Category::Cups);
    assert_eq!(cups.mode(), Mode::Token);
    assert_eq!(cups.crc(), crc32fast::hash(&token_set()));

    // Idempotent.
    assert_eq!(store::import_legacy(dir, Category::Tc).unwrap(), Import::Nothing);
}

#[test]
fn legacy_uri_only_is_imported() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("tc.uri"), "wss://legacy:8887").unwrap();
    assert_eq!(store::import_legacy(dir, Category::Tc).unwrap(), Import::Imported);
    let set = effective(&conf(dir), Category::Tc);
    assert_eq!(set.source, Source::Config);
    assert_eq!((set.uri.as_str(), set.uri_source), ("wss://legacy:8887", Source::Cups));
}

#[test]
fn invalid_legacy_blob_is_left_in_place() {
    let garbage_trust = [&[0x30u8, 0x03, 0x01, 0x02, 0x03][..], &blob::ABSENT, &token_line()].concat();
    for (what, bytes) in [("truncated", set_a()[..100].to_vec()), ("unparsable trust", garbage_trust)] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join("tc.cred"), &bytes).unwrap();
        fs::write(dir.join("tc.uri"), "wss://legacy").unwrap();
        assert_eq!(store::import_legacy(dir, Category::Tc).unwrap(), Import::Invalid, "{}", what);
        assert_eq!(fs::read(dir.join("tc.cred")).unwrap(), bytes, "{}", what);
        assert!(dir.join("tc.uri").exists(), "{}", what);
        assert!(!pointer(dir).exists(), "{}", what);
        assert_eq!(effective(&conf(dir), Category::Tc).source, Source::Config);
    }
}

#[test]
fn interrupted_import_finishes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("tc.cred"), set_a()).unwrap();
    // The import's commit happened; its renames did not.
    store::commit(dir, Category::Tc, &Update { uri: None, cred: Some(blob::split(&set_a()).unwrap()) }).unwrap();
    assert_eq!(store::import_legacy(dir, Category::Tc).unwrap(), Import::Finished);
    assert!(dir.join("tc.cred.imported").exists());
    assert_eq!(folders(dir), vec![1]);
}

#[test]
fn import_skipped_when_generation_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    store::commit(dir, Category::Tc, &update(&set_b(), "wss://newer")).unwrap();
    fs::write(dir.join("tc.cred"), set_a()).unwrap();
    fs::write(dir.join("tc.uri"), "wss://legacy").unwrap();
    assert_eq!(store::import_legacy(dir, Category::Tc).unwrap(), Import::Finished);
    let set = effective(&conf(dir), Category::Tc);
    assert_eq!(set.cert.unwrap().bytes, fixture("client-other.der"));
    assert_eq!(set.uri, "wss://newer");
    assert!(dir.join("tc.cred.imported").exists() && dir.join("tc.uri.imported").exists());
}

#[test]
fn import_keeps_legacy_files_when_current_is_damaged() {
    test_log::install();
    for case in ["garbage pointer", "dangling pointer", "no key file", "truncated certificate"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        store::commit(dir, Category::Tc, &update(&set_b(), "wss://newer")).unwrap();
        let folder = store::generations_dir(dir, Category::Tc).join("1");
        match case {
            "garbage pointer" => fs::write(pointer(dir), "garbage\n").unwrap(),
            "dangling pointer" => fs::write(pointer(dir), "5\n").unwrap(),
            "no key file" => fs::remove_file(folder.join("tc.key")).unwrap(),
            _ => {
                let crt = fs::read(folder.join("tc.crt")).unwrap();
                fs::write(folder.join("tc.crt"), &crt[..crt.len() / 2]).unwrap();
            }
        }
        fs::write(dir.join("tc.cred"), set_a()).unwrap();
        fs::write(dir.join("tc.uri"), "wss://legacy").unwrap();
        let before = snapshot(dir);

        assert_eq!(store::import_legacy(dir, Category::Tc).unwrap(), Import::Damaged, "{}", case);
        assert_eq!(snapshot(dir), before, "{}: something was touched", case);
        assert!(!dir.join("tc.cred.imported").exists(), "{}", case);
        let errors = test_log::lines_with(&pointer(dir).display().to_string());
        assert!(errors.iter().any(|l| l.starts_with("ERROR")), "{}: {:?}", case, errors);
    }
}

#[test]
fn cups_set_wins_once_committed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    let conf = conf(&dir);
    let before = effective(&conf, Category::Tc);
    assert_eq!(before.source, Source::Config);
    assert_eq!(before.cert.as_ref().unwrap().bytes, fixture("client.pem"));
    let config_crc = blob::crc_elements([
        Some(&fixture("ca.pem")),
        Some(&fixture("client.pem")),
        Some(&fixture("client.key.pkcs8.pem")),
    ]);
    assert_eq!(before.crc(), config_crc);

    store::commit(&dir, Category::Tc, &update(&set_a(), "wss://a")).unwrap();
    let after = effective(&conf, Category::Tc);
    assert_eq!((after.source, after.generation, after.mode()), (Source::Cups, Some(1), Mode::Mutual));
    assert_eq!(after.crc(), crc32fast::hash(&set_a()));
    assert!(tls::client_config(&after.tls_elements().unwrap(), tls::Fallback::SystemRoots).is_ok());
    // The CUPS category is untouched.
    assert_eq!(effective(&conf, Category::Cups).source, Source::Config);
}

#[test]
fn cups_token_set_is_eligible() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    store::commit(&dir, Category::Tc, &update(&token_set(), "wss://a")).unwrap();
    let set = effective(&conf(&dir), Category::Tc);
    assert_eq!((set.source, set.mode()), (Source::Cups, Mode::Token));
    let token = String::from_utf8(fixture("token.txt")).unwrap();
    assert_eq!(
        set.token_headers().unwrap(),
        vec![("Authorization".to_string(), format!("Bearer {}", token.trim()))]
    );
    // In token mode the key is not a TLS key.
    let elements = set.tls_elements().unwrap();
    assert!(elements.key.is_none() && elements.cert.is_none() && elements.trust.is_some());
    assert_eq!(
        set.summary("trust=der (1 cert), no client certificate"),
        "from CUPS (generation 1): trust=der (1 cert), no client certificate, token; URI from CUPS"
    );
}

#[test]
fn uri_only_generation_keeps_config_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    store::commit(&dir, Category::Tc, &Update { uri: Some("wss://from-cups".into()), cred: None }).unwrap();
    let set = effective(&conf(&dir), Category::Tc);
    assert_eq!(set.source, Source::Config);
    assert_eq!(set.cert.unwrap().bytes, fixture("client.pem"));
    assert_eq!((set.uri.as_str(), set.uri_source), ("wss://from-cups", Source::Cups));
}

#[test]
fn deleting_pointer_returns_to_config() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    store::commit(&dir, Category::Tc, &update(&set_a(), "wss://a")).unwrap();
    fs::remove_file(pointer(&dir)).unwrap();
    let set = effective(&conf(&dir), Category::Tc);
    assert_eq!((set.source, set.uri.as_str()), (Source::Config, "wss://configured:8887"));
    // The folders stay for a later restore.
    store::recover(&dir, Category::Tc).unwrap();
    assert_eq!(folders(&dir), vec![1]);
}

#[test]
fn store_ignored_when_cups_disabled() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    store::commit(&dir, Category::Tc, &update(&set_a(), "wss://a")).unwrap();
    let mut conf = conf(&dir);
    conf.cups.enabled = false;
    let set = effective(&conf, Category::Tc);
    assert_eq!((set.source, set.uri.as_str()), (Source::Config, "wss://configured:8887"));
}

#[test]
fn config_token_header_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let mut conf = conf(tmp.path());
    conf.lns.tls_cert = String::new();
    conf.lns.tls_key = fixture_path("token.txt");
    let set = effective(&conf, Category::Tc);
    assert_eq!(set.mode(), Mode::Token);
    // As 0.4.0 built it: the trimmed file content after "Bearer ".
    let token = String::from_utf8(fixture("token.txt")).unwrap();
    assert_eq!(
        set.token_headers().unwrap(),
        vec![("Authorization".to_string(), format!("Bearer {}", token.trim()))]
    );
}

#[test]
fn missing_file_error_names_file() {
    let tmp = tempfile::tempdir().unwrap();
    let mut conf = conf(tmp.path());
    let missing = tmp.path().join("no-such-ca.pem").display().to_string();
    conf.lns.ca_cert = missing.clone();
    let set = effective(&conf, Category::Tc);
    let err = set.tls_elements().err().expect("a missing trust file is an error").to_string();
    assert!(err.contains(&missing), "{}", err);
    assert!(set.token_headers().is_err());
}

#[test]
fn failure_streak_warns_once() {
    let mut s = FailureStreak::default();
    assert!(!s.failed(1));
    assert!(!s.failed(1));
    assert!(s.failed(1));
    assert!(!s.failed(1));
    assert!(!s.failed(1));
    s.succeeded();
    assert!(!s.failed(1));
    assert!(!s.failed(1));
    assert!(s.failed(1));
    // Another generation starts a new streak.
    assert!(!s.failed(2));
    assert!(!s.failed(2));
    assert!(s.failed(2));
}

#[test]
fn tls_and_auth_failures_count_toward_streak() {
    use std::io;
    use rustls::{AlertDescription, CertificateError};
    use tokio_tungstenite::tungstenite::{self, http};

    let in_io = |e: rustls::Error| io::Error::new(io::ErrorKind::InvalidData, e);
    let http_status = |code: u16| {
        tungstenite::Error::Http(http::Response::builder().status(code).body(None).unwrap())
    };

    let counted: Vec<(&str, anyhow::Error)> = vec![
        ("bare rustls", anyhow::Error::new(rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer))),
        (
            "rustls in io under a context",
            anyhow::Error::new(in_io(rustls::Error::InvalidCertificate(CertificateError::Expired)))
                .context("Router discovery"),
        ),
        (
            "certificate required",
            anyhow::Error::new(in_io(rustls::Error::AlertReceived(AlertDescription::CertificateRequired))),
        ),
        (
            "unknown CA",
            anyhow::Error::new(tungstenite::Error::Io(in_io(rustls::Error::AlertReceived(
                AlertDescription::UnknownCA,
            )))),
        ),
        (
            "tungstenite TLS",
            anyhow::Error::new(tungstenite::Error::Tls(
                rustls::Error::AlertReceived(AlertDescription::BadCertificate).into(),
            )),
        ),
        ("HTTP 401", anyhow::Error::new(http_status(401))),
        ("HTTP 403", anyhow::Error::new(http_status(403))),
        ("load failure", anyhow!("ca.pem: no certificate found").context(LoadFailure(Category::Tc))),
    ];
    for (what, err) in &counted {
        assert!(tls_or_auth_failure(err), "{} was not counted", what);
    }

    let not_counted: Vec<(&str, anyhow::Error)> = vec![
        ("refused", anyhow::Error::new(io::Error::from(io::ErrorKind::ConnectionRefused))),
        ("timed out", anyhow::Error::new(io::Error::from(io::ErrorKind::TimedOut))),
        (
            "DNS",
            anyhow::Error::new(io::Error::other("failed to lookup address information: Name or service not known")),
        ),
        (
            "refused in tungstenite",
            anyhow::Error::new(tungstenite::Error::Io(io::Error::from(io::ErrorKind::ConnectionRefused))),
        ),
        ("HTTP 404", anyhow::Error::new(http_status(404))),
        ("HTTP 500", anyhow::Error::new(http_status(500))),
        ("discovery protocol", anyhow!("Router discovery response missing 'uri' field")),
    ];
    for (what, err) in &not_counted {
        assert!(!tls_or_auth_failure(err), "{} was counted", what);
    }
}

#[test]
fn streak_warning_text() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = store_dir(&tmp);
    let dir_str = dir.display().to_string();
    store::commit(&dir, Category::Tc, &update(&set_a(), "wss://a")).unwrap();
    let first = effective(&conf(&dir), Category::Tc);
    store::commit(&dir, Category::Tc, &update(&set_b(), "wss://b")).unwrap();
    let second = effective(&conf(&dir), Category::Tc);

    let text = streak_warning("LNS connection attempts", &second, &dir_str);
    let pointer = format!("{}/tc.current", dir_str);
    assert!(text.starts_with("3 LNS connection attempts in a row failed at TLS or authentication"), "{}", text);
    assert!(text.contains("CUPS-provided TC set (generation 2)"), "{}", text);
    assert!(text.contains("The set may be the cause."), "{}", text);
    assert!(text.contains(&format!("to restore generation 1: echo 1 > {}.", pointer)), "{}", text);
    assert!(text.contains(&format!("To use the config files: rm {}.", pointer)), "{}", text);
    let server = text.find("correct it there first").expect("the server comes first");
    assert!(server < text.find("echo 1").unwrap(), "{}", text);

    // Without a previous generation there is nothing to restore.
    let text = streak_warning("LNS connection attempts", &first, &dir_str);
    assert!(!text.contains("echo"), "{}", text);
    assert!(text.contains(&format!("Then, to use the config files: rm {}.", pointer)), "{}", text);
}
