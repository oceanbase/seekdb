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

//! Group and merge alternatives for a pair of scans.
use super::Requirements;
use crate::{LogicalOperator, ScanBinding, Statistics, access};
use query::{ColumnRef, Comparison, Expr, JoinKind, RelationIndex};
use sql_types::{ColumnDesc, Oid};

#[derive(Clone)]
pub struct Multiplicity {
    pub keys: [u64; 2],
    pub index: Option<Oid>,
    pub equality: usize,
    pub column: ColumnDesc,
}

#[derive(Clone)]
pub struct Runs {
    pub column: u64,
    pub index: Oid,
}

#[derive(Clone, Copy)]
pub enum Bound {
    All,
    Signed(Comparison, i64),
    Tuple(Comparison, i64),
}
#[derive(Clone, Copy)]
pub struct Partial {
    pub columns: [u64; 2],
    pub indexes: [(Oid, Bound); 2],
}

#[derive(Clone, Default)]
pub struct Group {
    pub counted: Option<Multiplicity>,
    pub runs: Option<Runs>,
    pub partial: Option<Partial>,
}

fn local(expr: &Expr) -> bool {
    match expr {
        Expr::Column(ColumnRef::Column(v)) => v.relation.0 == 1,
        Expr::Column(_)
        | Expr::OuterColumn { .. }
        | Expr::Subquery { .. }
        | Expr::OutputRef { .. } => false,
        _ => !expr.any_child(|c| !local(c)),
    }
}

fn cardinality_only(spec: &Requirements<'_>) -> bool {
    spec.group_keys.is_empty()
        && spec.group_sets.is_empty()
        && spec.having.is_empty()
        && spec.order.is_empty()
        && !spec.projection.is_empty()
        && spec.projection.iter().all(|t| {
            matches!(&t.expression,Expr::Aggregate(a)
        if a.arguments.is_empty() && a.filter.is_none() && a.order.is_empty() && !a.distinct)
        })
}

fn count(spec: &Requirements<'_>) -> Option<Multiplicity> {
    if !cardinality_only(spec) {
        return None;
    }
    let mut result = None;
    for (equality, p) in spec.filter.iter().enumerate() {
        if let Some((column, id)) = access::join_equality(p, RelationIndex(1)) {
            if column.relation.0 != 0
                || !column.column_type.sql_type.is_signed_integer()
                || result.is_some()
            {
                return None;
            }
            result = Some(Multiplicity {
                keys: [column.catalog_id()?.0, id],
                column: column.column_type,
                index: None,
                equality,
            })
        } else if p.uses_parameter() || !p.is_immutable() || p.any_child(|e| !local(e)) {
            return None;
        }
    }
    result
}

fn partial<C: Statistics>(
    catalog: &mut C,
    left: &ScanBinding<'_>,
    right: &ScanBinding<'_>,
    conditions: &[query::Predicate],
    spec: &Requirements<'_>,
) -> Result<Option<Partial>, C::Error> {
    let mut local = [Vec::new(), Vec::new()];
    for mut p in spec.filter.iter().cloned() {
        let mut side = None;
        let mut valid = p.is_immutable();
        p.substitute_columns(&mut |mut v, level| {
            valid &= level == 0 && v.relation.0 < 2 && side.is_none_or(|s| s == v.relation.0);
            side = Some(v.relation.0);
            v.relation = RelationIndex(0);
            Some(Expr::Column(ColumnRef::Column(v)))
        });
        let Some(i) = side.filter(|_| valid) else {
            return Ok(None);
        };
        local[i].push(p);
    }
    if local.iter().any(Vec::is_empty) {
        return Ok(None);
    }
    for p in conditions {
        let Some((var, b)) = access::join_equality(p, RelationIndex(1)) else {
            continue;
        };
        let Some(a) = var.catalog_id() else { continue };
        if var.relation.0 != 0 || var.column_type.sql_type.builtin() != Some(Oid::INT4) {
            continue;
        }

        catalog.prepare_access(left, &[])?;
        catalog.prepare_access(right, &[])?;
        let Some(first) = catalog.partial_access(left, a.0, &local[0])? else {
            continue;
        };
        let Some(second) = catalog.partial_access(right, b, &local[1])? else {
            continue;
        };
        return Ok(Some(Partial {
            columns: [a.0, b],
            indexes: [first, second],
        }));
    }
    Ok(None)
}

pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    spec: &Requirements<'_>,
    independent: bool,
    startup: bool,
) -> Result<Option<Box<Group>>, C::Error> {
    let LogicalOperator::Join {
        left,
        right,
        conditions,
        kind: JoinKind::Inner,
        on_probes,
        ..
    } = node
    else {
        return Ok(None);
    };
    let (LogicalOperator::Scan { table: left, .. }, LogicalOperator::Scan { table: right, .. }) =
        (left.as_ref(), right.as_ref())
    else {
        return Ok(None);
    };
    if !on_probes.is_empty() {
        return Ok(None);
    }
    let mut result = Group::default();
    let methods = catalog.join_methods();
    if methods.hash && conditions.is_empty() {
        if let Some(mut path) = count(spec) {
            if catalog.index_scans_enabled() {
                catalog.prepare_access(left, &[])?;
                let column = path.keys[0];
                path.index = catalog
                    .ordered_access(left, &[column], &[column], true)?
                    .filter(|p| !p.fetch_heap && p.positions == [0])
                    .map(|p| p.index);
            }
            result.counted = Some(path)
        }
    }
    if independent
        && methods.merge
        && !methods.hash
        && !methods.nested_loop
        && catalog.index_scans_enabled()
    {
        if !startup && !spec.filter.is_empty() {
            result.partial = partial(catalog, left, right, conditions, spec)?;
        }
        if catalog.eager_aggregate_enabled()
            && spec.group_keys.len() >= 2
            && spec.group_sets.is_empty()
        {
            for test in conditions.iter().chain(spec.filter) {
                let Some((_, column)) = access::join_equality(test, RelationIndex(1)) else {
                    continue;
                };
                catalog.prepare_access(right, &[])?;
                if let Some(path) = catalog
                    .ordered_access(right, &[column], &[column], false)?
                    .filter(|p| !p.fetch_heap && p.positions == [0])
                {
                    result.runs = Some(Runs {
                        column,
                        index: path.index,
                    });
                    break;
                }
            }
        }
    }
    Ok(
        (result.counted.is_some() || result.runs.is_some() || result.partial.is_some())
            .then(|| Box::new(result)),
    )
}
