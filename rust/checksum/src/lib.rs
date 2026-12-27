// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

const CRC32C_POLYNOMIAL: u32 = 0x82f6_3b78;

const fn crc32c_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut index = 0;
    while index < table.len() {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 == 1 {
                (value >> 1) ^ CRC32C_POLYNOMIAL
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}

static CRC32C_TABLE: [u32; 256] = crc32c_table();

/// Extends a raw Castagnoli checksum. Start with zero for a new checksum.
/// The state is in the low 32 bits and no final XOR is applied.
pub fn crc32c(state: u64, bytes: &[u8]) -> u64 {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("sse4.2") {
        // SAFETY: Runtime detection confirms SSE4.2 support.
        return unsafe { crc32c_sse42(state, bytes) };
    }
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("crc") {
        // SAFETY: Runtime detection confirms the CRC extension is available.
        return unsafe { crc32c_arm(state, bytes) };
    }
    crc32c_table_driven(state, bytes)
}

fn crc32c_table_driven(state: u64, bytes: &[u8]) -> u64 {
    let mut crc = state as u32;
    for &byte in bytes {
        crc = (crc >> 8) ^ CRC32C_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize];
    }
    u64::from(crc)
}

/// Raw checksum of a suffix from the checksum of the complete byte sequence.
/// With a zero initial state and no final xor, the prefix contributes its
/// checksum advanced through exactly suffix_len zero bytes.
pub fn crc32c_suffix(whole: u32, prefix: &[u8], suffix_len: usize) -> u64 {
    let mut crc = crc32c(0, prefix);
    for _ in 0..suffix_len / LANE {
        crc = shift_lane(crc);
    }
    crc32c(crc, &[0; LANE][..suffix_len % LANE]) ^ u64::from(whole)
}

// Three independent chains hide the dependency latency of CRC32 on large
// records. A combined prefix must advance by one lane before adding the
// following lane, whose initial state was zero.
const LANE: usize = 256;

const fn lane_shift_table() -> [[u32; 256]; 4] {
    let mut table = [[0; 256]; 4];
    let mut byte = 0;
    while byte < 4 {
        let mut bit = 1;
        while bit < 256 {
            let mut state = (bit as u32) << (byte * 8);
            let mut n = 0;
            while n < LANE {
                state = CRC32C_TABLE[(state & 255) as usize] ^ (state >> 8);
                n += 1;
            }
            let mut i = 0;
            while i < bit {
                table[byte][bit + i] = state ^ table[byte][i];
                i += 1;
            }
            bit *= 2;
        }
        byte += 1;
    }
    table
}

