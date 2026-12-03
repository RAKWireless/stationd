//! Paths to the committed test PKI in `tests/fixtures/pki/`.

use std::path::PathBuf;

/// Absolute path of a fixture file, whatever directory the test runs from.
pub fn path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pki")
        .join(name)
}

/// The same path as a string, for configuration fields that take one.
pub fn path_str(name: &str) -> String {
    path(name).to_string_lossy().into_owned()
}
