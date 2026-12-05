//! LNS-side messages: the EU868 channel plan and downlinks that carry their own `diid`.

use serde_json::{Value, json};

/// The device address used in every fake frame.
pub const DEV_ADDR: u32 = 0x2601_1234;

/// EU868 `router_config`: 8 multi-SF channels, one LoRa standard channel and one FSK
/// channel over two radios.
pub fn eu868_router_config() -> Value {
    let mux_time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();

    json!({
        "msgtype": "router_config",
        "NetID": [0],
        "JoinEui": [[0, 0xFFFFFFFFFFFFFFFFu64]],
        "region": "EU868",
        "hwspec": "sx1301/1",
        "freq_range": [863000000, 870000000],
        "max_eirp": 16.0,
        "DRs": [
            [12, 125, 0],  // DR0: SF12/125
            [11, 125, 0],  // DR1: SF11/125
            [10, 125, 0],  // DR2: SF10/125
            [9, 125, 0],   // DR3: SF9/125
            [8, 125, 0],   // DR4: SF8/125
            [7, 125, 0],   // DR5: SF7/125
            [7, 250, 0],   // DR6: SF7/250
            [0, 0, 0],     // DR7: FSK
        ],
        "sx1301_conf": [{
            "radio_0": { "enable": true, "freq": 867500000 },
            "radio_1": { "enable": true, "freq": 868500000 },
            "chan_multiSF_0": { "enable": true, "radio": 1, "if": -400000 },
            "chan_multiSF_1": { "enable": true, "radio": 1, "if": -200000 },
            "chan_multiSF_2": { "enable": true, "radio": 1, "if": 0 },
            "chan_multiSF_3": { "enable": true, "radio": 0, "if": -400000 },
            "chan_multiSF_4": { "enable": true, "radio": 0, "if": -200000 },
            "chan_multiSF_5": { "enable": true, "radio": 0, "if": 0 },
            "chan_multiSF_6": { "enable": true, "radio": 0, "if": 200000 },
            "chan_multiSF_7": { "enable": true, "radio": 0, "if": 400000 },
            "chan_Lora_std": { "enable": true, "radio": 1, "if": -200000, "bandwidth": 250000, "spread_factor": 7 },
            "chan_FSK": { "enable": true, "radio": 1, "if": 300000, "bandwidth": 125000, "datarate": 50000 }
        }],
        "nocca": true,
        "nodc": true,
        "nodwell": true,
        "MuxTime": mux_time,
    })
}

/// The channel frequencies `eu868_router_config` produces: each radio's centre plus the
/// channel's IF, in the order the channels are listed.
pub const EU868_CHANNEL_FREQUENCIES: [u32; 10] = [
    868_100_000,
    868_300_000,
    868_500_000,
    867_100_000,
    867_300_000,
    867_500_000,
    867_700_000,
    867_900_000,
    868_300_000,
    868_800_000,
];

/// The PHY payload of a downlink that identifies itself: an unconfirmed data-down frame
/// whose FCnt is the low 16 bits of `diid` and whose FRMPayload is `diid` as 4 bytes
/// big-endian. A downlink can then be matched to its `dnmsg` from the frame alone,
/// whatever downlink ID or UDP token the forwarder gives it.
pub fn pdu_bytes(diid: i64) -> Vec<u8> {
    let mut phy = Vec::with_capacity(17);
    phy.push(0x60); // MHDR: unconfirmed data down
    phy.extend_from_slice(&DEV_ADDR.to_le_bytes());
    phy.push(0x00); // FCtrl
    phy.extend_from_slice(&(diid as u16).to_le_bytes());
    phy.push(0x01); // FPort
    phy.extend_from_slice(&(diid as u32).to_be_bytes());
    phy.extend_from_slice(&[0x00; 4]); // MIC
    phy
}

/// `pdu_bytes` as the hex string a `dnmsg` carries.
pub fn pdu_for(diid: i64) -> String {
    hex::encode(pdu_bytes(diid))
}

/// The `diid` a frame built by `pdu_bytes` carries, if it is one.
pub fn diid_from_phy(phy: &[u8]) -> Option<i64> {
    if phy.len() != 17 || phy[0] != 0x60 || phy[1..5] != DEV_ADDR.to_le_bytes() {
        return None;
    }
    Some(u32::from_be_bytes([phy[9], phy[10], phy[11], phy[12]]) as i64)
}

