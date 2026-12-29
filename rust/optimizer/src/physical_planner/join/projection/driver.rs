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

//! Driver keys for a dependent VALUES list or a nested projection.
use crate::{LogicalOperator, Statistics, access};
use LogicalOperator::*;
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate};
use sql_types::Oid;

#[derive(Clone, Copy)]
pub struct ValuesPath {
    pub columns: [u64; 2],
    pub indexes: [Oid; 2],
    pub single: bool,
    pub memoize: bool,
}

#[derive(Clone, Copy)]
pub enum Projection {
    Constant,
    Forward(Oid),
}

fn driver(node: &LogicalOperator<'_>, column: &mut Option<u64>) -> bool {
    let Project { input, columns, .. } = node else {
        return false;
    };
    let [entry] = columns.as_slice() else {
        return false;
    };
    if matches!(input.as_ref(), OneRow) {
        match &entry.expression {
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(v),
            } if v.relation.0 == 0 => {
                let Some(id) = v.catalog_id() else {
                    return false;
                };
                *column.get_or_insert(id.0) == id.0
            }
            Expr::SignedInteger { .. } | Expr::Literal(_) => true,
            _ => false,
        }
    } else {
        false
    }
}

pub(super) fn values<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
) -> Result<Option<ValuesPath>, C::Error> {
    let Join {
        left: pair,
        right,
        conditions,
        kind: JoinKind::Inner,
        ..
    } = node
    else {
        return Ok(None);
    };
    let Join {
        left,
        right: lookup,
        conditions: cross,
        kind: JoinKind::Inner,
        ..
    } = pair.as_ref()
    else {
        return Ok(None);
    };
    let (
        Scan { table: a, .. },
        Scan { table: b, .. },
        Inline {
            input,
            lateral: true,
            ..
        },
    ) = (left.as_ref(), lookup.as_ref(), right.as_ref())
    else {
        return Ok(None);
    };
    if !cross.is_empty() || !catalog.index_scans_enabled() {
        return Ok(None);
    }
    let [
        Predicate::Compare {
            operator,
            left: Expr::Column(ColumnRef::Column(l)),
            right: Expr::Column(ColumnRef::Column(r)),
            ..
        },
    ] = conditions.as_slice()
    else {
        return Ok(None);
    };
    let (key, out) = if l.relation.0 == 1 { (l, r) } else { (r, l) };
    if key.relation.0 != 1
        || out.relation.0 != 2
        || access::key_comparison(*operator) != Some(Comparison::Eq)
    {
        return Ok(None);
    }
    let Some(lookup) = key.catalog_id() else {
        return Ok(None);
    };
    let mut column = None;
    let methods = catalog.join_methods();
    let single = match input.as_ref() {
        Project { input: child, .. } if matches!(child.as_ref(), Set { values: true, .. }) => {
            let Set { branches, .. } = child.as_ref() else {
                unreachable!()
            };
            if !branches
                .iter()
                .all(|(branch, _)| driver(branch, &mut column))
            {
                return Ok(None);
            }
            branches.len() == 1
        }
        node if driver(node, &mut column) => true,
        _ => return Ok(None),
    };
    if single && !methods.merge || !single && !methods.nested_loop {
        return Ok(None);
    }
    let Some(column) = column else {
        return Ok(None);
    };
    let columns = [column, lookup.0];
    let mut indexes = Vec::new();
    for (source, id) in [a, b].into_iter().zip(columns) {
        catalog.prepare_access(source, &[])?;
        let Some(index) = catalog
            .ordered_access(source, &[id], &[id], true)?
            .filter(|index| !index.fetch_heap && index.positions == [0])
        else {
            return Ok(None);
        };
        indexes.push(index.index);
    }
    Ok(Some(ValuesPath {
        columns,
        indexes: [indexes[0], indexes[1]],
        single,
        memoize: !single && catalog.memoize_enabled(),
    }))
}

pub(super) fn projected<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
) -> Result<Option<Projection>, C::Error> {
    let Join {
        left,
        right,
        kind: JoinKind::Left,
        ..
    } = node
    else {
        return Ok(None);
    };
    let Inline {
        input,
        lateral: false,
        ..
    } = right.as_ref()
    else {
        return Ok(None);
    };
    let Project { input, .. } = input.as_ref() else {
        return Ok(None);
    };
    let Join {
        right,
        kind: JoinKind::Left,
        ..
    } = input.as_ref()
    else {
        return Ok(None);
    };
    if matches!(left.as_ref(), Scan { .. }) {
        return Ok(Some(Projection::Constant));
    }
    if !catalog.index_scans_enabled() {
        return Ok(None);
    }
    let Inline {
        input,
        lateral: false,
        ..
    } = right.as_ref()
    else {
        return Ok(None);
    };
    let Project { input, columns, .. } = input.as_ref() else {
        return Ok(None);
    };
    let Scan { table, .. } = input.as_ref() else {
        return Ok(None);
    };
    let [entry] = columns.as_slice() else {
        return Ok(None);
    };
    let Expr::Column(ColumnRef::Column(v)) = &entry.expression else {
        return Ok(None);
    };
    let Some(id) = v.catalog_id() else {
        return Ok(None);
    };
    Ok(catalog
        .positive_access(table, id.0)?
        .map(Projection::Forward))
}
