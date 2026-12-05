use std::fmt;
use std::ops::RangeInclusive;

use chirpstack_api::gw;
use log::{debug, info, warn};

use super::messages::{RouterConfig, Sx1301Conf};
use crate::backend::{MAX_POWER_DBM, MIN_POWER_DBM};

/// Lowest TX power (dBm) a ChirpStack Gateway Mesh border gateway accepts with the region
/// files it ships: their `mappings.tx_power` table starts at 12 dBm, and
/// `tx_power_to_index()` refuses any power below the table's first entry. A mesh-relayed
/// downlink asking for less would be refused outright, so its power is raised to this.
const MIN_TX_POWER_DBM: i32 = 12;

/// The EIRP, in tenths of dBm, that LoRa Basics Station plans in a region it doesn't know:
/// its builtin 14 dBm.
const UNKNOWN_REGION_DDBM: i32 = 140;

/// The regions LoRa Basics Station's region switch knows (`s2e.c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Region {
    Eu868,
    Il915,
    Kr920,
    As923_1,
    Us915,
    Au915,
}

impl Region {
    /// The region a `router_config` names, as Basic Station matches it, ignoring case.
    /// `EU863`, `US902` and `AS923JP` are its aliases; ChirpStack and The Things Stack send
    /// `EU863` for EU868. Any other name, `AS923` and `IN865` among them, is a region Basic
    /// Station doesn't know.
    fn parse(name: &str) -> Option<Region> {
        const NAMES: [(&str, Region); 9] = [
            ("EU868", Region::Eu868),
            ("EU863", Region::Eu868),
            ("IL915", Region::Il915),
            ("KR920", Region::Kr920),
            ("AS923-1", Region::As923_1),
            ("AS923JP", Region::As923_1),
            ("US915", Region::Us915),
            ("US902", Region::Us915),
            ("AU915", Region::Au915),
        ];
        NAMES
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|&(_, region)| region)
    }

    /// The EIRP Basic Station plans for a downlink in this region, in tenths of dBm: one
    /// value, and for EU868 and IL915 another on one frequency range, both ends included.
    fn planned(self) -> PowerRule {
        let (default_ddbm, range) = match self {
            Region::Eu868 => (160, Some(((869_400_000, 869_650_000), 270))),
            Region::Il915 => (140, Some(((916_200_000, 916_400_000), 200))),
            Region::Kr920 => (230, None),
            Region::As923_1 => (130, None),
            Region::Us915 => (260, None),
            Region::Au915 => (300, None),
        };
        PowerRule { default_ddbm, range }
    }
}

/// The downlink EIRP for a `router_config`, in tenths of dBm: `default_ddbm` everywhere
/// except on `range` (first and last frequency in Hz, both included), which has its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PowerRule {
    default_ddbm: i32,
    range: Option<((u32, u32), i32)>,
}

impl PowerRule {
    fn at(&self, freq_hz: u32) -> i32 {
        match self.range {
            Some(((first, last), ddbm)) if (first..=last).contains(&freq_hz) => ddbm,
            _ => self.default_ddbm,
        }
    }

    /// Every value the rule can give.
    fn values(&self) -> impl Iterator<Item = i32> {
        std::iter::once(self.default_ddbm).chain(self.range.map(|(_, ddbm)| ddbm))
    }
}

/// Tenths of dBm as dBm, with one decimal only when there is a fraction.
fn format_ddbm(ddbm: i32) -> String {
    if ddbm % 10 == 0 {
        (ddbm / 10).to_string()
    } else {
        format!("{:.1}", f64::from(ddbm) / 10.0)
    }
}

/// The whole dBm sent for an EIRP in tenths of dBm: rounded down, so a frame never carries
/// more than the EIRP its duty-cycle band was chosen for, and bounded.
fn bounded_dbm(ddbm: i32) -> i32 {
    ddbm.div_euclid(10).clamp(MIN_POWER_DBM, MAX_POWER_DBM)
}

/// The log line that states a `router_config`'s downlink power, and the warnings it calls
/// for. Logged once per `router_config`.
fn describe_tx_power(state: &RouterConfigState) -> (String, Vec<String>) {
    let rule = state.power_rule();
    let max_eirp = state
        .max_eirp_ddbm
        .map_or_else(|| "absent".to_string(), format_ddbm);
    let mut line = format!(
        "Downlink TX power (EIRP; the backend subtracts its configured antenna gain), \
         region: {}, max_eirp: {}, {} dBm",
        state.region,
        max_eirp,
        format_ddbm(rule.default_ddbm)
    );
    if let Some(((first, last), ddbm)) = rule.range {
        line.push_str(&format!(", {} dBm on {}-{} Hz", format_ddbm(ddbm), first, last));
    }

    let mut warnings = Vec::new();
    if Region::parse(&state.region).is_none() {
        warnings.push(match state.max_eirp_ddbm {
            Some(_) => format!(
                "Unrecognized region: {} - downlinks use max_eirp as their EIRP",
                state.region
            ),
            None => format!(
                "Unrecognized region: {} - downlinks use {} dBm EIRP",
                state.region,
                format_ddbm(UNKNOWN_REGION_DDBM)
            ),
        });
    }
    let lowest = rule.values().min().unwrap_or(rule.default_ddbm);
    if lowest < MIN_TX_POWER_DBM * 10 {
        warnings.push(format!(
            "Planned TX power {} dBm EIRP is below {} dBm: downlinks relayed through Gateway \
             Mesh are raised to {} dBm; downlinks this gateway sends go out at the planned \
             power, which on most boards means their lowest gain-table entry",
            format_ddbm(lowest),
            MIN_TX_POWER_DBM,
            MIN_TX_POWER_DBM
        ));
    }
    if let Some(ddbm) = rule
        .values()
        .find(|&ddbm| !(MIN_POWER_DBM..=MAX_POWER_DBM).contains(&ddbm.div_euclid(10)))
    {
        warnings.push(format!(
            "max_eirp {} dBm is outside {}..{} dBm; downlinks are sent at {} dBm",
            max_eirp,
            MIN_POWER_DBM,
            MAX_POWER_DBM,
            bounded_dbm(ddbm)
        ));
    }

    (line, warnings)
}

/// Parsed and stored router_config state.
#[derive(Debug, Clone)]
pub struct RouterConfigState {
    /// Data rate table from router_config.
    /// Index is DR number, value is (SF, BW_kHz).
    /// SF=0 means FSK. BW=0 means FSK.
    pub drs: Vec<(u32, u32)>,

    /// Network ID filter.
    pub net_ids: Vec<u32>,

    /// JoinEUI filter ranges.
    pub join_eui_ranges: Vec<(u64, u64)>,

    /// Frequency range (min, max) in Hz.
    pub freq_range: (u32, u32),

    /// Region string.
    pub region: String,

    /// The LNS turned the duty-cycle limit off.
    pub nodc: bool,

    /// `max_eirp` in tenths of dBm when the LNS gave it, whatever its value, truncated
    /// toward zero as the C station's integer cast does.
    pub max_eirp_ddbm: Option<i32>,
}

impl RouterConfigState {
    /// Create from a received router_config message.
    pub fn from_router_config(rc: &RouterConfig) -> Self {
        let drs: Vec<(u32, u32)> = rc
            .drs
            .iter()
            .map(|entry| {
                let sf = entry.first().copied().unwrap_or(0) as u32;
                let bw = entry.get(1).copied().unwrap_or(0) as u32;
                (sf, bw)
            })
            .collect();

        let join_eui_ranges: Vec<(u64, u64)> = rc
            .join_eui
            .iter()
            .filter(|range| range.len() == 2)
            .map(|range| (range[0], range[1]))
            .collect();

        let freq_range = if rc.freq_range.len() == 2 {
            (rc.freq_range[0], rc.freq_range[1])
        } else {
            (0, 0)
        };

        let state = RouterConfigState {
            drs,
            net_ids: rc.net_id.clone(),
            join_eui_ranges,
            freq_range,
            region: rc.region.clone(),
            nodc: rc.nodc,
            max_eirp_ddbm: rc.max_eirp.map(|v| (v * 10.0) as i32),
        };

        let (line, warnings) = describe_tx_power(&state);
        info!("{}", line);
        for w in warnings {
            warn!("{}", w);
        }

        state
    }

    /// Whether the region is EU868, under any of the names Basic Station accepts for it.
    pub fn is_eu868(&self) -> bool {
        Region::parse(&self.region) == Some(Region::Eu868)
    }

    /// The downlink EIRP rule as LoRa Basics Station applies it. In a region it knows, the
    /// region's values, each lowered to `max_eirp` when that was given and is lower, 0 and
    /// below included. In a region it doesn't know, 14 dBm, replaced by `max_eirp` whatever
    /// its value, with no frequency range of its own.
    fn power_rule(&self) -> PowerRule {
        match Region::parse(&self.region) {
            Some(region) => {
                let planned = region.planned();
                let lower = |ddbm: i32| self.max_eirp_ddbm.map_or(ddbm, |max| ddbm.min(max));
                PowerRule {
                    default_ddbm: lower(planned.default_ddbm),
                    range: planned.range.map(|(range, ddbm)| (range, lower(ddbm))),
                }
            }
            None => PowerRule {
                default_ddbm: self.max_eirp_ddbm.unwrap_or(UNKNOWN_REGION_DDBM),
                range: None,
            },
        }
    }

    /// The EIRP, in tenths of dBm, of a downlink on `freq_hz`, as Basic Station plans it.
    /// It chooses the frame's duty-cycle band, and the power the frame carries is this
    /// value in whole dBm, so the two can't disagree.
    pub fn planned_eirp_ddbm(&self, freq_hz: u32) -> i32 {
        self.power_rule().at(freq_hz)
    }

    /// The TX power, in dBm, of a downlink on `freq_hz` sent by this gateway: the planned
    /// EIRP rounded down and bounded. The backend subtracts its configured antenna gain.
    pub fn tx_power_dbm(&self, freq_hz: u32) -> i32 {
        bounded_dbm(self.planned_eirp_ddbm(freq_hz))
    }

    /// The TX power, in dBm, of a downlink on `freq_hz` relayed through Gateway Mesh: the
    /// same as for this gateway, raised to the lowest power the border gateway accepts.
    pub fn mesh_tx_power_dbm(&self, freq_hz: u32) -> i32 {
        self.tx_power_dbm(freq_hz).max(MIN_TX_POWER_DBM)
    }