/// A Class A `dnmsg` answering `updf`: RX1 echoes the uplink's frequency and data rate,
/// RX2 is 869.525 MHz at DR0.
pub fn dnmsg_class_a(updf: &Value, diid: i64, rx_delay: Option<u8>) -> Value {
    json!({
        "msgtype": "dnmsg",
        "DevEui": "00-00-00-00-00-00-00-01",
        "dC": 0,
        "diid": diid,
        "pdu": pdu_for(diid),
        "RxDelay": rx_delay.unwrap_or(1),
        "RX1DR": updf.get("DR").cloned().unwrap_or(json!(5)),
        "RX1Freq": updf.get("Freq").cloned().unwrap_or(json!(868100000)),
        "RX2DR": 0,
        "RX2Freq": 869525000,
        "xtime": updf.pointer("/upinfo/xtime").cloned().unwrap_or(json!(0)),
        "rctx": updf.pointer("/upinfo/rctx").cloned().unwrap_or(json!(0)),
        "priority": 0,
    })
}

/// The `diid` of a `dntxed` (or any message that carries one).
pub fn diid_of(msg: &Value) -> Option<i64> {
    msg.get("diid").and_then(|v| v.as_i64())
}

/// `eu868_router_config` with the duty cycle on. The harness's plan sends `nodc: true`,
/// so the duty-cycle binaries use this one.
pub fn eu868_with_duty_cycle() -> Value {
    let mut rc = eu868_router_config();
    rc["nodc"] = json!(false);
    rc
}

/// `eu868_router_config` without `max_eirp`, as ChirpStack sends it, so every downlink
/// carries the region's own EIRP (27 dBm on 869.4-869.65 MHz rather than 16).
pub fn eu868_without_max_eirp() -> Value {
    let mut rc = eu868_router_config();
    rc.as_object_mut().unwrap().remove("max_eirp");
    rc
}

/// A Class A `dnmsg` answering `updf`, at DR0 in both windows, on `rx1` and `rx2`. Its
/// 17-byte frame takes 1 155 146 µs at SF12 without a CRC, so a 0.1 % band (3.6 s in the
/// hour) takes three and a 1 % band (36 s) takes 31.
pub fn dnmsg_dr0(updf: &Value, diid: i64, rx1: u32, rx2: u32) -> Value {
    let mut m = dnmsg_class_a(updf, diid, Some(1));
    m["RX1DR"] = json!(0);
    m["RX1Freq"] = json!(rx1);
    m["RX2Freq"] = json!(rx2);
    m
}

/// A Class C `dnmsg` with no uplink to answer: sent at once on RX2, at DR0.
pub fn dnmsg_class_c_immediate(diid: i64, rx2: u32) -> Value {
    json!({
        "msgtype": "dnmsg",
        "DevEui": "00-00-00-00-00-00-00-01",
        "dC": 2,
        "diid": diid,
        "pdu": pdu_for(diid),
        "RxDelay": 1,
        "RX2DR": 0,
        "RX2Freq": rx2,
        "priority": 0,
    })
}

/// A Class B `dnmsg` at DR0 on `freq`, at GPS time `gpstime` µs.
pub fn dnmsg_class_b(diid: i64, freq: u32, gpstime: i64) -> Value {
    json!({
        "msgtype": "dnmsg",
        "DevEui": "00-00-00-00-00-00-00-01",
        "dC": 1,
        "diid": diid,
        "pdu": pdu_for(diid),
        "DR": 0,
        "Freq": freq,
        "gpstime": gpstime,
        "priority": 0,
    })
}

/// A `dnsched` with one DR0 entry per `(diid, gpstime)`, all on `freq`.
pub fn dnsched_dr0(freq: u32, entries: &[(i64, i64)]) -> Value {
    let schedule: Vec<Value> = entries
        .iter()
        .map(|(diid, gpstime)| json!({ "pdu": pdu_for(*diid), "DR": 0, "Freq": freq, "gpstime": gpstime, "rctx": 0 }))
        .collect();
    json!({ "msgtype": "dnsched", "schedule": schedule })
}

/// GPS time now from the system clock, in µs, as the forwarder reads it without a GPS
/// uplink and as the fake Concentratord stamps uplinks.
pub fn gps_now_us() -> i64 {
    let d = super::sim::time_since_gps_epoch(std::time::SystemTime::now());
    d.seconds * 1_000_000 + d.nanos as i64 / 1000
}
