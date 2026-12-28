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

//! Plan positive membership and correlated EXISTS using logical column ids.
//! NOT IN retains its three-valued comparison even if the layouts align.
use super::{Keys, LeafGroups, filtered_rows, local, local_filter};
use crate::{LogicalOperator, ScanBinding, Statistics, SubqueryTest, access};
use query::{ColumnRef, Expr, Predicate};
use sql_types::Oid;

pub enum Membership {
    Driver {
        merge: bool,
        leaves: Vec<(usize, Option<Oid>)>,
    },
    Overlap {
        routes: Vec<[u64; 2]>,
        groups: LeafGroups,
        anti: bool,
    },
    Computed {
        leaves: Vec<usize>,
        merge: bool,
    },
    Columns(Vec<Leaf>),
    Bitmap(Bitmap),
}

pub struct Leaf {
    pub position: usize,
    pub buffered: bool,
}

fn equality(p: &Predicate) -> Option<[u64; 2]> {
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = p
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    let (a, b) = (left.sql_type()?, right.sql_type()?);
    if !(a.is_signed_integer() && a == b)
        && ![a, b].iter().all(|ty| {
            matches!(ty.oid(), Oid::TEXT | Oid::VARCHAR)
                && ty.text_collation() == Some(charset::TextCollation::C)
        })
    {
        return None;
    }
    let (x, y) = if left.references_outer() {
        (left, right)
    } else {
        (right, left)
    };
    let Expr::OuterColumn {
        levels: 1,
        value: ColumnRef::Column(l),
    } = x
    else {
        return None;
    };
    let Expr::Column(ColumnRef::Column(r)) = y else {
        return None;
    };
    Some([l.catalog_id()?.0, r.catalog_id()?.0])
}

fn integer_pair(p: &Predicate) -> Option<[u64; 2]> {
    let Predicate::Compare {
        operator,
        left,
        right,
        ..
    } = p
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq)
        || ![left, right]
            .iter()
            .all(|e| e.sql_type().is_some_and(|t| t.is_signed_integer()))
    {
        return None;
    }
    let (outer, inner) = if left.references_outer() {
        (left, right)
    } else {
        (right, left)
    };
    let Expr::OuterColumn {
        levels: 1,
        value: ColumnRef::Column(a),
    } = outer
    else {
        return None;
    };
    let Expr::Column(ColumnRef::Column(b)) = inner else {
        return None;
    };
    Some([a.catalog_id()?.0, b.catalog_id()?.0])
}

pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    outer: &LogicalOperator<'_>,
    inner: &LogicalOperator<'_>,
    test: &SubqueryTest,
    conditions: &[Predicate],
    filters: &[Predicate],
    order: &[query::SortKey],
) -> Result<Option<Membership>, C::Error> {
    let methods = catalog.join_methods();
    let merge = !methods.hash && methods.merge && !methods.nested_loop && catalog.sort_enabled();
    if !methods.partitionwise || !(methods.hash || merge) {
        return Ok(None);
    }
    let LogicalOperator::Scan {
        table: left,
        lock: None,
        ..
    } = outer
    else {
        return Ok(None);
    };
    let LogicalOperator::Scan { table: right, .. } = inner else {
        if order.len() != 1
            || !conditions.is_empty()
            || !catalog.sort_enabled()
            || !(merge || methods.nested_loop && methods.merge && catalog.index_scans_enabled())
        {
            return Ok(None);
        }
        return driver(catalog, left, inner, test, merge);
    };
    if !filters.iter().all(|p| local_filter(p) == Some(0)) {
        return Ok(None);
    }
    let tables: [&ScanBinding<'_>; 2] = [left, right];
    for table in tables {
        catalog.prepare_access(table, &[])?;
    }
    let bounds = i64::MIN..=i64::MAX;
    let (keys, rhs) = match test {
        SubqueryTest::Quantified {
            left: lhs @ Expr::Column(ColumnRef::Column(column)),
            right: rhs,
            operator,
            any: true,
        } if access::key_comparison(*operator) == Some(query::Comparison::Eq)
            && conditions.iter().all(|p| local_filter(p) == Some(0)) =>
        {
            if matches!(rhs, Expr::Call { .. })
                && lhs.sql_type() == rhs.sql_type()
                && local(lhs, 0).is_some()
                && local(rhs, 0).is_some()
            {
                let pairs =
                    catalog.aligned_leaves(tables, Keys::Expressions(&[[lhs, rhs]]), bounds)?;
                return Ok((!pairs.is_empty()).then(|| Membership::Computed {
                    leaves: pairs.into_iter().map(|p| p.position).collect(),
                    merge,
                }));
            }
            if !methods.hash
                || ![lhs, rhs]
                    .iter()
                    .all(|e| e.sql_type().is_some_and(|t| t.is_signed_integer()))
            {
                return Ok(None);
            }
            let Some(a) = column.catalog_id() else {
                return Ok(None);
            };
            let b = match rhs {
                Expr::Column(ColumnRef::Column(v)) => v.catalog_id().map(|id| id.0),
                Expr::OutputRef { index, .. } => catalog
                    .scan_metadata(right)?
                    .columns
                    .get(index.0)
                    .map(|c| c.id),
                _ => None,
            };
            let Some(b) = b else { return Ok(None) };
            ([a.0, b], conditions)
        }
        SubqueryTest::Exists { negated } if methods.hash && !conditions.is_empty() => {
            if let Some(routes) = conditions.iter().map(equality).collect::<Option<Vec<_>>>() {
                let groups = catalog.join_groups(
                    tables,
                    &routes,
                    [filters, &[]],
                    Some(query::PartitionJoinBounds {
                        preserve: [*negated, false],
                        interval: None,
                    }),
                )?;
                if !groups.is_empty() {
                    return Ok(Some(Membership::Overlap {
                        routes,
                        groups,
                        anti: *negated,
                    }));
                }
            }
            if *negated
                && conditions.len() >= 2
                && methods.nested_loop
                && catalog.index_scans_enabled()
                && conditions
                    .iter()
                    .chain(filters)
                    .all(Predicate::is_immutable)
            {
                return bitmap(catalog, tables, conditions, filters);
            }
            let [condition] = conditions else {
                return Ok(None);
            };
            let Some(keys) = integer_pair(condition) else {
                return Ok(None);
            };
            (keys, &[][..])
        }
        _ => return Ok(None),
    };
    let pairs = catalog.aligned_leaves(tables, Keys::Columns(keys), bounds)?;
    let mut leaves = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let position = pair.position;
        let n = filtered_rows(catalog, left, position, filters, pair.rows[0])?.round();
        let m = filtered_rows(catalog, right, position, rhs, pair.rows[1])?.round();
        leaves.push(Leaf {
            position,
            buffered: methods.nested_loop && n * m < n + m,
        });
    }
    Ok((!leaves.is_empty()).then_some(Membership::Columns(leaves)))
}

pub struct Bitmap {
    pub route: usize,
    pub intersection: bool,
    pub leaves: Vec<(usize, Vec<Oid>)>,
}

fn bitmap_column(test: &Predicate) -> Option<u64> {
    let Predicate::Compare {
        operator,
        left,
        right,
        ..
    } = test
    else {
        return None;
    };
    if operator.operation() != Some(query::Comparison::Eq)
        || left.sql_type() != right.sql_type()
        || !left.sql_type()?.is_signed_integer()
    {
        return None;
    }
    let (column, other) = match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), other)
        | (other, Expr::Column(ColumnRef::Column(v))) => (v, other),
        _ => return None,
    };
    if other.depends_on_row() && !other.references_outer() {
        return None;
    }
    Some(column.catalog_id()?.0)
}

