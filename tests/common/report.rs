//! Reconciles the downlinks a fake backend acknowledged as sent against the `dntxed`
//! messages the forwarder reported, by the `diid` carried in each frame.

use std::collections::BTreeSet;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// The forwarder told the LNS these were transmitted, but the backend never said so.
    pub dntxed_without_ok: Vec<i64>,
    /// The backend transmitted these, but the forwarder never told the LNS.
    pub ok_without_dntxed: Vec<i64>,
}

pub fn reconcile(acked_ok: &BTreeSet<i64>, dntxed: &BTreeSet<i64>) -> Reconciled {
    Reconciled {
        dntxed_without_ok: dntxed.difference(acked_ok).copied().collect(),
        ok_without_dntxed: acked_ok.difference(dntxed).copied().collect(),
    }
}