    /// Look up DR index from SF and BW (kHz).
    /// Returns -1 if not found.
    pub fn sf_bw_to_dr(&self, sf: u32, bw_khz: u32) -> i32 {
        for (i, (dr_sf, dr_bw)) in self.drs.iter().enumerate() {
            if *dr_sf == sf && *dr_bw == bw_khz {
                return i as i32;
            }
        }
        -1
    }

    /// Look up DR index for FSK.
    /// Returns -1 if not found.
    pub fn fsk_to_dr(&self) -> i32 {
        for (i, (sf, _bw)) in self.drs.iter().enumerate() {
            if *sf == 0 {
                return i as i32;
            }
        }
        -1
    }

    /// Get SF and BW (Hz) for a DR index.
    pub fn dr_to_sf_bw(&self, dr: i32) -> Option<(u32, u32)> {
        if dr < 0 || dr as usize >= self.drs.len() {
            return None;
        }
        let (sf, bw_khz) = self.drs[dr as usize];
        Some((sf, bw_khz * 1000)) // Convert kHz to Hz
    }
}

/// The only hardware spec a single concentrator runs: one SX1301-style board.
const SINGLE_BOARD_HWSPEC: &str = "sx1301/1";

/// A radio `freq` is 0 or within this range, as the reference station parses it.
const RADIO_FREQ_HZ: RangeInclusive<i64> = 1_000_000..=1_000_000_000;

/// The bands the SX1250 radio calibrates for, bounds excluded. The SX1302 HAL calibrates
/// every radio it starts and fails for a centre outside them, and every board Concentratord
/// supports uses the SX1250. Concentratord picks the centres itself, from the channels.
const SX1250_CALIBRATION_BANDS_HZ: [(u64, u64); 5] = [
    (430_000_000, 440_000_000),
    (470_000_000, 510_000_000),
    (779_000_000, 787_000_000),
    (863_000_000, 870_000_000),
    (902_000_000, 928_000_000),
];

/// Multi-SF channels are always 125 kHz wide.
const MULTI_SF_BANDWIDTH_HZ: u32 = 125_000;

/// The channel bandwidths a radio receives, for LoRa standard and FSK alike.
const LEGAL_BANDWIDTHS_HZ: [i64; 3] = [125_000, 250_000, 500_000];

/// The spreading factors of a LoRa standard channel.
const LORA_STD_SPREAD_FACTORS: RangeInclusive<i64> = 7..=12;

/// The FSK bit rates the SX1302 HAL accepts.
const FSK_DATARATES: RangeInclusive<i64> = 500..=250_000;

/// The FSK bit rate when the LNS gives none: LoRaWAN's FSK rate. The HAL's own default,
/// 64 kbps, would not receive LoRaWAN FSK uplinks.
const DEFAULT_FSK_DATARATE: u32 = 50_000;

/// A channel of one `sx1301_conf` board, named by its JSON key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelKey {
    MultiSf(usize),
    LoraStd,
    Fsk,
}

impl fmt::Display for ChannelKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChannelKey::MultiSf(i) => write!(f, "chan_multiSF_{}", i),
            ChannelKey::LoraStd => f.write_str("chan_Lora_std"),
            ChannelKey::Fsk => f.write_str("chan_FSK"),
        }
    }
}

/// The radio or channel of a board that a fault is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Radio(u8),
    Channel(ChannelKey),
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Place::Radio(n) => write!(f, "radio_{}", n),
            Place::Channel(key) => key.fmt(f),
        }
    }
}

/// What is wrong with a radio or a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalid {
    /// A radio `freq` that is neither 0 nor within 1-1000 MHz.
    RadioFreqOutOfRange(i64),
    /// A channel `radio` other than 0 or 1.
    RadioIndex(i64),
    /// The channel's radio is not in the board.
    RadioMissing(u8),
    /// The channel's radio has `enable: false`.
    RadioDisabled(u8),
    /// The channel's radio has no `freq`, or 0.
    RadioWithoutFreq(u8),
    /// The radio's frequency plus the channel's IF is 0 or less.
    FreqNotPositive(i128),
    /// The radio's frequency plus the channel's IF does not fit in 32 bits.
    FreqTooLarge(i128),
    /// The channel frequency is outside the plan's `freq_range`.
    FreqOutsideRange { freq: u32, min: u32, max: u32 },
    /// The channel does not fit in its radio's receive window; `limit` is the largest
    /// `|IF| + BW/2` that does.
    OutsideRadioWindow { if_freq: i64, bandwidth: u32, limit: u32 },
    /// Concentratord would open a radio for this channel at a centre the SX1250 can't be
    /// calibrated for.
    RadioCentreUncalibrated { freq: u32, centre: u64 },
    /// A given bandwidth other than 125, 250 or 500 kHz.
    IllegalBandwidth(i64),
    /// A given LoRa standard spreading factor outside 7-12.
    IllegalSpreadFactor(i64),
    /// A given FSK bit rate outside 500-250000.
    IllegalDatarate(i64),
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Invalid::RadioFreqOutOfRange(freq) => write!(
                f,
                "freq {} Hz is neither 0 nor within {}-{} Hz",
                freq,
                RADIO_FREQ_HZ.start(),
                RADIO_FREQ_HZ.end()
            ),
            Invalid::RadioIndex(radio) => write!(f, "radio {} is not 0 or 1", radio),
            Invalid::RadioMissing(n) => write!(f, "radio_{} is missing", n),
            Invalid::RadioDisabled(n) => write!(f, "radio_{} is disabled", n),
            Invalid::RadioWithoutFreq(n) => write!(f, "radio_{} has no freq", n),
            Invalid::FreqNotPositive(freq) => write!(f, "frequency {} Hz is not positive", freq),
            Invalid::FreqTooLarge(freq) => {
                write!(f, "frequency {} Hz does not fit in 32 bits", freq)
            }
            Invalid::FreqOutsideRange { freq, min, max } => write!(
                f,
                "frequency {} Hz is outside freq_range [{}, {}]",
                freq, min, max
            ),
            Invalid::OutsideRadioWindow {
                if_freq,
                bandwidth,
                limit,
            } => write!(
                f,
                "IF {} Hz with a {} Hz channel is outside its radio's window: |IF| + BW/2 must be at most {} Hz",
                if_freq, bandwidth, limit
            ),
            Invalid::RadioCentreUncalibrated { freq, centre } => {
                let bands: Vec<String> = SX1250_CALIBRATION_BANDS_HZ
                    .iter()
                    .map(|(low, high)| format!("{}-{}", low / 1_000_000, high / 1_000_000))
                    .collect();
                write!(
                    f,
                    "frequency {} Hz has Concentratord centre a radio at {} Hz, outside the bands the SX1250 calibrates for ({} MHz, bounds excluded)",
                    freq,
                    centre,
                    bands.join(", ")
                )
            }
            Invalid::IllegalBandwidth(bandwidth) => {
                write!(f, "bandwidth {} is not 125000, 250000 or 500000", bandwidth)
            }
            Invalid::IllegalSpreadFactor(sf) => write!(
                f,
                "spread_factor {} is not within {}-{}",
                sf,
                LORA_STD_SPREAD_FACTORS.start(),
                LORA_STD_SPREAD_FACTORS.end()
            ),
            Invalid::IllegalDatarate(datarate) => write!(
                f,
                "datarate {} is not within {}-{}",
                datarate,
                FSK_DATARATES.start(),
                FSK_DATARATES.end()
            ),
        }
    }
}

/// Why a channel plan can't be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouterConfigError {
    /// `sx1301_conf` does not hold exactly one board.
    BoardCount(usize),
    /// A `hwspec` other than `sx1301/1`.
    Hwspec(String),
    /// A radio or channel of a board is invalid.
    Board {
        board: usize,
        place: Place,
        invalid: Invalid,
    },
}

impl fmt::Display for RouterConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RouterConfigError::BoardCount(n) => {
                write!(f, "sx1301_conf has {} boards; exactly one is supported", n)
            }
            RouterConfigError::Hwspec(hwspec) => {
                write!(f, "hwspec {} is not {}", hwspec, SINGLE_BOARD_HWSPEC)
            }
            RouterConfigError::Board {
                board,
                place,
                invalid,
            } => write!(f, "board {}, {}: {}", board, place, invalid),
        }
    }
}

impl std::error::Error for RouterConfigError {}

/// Why a `router_config` was not taken.
#[derive(Debug)]
pub enum Rejection {
    /// The message does not parse as a `router_config`.
    Parse(serde_json::Error),
    /// The channel plan breaks a rule. Nothing was sent to the backend.
    Invalid(RouterConfigError),
    /// The backend did not accept the channel plan.
    ApplyFailed(anyhow::Error),
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rejection::Parse(e) => write!(f, "router_config rejected: cannot parse: {}", e),
            Rejection::Invalid(e) => write!(f, "router_config rejected: {}", e),
            Rejection::ApplyFailed(e) => {
                write!(f, "router_config not applied: backend error: {:#}", e)
            }
        }
    }
}

/// Validates `rc`, has `apply` send the translated plan to the backend, and only then
/// builds the state to install. `apply` is not called for an invalid plan, and no state
/// comes back unless it succeeded.
///
/// Success means the backend accepted the plan, not that the radio runs it: Concentratord
/// answers first and then restarts with the plan. The validation keeps out every plan
/// known to make that restart fail.
pub async fn accept<F, Fut>(rc: &RouterConfig, apply: F) -> Result<RouterConfigState, Rejection>
where
    F: FnOnce(gw::GatewayConfiguration) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let gw_config = to_gateway_configuration(rc).map_err(Rejection::Invalid)?;
    apply(gw_config).await.map_err(Rejection::ApplyFailed)?;
    Ok(RouterConfigState::from_router_config(rc))
}

