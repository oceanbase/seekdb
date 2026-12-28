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

//! Compare probe access with the original quantifier and null semantics
//! intact. A covered key alone is insufficient to remove a negative test.
use crate::physical_planner::scan::choose::covering::key as covering;
use crate::{LogicalOperator, Statistics, SubqueryTest, access};
use query::{ColumnRef, Comparison, Expr, Predicate};
use sql_types::Oid;

pub enum Member {
    Covered(Oid),
    Hash { index: Option<Oid>, unique: bool },
    Stream { index: Option<Oid> },
}

pub enum ComparisonProbe {
    Floating,
    Text { inner: u64, keys: Vec<(Expr, bool)> },
}

fn column(e: &Expr) -> Option<u64> {
    let Expr::Column(ColumnRef::Column(v)) = e else {
        return None;
    };
    (v.relation.0 == 0 && v.column_type.sql_type.is_signed_integer()).then_some(v.catalog_id()?.0)
}

pub(super) fn member<C: Statistics>(
    catalog: &mut C,
    outer: &LogicalOperator<'_>,
    inner: &LogicalOperator<'_>,
    predicates: &[Predicate],
    test: &SubqueryTest,
    negated: bool,
    unique: bool,
    stream: bool,
    only_constants: bool,
) -> Result<Option<Member>, C::Error> {
    let (key, positive) = match test {
        SubqueryTest::Exists { .. } => {
            let [
                Predicate::Compare {
                    left,
                    right,
                    operator,
                    ..
                },
            ] = predicates
            else {
                return Ok(None);
            };
            let (outer, key) = if left.references_outer() {
                (left, right)
            } else {
                (right, left)
            };
            if access::key_comparison(*operator) != Some(Comparison::Eq)
                || !matches!(outer,Expr::OuterColumn{levels:1,value:ColumnRef::Column(v)} if v.column_type.sql_type.is_signed_integer())
            {
                return Ok(None);
            }
            (key, false)
        }
        SubqueryTest::Quantified {
            left,
            right,
            operator,
            any,
        } => {
            if !predicates.is_empty()
                || access::key_comparison(*operator)
                    != Some(if *any { Comparison::Eq } else { Comparison::Ne })
            {
                return Ok(None);
            }
            let Some(probe) = column(left) else {
                return Ok(None);
            };
            if stream {
                let index = if only_constants {
                    covering(catalog, outer, probe)?
                } else {
                    None
                };
                return Ok(Some(Member::Stream { index }));
            }
            (right, *any && !negated)
        }
    };
    let Some(key) = column(key) else {
        return Ok(None);
    };
    let index = if unique {
        None
    } else {
        covering(catalog, inner, key)?
    };
    Ok(if positive && (unique || index.is_some()) {
        Some(Member::Hash { unique, index })
    } else {
        index.map(Member::Covered)
    })
}

pub(super) fn comparison<C: Statistics>(
    catalog: &C,
    inner: &LogicalOperator<'_>,
    test: &SubqueryTest,
    positive: bool,
) -> Result<Option<ComparisonProbe>, C::Error> {
    let SubqueryTest::Quantified {
        operator,
        left,
        right,
        any: true,
    } = test
    else {
        return Ok(None);
    };
    if let query::ComparisonOperator::UserComparison(oid) = operator {
        if let Some(function) = catalog.comparison_function(*oid)? {
            if let (Some(keys), Expr::Column(ColumnRef::Column(v))) =
                (function.text_probe_keys(left, right), right)
            {
                if let Some(column) = v.catalog_id() {
                    return Ok(Some(ComparisonProbe::Text {
                        inner: column.0,
                        keys,
                    }));
                }
            }
        }
    }
    if !positive
        || !catalog.join_methods().hash
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || left.is_volatile()
        || left.references_outer()
        || ![left, right].iter().all(|e| {
            matches!(
                e.sql_type().and_then(|t| t.builtin()),
                Some(Oid::FLOAT4 | Oid::FLOAT8)
            )
        })
        || !matches!(right,Expr::Column(ColumnRef::Column(v)) if v.identity==query::ColumnIdentity::Output(query::OutputOrdinal(0)))
    {
        return Ok(None);
    }
    use LogicalOperator::*;
    let Inline { input, .. } = inner else {
        return Ok(None);
    };
    let mut node = input.as_ref();
    while let Order { input, .. }
    | Limit { input, .. }
    | Distinct { input, .. }
    | Page { input, .. } = node
    {
        node = input.as_ref()
    }
    Ok(matches!(node,Project{columns,..}|Aggregate{columns,..}|Window{columns,..} if columns.len()==1).then_some(ComparisonProbe::Floating))
}
