//! Fakes and the in-process harness shared by the integration tests and, through
//! `#[path]`, by the example tools. Engines refer to each other only as `super::<module>`,
//! so they resolve both here and at an example's crate root.

#![allow(dead_code)]

pub mod cups;
pub mod forwarder;
pub mod lns;
pub mod logs;
pub mod msgs;
pub mod pki;
pub mod report;
pub mod sim;
pub mod tls;
pub mod udp_forwarder;

#[cfg(feature = "concentratord")]
pub mod concentratord;

#[allow(unused_imports)]
pub use forwarder::{BackendKind, Harness, Setup};
