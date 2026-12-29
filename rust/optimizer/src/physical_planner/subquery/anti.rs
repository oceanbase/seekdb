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

//! NOT IN is a two-valued anti join only if every component is known
//! non-null. Use validated read metadata, not the write-side restriction
//! (NOT VALID permits pre-existing nulls).
use crate::physical_planner::JoinMethods;
use crate::{LogicalOperator, Statistics, SubqueryTest, access};
use catalog_types::Column;
use query::{ColumnRef, Comparison, Expr, Predicate};

fn fields(expr: &Expr) -> &[Expr] {
    match expr {
        Expr::Row(items) => items,
        other => std::slice::from_ref(other),
    }
}

pub fn key(expr: &Expr, columns: &[Column], predicates: &[Predicate]) -> Option<u64> {
    let Expr::Column(ColumnRef::Column(v)) = expr else {
        return None;
    };
    let id = v.catalog_id()?.0;
    let column = columns.iter().find(|c| c.id == id)?;
    if v.relation.0 != 0 || !column.column_type.sql_type.is_signed_integer() {
        return None;
    }
    if !column.not_null_for_read
        && !predicates
            .iter()
            .any(|p| matches!(p,Predicate::NullTest{ row_width: None,operand,negated:true} if operand==expr))
    {
        return None;
    }
    Some(id)
}

pub enum AntiJoin {
    NestedLoop,
    Hash { outer: u64, inner: u64 },
    Merge { keys: Vec<(u64, u64)> },
}

pub(super) fn select<C: Statistics>(
    catalog: &C,
    outer: &LogicalOperator<'_>,
    inner: &LogicalOperator<'_>,
    predicates: &[Predicate],
    test: &SubqueryTest,
    negated: bool,
) -> Result<Option<AntiJoin>, C::Error> {
    let (LogicalOperator::Scan { table: left, .. }, LogicalOperator::Scan { table: right, .. }) =
        (outer, inner)
    else {
        return Ok(None);
    };
    if !matches!(test, SubqueryTest::Quantified { .. }) {
        return Ok(None);
    }
    Ok(method(
        catalog.join_methods(),
        catalog.scan_metadata(left)?.columns,
        catalog.scan_metadata(right)?.columns,
        predicates,
        test,
        negated,
    ))
}

fn method(
    enabled: JoinMethods,
    columns: &[Column],
    inner: &[Column],
    predicates: &[Predicate],
    test: &SubqueryTest,
    negated: bool,
) -> Option<AntiJoin> {
    let SubqueryTest::Quantified {
        left,
        right,
        operator,
        any,
    } = test
    else {
        return None;
    };
    let op = access::key_comparison(*operator)?;
    let ordered = negated
        && *any
        && matches!(
            op,
            Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge
        );
    if !(ordered || (!negated && !*any && op == Comparison::Ne))
        || fields(left).len()!=fields(right).len()
        || predicates.iter().any(|p| !matches!(p,Predicate::NullTest{ row_width: None,operand,negated:true} if fields(right).contains(operand)))
    {return None;}
    let keys = fields(left)
        .iter()
        .zip(fields(right))
        .map(|(l, r)| Some((key(l, columns, &[])?, key(r, inner, predicates)?)))
        .collect::<Option<Vec<_>>>()?;
    if ordered {
        return Some(AntiJoin::NestedLoop);
    }
    let &(outer, inner) = keys.first()?;
    let method = if enabled.merge && (keys.len() > 1 || !enabled.hash) {
        AntiJoin::Merge { keys }
    } else if enabled.hash {
        AntiJoin::Hash { outer, inner }
    } else {
        return None;
    };
    Some(method)
}

// A right-only test can use the base table nullability before a left join
// introduces its null-extended rows. The caller still checks independence.
pub(in crate::physical_planner) fn restriction<C: Statistics>(
    catalog: &C,
    right: &LogicalOperator<'_>,
    conditions: &[Predicate],
    id: usize,
    probe: &crate::RowProbe<'_>,
) -> Result<Option<AntiJoin>, C::Error> {
    let LogicalOperator::Scan {
        relation, table, ..
    } = right
    else {
        return Ok(None);
    };
    let LogicalOperator::Scan { table: source, .. } = &probe.input else {
        return Ok(None);
    };
    let [
        Predicate::Not(Expr::Call {
            function: query::Function::ArrayMember,
            operands,
            ..
        }),
    ] = conditions
    else {
        return Ok(None);
    };
    let [
        Expr::Subquery { index, .. },
        Expr::Column(ColumnRef::Column(subject)),
    ] = operands.as_ref()
    else {
        return Ok(None);
    };
    if *index != id || subject.relation != *relation {
        return Ok(None);
    }
    let mut subject = subject.clone();
    subject.relation = query::RelationIndex(0);
    let test = SubqueryTest::Quantified {
        left: Expr::Column(ColumnRef::Column(subject)),
        right: probe.target.expression.clone(),
        operator: query::ComparisonOperator::Native(Comparison::Ne),
        any: false,
    };
    Ok(method(
        catalog.join_methods(),
        catalog.scan_metadata(table)?.columns,
        catalog.scan_metadata(source)?.columns,
        &[],
        &test,
        false,
    ))
}

