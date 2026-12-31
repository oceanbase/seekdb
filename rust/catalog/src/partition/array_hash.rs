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

//! PostgreSQL hash_array_extended for partition routing.
use super::{hash_bytes, hash_integer, Error, Result, HASH_PARTITION_SEED};
use sql_types::{postgres::Array, Oid};
use values::Decimal;

pub(super) fn hash(ty: Oid, value: &[u8]) -> Result<u64> {
    let text = std::str::from_utf8(value).map_err(|_| Error::InvalidPartition)?;
    let mut result = 1u64;
    // Dimensions affect ordering, but only the flattened elements contribute to the hash.
    Array::visit(text, ty, |item| {
        let part = match (ty, item) {
            (_, None) => 0,
            (Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY, Some(s)) => hash_integer(s.trim().parse().ok()?),
            (Oid::NUMERIC_ARRAY, Some(s)) => numeric(&Decimal::postgres_input(s).ok()?),
            (Oid::FLOAT4_ARRAY, Some(s)) => floating(f64::from(s.trim().parse::<f32>().ok()?)),
            (Oid::FLOAT8_ARRAY, Some(s)) => floating(s.trim().parse().ok()?),
            _ => return None,
        };
        result = result.wrapping_mul(31).wrapping_add(part);
        Some(())
    })
    .ok_or(Error::InvalidPartition)?;
    Ok(result)
}

fn floating(n: f64) -> u64 {
    if n == 0.0 {
        return HASH_PARTITION_SEED;
    }
    let n = if n.is_nan() { f64::NAN } else { n };
    hash_bytes(&n.to_le_bytes())
}

// hash_numeric_extended hashes unsigned base-10000 digits without trailing
// zero groups, then mixes in the weight of the first group.
fn numeric(n: &Decimal) -> u64 {
    if n.is_zero() {
        return HASH_PARTITION_SEED - 1;
    }
    let digits = n.coefficient().magnitude().to_radix_be(10);
    let point = digits.len() as i32 - i32::from(n.scale());
    let weight = (point - 1).div_euclid(4);
    let mut padded = vec![0; ((weight + 1) * 4 - point) as usize];
    padded.extend(digits);
    padded.resize(padded.len().next_multiple_of(4), 0);
    let mut bytes = Vec::new();
    for group in padded.chunks_exact(4) {
        let digit = group.iter().fold(0u16, |acc, &d| acc * 10 + u16::from(d));
        bytes.extend_from_slice(&digit.to_le_bytes());
    }
    while bytes.ends_with(&[0, 0]) {
        bytes.truncate(bytes.len() - 2);
    }
    hash_bytes(&bytes) ^ weight as u64
}