/// Validates `router_config` and translates its one board into a Concentratord
/// configuration.
///
/// Every value comes from the message, from the zero defaults the reference station also
/// implies (a missing `enable` disables a channel, a missing `if` or `radio` is 0), or,
/// for a missing FSK datarate, from LoRaWAN's FSK rate. A missing LoRa standard bandwidth
/// or spreading factor, or a missing FSK bandwidth, goes to the backend as 0, which the
/// radio HAL replaces with its own default. Only enabled channels are checked, and the
/// first fault found is returned.
pub fn to_gateway_configuration(
    rc: &RouterConfig,
) -> Result<gw::GatewayConfiguration, RouterConfigError> {
    if !rc.hwspec.is_empty() && rc.hwspec != SINGLE_BOARD_HWSPEC {
        return Err(RouterConfigError::Hwspec(rc.hwspec.clone()));
    }
    // A second board would give Concentratord up to 16 multi-SF channels for one
    // concentrator, which has room for eight.
    let [board] = rc.sx1301_conf.as_slice() else {
        return Err(RouterConfigError::BoardCount(rc.sx1301_conf.len()));
    };
    let b = 0;
    check_radio_freq(board, b)?;
    let freq_range = match rc.freq_range.as_slice() {
        [min, max] => Some((*min, *max)),
        _ => None,
    };

    // The channels, and the key of each, in the order Concentratord gets them.
    let mut channels = Vec::new();
    let mut keys = Vec::new();

    let multi_sf_chans = [
        &board.chan_multi_sf_0,
        &board.chan_multi_sf_1,
        &board.chan_multi_sf_2,
        &board.chan_multi_sf_3,
        &board.chan_multi_sf_4,
        &board.chan_multi_sf_5,
        &board.chan_multi_sf_6,
        &board.chan_multi_sf_7,
    ];
    for (i, chan) in multi_sf_chans.iter().enumerate() {
        let Some(ch) = chan else { continue };
        if ch.enable != Some(true) {
            continue;
        }
        let key = ChannelKey::MultiSf(i);
        let radio_freq = channel_radio_freq(board, b, key, ch.radio)?;
        let freq = place_channel(b, key, radio_freq, ch.if_freq, MULTI_SF_BANDWIDTH_HZ, freq_range)?;
        debug!("Board {}, multi-SF channel {}: freq={}", b, i, freq);
        channels.push(lora_channel(freq, MULTI_SF_BANDWIDTH_HZ, vec![7, 8, 9, 10, 11, 12]));
        keys.push(key);
    }

    if let Some(ch) = &board.chan_lora_std
        && ch.enable == Some(true)
    {
        let key = ChannelKey::LoraStd;
        let radio_freq = channel_radio_freq(board, b, key, ch.radio)?;
        let bandwidth = given_bandwidth(b, key, ch.bandwidth)?;
        let sf = match ch.spread_factor {
            None => 0,
            Some(sf) if LORA_STD_SPREAD_FACTORS.contains(&sf) => sf as u32,
            Some(sf) => {
                return Err(invalid(b, Place::Channel(key), Invalid::IllegalSpreadFactor(sf)));
            }
        };
        let freq = place_channel(b, key, radio_freq, ch.if_freq, bandwidth, freq_range)?;
        debug!(
            "Board {}, LoRa std channel: freq={}, bw={}, sf={}",
            b, freq, bandwidth, sf
        );
        channels.push(lora_channel(freq, bandwidth, vec![sf]));
        keys.push(key);
    }

    if let Some(ch) = &board.chan_fsk
        && ch.enable == Some(true)
    {
        let key = ChannelKey::Fsk;
        let radio_freq = channel_radio_freq(board, b, key, ch.radio)?;
        let bandwidth = given_bandwidth(b, key, ch.bandwidth)?;
        let datarate = match ch.datarate {
            None => DEFAULT_FSK_DATARATE,
            Some(dr) if FSK_DATARATES.contains(&dr) => dr as u32,
            Some(dr) => {
                return Err(invalid(b, Place::Channel(key), Invalid::IllegalDatarate(dr)));
            }
        };
        let freq = place_channel(b, key, radio_freq, ch.if_freq, bandwidth, freq_range)?;
        debug!(
            "Board {}, FSK channel: freq={}, bw={}, datarate={}",
            b, freq, bandwidth, datarate
        );
        channels.push(gw::ChannelConfiguration {
            frequency: freq,
            modulation_config: Some(
                gw::channel_configuration::ModulationConfig::FskModulationConfig(
                    gw::FskModulationConfig {
                        bandwidth,
                        bitrate: datarate,
                        ..Default::default()
                    },
                ),
            ),
            ..Default::default()
        });
        keys.push(key);
    }

    check_radio_centres(b, &channels, &keys)?;

    info!(
        "Translated router_config to {} channel configurations",
        channels.len()
    );

    Ok(gw::GatewayConfiguration {
        gateway_id: String::new(),
        gateway_id_legacy: Vec::new(),
        version: "".to_string(),
        channels,
        stats_interval: None,
    })
}

fn invalid(board: usize, place: Place, invalid: Invalid) -> RouterConfigError {
    RouterConfigError::Board {
        board,
        place,
        invalid,
    }
}

fn lora_channel(frequency: u32, bandwidth: u32, spreading_factors: Vec<u32>) -> gw::ChannelConfiguration {
    gw::ChannelConfiguration {
        frequency,
        modulation_config: Some(
            gw::channel_configuration::ModulationConfig::LoraModulationConfig(
                gw::LoraModulationConfig {
                    bandwidth,
                    spreading_factors,
                    ..Default::default()
                },
            ),
        ),
        ..Default::default()
    }
}

/// Every radio the board has, used or not: a `freq` that is given is 0 or within
/// 1-1000 MHz.
fn check_radio_freq(board: &Sx1301Conf, b: usize) -> Result<(), RouterConfigError> {
    for (n, radio) in [(0u8, &board.radio_0), (1u8, &board.radio_1)] {
        if let Some(freq) = radio.as_ref().and_then(|r| r.freq)
            && freq != 0
            && !RADIO_FREQ_HZ.contains(&freq)
        {
            return Err(invalid(b, Place::Radio(n), Invalid::RadioFreqOutOfRange(freq)));
        }
    }
    Ok(())
}

/// The frequency of the radio an enabled channel uses. A missing `radio` is 0.
///
/// A radio without `enable` counts as enabled. The reference station lays the LNS's radio
/// fields over the gateway's own radio setup, so a missing `enable` leaves it to the
/// gateway; here the backend owns that setup. Only `enable: false` rules the radio out.
fn channel_radio_freq(
    board: &Sx1301Conf,
    b: usize,
    key: ChannelKey,
    radio: Option<i64>,
) -> Result<i64, RouterConfigError> {
    let place = Place::Channel(key);
    let (n, conf) = match radio.unwrap_or(0) {
        0 => (0u8, &board.radio_0),
        1 => (1u8, &board.radio_1),
        other => return Err(invalid(b, place, Invalid::RadioIndex(other))),
    };
    let Some(conf) = conf else {
        return Err(invalid(b, place, Invalid::RadioMissing(n)));
    };
    if conf.enable == Some(false) {
        return Err(invalid(b, place, Invalid::RadioDisabled(n)));
    }
    match conf.freq {
        Some(freq) if freq > 0 => Ok(freq),
        _ => Err(invalid(b, place, Invalid::RadioWithoutFreq(n))),
    }
}

/// A given LoRa standard or FSK bandwidth must be legal. A missing one is 0, which the
/// radio HAL reads as "undefined" and replaces with its default.
fn given_bandwidth(b: usize, key: ChannelKey, bandwidth: Option<i64>) -> Result<u32, RouterConfigError> {
    match bandwidth {
        None => Ok(0),
        Some(bw) if LEGAL_BANDWIDTHS_HZ.contains(&bw) => Ok(bw as u32),
        Some(bw) => Err(invalid(b, Place::Channel(key), Invalid::IllegalBandwidth(bw))),
    }
}

/// The channel's frequency, checked against `freq_range` and its radio's window.
fn place_channel(
    b: usize,
    key: ChannelKey,
    radio_freq: i64,
    if_freq: Option<i64>,
    bandwidth: u32,
    freq_range: Option<(u32, u32)>,
) -> Result<u32, RouterConfigError> {
    let (freq, if_freq) = channel_frequency(b, key, radio_freq, if_freq, freq_range)?;
    check_window(b, key, if_freq, bandwidth)?;
    Ok(freq)
}

/// The radio's frequency plus the channel's IF (0 when missing). It must be positive, fit
/// in 32 bits, and lie within `freq_range`, bounds included, when the plan gives one.
/// Returns the frequency and the IF.
fn channel_frequency(
    b: usize,
    key: ChannelKey,
    radio_freq: i64,
    if_freq: Option<i64>,
    freq_range: Option<(u32, u32)>,
) -> Result<(u32, i64), RouterConfigError> {
    let place = Place::Channel(key);
    let if_freq = if_freq.unwrap_or(0);
    // In i128, the sum of two i64 can't overflow.
    let freq = i128::from(radio_freq) + i128::from(if_freq);
    if freq <= 0 {
        return Err(invalid(b, place, Invalid::FreqNotPositive(freq)));
    }
    let Ok(freq) = u32::try_from(freq) else {
        return Err(invalid(b, place, Invalid::FreqTooLarge(freq)));
    };
    if let Some((min, max)) = freq_range
        && !(min..=max).contains(&freq)
    {
        return Err(invalid(b, place, Invalid::FreqOutsideRange { freq, min, max }));
    }
    Ok((freq, if_freq))
}

/// The width of the receive window Concentratord places a radio with, for a channel of
/// this bandwidth. These are the SX1301 radio widths; a missing bandwidth (0) gets the
/// 125 kHz one, as in Concentratord.
fn radio_window_hz(bandwidth: u32) -> u32 {
    match bandwidth {
        500_000 => 1_100_000,
        250_000 => 1_000_000,
        _ => 925_000,
    }
}

/// The whole channel must lie inside its radio's window: `|IF| + BW/2 <= W/2`.
///
/// Concentratord ignores the plan's radio frequencies and works out its own from the
/// channels, after it has acknowledged the plan, and exits when they don't fit on its two
/// radios. It opens a radio only for a channel that no open radio receives, which uses the
/// fewest radios possible. So channels that fit the windows of the plan's own two radios
/// always fit Concentratord's two.
fn check_window(
    b: usize,
    key: ChannelKey,
    if_freq: i64,
    bandwidth: u32,
) -> Result<(), RouterConfigError> {
    let limit = radio_window_hz(bandwidth) / 2;
    if if_freq.unsigned_abs() + u64::from(bandwidth / 2) > u64::from(limit) {
        return Err(invalid(
            b,
            Place::Channel(key),
            Invalid::OutsideRadioWindow {
                if_freq,
                bandwidth,
                limit,
            },
        ));
    }
    Ok(())
}

