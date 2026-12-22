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

//! Evaluate TABLESAMPLE parameters once per scan. SYSTEM shares the
//! decision across a block, BERNOULLI samples individual rows. Clustered
//! scans have no heap TID and enumerate visible keys in storage order.
use super::*;
use scalar::PhysicalExpr;
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::{hash_bytes_extended, TupleId};
use std::hash::{BuildHasher, RandomState};

pub(super) struct Sample {
    block: bool,
    seed: u32,
    threshold: u64,
    ordinal: u64,
}

fn invalid(state: SqlState, message: &str) -> Error {
    Error::Function(Box::new(Diagnostic::error(state, message)))
}

impl Sample {
    pub(super) fn new(
        block: bool,
        percent: &PhysicalExpr,
        seed: Option<&PhysicalExpr>,
        params: &[ScalarValue],
        eval: EvalContext<'_>,
    ) -> Result<Self, Error> {
        let number = |expr: &PhysicalExpr| -> Result<Option<f64>, Error> {
            Ok(expr
                .evaluate_with_values(eval.outer.unwrap_or_default(), params, eval)?
                .as_float()?)
        };
        let percent = number(percent)?.ok_or_else(|| {
            invalid(
                SqlState::INVALID_TABLESAMPLE_ARGUMENT,
                "TABLESAMPLE parameter cannot be null",
            )
        })?;
        let seed = if let Some(expr) = seed {
            let value = number(expr)?.ok_or_else(|| {
                invalid(
                    SqlState::INVALID_TABLESAMPLE_REPEAT,
                    "TABLESAMPLE REPEATABLE parameter cannot be null",
                )
            })?;
            if value == 0.0 {
                0
            } else {
                let normalized = if value.is_nan() { f64::NAN } else { value };
                hash_bytes_extended(&normalized.to_le_bytes(), 0) as u32
            }
        } else {
            RandomState::new().hash_one(()) as u32
        };
        if !(0.0..=100.0).contains(&percent) {
            return Err(invalid(
                SqlState::INVALID_TABLESAMPLE_ARGUMENT,
                "sample percentage must be between 0 and 100",
            ));
        }
        let threshold = ((1_u64 << 32) as f64 * percent / 100.0).round_ties_even() as u64;
        Ok(Self {
            block,
            seed,
            threshold,
            ordinal: 0,
        })
    }

    pub(super) fn empty(&self) -> bool {
        self.threshold == 0
    }

    pub(super) fn keep(&mut self, value: Option<&ScalarValue>) -> Result<bool, Error> {
        if self.threshold == 1_u64 << 32 {
            return Ok(true);
        }
        let Some(value) = value else {
            // Keep a fixed group size across executor batch boundaries and
            // LSM rewrites. The ordinal is private to this sample scan.
            const ROWS_PER_BLOCK: u64 = 128;
            let position = if self.block { self.ordinal / ROWS_PER_BLOCK } else { self.ordinal };
            self.ordinal = self.ordinal.checked_add(1).ok_or(Error::InvalidRow)?;
            let hash = hash_bytes_extended(&position.to_le_bytes(), u64::from(self.seed)) as u32;
            return Ok(u64::from(hash) < self.threshold);
        };
        let tid = value
            .as_i64()?
            .and_then(TupleId::unpack)
            .ok_or(Error::InvalidRow)?;
        let mut bytes = [0; 12];
        bytes[..4].copy_from_slice(&tid.block().to_le_bytes());
        let end = if self.block {
            8
        } else {
            bytes[4..8].copy_from_slice(&u32::from(tid.offset()).to_le_bytes());
            12
        };
        bytes[end - 4..end].copy_from_slice(&self.seed.to_le_bytes());
        let hash = hash_bytes_extended(&bytes[..end], 0) as u32;
        Ok(u64::from(hash) < self.threshold)
    }
}
