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

//! Distinct pairs can be cheaper than forming a product for a two-column
//! membership test. Column identities stay local to their three inputs.

use super::scan::ParallelScan;
use crate::{LogicalOperator, ScanBinding, Statistics, SubqueryTest, access};
use query::{ColumnIdentity, ColumnRef, Expr, SortKey, TargetEntry};
use sql_types::Oid;

pub struct PartitionIndex {
    pub position: usize,
    pub index: Oid,
    pub rows: f32,
}

pub enum PairMethod {
    Partitioned(Vec<PartitionIndex>),
    Ordered {
        pairs: Oid,
        left: Oid,
        right: Oid,
    },
    Parallel {
        pairs: ParallelScan,
        left: ParallelScan,
        right: Oid,
    },
    Computed {
        left: Oid,
        inputs: [usize; 2],
    },
}

pub struct UniquePairs {
    pub method: PairMethod,
    pub keys: [u64; 2],
    pub inner: [ColumnIdentity; 2],
    pub memoize: bool,
    pub ordered: usize,
}

struct Requirements<'a, 'sql> {
    projection: &'a [TargetEntry<'sql>],
    order: &'a [SortKey],
}

fn key(expr: &Expr) -> Option<ColumnIdentity> {
    let Expr::Column(ColumnRef::Column(column)) = expr else {
        return None;
    };
    column
        .column_type
        .sql_type
        .is_signed_integer()
        .then_some(column.identity)
}

fn catalog_id(expr: &Expr) -> Option<u64> {
    let ColumnIdentity::Catalog(column) = key(expr)? else {
        return None;
    };
    Some(column.0)
}

fn common_order(spec: &Requirements<'_, '_>, fields: &[Expr], prefix: usize) -> usize {
    spec.order
        .iter()
        .zip(fields)
        .take(prefix)
        .take_while(|(key, field)| {
            let expr = match &key.expression {
                Expr::OutputRef { index, .. } => {
                    spec.projection.get(index.0).map(|item| &item.expression)
                }
                value => Some(value),
            };
            expr == Some(*field)
                && !key.descending
                && !key.nulls_first
                && key.comparison == Default::default()
        })
        .count()
}

pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    order: &[SortKey],
    distinct: bool,
) -> Result<Option<UniquePairs>, C::Error> {
    use LogicalOperator::*;
    let Project { input, columns, .. } = node else {
        return Ok(None);
    };
    let SubqueryFilter {
        outer,
        inner,
        test,
        predicates,
        negated: false,
        ..
    } = input.as_ref()
    else {
        return Ok(None);
    };
    if distinct || !predicates.is_empty() || !candidate(catalog, outer, inner, test, columns)? {
        return Ok(None);
    }
    let Join { left, right, .. } = outer.as_ref() else {
        return Ok(None);
    };
    let (Scan { table: l, .. }, Scan { table: r, .. }) = (left.as_ref(), right.as_ref()) else {
        return Ok(None);
    };
    let SubqueryTest::Quantified {
        left: Expr::Row(fields),
        right: Expr::Row(source),
        ..
    } = test.as_ref()
    else {
        return Ok(None);
    };
    let [a, b] = source.as_slice() else {
        return Ok(None);
    };
    let (Some(x), Some(y), Some(a), Some(b)) = (
        catalog_id(&fields[0]),
        catalog_id(&fields[1]),
        key(a),
        key(b),
    ) else {
        return Ok(None);
    };
    let spec = Requirements {
        projection: columns,
        order,
    };
    let mut required = [vec![x], vec![y]];
    for target in columns {
        let Expr::Column(ColumnRef::Column(var)) = &target.expression else {
            return Ok(None);
        };
        let Some(id) = var.catalog_id() else {
            return Ok(None);
        };
        let Some(ids) = required.get_mut(var.relation.0) else {
            return Ok(None);
        };
        if !ids.contains(&id.0) {
            ids.push(id.0);
        }
    }
    catalog.prepare_access(l, &[])?;
    catalog.prepare_access(r, &[])?;
    let method = match inner.as_ref() {
        Scan { table, .. } => {
            let (ColumnIdentity::Catalog(first), ColumnIdentity::Catalog(second)) = (a, b) else {
                return Ok(None);
            };
            catalog.prepare_access(table, &[])?;
            if first == second {
                let leaves = catalog.pair_indexes([table, l, r], [first.0, x, y])?;
                if leaves.len() < 2 {
                    return Ok(None);
                }
                PairMethod::Partitioned(leaves)
            } else {
                let Some(left) = covering(catalog, l, &[x], &required[0])? else {
                    return Ok(None);
                };
                let Some(right) = covering(catalog, r, &[y], &required[1])? else {
                    return Ok(None);
                };
                if catalog.index_scans_enabled() {
                    let keys = [first.0, second.0];
                    let Some(pairs) = covering(catalog, table, &keys, &keys)? else {
                        return Ok(None);
                    };
                    PairMethod::Ordered { pairs, left, right }
                } else {
                    if !catalog.hash_aggregation_enabled() || catalog.bitmap_access(r, y)?.is_none() {
                        return Ok(None);
                    }
                    let (Some(pairs), Some(left)) = (
                        catalog.parallel_access(table, false, false, 1)?,
                        catalog.parallel_access(l, false, false, 1)?,
                    ) else {
                        return Ok(None);
                    };
                    PairMethod::Parallel { pairs, left, right }
                }
            }
        }
        Inline { input, .. } if a != b => {
            let Project { columns, .. } = input.as_ref() else {
                return Ok(None);
            };
            let source = |key| {
                let position = match key {
                    ColumnIdentity::Output(slot) => slot.0,
                    ColumnIdentity::Catalog(id) => usize::try_from(id.0).ok()?.checked_sub(1)?,
                    _ => return None,
                };
                let Expr::Call { operands, .. } = &columns.get(position)?.expression else {
                    return None;
                };
                let mut inputs = operands
                    .iter()
                    .enumerate()
                    .filter_map(|(i, value)| matches!(value, Expr::Column(_)).then_some(i));
                let only = inputs.next()?;
                inputs.next().is_none().then_some(only)
            };
            let (Some(first), Some(second)) = (source(a), source(b)) else {
                return Ok(None);
            };
            let Some(left) = covering(catalog, l, &[x], &required[0])? else {
                return Ok(None);
            };
            PairMethod::Computed {
                left,
                inputs: [first, second],
            }
        }
        _ => return Ok(None),
    };
    let prefix = if matches!(method, PairMethod::Computed { .. }) {
        1
    } else {
        2
    };
    Ok(Some(UniquePairs {
        ordered: common_order(&spec, fields, prefix),
        memoize: !matches!(method, PairMethod::Partitioned(_)) && catalog.memoize_enabled(),
        keys: [x, y],
        inner: [a, b],
        method,
    }))
}

