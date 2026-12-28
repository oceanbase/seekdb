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
    Bitmap,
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
        return Ok((order.len() == 1
            && conditions.is_empty()
            && catalog.sort_enabled()
            && (merge || methods.nested_loop && methods.merge && catalog.index_scans_enabled()))
        .then_some(Membership::Driver { merge }));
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
                return Ok(Some(Membership::Bitmap));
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
