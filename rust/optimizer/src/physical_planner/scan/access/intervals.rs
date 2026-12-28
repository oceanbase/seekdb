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

//! Conservative signed key intervals for partition pruning. A disjunction
//! is usable only if every arm constrains the same input column.
use super::key_comparison;
use query::{ColumnRef, Comparison, Expr, LogicalOperator, Predicate};

fn leaf(p: &Predicate) -> Option<(&Expr, (i64, i64))> {
    let Predicate::Compare {
        left: left @ Expr::Column(ColumnRef::Column(v)),
        right: Expr::SignedInteger { value, .. },
        operator,
        ..
    } = p
    else {
        return None;
    };
    if !v.column_type.sql_type.is_signed_integer() {
        return None;
    }
    use Comparison::*;
    let range = match key_comparison(*operator)? {
        Ge => (*value, i64::MAX),
        Gt => (value.saturating_add(1), i64::MAX),
        Le => (i64::MIN, *value),
        Lt => (i64::MIN, value.saturating_sub(1)),
        Eq => (*value, *value),
        _ => return None,
    };
    Some((left, range))
}

fn arm(p: &Predicate) -> Option<(&Expr, (i64, i64))> {
    let Predicate::Logical {
        operator: LogicalOperator::And,
        operands,
    } = p
    else {
        return leaf(p);
    };
    let mut key = None;
    let mut range = (i64::MIN, i64::MAX);
    for expr in operands {
        let Expr::Predicate(p) = expr else {
            return None;
        };
        let (input, (lo, hi)) = arm(p)?;
        if key.replace(input).is_some_and(|prior| prior != input) {
            return None;
        }
        range = (range.0.max(lo), range.1.min(hi));
    }
    Some((key?, range))
}

pub fn integer_intervals(p: &Predicate) -> Option<(&Expr, Vec<(i64, i64)>)> {
    let Predicate::Logical {
        operator: LogicalOperator::Or,
        operands,
    } = p
    else {
        let (input, range) = arm(p)?;
        return Some((input, vec![range]));
    };
    let mut key = None;
    let mut spans = Vec::new();
    for expr in operands {
        let Expr::Predicate(p) = expr else {
            return None;
        };
        let (input, mut ranges) = integer_intervals(p)?;
        if key.replace(input).is_some_and(|prior| prior != input) {
            return None;
        }
        spans.append(&mut ranges);
    }
    spans.sort_unstable();
    let mut result = Vec::<(i64, i64)>::new();
    for (lo, hi) in spans {
        if lo > hi {
            continue;
        }
        if let Some(last) = result.last_mut() {
            if last.1.saturating_add(1) >= lo {
                last.1 = last.1.max(hi);
                continue;
            }
        }
        result.push((lo, hi));
    }
    Some((key?, result))
}
