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

//! PostgreSQL LZ streams. The surrounding datum supplies the raw length.
const WINDOW: usize = 4096;
const MAX_MATCH: usize = 273;

// PostgreSQL hashes four bytes as signed chars on Linux/x86. The hash
// affects only match selection, not the decoder or the stream format.
fn hash(bytes: &[u8], mask: usize) -> usize {
    let byte = |n: usize| bytes[n] as i8 as usize;
    let key = if bytes.len() < 4 {
        byte(0)
    } else {
        (byte(0) << 6) ^ (byte(1) << 4) ^ (byte(2) << 2) ^ byte(3)
    };
    key & mask
}

/// Apply the default TOAST compression policy. Stop if the first KiB
/// has no references or the stream cannot save at least a quarter.
pub fn compress(input: &[u8]) -> Option<Vec<u8>> {
    if input.len() < 32 || input.len() > i32::MAX as usize {
        return None;
    }
    let limit = input.len() * 3 / 4;
    let buckets = 8usize << input.len().clamp(64, 1024).ilog2();
    let mask = buckets - 1;
    let mut head = vec![usize::MAX; buckets];
    let mut previous = vec![usize::MAX; WINDOW];
    let mut found = false;
    let mut pos = 0;
    let mut output = Vec::with_capacity(limit.min(4096));
    while pos < input.len() {
        let control = output.len();
        output.push(0);
        for bit in 0..8 {
            if pos == input.len() {
                break;
            }
            if output.len() >= limit || (!found && output.len() >= 1024) {
                return None;
            }
            let mut candidate = head[hash(&input[pos..], mask)];
            let mut distance = 0;
            let mut length = 0;
            let mut good = 128;
            let max = MAX_MATCH.min(input.len() - pos);
            while candidate < pos && pos - candidate < WINDOW - 1 {
                let mut n = 0;
                while n < max && input[pos + n] == input[candidate + n] {
                    n += 1;
                }
                if n > length {
                    length = n;
                    distance = pos - candidate;
                }
                if length >= good || length == max {
                    break;
                }
                good -= good / 10;
                candidate = previous[candidate % WINDOW];
            }
            if length >= 3 {
                found = true;
                output[control] |= 1 << bit;
                output.push(((distance >> 8) as u8) << 4 | (length - 3).min(15) as u8);
                output.push(distance as u8);
                if length >= 18 {
                    output.push((length - 18) as u8);
                }
            } else {
                output.push(input[pos]);
                length = 1;
            }
            for i in pos..pos + length {
                let id = hash(&input[i..], mask);
                previous[i % WINDOW] = head[id];
                head[id] = i;
            }
            pos += length;
        }
    }
    (output.len() < limit).then_some(output)
}

/// Decode a complete stream. Reject overlong references, trailing data
/// and underfilled output. References may overlap their own destination.
pub fn decompress(mut stream: &[u8], raw_size: usize) -> Option<Vec<u8>> {
    if raw_size > stream.len().saturating_mul(MAX_MATCH / 3) {
        return None;
    }
    let mut output = Vec::new();
    output.try_reserve_exact(raw_size).ok()?;
    while !stream.is_empty() {
        if output.len() == raw_size {
            return None;
        }
        let control = stream[0];
        stream = &stream[1..];
        for bit in 0..8 {
            if control & (1 << bit) == 0 {
                output.push(*stream.first()?);
                stream = &stream[1..];
            } else {
                let [tag, low, rest @ ..] = stream else {
                    return None;
                };
                let distance = (usize::from(tag >> 4) << 8) | usize::from(*low);
                let mut len = usize::from(tag & 15) + 3;
                stream = rest;
                if len == 18 {
                    len += usize::from(*stream.first()?);
                    stream = &stream[1..];
                }
                if distance == 0 || distance > output.len() || len > raw_size - output.len() {
                    return None;
                }
                for _ in 0..len {
                    output.push(output[output.len() - distance]);
                }
            }
            if stream.is_empty() || output.len() == raw_size {
                break;
            }
        }
    }
    (output.len() == raw_size).then_some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interoperates_with_postgres_overlapping_reference() {
        let plain = b"abcdefgh".repeat(12);
        let stream = b"\x00abcdefgh\x01\x0f\x08\x46";
        assert_eq!(compress(&plain).as_deref(), Some(stream.as_slice()));
        assert_eq!(decompress(stream, plain.len()), Some(plain));
    }

    #[test]
    fn rejects_malformed_references_and_wrong_output_lengths() {
        for stream in [
            b"\x01\x00\x01".as_slice(),
            b"\x02a\x00\x00",
            b"\x02a\x0f\x01",
        ] {
            assert!(decompress(stream, 4).is_none());
        }
        assert!(decompress(b"\x02a\x00\x01", 3).is_none());
        assert!(decompress(b"\x02a\x00\x01", 5).is_none());
        assert!(decompress(b"\x02a\x00\x01x", 4).is_none());
    }
}
