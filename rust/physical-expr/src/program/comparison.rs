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

//! Multi-value comparisons that must preserve SQL operand order.

use crate::{
    evaluate::compare_choice, record, Error, EvalContext, IntegerMembership, PreparedComparison,
    ScalarValue,
};
use sql_types::{postgres::Comparison, Oid, SqlType};
use std::{cmp::Ordering, sync::Arc};
use values::Truth;

impl IntegerMembership {
    pub(super) fn probe(
        &self,
        value: &ScalarValue,
        all: bool,
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        // Non-strict equality can match a NULL subject to any key.
        let probe = match value.as_i64()? {
            Some(word) => {
                let word = i32::try_from(word).map_err(|_| Error::TypeMismatch)?;
                let hash = sql_types::postgres::hash_int4(word);
                Some((self.buckets.get(&hash), self.null))
            }
            None => None,
        };
        let linear = if probe.is_none() {
            0..self.keys.len()
        } else {
            0..0
        };
        let (bucket, null) = probe.unwrap_or_default();
        let candidates = linear
            .chain(bucket.into_iter().flatten().copied())
            .chain(null);
        let operator = PreparedComparison::UserComparison(self.equality);
        let ty = Oid::INT4.sql_type();
        let mut result = Truth::from(all);
        for (index, offset) in candidates.enumerate() {
            context.check_iteration(index)?;
            let equal = operator.test(value, self.keys[offset].clone(), &ty, &ty, *context)?;
            let matched = if all { equal.negated() } else { equal };
            if matched == Truth::Unknown {
                result = Truth::Unknown;
            } else if matched != Truth::from(all) {
                return Ok(matched.into());
            }
        }
        Ok(result.into())
    }
}

pub(super) struct Choice {
    pub(super) types: Arc<[SqlType]>,
    pub(super) prefer: Ordering,
    pub(super) records: bool,
    pub(super) collation: Option<charset::TextCollation>,
}

impl Choice {
    // The winner's original descriptor is needed again after any number of
    // losing candidates. Keep its index alongside the value in the frame.
    pub(super) fn consider(&self, slots: &mut [ScalarValue], index: usize) -> Result<(), Error> {
        let next = &slots[2];
        let value = next.view(&self.types[index])?;
        if value.is_null() {
            return Ok(());
        }
        if !slots[0].is_null() {
            let prior = &slots[0];
            let order = if self.records {
                record::array_order(record_key(next)?, record_key(prior)?).map_err(|e| match e {
                    Error::TypeMismatch => Error::Function(Box::new(sql_error::Diagnostic::error(
                        sql_error::SqlState::DATATYPE_MISMATCH,
                        "cannot compare record arrays with incompatible element types",
                    ))),
                    other => other,
                })?
            } else {
                let pos = slots[1].as_i64()?.ok_or(Error::InvalidProgram)? as usize;
                compare_choice(value, prior.view(&self.types[pos])?, self.collation)?
            };
            if order != self.prefer {
                return Ok(());
            }
        }
        slots[0] = std::mem::replace(&mut slots[2], ScalarValue::NULL);
        slots[1] = ScalarValue::bigint(index as i64);
        Ok(())
    }
}

fn record_key(value: &ScalarValue) -> Result<(&ScalarValue, &[SqlType]), Error> {
    let types = value.record_array_types().ok_or_else(|| {
        Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            "record array comparison requires element descriptors",
        )))
    })?;
    Ok((value, types))
}

pub(super) struct RowPair {
    pub(super) test: Comparison,
    pub(super) left: SqlType,
    pub(super) right: SqlType,
}

impl RowPair {
    // An unknown pair in an equality test can still be disproved later.
    // An ordering test stops at that pair.
    pub(super) fn decisive(&self, slots: &mut [ScalarValue]) -> Result<bool, Error> {
        let a = slots[1].view(&self.left)?;
        let b = slots[2].view(&self.right)?;
        let result = if a.is_null() || b.is_null() {
            match self.test {
                Comparison::Eq | Comparison::Ne => {
                    slots[0] = ScalarValue::NULL;
                    return Ok(false);
                }
                Comparison::NullSafeEq if a.is_null() == b.is_null() => return Ok(false),
                Comparison::NullSafeEq => Truth::False,
                _ => Truth::Unknown,
            }
        } else {
            let order = compare_choice(a, b, None)?;
            if order == Ordering::Equal {
                return Ok(false);
            }
            Truth::from(self.test.test(order))
        };
        slots[0] = result.into();
        Ok(true)
    }
}
