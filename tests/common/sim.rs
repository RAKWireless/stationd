//! Pure building blocks shared by the fake backends: the concentrator counter, uplink
//! frames, acknowledgement statuses and GPS time. Nothing here does I/O.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chirpstack_api::{gw, pbjson_types};

/// 1980-01-06T00:00:00Z, the GPS epoch, in Unix seconds.
pub const GPS_EPOCH_UNIX_SECS: u64 = 315_964_800;
/// GPS time runs ahead of UTC by the leap seconds added since 1980: 18 since 2017-01-01.
/// This is the one value to change if a leap second is ever added.
pub const GPS_UTC_LEAP_SECONDS: u64 = 18;

/// A concentrator's free-running 32-bit microsecond counter.
///
/// Real hardware counts microseconds since the radio started and wraps at 2^32 (about
/// 71.6 minutes). Deriving the value from elapsed time, not from a sequence number, is
/// what lets a forwarder compare counter progress against its own clock.
#[derive(Debug, Clone, Copy)]
pub struct CountUs {
    start: u32,
    epoch: Instant,
}

impl CountUs {
    pub fn new(start: u32) -> Self {
        Self::with_epoch(start, Instant::now())
    }

    pub fn with_epoch(start: u32, epoch: Instant) -> Self {
        CountUs { start, epoch }
    }

    pub fn at(&self, now: Instant) -> u32 {
        let elapsed_us = now.saturating_duration_since(self.epoch).as_micros() as u64;
        ((self.start as u64 + elapsed_us) & 0xFFFF_FFFF) as u32
    }

    pub fn now(&self) -> u32 {
        self.at(Instant::now())
    }
}

/// Concentratord's uplink context: the counter, big-endian.
pub fn context_bytes(count_us: u32) -> Vec<u8> {
    count_us.to_be_bytes().to_vec()
}

/// The per-item statuses Concentratord reports for a downlink with `n_items` items.
///
/// Item `i` gets `statuses[i]`, and a list shorter than the items repeats its last entry.
/// Concentratord stops at the first item it accepts, so every item after the first `OK`
/// is `IGNORED`.
pub fn ack_items(statuses: &[gw::TxAckStatus], n_items: usize) -> Vec<gw::DownlinkTxAckItem> {
    let statuses = if statuses.is_empty() {
        &[gw::TxAckStatus::Ok][..]
    } else {
        statuses
    };
    let mut accepted = false;
    (0..n_items)
        .map(|i| {
            let status = if accepted {
                gw::TxAckStatus::Ignored
            } else {
                statuses[i.min(statuses.len() - 1)]
            };
            if status == gw::TxAckStatus::Ok {
                accepted = true;
            }
            gw::DownlinkTxAckItem {
                status: status.into(),
            }
        })
        .collect()
}

/// Parses `"TOO_LATE,OK"` into statuses, by their protobuf names.
pub fn parse_statuses(list: &str) -> anyhow::Result<Vec<gw::TxAckStatus>> {
    let statuses = list
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            gw::TxAckStatus::from_str_name(s)
                .ok_or_else(|| anyhow::anyhow!("unknown TX ack status: {}", s))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    if statuses.is_empty() {
        anyhow::bail!("empty TX ack status list");
    }
    Ok(statuses)
}

/// Parses a per-downlink pattern such as `"OK;TOO_LATE,OK"`: `;` separates downlinks and
/// `,` separates the items (or attempts) of one downlink.
pub fn parse_ack_pattern(pattern: &str) -> anyhow::Result<Vec<Vec<String>>> {
    let downlinks: Vec<Vec<String>> = pattern
        .split(';')
        .map(|d| {
            d.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .collect();
    if downlinks.iter().any(|d| d.is_empty()) {
        anyhow::bail!("empty entry in ack pattern: {:?}", pattern);
    }
    Ok(downlinks)
}

/// GPS time for a UTC instant, as Concentratord puts it in `time_since_gps_epoch`.
pub fn time_since_gps_epoch(utc: SystemTime) -> pbjson_types::Duration {
    let since_unix = utc.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    pbjson_types::Duration {
        seconds: (since_unix.as_secs() + GPS_UTC_LEAP_SECONDS - GPS_EPOCH_UNIX_SECS) as i64,
        nanos: since_unix.subsec_nanos() as i32,
    }
}

/// What a fake backend puts on air for one uplink.
#[derive(Debug, Clone)]
pub struct UplinkSpec {
    pub frequency: u32,
    pub sf: u32,
    pub bw: u32,
    pub phy_payload: Vec<u8>,
}

impl Default for UplinkSpec {
    fn default() -> Self {
        UplinkSpec {
            frequency: 868_100_000,
            sf: 7,
            bw: 125_000,
            phy_payload: unconfirmed_data_up(0x2601_1234, 1, &[0xDE, 0xAD, 0xBE, 0xEF]),
        }
    }
}

/// An unconfirmed data-up frame on FPort 1 with a dummy MIC.
pub fn unconfirmed_data_up(dev_addr: u32, fcnt: u16, frm_payload: &[u8]) -> Vec<u8> {
    let mut phy = Vec::with_capacity(13 + frm_payload.len());
    phy.push(0x40); // MHDR: unconfirmed data up
    phy.extend_from_slice(&dev_addr.to_le_bytes());
    phy.push(0x00); // FCtrl
    phy.extend_from_slice(&fcnt.to_le_bytes());
    phy.push(0x01); // FPort
    phy.extend_from_slice(frm_payload);
    phy.extend_from_slice(&[0x00; 4]); // MIC
    phy
}

/// The Concentratord uplink event for `spec`, stamped with `count_us`.
pub fn uplink_frame(
    spec: &UplinkSpec,
    count_us: u32,
    uplink_id: u32,
    gps_time: Option<SystemTime>,
) -> gw::UplinkFrame {
    gw::UplinkFrame {
        phy_payload: spec.phy_payload.clone(),
        tx_info: Some(gw::UplinkTxInfo {
            frequency: spec.frequency,
            modulation: Some(gw::Modulation {
                parameters: Some(gw::modulation::Parameters::Lora(gw::LoraModulationInfo {
                    bandwidth: spec.bw,
                    spreading_factor: spec.sf,
                    code_rate: gw::CodeRate::Cr45.into(),
                    polarization_inversion: false,
                    ..Default::default()
                })),
            }),
        }),
        rx_info: Some(gw::UplinkRxInfo {
            uplink_id,
            context: context_bytes(count_us),
            time_since_gps_epoch: gps_time.map(time_since_gps_epoch),
            rssi: -60,
            snr: 10.0,
            crc_status: gw::CrcStatus::CrcOk.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}
