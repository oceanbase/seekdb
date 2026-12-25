// Copyright (c) 2025 OceanBase.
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


//! PostgreSQL lookup3 hashing for textual SQL and partition keys.

pub fn hash_int4(value: i32) -> i32 {
    hash_bytes_extended(&value.to_le_bytes(), 0) as i32
}

/// Fold the high bits with sign extension removed, so equal integers of
/// different widths produce the same hash (PostgreSQL hashint8extended).
pub fn hash_integer_extended(value: i64, seed: u64) -> u64 {
    let high = (value >> 32) as i32;
    let word = value as i32 ^ if value < 0 { !high } else { high };
    hash_bytes_extended(&word.to_le_bytes(), seed)
}

fn mix(state: &mut [u32; 3]) {
    for rot in [4, 6, 8, 16, 19, 4] {
        state[0] = state[0].wrapping_sub(state[2]) ^ state[2].rotate_left(rot);
        state[2] = state[2].wrapping_add(state[1]);
        state.rotate_left(1);
    }
}

pub fn hash_bytes_extended(bytes: &[u8], seed: u64) -> u64 {
    let base = (0x9e3779b9u32 + 3923095).wrapping_add(bytes.len() as u32);
    let mut state = [base; 3];
    if seed != 0 {
        state[0] = base.wrapping_add((seed >> 32) as u32);
        state[1] = base.wrapping_add(seed as u32);
        mix(&mut state);
    }
    let mut blocks = bytes.chunks_exact(12);
    for chunk in &mut blocks {
        for (word, bytes) in state.iter_mut().zip(chunk.chunks_exact(4)) {
            *word = word.wrapping_add(u32::from_le_bytes(bytes.try_into().unwrap()));
        }
        mix(&mut state);
    }
    // lookup3 reserves the low byte of the final word for the length.
    for (i, &byte) in blocks.remainder().iter().enumerate() {
        let shift = (i % 4 + usize::from(i >= 8)) * 8;
        state[i / 4] = state[i / 4].wrapping_add(u32::from(byte) << shift);
    }
    for rot in [14, 11, 25, 16, 4, 14, 24] {
        state[2] = (state[2] ^ state[1]).wrapping_sub(state[1].rotate_left(rot));
        state.rotate_left(1);
    }
    (u64::from(state[0]) << 32) | u64::from(state[1])
}
