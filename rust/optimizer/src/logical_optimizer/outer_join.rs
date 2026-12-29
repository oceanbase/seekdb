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

//! Remove null-extended rows only when a strict predicate rejects them.
//! This must run before enumeration so both joins and their child scans
//! are costed with the same preservation requirements.
use crate::{LogicalOperator, access};
use query::{Expr, JoinKind, Predicate, RelationIndex};

pub(super) fn reduce(node: &mut LogicalOperator<'_>) {
    discard_unmatched_prefix(node);
    let LogicalOperator::Filter { input, predicates } = node else {
        return;
    };
    let filters = predicates;
    let node = input.as_mut();
    let LogicalOperator::Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return;
    };
    if *kind != JoinKind::Left
        || !on_probes.is_empty()
        || !matches!(
            conditions.as_slice(),
            [] | [Predicate::Truth(Expr::Boolean(true))]
        )
    {
        return;
    }
    let (
        LogicalOperator::Scan {
            relation: RelationIndex(0),
            ..
        },
        LogicalOperator::Scan {
            relation: RelationIndex(1),
            ..
        },
    ) = (&**left, &**right)
    else {
        return;
    };
    let [predicate] = filters.as_slice() else {
        return;
    };
    let Some((outer, _)) = access::join_equality(predicate, RelationIndex(1)) else {
        return;
    };
    if outer.catalog_id().is_none() {
        return;
    }
    if !outer.column_type.sql_type.is_signed_integer() {
        return;
    }
    *kind = JoinKind::Inner;
    *conditions = std::mem::take(filters);
}

/// In (A FULL B) RIGHT C on B.k = C.k an unmatched A has no B.k,
/// so it cannot reach the output. Restrict the proof to a strict built-in
/// comparison between the two base relations, with no residual terms.
fn discard_unmatched_prefix(node: &mut LogicalOperator<'_>) {
    let LogicalOperator::Join {
        kind: JoinKind::Right,
        left,
        right,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return;
    };
    if !on_probes.is_empty() {
        return;
    }
    let [
        Predicate::Compare {
            left: a,
            right: b,
            operator,
            ..
        },
    ] = conditions.as_slice()
    else {
        return;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return;
    }
    let (Expr::Column(query::ColumnRef::Column(a)), Expr::Column(query::ColumnRef::Column(b))) =
        (a, b)
    else {
        return;
    };
    let LogicalOperator::Scan { relation: c, .. } = right.as_ref() else {
        return;
    };
    let LogicalOperator::Join { right, kind, .. } = left.as_mut() else {
        return;
    };
    let LogicalOperator::Scan {
        relation: middle, ..
    } = right.as_ref()
    else {
        return;
    };
    if *kind == JoinKind::Full
        && ((a.relation == *middle && b.relation == *c)
            || (b.relation == *middle && a.relation == *c))
    {
        *kind = JoinKind::Right;
    }
}
