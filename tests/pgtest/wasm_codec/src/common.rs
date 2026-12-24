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

use sql_spi::Row;

#[allow(warnings)]
pub mod fb {
    include!(concat!(env!("OUT_DIR"), "/frame_generated.rs"));
}

pub fn bytes_score(v: &[u8]) -> i64 {
    v.len() as i64 + v.first().copied().unwrap_or_default() as i64
}

pub fn score(row: &Row, take: usize) -> i64 {
    row[..take]
        .iter()
        .map(|v| match v.as_i64() {
            Ok(n) => n.unwrap_or(-1),
            Err(_) => bytes_score(v.as_bytes().unwrap().unwrap()),
        })
        .sum()
}
