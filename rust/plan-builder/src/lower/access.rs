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

//! Choose storage access for bound predicates and join keys.

mod intervals;
pub use intervals::integer_intervals;
pub(super) use optimizer::physical_planner::scan::match_predicate;

use catalog_types::FulltextIndex;
use physical_plan::IndexSearch;
use physical_plan::PrimaryKeySelection;
use query::{ColumnRef, Comparison, Expr, Predicate, RelationIndex};

pub(super) enum AccessStrategy<I> {
    Base(PrimaryKeySelection),
    Point(Vec<physical_plan::KeyArgument>),
    Index { storage: I, value: IndexSearch },
    ParallelScan,
    Fulltext { index: FulltextIndex, matched: query::FulltextMatch, output: u64 },
}

pub(super) use optimizer::access::search_keys;
use optimizer::access::SearchKey;
/// Select a single cross-input integer key from a conjunction above a
/// joined prefix. Any other tests must be rechecked before marking a hit.
pub fn full_hash_clause(conditions: &[Predicate], right_range: usize) -> Option<(usize, &Expr, &Expr)> {
    if conditions.len() < 2 || right_range < 2 {
        return None;
    }
    let mut candidates = conditions.iter().enumerate().filter_map(|(i, p)| {
        let Predicate::Compare { left, right, operator, .. } = p else { return None };
        let (Expr::Column(ColumnRef::Column(x)), Expr::Column(ColumnRef::Column(y))) = (left, right)
            else { return None };
        if key_comparison(*operator) != Some(Comparison::Eq)
            || !left.sql_type()?.is_signed_integer() || !right.sql_type()?.is_signed_integer() {
            return None;
        }
        if x.relation.0 < right_range && y.relation.0 == right_range {
            Some((i, left, right))
        } else if y.relation.0 < right_range && x.relation.0 == right_range {
            Some((i, right, left))
        } else {
            None
        }
    });
    let key = candidates.next()?;
    candidates.next().is_none().then_some(key)
}

pub use optimizer::access::key_comparison;


use optimizer::physical_planner::scan::IndexKey;

pub(super) fn bind_key(key: IndexKey) -> IndexSearch {
    match key {
        IndexKey::Tuple(key) => IndexSearch::Tuple(key),
        IndexKey::Point(value) => IndexSearch::Point(value),
        IndexKey::SignedRange { lower, upper } => IndexSearch::SignedRange { lower, upper },
    }
}

pub(super) fn index_search_key(
    filter: &[SearchKey<'_>], column_id: u64, use_range: bool,
) -> Option<IndexSearch> {
    optimizer::access::index_search_key(filter, column_id, use_range).map(bind_key)
}

pub(super) use optimizer::physical_planner::join::placement::{prefix_filter, selective_outer, JoinPrefix};

/// An integer attribute of an anonymous result row can use the same
/// equality semantics as a signed table key. Keep the full ON test too.
pub(super) fn record_keys(
    condition: &Predicate, inner: RelationIndex, slots: &[Vec<u64>],
) -> Option<(physical_plan::RecordKey, physical_plan::RecordKey)> {
    let Predicate::Compare { operator, left, right, .. } = condition else { return None };
    if key_comparison(*operator) != Some(Comparison::Eq) { return None; }
    let field = |expr: &Expr| {
        let Expr::Call { function: query::Function::Field(index), operands, return_type, .. } = expr else { return None };
        let [Expr::Column(ColumnRef::Column(var))] = operands.as_ref() else { return None };
        let query::ColumnIdentity::Output(column) = var.identity else { return None };
        let (_, ty) = var.column_type.sql_type.record_fields()?.get(*index)?;
        if ty != return_type || !ty.is_signed_integer() { return None; }
        Some((var.relation, physical_plan::RecordKey {
            input: physical_expr::InputSlot(column.0), field: *index, ty: ty.oid(),
        }))
    };
    let (a,b) = (field(left)?, field(right)?);
    let ((rel, mut lhs), (rhs_rel, rhs)) = if a.0 == inner { (b, a) } else { (a, b) };
    if rhs_rel != inner || rel.0 >= inner.0 || lhs.input.0 >= slots.get(rel.0)?.len() { return None; }
    lhs.input.0 += slots[..rel.0].iter().map(Vec::len).sum::<usize>();
    Some((lhs, rhs))
}

pub(super) use optimizer::access::{hash_equality, join_equality, join_keys};
