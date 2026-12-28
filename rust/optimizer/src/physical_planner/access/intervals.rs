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

//! Signed key intervals for partition pruning and partial index selection. A disjunction
//! is usable only if every arm constrains the same input column.
use super::*;
use query::{ComparisonType, LogicalOperator};
use sql_types::Oid;

/// Normalize a comparison without evaluating parameters or user operators.
/// Tuple scans accept inclusive bounds. Never widen a strict endpoint here:
/// a widened index predicate could incorrectly admit rows missing from the index.
pub fn integer_bound(predicate: &Predicate) -> Option<(&Expr, Comparison, i64)> {
    use Comparison::*;
    let Predicate::Compare {
        left,
        right,
        operator,
        comparison_type: ComparisonType::Value,
    } = predicate
    else {
        return None;
    };
    let (column, value, reversed) = match (left, right) {
        (column @ Expr::Column(ColumnRef::Column(_)), Expr::SignedInteger { value, .. }) => {
            (column, *value, false)
        }
        (Expr::SignedInteger { value, .. }, column @ Expr::Column(ColumnRef::Column(_))) => {
            (column, *value, true)
        }
        _ => return None,
    };
    if !column.sql_type()?.is_signed_integer() {
        return None;
    }
    let (comparison, bound) = match (key_comparison(*operator)?, reversed) {
        (Eq, _) => (Eq, value),
        (Ge, false) | (Le, true) => (Ge, value),
        (Gt, false) | (Lt, true) => (Ge, value.checked_add(1)?),
        (Le, false) | (Ge, true) => (Le, value),
        (Lt, false) | (Gt, true) => (Le, value.checked_sub(1)?),
        _ => return None,
    };
    Some((column, comparison, bound))
}

fn leaf(p: &Predicate) -> Option<(&Expr, (i64, i64))> {
    let (column, comparison, bound) = integer_bound(p)?;
    let range = match comparison {
        Comparison::Ge => (bound, i64::MAX),
        Comparison::Le => (i64::MIN, bound),
        Comparison::Eq => (bound, bound),
        _ => return None,
    };
    Some((column, range))
}

// A C-collated equality fixes the column value, so the index predicate
// can be tested against it. Exclude padded types and nonliteral operands.
fn text_bound(predicate: &Predicate) -> Option<(&Expr, Comparison, &[u8])> {
    let Predicate::Compare {
        left: column @ Expr::Column(ColumnRef::Column(_)),
        right: Expr::Literal(literal),
        operator,
        comparison_type: ComparisonType::Text(charset::TextCollation::C),
    } = predicate
    else {
        return None;
    };
    let supported = |oid| matches!(oid, Some(Oid::NAME | Oid::TEXT | Oid::VARCHAR));
    if !supported(column.sql_type()?.builtin())
        || !supported(literal.return_type.builtin())
        || literal.form != query::LiteralForm::Text
    {
        return None;
    }
    Some((column, key_comparison(*operator)?, &literal.bytes))
}

/// The full query may be more restrictive than the chosen scan bound.
/// Only intersect conjuncts for the same bound column. An OR in the
/// index predicate covers the query only within its merged intervals.
pub fn implies_index_predicate(filter: &[Predicate], required: &Predicate) -> bool {
    if filter.contains(required) {
        return true;
    }
    if let Some((column, operator, limit)) = text_bound(required) {
        return filter.iter().any(|predicate| {
            matches!(text_bound(predicate), Some((key, Comparison::Eq, value))
                if key == column && operator.test(charset::TextCollation::C.compare(value, limit)))
        });
    }
    let Some((column, spans)) = integer_intervals(required) else {
        return false;
    };
    if !matches!(
        column.sql_type().and_then(|t| t.builtin()),
        Some(Oid::INT2 | Oid::INT4 | Oid::INT8)
    ) {
        return false;
    }
    let mut bounds = None;
    for predicate in filter {
        let Some((key, (low, high))) = leaf(predicate) else {
            continue;
        };
        if key != column {
            continue;
        }
        let (start, end) = bounds.get_or_insert((i64::MIN, i64::MAX));
        *start = (*start).max(low);
        *end = (*end).min(high);
    }
    bounds.is_some_and(|(start, end)| {
        spans
            .iter()
            .any(|&(low, high)| low <= start && start <= end && end <= high)
    })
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