pub struct PointAnti {
    pub column: u64,
    pub index: sql_types::Oid,
}

pub(super) fn point<C: Statistics>(
    catalog: &mut C,
    inner: &LogicalOperator<'_>,
    test: &SubqueryTest,
    predicates: &[Predicate],
    anti: Option<&AntiJoin>,
) -> Result<Option<PointAnti>, C::Error> {
    let LogicalOperator::Scan { table, .. } = inner else {
        return Ok(None);
    };
    let column = match (test, anti) {
        (
            SubqueryTest::Quantified {
                left: Expr::Column(_),
                right: Expr::Column(_),
                ..
            },
            Some(AntiJoin::Hash { inner, .. }),
        ) => *inner,
        (SubqueryTest::Exists { negated: true }, _) => {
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
            if access::key_comparison(*operator) != Some(Comparison::Eq) {
                return Ok(None);
            }
            let (outer, inner) = if left.references_outer() {
                (left, right)
            } else {
                (right, left)
            };
            let (
                Expr::OuterColumn {
                    levels: 1,
                    value: ColumnRef::Column(a),
                },
                Expr::Column(ColumnRef::Column(b)),
            ) = (outer, inner)
            else {
                return Ok(None);
            };
            if !a.column_type.sql_type.is_signed_integer()
                || !b.column_type.sql_type.is_signed_integer()
            {
                return Ok(None);
            }
            let Some(column) = b.catalog_id() else {
                return Ok(None);
            };
            column.0
        }
        _ => return Ok(None),
    };
    catalog.prepare_access(table, &[])?;
    Ok(catalog
        .strict_point_access(table, column)?
        .map(|index| PointAnti { index, column }))
}

pub struct RightAnti {
    pub bitmap: sql_types::Oid,
    pub index: sql_types::Oid,
    pub exclusion: u64,
    pub candidate: u64,
    pub comparison: Comparison,
    pub value: i64,
}

pub(super) fn right<C: Statistics>(
    catalog: &mut C,
    outer: &LogicalOperator<'_>,
    inner: &LogicalOperator<'_>,
    predicates: &[Predicate],
    filters: &[Predicate],
) -> Result<Option<RightAnti>, C::Error> {
    let methods = catalog.join_methods();
    if !methods.merge
        || methods.hash
        || methods.nested_loop
        || !catalog.index_scans_enabled()
        || !catalog.sort_enabled()
    {
        return Ok(None);
    }
    let (
        LogicalOperator::Scan {
            table, lock: None, ..
        },
        LogicalOperator::Scan {
            table: excluded, ..
        },
    ) = (outer, inner)
    else {
        return Ok(None);
    };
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
    if access::key_comparison(*operator) != Some(Comparison::Eq) {
        return Ok(None);
    }
    let (a, b) = match (left, right) {
        (
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(a),
            },
            Expr::Column(ColumnRef::Column(b)),
        )
        | (
            Expr::Column(ColumnRef::Column(b)),
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(a),
            },
        ) => (a, b),
        _ => return Ok(None),
    };
    let [
        Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            operator,
            right: Expr::SignedInteger { value, .. },
            ..
        },
    ] = filters
    else {
        return Ok(None);
    };
    if [a, b, v]
        .iter()
        .any(|var| var.relation.0 != 0 || !var.column_type.sql_type.is_signed_integer())
    {
        return Ok(None);
    }
    let Some(
        comparison @ (Comparison::Lt
        | Comparison::Le
        | Comparison::Gt
        | Comparison::Ge
        | Comparison::Eq),
    ) = access::key_comparison(*operator)
    else {
        return Ok(None);
    };
    let (Some(a), Some(b), Some(v)) = (a.catalog_id(), b.catalog_id(), v.catalog_id()) else {
        return Ok(None);
    };
    catalog.prepare_access(table, &[])?;
    if catalog.bitmap_access(table, v.0)?.is_none() {
        return Ok(None);
    }
    catalog.prepare_access(excluded, &[])?;
    let signed = |path: &crate::physical_planner::scan::OrderedIndex| {
        !path.fetch_heap && path.positions == [0]
    };
    let Some(index) = catalog
        .ordered_access(excluded, &[b.0], &[b.0], true)?
        .filter(signed)
    else {
        return Ok(None);
    };
    let Some(bitmap) = catalog
        .ordered_access(table, &[v.0], &[v.0], true)?
        .filter(signed)
    else {
        return Ok(None);
    };
    Ok(Some(RightAnti {
        bitmap: bitmap.index,
        index: index.index,
        exclusion: b.0,
        candidate: a.0,
        comparison,
        value: *value,
    }))
}
