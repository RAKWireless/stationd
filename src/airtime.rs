// --- Revised 3-Clause BSD License ---
// Copyright Semtech Corporation 2022. All rights reserved.
//
// Redistribution and use in source and binary forms, with or without modification,
// are permitted provided that the following conditions are met:
//
//     * Redistributions of source code must retain the above copyright notice,
//       this list of conditions and the following disclaimer.
//     * Redistributions in binary form must reproduce the above copyright notice,
//       this list of conditions and the following disclaimer in the documentation
//       and/or other materials provided with the distribution.
//     * Neither the name of the Semtech corporation nor the names of its
//       contributors may be used to endorse or promote products derived from this
//       software without specific prior written permission.
//
// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND
// ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED
// WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
// DISCLAIMED. IN NO EVENT SHALL SEMTECH CORPORATION. BE LIABLE FOR ANY DIRECT,
// INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING,
// BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
// DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
// LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE
// OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF
// ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

//! Time on air of a downlink, as LoRa Basics Station computes it.
//!
//! This is `_calcAirTime` from Basic Station's `src/s2e.c` (itself adapted from LMIC),
//! ported to Rust with its integer arithmetic unchanged, so that stationd's duty-cycle
//! accounting gives the C station's airtime to the microsecond. Two of its properties
//! are kept on purpose:
//! - CR 4/5 and an explicit header, the only coding the C station sends with;
//! - at SF10-12 the divisor is shifted right in integer arithmetic, which makes the
//!   result up to 64 ppm longer than the exact formula. Matching the C station matters
//!   more here than the last microsecond.

/// The modulation of a frame, as far as its airtime depends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modulation {
    Lora { sf: u32, bw_hz: u32 },
    /// 50 kbit/s FSK, the only FSK rate the C station computes.
    Fsk,
}

/// Microseconds on air for a frame of `len` payload bytes. `crc` adds the payload CRC;
/// `preamble` is in symbols, where 0 means the radio's default of 8. FSK counts a fixed
/// overhead of 11 bytes and ignores both.
///
/// `None` for a LoRa spreading factor outside 7-12, a bandwidth other than 125, 250 or
/// 500 kHz, or a payload over 255 bytes, none of which the C station can send.
pub fn airtime_us(m: Modulation, len: usize, crc: bool, preamble: u16) -> Option<i64> {
    if len > 255 {
        return None;
    }
    let plen = len as i64;
    let (sf, bw) = match m {
        Modulation::Fsk => {
            // preamble 5, sync word 3, length 1, CRC 2 bytes, at 50 kbit/s
            return Some((plen + 5 + 3 + 1 + 2) * 8 * 1_000_000 / 50_000);
        }
        Modulation::Lora { sf, bw_hz } => {
            let bw = match bw_hz {
                125_000 => 0,
                250_000 => 1,
                500_000 => 2,
                _ => return None,
            };
            if !(7..=12).contains(&sf) {
                return None;
            }
            (sf as i64, bw)
        }
    };
    let preamble = if preamble == 0 { 8 } else { preamble as i64 };

    let sfx = 4 * sf;
    // Low data rate optimisation at SF11 and SF12 on 125 kHz.
    let q = sfx - if sf >= 11 && bw == 0 { 8 } else { 0 };
    let mut tmp = 8 * plen - sfx + 28 + if crc { 16 } else { 0 };
    if tmp > 0 {
        tmp = (tmp + q - 1) / q;
        tmp *= 5; // CR 4/5
        tmp += 8;
    } else {
        tmp = 8;
    }
    // Quarter symbols: the payload, 4.25 symbols of sync and the preamble.
    tmp = (tmp << 2) + 17 + 4 * preamble;

    // One symbol is 2^sf / bw seconds. With bw = 15625 * 2^(3 + bw) and the quarter
    // symbols above, the time is tmp << (sf - 5 - bw) / 15625 seconds. The shift is
    // capped at 4, and the divisor shifted instead, as the C code does to stay within
    // its integer range.
    let mut shift = sf - (3 + 2) - bw;
    let mut div: i64 = 15625;
    if shift > 4 {
        div >>= shift - 4;
        shift = 4;
    }
    Some(((tmp << shift) * 1_000_000 + div / 2) / div)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lora(sf: u32, bw_hz: u32) -> Modulation {
        Modulation::Lora { sf, bw_hz }
    }

    #[test]
    fn airtime_reference_values() {
        // The values the C station's self-test and the duty-cycle tests rely on.
        assert_eq!(airtime_us(lora(12, 125_000), 17, false, 0), Some(1_155_146));
        assert_eq!(airtime_us(lora(12, 125_000), 17, true, 0), Some(1_318_996));
        assert_eq!(airtime_us(lora(12, 125_000), 20, false, 0), Some(1_318_996));
        assert_eq!(airtime_us(lora(7, 125_000), 8, false, 0), Some(36_096));
        assert_eq!(airtime_us(lora(12, 125_000), 51, false, 0), Some(2_302_099));
        assert_eq!(airtime_us(Modulation::Fsk, 12, false, 0), Some(3_680));
        // A preamble of 0 is the default 8.
        assert_eq!(
            airtime_us(lora(9, 125_000), 30, false, 0),
            airtime_us(lora(9, 125_000), 30, false, 8)
        );
    }

    #[test]
    fn airtime_refuses_what_the_c_station_cannot_send() {
        assert_eq!(airtime_us(lora(6, 125_000), 10, false, 0), None);
        assert_eq!(airtime_us(lora(13, 125_000), 10, false, 0), None);
        assert_eq!(airtime_us(lora(0, 125_000), 10, false, 0), None);
        assert_eq!(airtime_us(lora(7, 200_000), 10, false, 0), None);
        assert_eq!(airtime_us(lora(7, 125_000), 256, false, 0), None);
        assert!(airtime_us(lora(7, 125_000), 255, false, 0).is_some());
        assert!(airtime_us(lora(7, 125_000), 0, false, 0).is_some());
    }

    /// Every value the C station's `_calcAirTime` gives for SF7-12 at 125, 250 and
    /// 500 kHz and for FSK, payloads 0-255, no CRC, preamble 8: one line per
    /// modulation, as the fork driver prints them.
    #[test]
    fn airtime_matches_the_c_station() {
        let table = include_str!("../tests/fixtures/dutycycle/airtime.tsv");
        let mut rows = 0;
        for line in table.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
            let mut cols = line.split('\t');
            let sf: u32 = cols.next().unwrap().parse().unwrap();
            let bw_hz: u32 = cols.next().unwrap().parse().unwrap();
            let m = if sf == 0 { Modulation::Fsk } else { lora(sf, bw_hz) };
            let values: Vec<i64> = cols.map(|v| v.parse().unwrap()).collect();
            assert_eq!(values.len(), 256, "{}", line);
            for (len, expected) in values.iter().enumerate() {
                assert_eq!(
                    airtime_us(m, len, false, 8),
                    Some(*expected),
                    "SF{} {} Hz, {} bytes",
                    sf,
                    bw_hz,
                    len
                );
            }
            rows += 1;
        }
        assert_eq!(rows, 19, "SF7-12 at three bandwidths, and FSK");
    }
}