fn shift_lane(crc: u64) -> u64 {
    static TABLE: [[u32; 256]; 4] = lane_shift_table();
    let [a, b, c, d] = (crc as u32).to_le_bytes();
    u64::from(
        TABLE[0][a as usize] ^ TABLE[1][b as usize] ^ TABLE[2][c as usize] ^ TABLE[3][d as usize],
    )
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn crc32c_sse42(state: u64, bytes: &[u8]) -> u64 {
    use std::arch::x86_64::_mm_crc32_u64;

    const WORDS: usize = LANE / 8;
    let mut crc = u64::from(state as u32);
    let (stripes, tail) = bytes.as_chunks::<{ 3 * LANE }>();
    for stripe in stripes {
        let (words, _) = stripe.as_chunks::<8>();
        let mut second = 0;
        let mut third = 0;
        for i in 0..WORDS {
            crc = _mm_crc32_u64(crc, u64::from_le_bytes(words[i]));
            second = _mm_crc32_u64(second, u64::from_le_bytes(words[i + WORDS]));
            third = _mm_crc32_u64(third, u64::from_le_bytes(words[i + 2 * WORDS]));
        }
        crc = shift_lane(shift_lane(crc) ^ second) ^ third;
    }
    let (chunks, remainder) = tail.as_chunks::<8>();
    for &chunk in chunks {
        crc = _mm_crc32_u64(crc, u64::from_le_bytes(chunk));
    }
    crc32c_table_driven(crc, remainder)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn crc32c_arm(state: u64, bytes: &[u8]) -> u64 {
    let mut crc = state as u32;
    let (chunks, remainder) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        crc = std::arch::aarch64::__crc32cd(crc, u64::from_le_bytes(chunk));
    }
    crc32c_table_driven(u64::from(crc), remainder)
}

pub fn crc64(bytes: &[u8]) -> u64 {
    crc64_with_seed(0, bytes)
}

pub fn crc64_with_seed(seed: u64, bytes: &[u8]) -> u64 {
    let mut crc = seed;
    let (chunks, remainder) = bytes.as_chunks::<8>();
    for chunk in chunks {
        let value = u64::from_le_bytes(*chunk) ^ crc;
        crc = CRC_TABLES[7][(value & 0xff) as usize]
            ^ CRC_TABLES[6][((value >> 8) & 0xff) as usize]
            ^ CRC_TABLES[5][((value >> 16) & 0xff) as usize]
            ^ CRC_TABLES[4][((value >> 24) & 0xff) as usize]
            ^ CRC_TABLES[3][((value >> 32) & 0xff) as usize]
            ^ CRC_TABLES[2][((value >> 40) & 0xff) as usize]
            ^ CRC_TABLES[1][((value >> 48) & 0xff) as usize]
            ^ CRC_TABLES[0][(value >> 56) as usize];
    }
    for byte in remainder {
        crc = CRC_TABLES[0][((crc ^ u64::from(*byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

const fn make_crc_tables() -> [[u64; 256]; 8] {
    let mut tables = [[0; 256]; 8];
    let mut index = 0;
    while index < 256 {
        let mut value = index as u64;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 != 0 {
                (value >> 1) ^ 0xc96c5795d7870f42
            } else {
                value >> 1
            };
            bit += 1;
        }
        tables[0][index] = value;
        index += 1;
    }
    let mut table = 1;
    while table < 8 {
        let mut index = 0;
        while index < 256 {
            let previous = tables[table - 1][index];
            tables[table][index] = (previous >> 8) ^ tables[0][(previous & 0xff) as usize];
            index += 1;
        }
        table += 1;
    }
    tables
}

static CRC_TABLES: [[u64; 256]; 8] = make_crc_tables();

#[cfg(test)]
mod tests {
    use super::{crc32c, crc32c_table_driven};

    #[test]
    fn crc32c_matches_standard_vector_without_final_xor() {
        assert_eq!(crc32c(0, b"123456789"), 0x58e3_fa20);
        assert_eq!(crc32c(0x58e3_fa20, b""), 0x58e3_fa20);
    }

    #[test]
    fn crc32c_matches_streaming_updates_across_stripes_and_tails() {
        let bytes: Vec<_> = (0..65_544).map(|n| (n * 173 + n / 31) as u8).collect();
        for offset in 0..8 {
            for len in [
                0, 1, 7, 8, 767, 768, 769, 1535, 1536, 1537, 4095, 4096, 65536,
            ] {
                let data = &bytes[offset..offset + len];
                let seed = 0x1234_5678_9abc_def0;
                let expected = crc32c_table_driven(seed, data);
                assert_eq!(crc32c(seed, data), expected);
                assert_eq!(data.chunks(977).fold(seed, crc32c) as u32, expected as u32);
            }
        }
    }

    #[test]
    fn suffix_checksum_matches_a_fresh_stream() {
        let bytes: Vec<_> = (0..66_000).map(|i| (i * 173 + i / 31) as u8).collect();
        for offset in [0, 1, 64, 74, 256, 319] {
            for len in (0..=512).chain([767, 768, 769, 2950, 4096, 65536]) {
                let data = &bytes[..offset + len];
                let whole = crc32c_table_driven(0, data);
                assert_eq!(
                    super::crc32c_suffix(whole as u32, &data[..offset], len),
                    crc32c_table_driven(0, &data[offset..])
                );
            }
        }
    }

    #[test]
    fn crc32c_hardware_path_matches_table_driven_chunks() {
        let bytes = (0..1031)
            .map(|index| (index * 197 + index / 7) as u8)
            .collect::<Vec<_>>();
        assert_eq!(crc32c_table_driven(0, &bytes), crc32c(0, &bytes));
        let mut hardware = 0;
        let mut software = 0;
        for chunk in bytes.chunks(37) {
            hardware = crc32c(hardware, chunk);
            software = crc32c_table_driven(software, chunk);
        }
        assert_eq!(software, hardware);
    }
}