/// The radio centres Concentratord picks for `channels`, as its allocation does
/// (`get_radio_frequencies` in its `config/helpers.rs`): each channel can be received by
/// any centre from `freq + BW/2 - W/2` to `freq - BW/2 + W/2`; the channels are taken in
/// order of that highest centre, and a channel no open radio receives opens one at its
/// highest centre. Returns each centre with the index of the channel that opened it.
///
/// The window rule makes this two radios at most, which is all Concentratord has.
fn concentratord_radio_centres(channels: &[gw::ChannelConfiguration]) -> Vec<(u64, usize)> {
    // Frequency and bandwidth as Concentratord files a channel: a LoRa channel with
    // several spreading factors is multi-SF, 125 kHz wide on every board it supports.
    let mut placed: Vec<(u64, u64, usize)> = channels
        .iter()
        .enumerate()
        .map(|(i, ch)| {
            let bandwidth = match &ch.modulation_config {
                Some(gw::channel_configuration::ModulationConfig::LoraModulationConfig(l))
                    if l.spreading_factors.len() > 1 =>
                {
                    MULTI_SF_BANDWIDTH_HZ
                }
                Some(gw::channel_configuration::ModulationConfig::LoraModulationConfig(l)) => {
                    l.bandwidth
                }
                Some(gw::channel_configuration::ModulationConfig::FskModulationConfig(f)) => {
                    f.bandwidth
                }
                _ => 0,
            };
            (u64::from(ch.frequency), u64::from(bandwidth), i)
        })
        .collect();
    let half_window = |bandwidth: u64| u64::from(radio_window_hz(bandwidth as u32) / 2);
    // Half the window is never less than half the channel once the window check passed.
    let highest_centre = |freq: u64, bandwidth: u64| freq + (half_window(bandwidth) - bandwidth / 2);
    // Stable, as Concentratord's sort: channels with the same highest centre keep their order.
    placed.sort_by_key(|(freq, bandwidth, _)| highest_centre(*freq, *bandwidth));

    let mut centres: Vec<(u64, usize)> = Vec::new();
    for (freq, bandwidth, i) in placed {
        let received = centres
            .iter()
            .any(|(centre, _)| freq + bandwidth / 2 <= centre + half_window(bandwidth));
        if !received {
            centres.push((highest_centre(freq, bandwidth), i));
        }
    }
    centres
}

