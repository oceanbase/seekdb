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

//! PostgreSQL pg_snapshot values. The SQL type is independent of the
//! transaction manager and can also represent snapshots received by Bind.
use std::fmt;

#[derive(Debug)]
pub struct PgSnapshot {
    pub xmin: u64,
    pub xmax: u64,
    pub xip: Vec<u64>,
}

impl PgSnapshot {
    fn validated(xmin: u64, xmax: u64, mut xip: Vec<u64>) -> Option<Self> {
        // Epoch bits do not turn InvalidTransactionId into a valid bound.
        if xmin as u32 == 0
            || xmax as u32 == 0
            || xmin > xmax
            || !xip.is_sorted()
            || xip.iter().any(|id| !(xmin..xmax).contains(id))
        {
            return None;
        }
        xip.dedup();
        Some(Self { xmin, xmax, xip })
    }

    pub fn parse(text: &str) -> Option<Self> {
        // PostgreSQL reads each field with strtou64, including its sign
        // and overflow rules. Whitespace is accepted before a field only.
        fn number(s: &str) -> Option<u64> {
            let s = s.trim_ascii_start();
            let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(match digits.parse::<u64>() {
                Ok(n) if s.starts_with('-') => n.wrapping_neg(),
                Ok(n) => n,
                Err(_) => u64::MAX,
            })
        }
        let (xmin, rest) = text.split_once(':')?;
        let (xmax, ids) = rest.split_once(':')?;
        let xip = ids
            .split_terminator(',')
            .map(number)
            .collect::<Option<Vec<_>>>()?;
        Self::validated(number(xmin)?, number(xmax)?, xip)
    }

    pub fn from_binary(mut bytes: &[u8]) -> Option<Self> {
        let count = u32::from_be_bytes(bytes.split_off(..4)?.try_into().ok()?);
        let xmin = u64::from_be_bytes(bytes.split_off(..8)?.try_into().ok()?);
        let xmax = u64::from_be_bytes(bytes.split_off(..8)?.try_into().ok()?);
        let (ids, tail) = bytes.as_chunks::<8>();
        if !tail.is_empty() || ids.len() != count as usize {
            return None;
        }
        Self::validated(
            xmin,
            xmax,
            ids.iter().copied().map(u64::from_be_bytes).collect(),
        )
    }

    pub fn visible(&self, xid: u64) -> bool {
        xid < self.xmax && self.xip.binary_search(&xid).is_err()
    }
}

impl fmt::Display for PgSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:", self.xmin, self.xmax)?;
        for (i, id) in self.xip.iter().enumerate() {
            if i != 0 {
                f.write_str(",")?;
            }
            write!(f, "{id}")?;
        }
        Ok(())
    }
}
