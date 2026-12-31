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
//! decision across a block, BERNOULLI samples individual rows. Enumerate
//! visible keys in storage order so allocation gaps do not affect sampling.
use super::*;
use physical_expr::{ColumnEvaluation, PhysicalExpr};
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::hash_bytes_extended;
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
        let outer = eval.outer.unwrap_or_default();
        let read = |slot: physical_expr::InputSlot, _: &sql_types::SqlType| outer.value(slot.0);
        let evaluation = ColumnEvaluation::borrowed(&read, params, eval);
        let percent = evaluation.value(percent)?.as_float()?.ok_or_else(|| {
            invalid(
                SqlState::INVALID_TABLESAMPLE_ARGUMENT,
                "TABLESAMPLE parameter cannot be null",
            )
        })?;
        let seed = if let Some(expr) = seed {
            let value = evaluation.value(expr)?.as_float()?.ok_or_else(|| {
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

    pub(super) fn keep(&mut self) -> Result<bool, Error> {
        if self.threshold == 1_u64 << 32 {
            return Ok(true);
        }
        // Keep a fixed group size across executor batch boundaries and
        // LSM rewrites. The ordinal is private to this sample scan.
        const ROWS_PER_BLOCK: u64 = 128;
        let position = if self.block { self.ordinal / ROWS_PER_BLOCK } else { self.ordinal };
        self.ordinal = self.ordinal.checked_add(1).ok_or(Error::InvalidRow)?;
        let hash = hash_bytes_extended(&position.to_le_bytes(), u64::from(self.seed)) as u32;
        Ok(u64::from(hash) < self.threshold)
    }
}
