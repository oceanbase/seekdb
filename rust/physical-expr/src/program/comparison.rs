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

use crate::{Error, EvalContext, ScalarValue};
use sql_function::ordering::ScalarOrder;
use sql_types::{postgres::Comparison, SqlType};
use std::cmp::Ordering;
use values::Truth;

pub(super) fn probe(
    table: &sql_function::HashedMembership,
    value: &ScalarValue,
    all: bool,
    context: &EvalContext<'_>,
) -> Result<ScalarValue, Error> {
    let candidates = table.candidates(value)?;
    let operator = crate::ordering::BoundComparison::UserComparison(table.equality);
    let mut result = Truth::from(all);
    for (index, key) in candidates.enumerate() {
        context.check_iteration(index)?;
        let equal = operator.test(value, key, context)?;
        let matched = if all { equal.negated() } else { equal };
        if matched == Truth::Unknown {
            result = Truth::Unknown;
        } else if matched != Truth::from(all) {
            return Ok(matched.into());
        }
    }
    Ok(result.into())
}

/// Each argument has already been coerced to the result declaration.
pub(super) struct Choice {
    ty: SqlType,
    order: ScalarOrder,
    prefer: Ordering,
}

impl Choice {
    pub(super) fn bind(ty: &SqlType, greatest: bool) -> Self {
        Self {
            ty: ty.clone(),
            order: ScalarOrder::bind(ty),
            prefer: if greatest {
                Ordering::Greater
            } else {
                Ordering::Less
            },
        }
    }

    pub(super) fn prefers(&self, next: &ScalarValue, prior: &ScalarValue) -> Result<bool, Error> {
        if next.is_null() || prior.is_null() {
            return Ok(!next.is_null());
        }
        let order = self.order.compare_non_null(&self.ty, next, prior)?;
        Ok(order == self.prefer)
    }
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
            let order = sql_function::ordering::compare_row_field(&slots[1], &slots[2], a, b)?;
            if order == Ordering::Equal {
                return Ok(false);
            }
            Truth::from(self.test.test(order))
        };
        slots[0] = result.into();
        Ok(true)
    }
}