fn covering<C: Statistics>(
    catalog: &C,
    source: &ScanBinding<'_>,
    keys: &[u64],
    required: &[u64],
) -> Result<Option<Oid>, C::Error> {
    Ok(catalog
        .ordered_access(source, keys, required, false)?
        .filter(|index| !index.fetch_heap && index.positions.iter().copied().eq(0..keys.len()))
        .map(|index| index.index))
}

fn candidate<C: Statistics>(
    catalog: &C,
    outer: &LogicalOperator<'_>,
    inner: &LogicalOperator<'_>,
    test: &crate::SubqueryTest,
    columns: &[TargetEntry<'_>],
) -> Result<bool, C::Error> {
    let LogicalOperator::Join {
        left,
        right,
        kind: query::JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
        ..
    } = outer
    else {
        return Ok(false);
    };
    let (
        LogicalOperator::Scan {
            table: l,
            lock: None,
            ..
        },
        LogicalOperator::Scan {
            table: r,
            lock: None,
            ..
        },
    ) = (&**left, &**right)
    else {
        return Ok(false);
    };
    let crate::SubqueryTest::Quantified {
        any: true,
        left: Expr::Row(fields),
        operator,
        ..
    } = test
    else {
        return Ok(false);
    };
    if !catalog.join_methods().merge ||
       !conditions.is_empty() || !on_probes.is_empty() || fields.len()!=2 ||
       access::key_comparison(*operator)!=Some(query::Comparison::Eq) ||
       !fields.iter().enumerate().all(|(i,e)|matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0==i && v.column_type.sql_type.is_signed_integer())) ||
       !columns.iter().all(|item|matches!(item.expression,Expr::Column(ColumnRef::Column(_)))){return Ok(false)}
    let source = match inner {
        LogicalOperator::Scan {
            table, lock: None, ..
        } if catalog.join_methods().nested_loop => table,
        LogicalOperator::Inline {
            input,
            lateral: false,
            ..
        } if catalog.join_methods().hash
            && catalog.hash_aggregation_enabled()
            && catalog.index_scans_enabled() =>
        {
            let LogicalOperator::Project { input, columns, .. } = &**input else {
                return Ok(false);
            };
            let LogicalOperator::Scan {
                table, lock: None, ..
            } = &**input
            else {
                return Ok(false);
            };
            if columns.len() != 2
                || columns.iter().any(|c| {
                    !c.expression.is_immutable() || c.expression.contains_set_returning_call()
                })
            {
                return Ok(false);
            }
            table
        }
        _ => return Ok(false),
    };
    if matches!(test,crate::SubqueryTest::Quantified{right:Expr::Row(fields),..}
        if matches!(fields.as_slice(),[a,b] if a==b && matches!(a,Expr::Column(_))))
    {
        // A repeated inner key may have disjoint per-leaf statistics
        // even when no parent row count has been collected.
        return Ok(true);
    }
    let (Some(a), Some(b), Some(pairs)) = (
        catalog.estimated_rows(l)?,
        catalog.estimated_rows(r)?,
        catalog.estimated_rows(source)?,
    ) else {
        return Ok(false);
    };
    // Even with no duplicate pairs, building the key relation and
    // reading both sides should cost less than enumerating the product.
    Ok(a + b + pairs < a * b)
}