/// Every radio centre Concentratord picks must be one the SX1250 can be calibrated for.
/// The HAL calibrates each radio when Concentratord restarts with the plan, after it has
/// acknowledged it, and Concentratord exits when that fails. The fault is reported on the
/// channel whose frequency sets that centre.
fn check_radio_centres(
    b: usize,
    channels: &[gw::ChannelConfiguration],
    keys: &[ChannelKey],
) -> Result<(), RouterConfigError> {
    for (centre, i) in concentratord_radio_centres(channels) {
        let calibrated = SX1250_CALIBRATION_BANDS_HZ
            .iter()
            .any(|(low, high)| *low < centre && centre < *high);
        if !calibrated {
            return Err(invalid(
                b,
                Place::Channel(keys[i]),
                Invalid::RadioCentreUncalibrated {
                    freq: channels[i].frequency,
                    centre,
                },
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Plans as LNSs send them. They are files so that the harness tests can send the same
    // ones over a real connection.
    const EU868: &str = include_str!("../../tests/fixtures/router_config/eu868.json");
    const US915_FSB2: &str = include_str!("../../tests/fixtures/router_config/us915-fsb2.json");

    fn parse(json: &str) -> RouterConfig {
        serde_json::from_str(json).unwrap()
    }

    fn multi_sf(frequency: u32) -> gw::ChannelConfiguration {
        gw::ChannelConfiguration {
            frequency,
            modulation_config: Some(
                gw::channel_configuration::ModulationConfig::LoraModulationConfig(
                    gw::LoraModulationConfig {
                        bandwidth: 125000,
                        spreading_factors: vec![7, 8, 9, 10, 11, 12],
                        ..Default::default()
                    },
                ),
            ),
            ..Default::default()
        }
    }

    fn lora_std(frequency: u32, bandwidth: u32, spreading_factor: u32) -> gw::ChannelConfiguration {
        gw::ChannelConfiguration {
            frequency,
            modulation_config: Some(
                gw::channel_configuration::ModulationConfig::LoraModulationConfig(
                    gw::LoraModulationConfig {
                        bandwidth,
                        spreading_factors: vec![spreading_factor],
                        ..Default::default()
                    },
                ),
            ),
            ..Default::default()
        }
    }

    fn fsk(frequency: u32, bandwidth: u32, bitrate: u32) -> gw::ChannelConfiguration {
        gw::ChannelConfiguration {
            frequency,
            modulation_config: Some(
                gw::channel_configuration::ModulationConfig::FskModulationConfig(
                    gw::FskModulationConfig {
                        bandwidth,
                        bitrate,
                        ..Default::default()
                    },
                ),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn valid_eu868_translation_unchanged() {
        let gc = to_gateway_configuration(&parse(EU868)).unwrap();
        assert_eq!(
            gc.channels,
            vec![
                multi_sf(868_100_000),
                multi_sf(868_300_000),
                multi_sf(868_500_000),
                multi_sf(867_100_000),
                multi_sf(867_300_000),
                multi_sf(867_500_000),
                multi_sf(867_700_000),
                multi_sf(867_900_000),
                lora_std(868_300_000, 250_000, 7),
                fsk(868_800_000, 125_000, 50_000),
            ]
        );
        assert_eq!(gc.version, "");
        assert_eq!(gc.stats_interval, None);
    }

    #[test]
    fn valid_us915_translation_unchanged() {
        let gc = to_gateway_configuration(&parse(US915_FSB2)).unwrap();
        assert_eq!(
            gc.channels,
            vec![
                multi_sf(903_900_000),
                multi_sf(904_100_000),
                multi_sf(904_300_000),
                multi_sf(904_500_000),
                multi_sf(904_700_000),
                multi_sf(904_900_000),
                multi_sf(905_100_000),
                multi_sf(905_300_000),
                lora_std(904_600_000, 500_000, 8),
            ]
        );
    }

    /// Basic Station's EIRP for each region it knows, under every name it accepts, at each
    /// edge of a frequency range with its own value; 14 dBm in a region it doesn't know.
    #[test]
    fn planned_eirp_follows_basic_station_regions() {
        let cases: &[(&str, u32, i32)] = &[
            ("EU868", 867_100_000, 160),
            ("EU868", 869_399_999, 160),
            ("EU868", 869_400_000, 270),
            ("EU868", 869_525_000, 270),
            ("EU868", 869_650_000, 270),
            ("EU868", 869_650_001, 160),
            ("EU863", 869_525_000, 270),
            ("eu868", 869_525_000, 270),
            ("IL915", 916_199_999, 140),
            ("IL915", 916_200_000, 200),
            ("IL915", 916_300_000, 200),
            ("IL915", 916_400_000, 200),
            ("IL915", 916_500_000, 140),
            ("KR920", 922_100_000, 230),
            ("AS923-1", 923_200_000, 130),
            ("AS923JP", 923_200_000, 130),
            ("US915", 923_300_000, 260),
            ("US902", 923_300_000, 260),
            ("AU915", 923_300_000, 300),
            ("AS923", 923_200_000, 140),
            ("IN865", 866_550_000, 140),
            ("", 868_100_000, 140),
        ];
        for &(region, freq, ddbm) in cases {
            let rc = rc_with_max_eirp(region, None);
            assert_eq!(rc.planned_eirp_ddbm(freq), ddbm, "{region:?} at {freq}");
        }
        assert!(rc_with_max_eirp("eu863", None).is_eu868());
        assert!(!rc_with_max_eirp("AS923", None).is_eu868());
    }

    /// In a region Basic Station knows, `max_eirp` only lowers each value, 0 and below
    /// included. In one it doesn't know, it replaces the 14 dBm whatever its value.
    #[test]
    fn max_eirp_lowers_known_regions_and_sets_unknown_ones() {
        let cases: &[(&str, f64, u32, i32)] = &[
            ("EU868", 30.0, 869_525_000, 270),
            ("EU868", 20.0, 867_100_000, 160),
            ("EU868", 20.0, 869_525_000, 200),
            ("EU868", 14.5, 867_100_000, 145),
            ("EU868", 0.0, 869_525_000, 0),
            ("EU868", -3.0, 867_100_000, -30),
            ("IL915", 16.0, 916_300_000, 160),
            ("IL915", 16.0, 916_500_000, 140),
            ("US915", 30.0, 923_300_000, 260),
            ("US915", 21.0, 923_300_000, 210),
            ("AS923", 20.0, 923_200_000, 200),
            ("IN865", 5.0, 866_550_000, 50),
        ];
        for &(region, max_eirp, freq, ddbm) in cases {
            let rc = rc_with_max_eirp(region, Some(max_eirp));
            assert_eq!(rc.planned_eirp_ddbm(freq), ddbm, "{region} with {max_eirp} at {freq}");
        }
    }

    /// The power sent is the planned EIRP rounded down to whole dBm and bounded. A frame
    /// relayed through Gateway Mesh is raised to the border gateway's floor.
    #[test]
    fn tx_power_rounds_down_and_is_bounded() {
        // (region, max_eirp, frequency, power sent directly, power sent through the mesh)
        let cases: &[(&str, Option<f64>, u32, i32, i32)] = &[
            ("EU868", None, 867_100_000, 16, 16),
            ("EU868", None, 869_525_000, 27, 27),
            ("EU868", Some(14.0), 869_525_000, 14, 14),
            ("EU868", Some(14.5), 867_100_000, 14, 14),
            ("EU868", Some(9.5), 869_800_000, 9, 12),
            ("EU868", Some(5.0), 869_525_000, 5, 12),
            ("EU868", Some(0.0), 869_525_000, 0, 12),
            ("EU868", Some(-0.5), 869_525_000, -1, 12),
            ("EU868", Some(-200.0), 867_100_000, MIN_POWER_DBM, 12),
            ("US915", None, 923_300_000, 26, 26),
            ("AU915", None, 923_300_000, 30, 30),
            ("IN865", None, 866_550_000, 14, 14),
            ("IN865", Some(1000.0), 866_550_000, MAX_POWER_DBM, MAX_POWER_DBM),
        ];
        for &(region, max_eirp, freq, direct, mesh) in cases {
            let rc = rc_with_max_eirp(region, max_eirp);
            assert_eq!(rc.tx_power_dbm(freq), direct, "{region} with {max_eirp:?} at {freq}");
            assert_eq!(rc.mesh_tx_power_dbm(freq), mesh, "{region} with {max_eirp:?} at {freq}");
        }
    }

    /// The duty cycle charges a frame to the band of its planned EIRP, and Concentratord,
    /// whose EU868 band table is the same, picks the band of the power the frame carries.
    /// They agree on every band and edge, except on 869.7-870 MHz with a planned EIRP
    /// strictly between 9 and 10 dBm: rounded down to 9, it falls in the entry with no
    /// limit, while stationd counts band Q at 1 %, the stricter of the two.
    #[test]
    fn band_of_power_sent_matches_band_charged() {
        use crate::dutycycle::{band, Band};
        let freqs = [
            863_000_000, 864_999_999, 865_000_000, 867_100_000, 867_999_999, 868_000_000,
            868_100_000, 868_599_999, 868_600_000, 868_700_000, 869_199_999, 869_200_000,
            869_399_999, 869_400_000, 869_525_000, 869_649_999, 869_650_000, 869_700_000,
            869_800_000, 869_999_999, 870_000_000,
        ];
        let max_eirps = std::iter::once(None).chain((-50..=300).map(|t| Some(f64::from(t) / 10.0)));
        let mut exceptions = 0;
        for max_eirp in max_eirps {
            let rc = rc_with_max_eirp("EU868", max_eirp);
            for freq in freqs {
                let planned = rc.planned_eirp_ddbm(freq);
                let sent = band(freq, rc.tx_power_dbm(freq) * 10);
                if (869_700_000..870_000_000).contains(&freq) && (91..=99).contains(&planned) {
                    assert_eq!(band(freq, planned), Some(Band::Q), "{max_eirp:?} at {freq}");
                    assert_eq!(sent, Some(Band::QLow), "{max_eirp:?} at {freq}");
                    exceptions += 1;
                } else {
                    assert_eq!(band(freq, planned), sent, "{max_eirp:?} at {freq}");
                }
            }
        }
        assert!(exceptions > 0, "the 9-10 dBm case was exercised");
    }

    /// Concentratord subtracts its antenna gain from the power in `i8` arithmetic, which
    /// wraps in release builds. Within the bounds it can't wrap for any plausible gain.
    #[test]
    fn bounded_power_minus_antenna_gain_fits_i8() {
        for gain in -20..=30 {
            for power in [MIN_POWER_DBM, MAX_POWER_DBM] {
                assert!(i8::try_from(power - gain).is_ok(), "{power} - {gain}");
            }
        }
    }

    #[test]
    fn tx_power_log_line_and_warnings() {
        const PREFIX: &str = "Downlink TX power (EIRP; the backend subtracts its configured antenna gain), ";
        let below_12 = |lowest: &str| {
            format!(
                "Planned TX power {lowest} dBm EIRP is below 12 dBm: downlinks relayed through \
                 Gateway Mesh are raised to 12 dBm; downlinks this gateway sends go out at the \
                 planned power, which on most boards means their lowest gain-table entry"
            )
        };

        let (line, warnings) = describe_tx_power(&rc_with_max_eirp("EU863", None));
        assert_eq!(
            line,
            format!("{PREFIX}region: EU863, max_eirp: absent, 16 dBm, 27 dBm on 869400000-869650000 Hz")
        );
        assert!(warnings.is_empty(), "{warnings:?}");

        let (line, warnings) = describe_tx_power(&rc_with_max_eirp("US915", Some(14.5)));
        assert_eq!(line, format!("{PREFIX}region: US915, max_eirp: 14.5, 14.5 dBm"));
        assert!(warnings.is_empty(), "{warnings:?}");

        let (line, warnings) = describe_tx_power(&rc_with_max_eirp("EU868", Some(5.0)));
        assert_eq!(
            line,
            format!("{PREFIX}region: EU868, max_eirp: 5, 5 dBm, 5 dBm on 869400000-869650000 Hz")
        );
        assert_eq!(warnings, vec![below_12("5")]);

        let (line, warnings) = describe_tx_power(&rc_with_max_eirp("IN865", None));
        assert_eq!(line, format!("{PREFIX}region: IN865, max_eirp: absent, 14 dBm"));
        assert_eq!(warnings, vec!["Unrecognized region: IN865 - downlinks use 14 dBm EIRP".to_string()]);

        let (_, warnings) = describe_tx_power(&rc_with_max_eirp("IN865", Some(1000.0)));
        assert_eq!(
            warnings,
            vec![
                "Unrecognized region: IN865 - downlinks use max_eirp as their EIRP".to_string(),
                "max_eirp 1000 dBm is outside -30..50 dBm; downlinks are sent at 50 dBm".to_string(),
            ]
        );

        let (_, warnings) = describe_tx_power(&rc_with_max_eirp("EU868", Some(-200.0)));
        assert_eq!(
            warnings,
            vec![
                below_12("-200"),
                "max_eirp -200 dBm is outside -30..50 dBm; downlinks are sent at -30 dBm".to_string(),
            ]
        );
    }

    fn rc_with_max_eirp(region: &str, max_eirp: Option<f64>) -> RouterConfigState {
        let mut v = serde_json::json!({ "msgtype": "router_config", "region": region });
        if let Some(m) = max_eirp {
            v["max_eirp"] = serde_json::json!(m);
        }
        RouterConfigState::from_router_config(&serde_json::from_value(v).unwrap())
    }

    /// The EIRP that chooses a direct-path frame's duty-cycle band, as the C station
    /// plans it, and the band it gives.
    #[test]
    fn planned_eirp_direct_path_cases() {
        use crate::dutycycle::{band, Band};
        let cases: &[(Option<f64>, u32, i32, Option<Band>)] = &[
            (None, 869_525_000, 270, Some(Band::P)),
            (None, 869_400_000, 270, Some(Band::P)),
            (None, 869_650_000, 270, None),
            (None, 869_800_000, 160, Some(Band::Q)),
            (Some(9.0), 869_800_000, 90, Some(Band::QLow)),
            (Some(0.0), 869_800_000, 0, Some(Band::QLow)),
            (Some(14.0), 867_100_000, 140, Some(Band::L)),
            (Some(30.0), 869_525_000, 270, Some(Band::P)),
            (None, 867_100_000, 160, Some(Band::L)),
        ];
        for &(max_eirp, freq, eirp, expected) in cases {
            let rc = rc_with_max_eirp("EU868", max_eirp);
            assert_eq!(rc.planned_eirp_ddbm(freq), eirp, "{:?} at {}", max_eirp, freq);
            assert_eq!(band(freq, eirp), expected, "{:?} at {}", max_eirp, freq);
        }
        assert!(rc_with_max_eirp("EU863", None).is_eu868());
        assert!(!rc_with_max_eirp("US915", None).is_eu868());
    }

    #[test]
    fn max_eirp_truncates_like_the_c_station() {
        assert_eq!(rc_with_max_eirp("EU868", Some(14.59)).max_eirp_ddbm, Some(145));
        assert_eq!(rc_with_max_eirp("EU868", Some(-0.55)).max_eirp_ddbm, Some(-5));
    }

    #[test]
    fn explicit_zero_max_eirp_is_kept() {
        let zero = rc_with_max_eirp("EU868", Some(0.0));
        assert_eq!(zero.max_eirp_ddbm, Some(0));
        assert_eq!(zero.planned_eirp_ddbm(869_800_000), 0);
        let absent = rc_with_max_eirp("EU868", None);
        assert_eq!(absent.max_eirp_ddbm, None);
        assert_eq!(absent.planned_eirp_ddbm(869_800_000), 160);
        let null: RouterConfigState = RouterConfigState::from_router_config(
            &serde_json::from_str(r#"{"msgtype":"router_config","region":"EU868","max_eirp":null}"#).unwrap(),
        );
        assert_eq!(null.max_eirp_ddbm, None);
    }

    // -- Validation --

    const CHIRPSTACK_EU868: &str =
        include_str!("../../tests/fixtures/router_config/chirpstack-eu868.json");

    use serde_json::{Value, json};

    fn eu868_value() -> Value {
        serde_json::from_str(EU868).unwrap()
    }

    fn from_value(v: Value) -> RouterConfig {
        serde_json::from_value(v).unwrap()
    }

    /// Sets the field at `path`, a JSON pointer, adding it if it is missing.
    fn set(v: &mut Value, path: &str, value: Value) {
        let (parent, key) = path.rsplit_once('/').unwrap();
        v.pointer_mut(parent)
            .and_then(Value::as_object_mut)
            .unwrap_or_else(|| panic!("no object at {}", parent))
            .insert(key.to_string(), value);
    }

    fn remove(v: &mut Value, path: &str) {
        let (parent, key) = path.rsplit_once('/').unwrap();
        v.pointer_mut(parent)
            .and_then(Value::as_object_mut)
            .unwrap_or_else(|| panic!("no object at {}", parent))
            .remove(key)
            .unwrap_or_else(|| panic!("no {}", path));
    }

    fn eu868_with(path: &str, value: Value) -> RouterConfig {
        let mut v = eu868_value();
        set(&mut v, path, value);
        from_value(v)
    }

    fn eu868_without(path: &str) -> RouterConfig {
        let mut v = eu868_value();
        remove(&mut v, path);
        from_value(v)
    }

    const BOARD: &str = "/sx1301_conf/0";

    fn board(field: &str) -> String {
        format!("{}/{}", BOARD, field)
    }

    /// The channels of the EU868 fixture that use radio 1.
    const RADIO_1_CHANNELS: [&str; 5] = [
        "chan_multiSF_0",
        "chan_multiSF_1",
        "chan_multiSF_2",
        "chan_Lora_std",
        "chan_FSK",
    ];

    const ALL_CHANNELS: [&str; 10] = [
        "chan_multiSF_0",
        "chan_multiSF_1",
        "chan_multiSF_2",
        "chan_multiSF_3",
        "chan_multiSF_4",
        "chan_multiSF_5",
        "chan_multiSF_6",
        "chan_multiSF_7",
        "chan_Lora_std",
        "chan_FSK",
    ];

    fn rejection(rc: &RouterConfig) -> String {
        to_gateway_configuration(rc).unwrap_err().to_string()
    }

    fn eu868_channels() -> Vec<gw::ChannelConfiguration> {
        to_gateway_configuration(&parse(EU868)).unwrap().channels
    }

    #[test]
    fn no_board_is_rejected() {
        let rc = eu868_with("/sx1301_conf", json!([]));
        assert_eq!(
            rejection(&rc),
            "sx1301_conf has 0 boards; exactly one is supported"
        );
    }

    #[test]
    fn second_board_is_rejected() {
        let mut v = eu868_value();
        let board = v.pointer(BOARD).unwrap().clone();
        set(&mut v, "/sx1301_conf", json!([board.clone(), board]));
        set(&mut v, "/hwspec", json!("sx1301/2"));
        assert_eq!(rejection(&from_value(v.clone())), "hwspec sx1301/2 is not sx1301/1");
        set(&mut v, "/hwspec", json!("sx1301/1"));
        assert_eq!(
            rejection(&from_value(v)),
            "sx1301_conf has 2 boards; exactly one is supported"
        );
    }

    #[test]
    fn other_hwspec_is_rejected() {
        let rc = eu868_with("/hwspec", json!("sx1301/2"));
        assert_eq!(rejection(&rc), "hwspec sx1301/2 is not sx1301/1");
    }

    #[test]
    fn absent_hwspec_is_accepted() {
        let gc = to_gateway_configuration(&eu868_without("/hwspec")).unwrap();
        assert_eq!(gc.channels, eu868_channels());
    }

    /// The EU868 fixture with nothing on radio 1, and radio 1 set to `radio_1`.
    fn eu868_radio_1_unused(radio_1: Value) -> RouterConfig {
        let mut v = eu868_value();
        for chan in RADIO_1_CHANNELS {
            set(&mut v, &board(chan), json!({ "enable": false }));
        }
        set(&mut v, &board("radio_1"), radio_1);
        from_value(v)
    }

    #[test]
    fn radio_freq_out_of_range_is_rejected() {
        for freq in [999_999i64, 1_000_000_001, -5] {
            let expected = format!(
                "board 0, radio_1: freq {} Hz is neither 0 nor within 1000000-1000000000 Hz",
                freq
            );
            let rc = eu868_with(&board("radio_1/freq"), json!(freq));
            assert_eq!(rejection(&rc), expected);
            // Checked on every radio, also one that is disabled and unused.
            let rc = eu868_radio_1_unused(json!({ "enable": false, "freq": freq }));
            assert_eq!(rejection(&rc), expected);
        }
        for freq in [1_000_000i64, 1_000_000_000] {
            let rc = eu868_radio_1_unused(json!({ "enable": true, "freq": freq }));
            to_gateway_configuration(&rc).unwrap();
        }
    }

    #[test]
    fn radio_index_out_of_range_is_rejected() {
        for chan in ["chan_multiSF_3", "chan_Lora_std", "chan_FSK"] {
            for radio in [2i64, 255, 300, -1] {
                let rc = eu868_with(&board(&format!("{}/radio", chan)), json!(radio));
                assert_eq!(
                    rejection(&rc),
                    format!("board 0, {}: radio {} is not 0 or 1", chan, radio)
                );
            }
        }
    }

    #[test]
    fn missing_radio_is_rejected() {
        let rc = eu868_without(&board("radio_1"));
        assert_eq!(rejection(&rc), "board 0, chan_multiSF_0: radio_1 is missing");
    }

    #[test]
    fn disabled_radio_is_rejected() {
        let rc = eu868_with(&board("radio_1/enable"), json!(false));
        assert_eq!(rejection(&rc), "board 0, chan_multiSF_0: radio_1 is disabled");
    }

    #[test]
    fn radio_without_freq_is_rejected() {
        let expected = "board 0, chan_multiSF_0: radio_1 has no freq";
        assert_eq!(rejection(&eu868_without(&board("radio_1/freq"))), expected);
        assert_eq!(rejection(&eu868_with(&board("radio_1/freq"), json!(0))), expected);
    }

    #[test]
    fn radio_without_enable_is_used() {
        let gc = to_gateway_configuration(&eu868_without(&board("radio_1/enable"))).unwrap();
        assert_eq!(gc.channels, eu868_channels());
    }

    #[test]
    fn disabled_radio_without_channels_is_accepted() {
        let mut v = eu868_value();
        set(&mut v, &board("radio_1/enable"), json!(false));
        for chan in RADIO_1_CHANNELS {
            set(&mut v, &board(&format!("{}/radio", chan)), json!(0));
        }
        let gc = to_gateway_configuration(&from_value(v)).unwrap();
        assert_eq!(gc.channels.len(), 10);
        assert_eq!(gc.channels[0].frequency, 867_100_000);
    }

    #[test]
    fn channel_outside_freq_range_is_rejected() {
        let rc = eu868_with("/freq_range", json!([863_000_000, 867_000_000]));
        assert_eq!(
            rejection(&rc),
            "board 0, chan_multiSF_0: frequency 868100000 Hz is outside freq_range [863000000, 867000000]"
        );
    }

    #[test]
    fn negative_channel_freq_is_rejected() {
        let mut v = eu868_value();
        remove(&mut v, "/freq_range");
        set(&mut v, &board("radio_0/freq"), json!(1_000_000));
        set(&mut v, &board("chan_multiSF_3/if"), json!(-2_000_000));
        assert_eq!(
            rejection(&from_value(v)),
            "board 0, chan_multiSF_3: frequency -1000000 Hz is not positive"
        );
    }

    #[test]
    fn channel_freq_overflow_is_rejected() {
        let rc = eu868_with(&board("chan_multiSF_3/if"), json!(5_000_000_000i64));
        assert_eq!(
            rejection(&rc),
            "board 0, chan_multiSF_3: frequency 5867500000 Hz does not fit in 32 bits"
        );
        let rc = eu868_with(&board("chan_multiSF_3/if"), json!(i64::MAX));
        assert_eq!(
            rejection(&rc),
            "board 0, chan_multiSF_3: frequency 9223372037722275807 Hz does not fit in 32 bits"
        );
    }

    #[test]
    fn freq_range_bounds_are_inclusive() {
        // The lowest and the highest channel of the plan sit on the bounds.
        let rc = eu868_with("/freq_range", json!([867_100_000, 868_800_000]));
        assert_eq!(to_gateway_configuration(&rc).unwrap().channels, eu868_channels());
    }

    #[test]
    fn missing_freq_range_accepts_any_positive_freq() {
        let mut v = eu868_value();
        remove(&mut v, "/freq_range");
        set(&mut v, &board("radio_0/freq"), json!(433_175_000));
        let gc = to_gateway_configuration(&from_value(v)).unwrap();
        assert_eq!(gc.channels[3].frequency, 432_775_000);
    }

    #[test]
    fn channel_outside_radio_window_is_rejected() {
        for (chan, if_freq) in [("chan_multiSF_3", -400_001i64), ("chan_multiSF_7", 400_001)] {
            let rc = eu868_with(&board(&format!("{}/if", chan)), json!(if_freq));
            assert_eq!(
                rejection(&rc),
                format!(
                    "board 0, {}: IF {} Hz with a 125000 Hz channel is outside its radio's window: |IF| + BW/2 must be at most 462500 Hz",
                    chan, if_freq
                )
            );
        }

        let rc = eu868_with(&board("chan_Lora_std/if"), json!(375_001));
        assert_eq!(
            rejection(&rc),
            "board 0, chan_Lora_std: IF 375001 Hz with a 250000 Hz channel is outside its radio's window: |IF| + BW/2 must be at most 500000 Hz"
        );

        let mut v = eu868_value();
        set(&mut v, &board("chan_Lora_std/bandwidth"), json!(500_000));
        set(&mut v, &board("chan_Lora_std/if"), json!(300_001));
        assert_eq!(
            rejection(&from_value(v)),
            "board 0, chan_Lora_std: IF 300001 Hz with a 500000 Hz channel is outside its radio's window: |IF| + BW/2 must be at most 550000 Hz"
        );

        let mut v = eu868_value();
        remove(&mut v, &board("chan_FSK/bandwidth"));
        set(&mut v, &board("chan_FSK/if"), json!(462_501));
        assert_eq!(
            rejection(&from_value(v)),
            "board 0, chan_FSK: IF 462501 Hz with a 0 Hz channel is outside its radio's window: |IF| + BW/2 must be at most 462500 Hz"
        );
    }

    #[test]
    fn radio_window_bounds_are_inclusive() {
        let mut v = eu868_value();
        set(&mut v, &board("chan_multiSF_3/if"), json!(-400_000));
        set(&mut v, &board("chan_multiSF_7/if"), json!(400_000));
        set(&mut v, &board("chan_Lora_std/if"), json!(375_000));
        remove(&mut v, &board("chan_FSK/bandwidth"));
        set(&mut v, &board("chan_FSK/if"), json!(-462_500));
        to_gateway_configuration(&from_value(v)).unwrap();

        let mut v = eu868_value();
        set(&mut v, &board("chan_Lora_std/bandwidth"), json!(500_000));
        set(&mut v, &board("chan_Lora_std/if"), json!(-300_000));
        to_gateway_configuration(&from_value(v)).unwrap();
    }

    /// The EU868 fixture with `freq_range` removed, `radio_0` at `freq`, and `chan` the only
    /// enabled channel, on radio 0 at IF 0. It opens Concentratord's only radio.
    fn only_channel(chan: &str, freq: i64, conf: Value) -> RouterConfig {
        let mut v = eu868_value();
        remove(&mut v, "/freq_range");
        for c in ALL_CHANNELS {
            set(&mut v, &board(c), json!({ "enable": false }));
        }
        set(&mut v, &board("radio_0/freq"), json!(freq));
        let mut conf = conf;
        conf["enable"] = json!(true);
        conf["radio"] = json!(0);
        conf["if"] = json!(0);
        set(&mut v, &board(chan), conf);
        from_value(v)
    }

    #[test]
    fn radio_centre_outside_calibration_bands_is_rejected() {
        // A lone channel opens a radio at its highest centre, `freq - BW/2 + W/2`.
        let cases = [
            ("chan_multiSF_3", 869_600_000i64, json!({}), 870_000_000u64),
            ("chan_multiSF_3", 862_600_000, json!({}), 863_000_000),
            ("chan_multiSF_3", 600_000_000, json!({}), 600_400_000),
            ("chan_multiSF_3", 999_600_001, json!({}), 1_000_000_001),
            (
                "chan_Lora_std",
                927_700_000,
                json!({ "bandwidth": 500_000, "spread_factor": 8 }),
                928_000_000,
            ),
            ("chan_FSK", 869_537_500, json!({ "datarate": 50_000 }), 870_000_000),
        ];
        for (chan, freq, conf, centre) in cases {
            assert_eq!(
                rejection(&only_channel(chan, freq, conf)),
                format!(
                    "board 0, {}: frequency {} Hz has Concentratord centre a radio at {} Hz, outside the bands the SX1250 calibrates for (430-440, 470-510, 779-787, 863-870, 902-928 MHz, bounds excluded)",
                    chan, freq, centre
                )
            );
        }
    }

    #[test]
    fn radio_centre_inside_calibration_bands_is_accepted() {
        let cases = [
            ("chan_multiSF_3", 869_599_999i64, json!({})),
            ("chan_multiSF_3", 862_600_001, json!({})),
            ("chan_multiSF_3", 433_175_000, json!({})),
            ("chan_multiSF_3", 470_300_000, json!({})),
            ("chan_Lora_std", 927_699_999, json!({ "bandwidth": 500_000, "spread_factor": 8 })),
            ("chan_FSK", 869_537_499, json!({ "datarate": 50_000 })),
        ];
        for (chan, freq, conf) in cases {
            let gc = to_gateway_configuration(&only_channel(chan, freq, conf)).unwrap();
            assert_eq!(gc.channels.len(), 1);
            assert_eq!(i64::from(gc.channels[0].frequency), freq);
        }
    }

    /// AU915 sub-band 8, 926.4-927.8 MHz and the 500 kHz channel at 927.1 MHz, with the
    /// three highest channels `shift` Hz higher, on a second radio at `radio_1`.
    fn au915_sub_band_8(radio_1: i64, shift: i64) -> RouterConfig {
        let mut v = eu868_value();
        set(&mut v, "/region", json!("AU915"));
        set(&mut v, "/freq_range", json!([915_000_000, 928_000_000]));
        set(&mut v, &board("radio_0/freq"), json!(926_800_000));
        set(&mut v, &board("radio_1/freq"), json!(radio_1));
        for (i, if_freq) in [-400_000i64, -200_000, 0, 200_000, 400_000].iter().enumerate() {
            set(&mut v, &board(&format!("chan_multiSF_{}", i)), json!({ "enable": true, "radio": 0, "if": if_freq }));
        }
        for (i, freq) in [927_400_000i64, 927_600_000, 927_800_000].iter().enumerate() {
            let chan = json!({ "enable": true, "radio": 1, "if": freq + shift - radio_1 });
            set(&mut v, &board(&format!("chan_multiSF_{}", i + 5)), chan);
        }
        set(
            &mut v,
            &board("chan_Lora_std"),
            json!({ "enable": true, "radio": 0, "if": 300_000, "bandwidth": 500_000, "spread_factor": 8 }),
        );
        set(&mut v, &board("chan_FSK"), json!({ "enable": false }));
        from_value(v)
    }

    #[test]
    fn radio_centres_are_concentratords_not_each_channels() {
        // 927.8 MHz alone would open a radio at 928.2 MHz, but Concentratord receives it on
        // the radio 927.4 MHz opens, at 927.8 MHz: the plan runs, and is accepted.
        let gc = to_gateway_configuration(&au915_sub_band_8(927_600_000, 0)).unwrap();
        assert_eq!(gc.channels.len(), 9);
        let centres: Vec<u64> = concentratord_radio_centres(&gc.channels)
            .iter()
            .map(|(centre, _)| *centre)
            .collect();
        assert_eq!(centres, vec![926_800_000, 927_800_000]);

        // The three highest channels 200 kHz higher: 927.6 MHz opens the second radio at
        // 928 MHz, which the SX1250 can't be calibrated for.
        assert_eq!(
            rejection(&au915_sub_band_8(927_800_000, 200_000)),
            "board 0, chan_multiSF_5: frequency 927600000 Hz has Concentratord centre a radio at 928000000 Hz, outside the bands the SX1250 calibrates for (430-440, 470-510, 779-787, 863-870, 902-928 MHz, bounds excluded)"
        );
    }

    #[test]
    fn lora_std_illegal_bandwidth_is_rejected() {
        for bw in [200_000i64, 0] {
            let rc = eu868_with(&board("chan_Lora_std/bandwidth"), json!(bw));
            assert_eq!(
                rejection(&rc),
                format!("board 0, chan_Lora_std: bandwidth {} is not 125000, 250000 or 500000", bw)
            );
        }
    }

    #[test]
    fn lora_std_illegal_sf_is_rejected() {
        for sf in [6i64, 13, 0] {
            let rc = eu868_with(&board("chan_Lora_std/spread_factor"), json!(sf));
            assert_eq!(
                rejection(&rc),
                format!("board 0, chan_Lora_std: spread_factor {} is not within 7-12", sf)
            );
        }
    }

    #[test]
    fn fsk_illegal_datarate_is_rejected() {
        for dr in [0i64, 499, 250_001, -1, 1 << 32] {
            let rc = eu868_with(&board("chan_FSK/datarate"), json!(dr));
            assert_eq!(
                rejection(&rc),
                format!("board 0, chan_FSK: datarate {} is not within 500-250000", dr)
            );
        }
        for dr in [500u32, 250_000] {
            let rc = eu868_with(&board("chan_FSK/datarate"), json!(dr));
            let gc = to_gateway_configuration(&rc).unwrap();
            assert_eq!(gc.channels[9], fsk(868_800_000, 125_000, dr));
        }
    }

    #[test]
    fn fsk_illegal_bandwidth_is_rejected() {
        for bw in [0i64, 200_000, -1] {
            let rc = eu868_with(&board("chan_FSK/bandwidth"), json!(bw));
            assert_eq!(
                rejection(&rc),
                format!("board 0, chan_FSK: bandwidth {} is not 125000, 250000 or 500000", bw)
            );
        }
    }

    #[test]
    fn missing_modulation_fields_use_backend_defaults() {
        let mut v = eu868_value();
        remove(&mut v, &board("chan_Lora_std/bandwidth"));
        remove(&mut v, &board("chan_Lora_std/spread_factor"));
        remove(&mut v, &board("chan_FSK/bandwidth"));
        remove(&mut v, &board("chan_FSK/datarate"));
        let gc = to_gateway_configuration(&from_value(v)).unwrap();
        assert_eq!(gc.channels[8], lora_std(868_300_000, 0, 0));
        assert_eq!(gc.channels[9], fsk(868_800_000, 0, 50_000));
    }

    #[test]
    fn chirpstack_fsk_channel_is_accepted() {
        let gc = to_gateway_configuration(&parse(CHIRPSTACK_EU868)).unwrap();
        let mut expected = eu868_channels();
        // ChirpStack sends the FSK channel as `{"enable": true}` alone: radio 0, IF 0.
        expected[9] = fsk(867_500_000, 0, 50_000);
        assert_eq!(gc.channels, expected);
    }

    #[test]
    fn absent_enable_disables_channel() {
        let mut v = eu868_value();
        for chan in ["chan_multiSF_0", "chan_Lora_std", "chan_FSK"] {
            remove(&mut v, &board(&format!("{}/enable", chan)));
            set(&mut v, &board(&format!("{}/radio", chan)), json!(7));
        }
        let gc = to_gateway_configuration(&from_value(v)).unwrap();
        assert_eq!(gc.channels, eu868_channels()[1..8].to_vec());
    }

    #[test]
    fn absent_if_and_radio_default_to_zero() {
        let rc = eu868_with(&board("chan_multiSF_0"), json!({ "enable": true }));
        let gc = to_gateway_configuration(&rc).unwrap();
        assert_eq!(gc.channels[0], multi_sf(867_500_000));
    }

    #[test]
    fn disabled_channel_is_not_validated() {
        let rc = eu868_with(
            &board("chan_multiSF_0"),
            json!({ "enable": false, "radio": 9, "if": -999_999_999 }),
        );
        let gc = to_gateway_configuration(&rc).unwrap();
        assert_eq!(gc.channels, eu868_channels()[1..].to_vec());
    }

    // -- Concentratord's radio allocation --

    /// A copy of Concentratord's radio allocation: `get_radio_frequencies` and
    /// `get_radio_for_channel` in `chirpstack-concentratord-sx1302/src/config/helpers.rs`
    /// at v4.6.0, with the channels taken from the configuration sent to it, as its
    /// `handler/config.rs` files them. Concentratord works out the radio centres itself
    /// after it has acknowledged a plan, and exits when the channels don't fit, so the
    /// validation must only let through plans this places. If Concentratord changes how it
    /// places radios, this copy has to follow. Only types and visibility differ from the
    /// original; the arithmetic is the same `u32` arithmetic.
    mod concentratord_allocation {
        use chirpstack_api::gw;

        const DEFAULT_RADIO_BANDWIDTH: u32 = 925000;
        /// Every SX1302 model Concentratord v4.6.0 supports has two radios and 125 kHz
        /// multi-SF channels (`config/vendor/`).
        pub const RADIO_COUNT: usize = 2;
        const LORA_MULTI_SF_BANDWIDTH: u32 = 125000;

        pub struct ChannelConfiguration {
            pub freq_hz: u32,
            pub bandwidth: u32,
        }

        impl ChannelConfiguration {
            fn min_radio_freq(&self) -> u32 {
                let radio_bw = get_radio_bandwidth(self.bandwidth);
                self.freq_hz - (self.bandwidth / 2) + (radio_bw / 2)
            }
        }

        fn get_radio_bandwidth(channel_bw: u32) -> u32 {
            match channel_bw {
                500000 => 1100000,
                250000 => 1000000,
                125000 => 925000,
                _ => DEFAULT_RADIO_BANDWIDTH,
            }
        }

        /// The channels Concentratord sees: a LoRa channel with several spreading factors is
        /// multi-SF, with one it is LoRa standard.
        pub fn channels(gc: &gw::GatewayConfiguration) -> Result<Vec<ChannelConfiguration>, String> {
            let mut multi_sf = 0;
            let mut channels = Vec::new();
            for c in &gc.channels {
                match &c.modulation_config {
                    Some(gw::channel_configuration::ModulationConfig::LoraModulationConfig(v)) => {
                        if v.spreading_factors.len() > 1 {
                            multi_sf += 1;
                            if multi_sf > 8 {
                                return Err("too many multi-SF channels in configuration".into());
                            }
                            channels.push(ChannelConfiguration {
                                freq_hz: c.frequency,
                                bandwidth: LORA_MULTI_SF_BANDWIDTH,
                            });
                        } else {
                            channels.push(ChannelConfiguration {
                                freq_hz: c.frequency,
                                bandwidth: v.bandwidth,
                            });
                        }
                    }
                    Some(gw::channel_configuration::ModulationConfig::FskModulationConfig(v)) => {
                        channels.push(ChannelConfiguration {
                            freq_hz: c.frequency,
                            bandwidth: v.bandwidth,
                        });
                    }
                    _ => {}
                }
            }
            Ok(channels)
        }

        pub fn get_radio_frequencies(mut channels: Vec<ChannelConfiguration>) -> Result<Vec<u32>, String> {
            let mut radios = vec![0; RADIO_COUNT];

            // sort vector by min radio freq
            channels.sort_by_key(|a| a.min_radio_freq());

            for c in channels {
                let channel_max = c.freq_hz + (c.bandwidth / 2);
                let radio_bw = get_radio_bandwidth(c.bandwidth);
                let min_radio_center_freq = c.freq_hz - (c.bandwidth / 2) + (radio_bw / 2);

                for (i, radio_freq) in radios.iter_mut().enumerate() {
                    // the radio is not defined yet, use it
                    if *radio_freq == 0 {
                        *radio_freq = min_radio_center_freq;
                        break;
                    }

                    // channel fits within bandwidth of radio
                    if channel_max <= *radio_freq + (radio_bw / 2) {
                        break;
                    }

                    // the channel does not fit
                    if i == (RADIO_COUNT - 1) {
                        return Err(
                            "the channels do not fit within the bandwidth of the two radios".into(),
                        );
                    }
                }
            }

            Ok(radios)
        }

        pub fn get_radio_for_channel(radios: &[u32], freq_hz: u32, bandwidth: u32) -> Result<usize, String> {
            let chan_min = freq_hz - (bandwidth / 2);
            let chan_max = freq_hz + (bandwidth / 2);

            let radio_bandwidth = get_radio_bandwidth(bandwidth);
            for (i, radio_freq) in radios.iter().enumerate() {
                if chan_min >= radio_freq - (radio_bandwidth / 2)
                    && chan_max <= radio_freq + (radio_bandwidth / 2)
                {
                    return Ok(i);
                }
            }

            Err("channel does not fit in radio bandwidth".into())
        }
    }

    /// Runs Concentratord's allocation on `gc` as it would after a restart: every channel
    /// placed on one of two radios, every radio it starts at a centre the SX1250 calibrates
    /// for, and the same centres as the validation worked out.
    fn assert_concentratord_places(gc: &gw::GatewayConfiguration, plan: &str) {
        use concentratord_allocation as ca;
        let radios = ca::get_radio_frequencies(ca::channels(gc).unwrap())
            .unwrap_or_else(|e| panic!("{}: {}", e, plan));
        let used: Vec<u64> = radios.iter().filter(|r| **r != 0).map(|r| u64::from(*r)).collect();
        for centre in &used {
            assert!(
                SX1250_CALIBRATION_BANDS_HZ
                    .iter()
                    .any(|(low, high)| low < centre && centre < high),
                "radio centre {} outside the SX1250's calibration bands: {}",
                centre,
                plan
            );
        }
        let validated: Vec<u64> = concentratord_radio_centres(&gc.channels)
            .iter()
            .map(|(centre, _)| *centre)
            .collect();
        assert_eq!(validated, used, "the validation's centres differ from Concentratord's: {}", plan);
        for c in ca::channels(gc).unwrap() {
            ca::get_radio_for_channel(&radios, c.freq_hz, c.bandwidth)
                .unwrap_or_else(|e| panic!("{} ({} Hz): {}", e, c.freq_hz, plan));
        }
    }

    /// xorshift64, seeded, so that a failure can be replayed.
    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        /// Uniform in `lo..=hi`.
        fn range(&mut self, lo: i64, hi: i64) -> i64 {
            lo + (self.next() % (hi - lo + 1) as u64) as i64
        }

        fn chance(&mut self, percent: u64) -> bool {
            self.next() % 100 < percent
        }

        fn pick<T: Copy>(&mut self, items: &[T]) -> T {
            items[(self.next() % items.len() as u64) as usize]
        }
    }

    /// A random IF for a channel of this bandwidth: mostly inside its window, sometimes
    /// anywhere in ±600 kHz on a 25 kHz grid, so that some plans break the window rule.
    fn random_if(rng: &mut XorShift, bandwidth: u32) -> i64 {
        if rng.chance(90) {
            let limit = i64::from(radio_window_hz(bandwidth) / 2 - bandwidth / 2);
            rng.range(-limit, limit)
        } else {
            25_000 * rng.range(-24, 24)
        }
    }

    /// A random one-board plan. Its two radios are inside one of the SX1250's calibration
    /// bands, or, in a quarter of the plans, within 1 MHz of one of the bands' edges, where
    /// the centres Concentratord picks can fall outside. Returns the plan and whether its
    /// radios are near an edge.
    fn generated_plan(rng: &mut XorShift) -> (Value, bool) {
        let near_bound = rng.chance(25);
        let (low, high) = rng.pick(&SX1250_CALIBRATION_BANDS_HZ);
        let (low, high) = (low as i64, high as i64);
        let edge = rng.pick(&[low, high]);
        let mut radio_freq = || {
            if near_bound {
                rng.range(edge - 1_000_000, edge + 1_000_000)
            } else {
                rng.range(low + 500_000, high - 500_000)
            }
        };
        let mut board = json!({
            "radio_0": { "enable": true, "freq": radio_freq() },
            "radio_1": { "enable": true, "freq": radio_freq() },
        });
        for i in 0..8 {
            let chan = if rng.chance(80) {
                json!({
                    "enable": true,
                    "radio": rng.range(0, 1),
                    "if": random_if(rng, MULTI_SF_BANDWIDTH_HZ),
                })
            } else {
                json!({ "enable": false })
            };
            board[format!("chan_multiSF_{}", i)] = chan;
        }
        for (key, modulation) in [("chan_Lora_std", "spread_factor"), ("chan_FSK", "datarate")] {
            if !rng.chance(80) {
                board[key] = json!({ "enable": false });
                continue;
            }
            let bandwidth: Option<u32> = rng.pick(&[Some(125_000), Some(250_000), Some(500_000), None]);
            let mut chan = json!({
                "enable": true,
                "radio": rng.range(0, 1),
                "if": random_if(rng, bandwidth.unwrap_or(0)),
            });
            if let Some(bw) = bandwidth {
                chan["bandwidth"] = json!(bw);
            }
            if rng.chance(80) {
                chan[modulation] = if key == "chan_FSK" { json!(50_000) } else { json!(rng.range(7, 12)) };
            }
            board[key] = chan;
        }
        let plan = json!({
            "msgtype": "router_config",
            "hwspec": "sx1301/1",
            "sx1301_conf": [board],
        });
        (plan, near_bound)
    }

    #[test]
    fn accepted_plans_fit_concentratord_radios() {
        for (name, json) in [
            ("eu868.json", EU868),
            ("us915-fsb2.json", US915_FSB2),
            ("chirpstack-eu868.json", CHIRPSTACK_EU868),
        ] {
            assert_concentratord_places(&to_gateway_configuration(&parse(json)).unwrap(), name);
        }

        let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
        let (mut accepted, mut accepted_near_bound) = (0, 0);
        for _ in 0..10_000 {
            let (plan, near_bound) = generated_plan(&mut rng);
            if let Ok(gc) = to_gateway_configuration(&from_value(plan.clone())) {
                assert_concentratord_places(&gc, &plan.to_string());
                accepted += 1;
                if near_bound {
                    accepted_near_bound += 1;
                }
            }
        }
        println!(
            "{} of 10000 generated plans accepted, {} of them near a band edge",
            accepted, accepted_near_bound
        );
        // Enough accepted plans that the property says something, including near the
        // bands' edges.
        assert!(accepted >= 1000, "only {} generated plans accepted", accepted);
        assert!(
            accepted_near_bound >= 100,
            "only {} generated plans near a band edge accepted",
            accepted_near_bound
        );
    }

    // -- Accepting a plan --

    #[tokio::test]
    async fn rejected_router_config_installs_no_state() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(0u32));
        let counted = calls.clone();
        let rc = eu868_with(&board("chan_multiSF_3/radio"), json!(2));
        let result = accept(&rc, move |_| {
            *counted.lock().unwrap() += 1;
            async { Ok(()) }
        })
        .await;
        assert!(matches!(result, Err(Rejection::Invalid(_))));
        assert_eq!(*calls.lock().unwrap(), 0, "an invalid plan never reaches the backend");
    }

    #[tokio::test]
    async fn backend_apply_failure_installs_no_state() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(0u32));
        let counted = calls.clone();
        let result = accept(&parse(EU868), move |_| {
            *counted.lock().unwrap() += 1;
            async { Err(anyhow::anyhow!("no reply")) }
        })
        .await;
        assert!(matches!(result, Err(Rejection::ApplyFailed(_))));
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn accepted_router_config_returns_state() {
        let sent = std::sync::Arc::new(std::sync::Mutex::new(None));
        let recorded = sent.clone();
        let state = accept(&parse(EU868), move |gc| {
            *recorded.lock().unwrap() = Some(gc);
            async { Ok(()) }
        })
        .await
        .unwrap();
        assert_eq!(state.freq_range, (863_000_000, 870_000_000));
        assert_eq!(state.drs.len(), 8);
        assert_eq!(state.dr_to_sf_bw(6), Some((7, 250_000)));
        assert_eq!(
            sent.lock().unwrap().as_ref().unwrap().channels,
            eu868_channels(),
            "the backend gets the translated plan"
        );
    }

    #[test]
    fn rejection_messages() {
        let parse_error = serde_json::from_str::<RouterConfig>(
            r#"{"msgtype": "router_config", "sx1301_conf": [{"chan_multiSF_0": {"radio": "x"}}]}"#,
        )
        .unwrap_err();
        assert_eq!(
            Rejection::Parse(parse_error).to_string(),
            "router_config rejected: cannot parse: invalid type: string \"x\", expected i64 at line 1 column 77"
        );
        assert_eq!(
            Rejection::Invalid(invalid(
                0,
                Place::Channel(ChannelKey::Fsk),
                Invalid::IllegalDatarate(64)
            ))
            .to_string(),
            "router_config rejected: board 0, chan_FSK: datarate 64 is not within 500-250000"
        );
        let backend = anyhow::anyhow!("no reply").context("SetGatewayConfiguration failed after 3 attempts");
        assert_eq!(
            Rejection::ApplyFailed(backend).to_string(),
            "router_config not applied: backend error: SetGatewayConfiguration failed after 3 attempts: no reply"
        );
    }
}