fn bitmap<C: Statistics>(
    catalog: &C,
    tables: [&ScanBinding<'_>; 2],
    tests: &[Predicate],
    filters: &[Predicate],
) -> Result<Option<Membership>, C::Error> {
    for (route, test) in tests.iter().enumerate() {
        let Some(keys) = integer_pair(test) else {
            continue;
        };
        let bounds = match access::index_search_key(&access::search_keys(filters), keys[0], true) {
            Some(crate::physical_planner::scan::IndexKey::SignedRange { lower, upper }) => {
                lower..=upper
            }
            _ => i64::MIN..=i64::MAX,
        };
        let pairs = catalog.aligned_leaves(tables, Keys::Columns(keys), bounds)?;
        if pairs.is_empty() {
            continue;
        }
        let terms = tests
            .iter()
            .enumerate()
            .filter_map(|(i, p)| (i != route).then_some(p))
            .collect::<Vec<_>>();
        let (intersection, columns) = match terms.as_slice() {
            [Predicate::Logical { operator, operands }] => (
                *operator == query::LogicalOperator::And,
                operands
                    .iter()
                    .map(|expr| match expr {
                        Expr::Predicate(p) => bitmap_column(p),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>(),
            ),
            _ => (true, terms.iter().map(|p| bitmap_column(p)).collect()),
        };
        let Some(columns) = columns.filter(|c| c.len() >= 2) else {
            return Ok(None);
        };
        let mut leaves = Vec::with_capacity(pairs.len());
        for pair in pairs {
            let mut indexes = Vec::new();
            for &column in &columns {
                let Some(index) = catalog.leaf_bitmap(tables[1], pair.position, column, false)?
                else {
                    return Ok(None);
                };
                indexes.push(index);
            }
            leaves.push((pair.position, indexes));
        }
        return Ok(Some(Membership::Bitmap(Bitmap {
            route,
            intersection,
            leaves,
        })));
    }
    Ok(None)
}

fn output<'a, 's>(
    mut node: &'a LogicalOperator<'s>,
    key: &Expr,
) -> Option<(&'a ScanBinding<'s>, u64)> {
    use LogicalOperator::*;
    let mut field = 0;
    let mut id = None;
    if let Expr::Column(ColumnRef::Column(v)) = key {
        id = v.catalog_id().map(|c| c.0);
        if let query::ColumnIdentity::Output(slot) = v.identity {
            field = slot.0;
        }
    } else if let Expr::OutputRef { index, .. } = key {
        field = index.0;
    } else {
        return None;
    }
    loop {
        match node {
            Scan { table, .. } => return Some((table, id?)),
            Inline {
                input,
                lateral: false,
                ..
            }
            | Filter { input, .. } => node = input,
            Project { columns, input, .. } => {
                let key = &columns.get(field)?.expression;
                let Expr::Column(ColumnRef::Column(v)) = key else {
                    return None;
                };
                if v.relation.0 != 0 {
                    return None;
                }
                id = v.catalog_id().map(|c| c.0);
                if let query::ColumnIdentity::Output(slot) = v.identity {
                    field = slot.0;
                }
                node = input;
            }
            SubqueryFilter { outer, .. } => node = outer,
            Join { left, .. } => node = left,
            _ => return None,
        }
    }
}

fn driver<C: Statistics>(
    catalog: &mut C,
    left: &ScanBinding<'_>,
    inner: &LogicalOperator<'_>,
    test: &SubqueryTest,
    merge: bool,
) -> Result<Option<Membership>, C::Error> {
    let SubqueryTest::Quantified {
        any: true,
        left: Expr::Column(ColumnRef::Column(column)),
        right,
        ..
    } = test
    else {
        return Ok(None);
    };
    let (Some(a), Some((table, b))) = (column.catalog_id(), output(inner, right)) else {
        return Ok(None);
    };
    catalog.prepare_access(left, &[])?;
    catalog.prepare_access(table, &[])?;
    let pairs =
        catalog.aligned_leaves([left, table], Keys::Columns([a.0, b]), i64::MIN..=i64::MAX)?;
    let mut leaves = Vec::new();
    for pair in pairs {
        let index = if merge {
            None
        } else {
            let Some(index) = catalog.leaf_statistics(left, pair.position, a.0)?.1 else {
                return Ok(None);
            };
            Some(index)
        };
        leaves.push((pair.position, index));
    }
    Ok((!leaves.is_empty()).then_some(Membership::Driver { merge, leaves }))
}

pub(crate) fn joined<C: Statistics>(
    catalog: &mut C,
    outer: &LogicalOperator<'_>,
    inner: &LogicalOperator<'_>,
    test: &SubqueryTest,
    path: &super::Aligned,
) -> Result<Vec<usize>, C::Error> {
    let SubqueryTest::Quantified {
        any: true,
        left: Expr::Column(ColumnRef::Column(column)),
        right,
        ..
    } = test
    else {
        return Ok(vec![]);
    };
    let LogicalOperator::Join {
        left,
        right: second,
        ..
    } = outer
    else {
        return Ok(vec![]);
    };
    let source = match column.relation.0 {
        0 => left,
        1 => second,
        _ => return Ok(vec![]),
    };
    let LogicalOperator::Scan { table, .. } = source.as_ref() else {
        return Ok(vec![]);
    };
    let (Some(a), Some((member, b))) = (column.catalog_id(), output(inner, right)) else {
        return Ok(vec![]);
    };
    catalog.prepare_access(member, &[])?;
    let pairs = catalog.aligned_leaves(
        [table, member],
        Keys::Columns([a.0, b]),
        i64::MIN..=i64::MAX,
    )?;
    if !pairs
        .iter()
        .map(|p| p.position)
        .eq(path.leaves.iter().map(|p| p.position))
    {
        return Ok(vec![]);
    }
    Ok(pairs.into_iter().map(|p| p.position).collect())
}
