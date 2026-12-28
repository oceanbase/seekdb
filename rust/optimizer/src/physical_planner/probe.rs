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

//! Decide how a subquery consumes its enclosing row before binding slots.

use super::scan::choose::extrema;
use crate::{LogicalOperator, RowProbe, ScalarProbe, Statistics, access};
use query::{ColumnRef, Comparison, Expr, Predicate, SubqueryKind};
use sql_types::Oid;

pub struct ProbeStrategy {
    pub method: ProbeMethod,
    pub fixed_for_scan: bool,
    pub first_match: bool,
    pub anti: Option<super::subquery::anti::AntiJoin>,
    pub semi: Option<Box<super::subquery::semi::Restriction>>,
}

pub enum ProbeMethod {
    PartitionedDelete(Box<super::partition_exists::DeleteProbe>),
    Evaluate,
    Lookup {
        key: Box<Expr>,
        column: Box<Expr>,
        first_only: bool,
    },
    Exists,
    Array {
        index: Oid,
        outer: Option<Box<Expr>>,
    },
    Extremum {
        access: Box<Endpoint>,
        hash: bool,
    },
}

pub enum Endpoint {
    Index {
        index: Oid,
        bounds: values::IndexEndpoint<Expr>,
    },
    First {
        column: Expr,
    },
}

pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    node: &mut LogicalOperator<'_>,
) -> Result<(), C::Error> {
    use LogicalOperator::*;
    match node {
        ScalarApply { probes, .. } => choose(catalog, probes, true),
        Join {
            on_probes,
            conditions,
            right,
            kind,
            ..
        } => {
            choose(catalog, on_probes, false)?;
            if *kind == query::JoinKind::Left {
                let semi = super::subquery::semi::restrict(catalog, conditions, on_probes, right)?;
                if let [(id, ScalarProbe::Rows(row))] = on_probes.as_mut_slice() {
                    row.strategy.as_mut().ok_or(crate::Unsupported)?.semi = semi;
                    let anti =
                        super::subquery::anti::restriction(catalog, right, conditions, *id, row)?;
                    row.strategy.as_mut().ok_or(crate::Unsupported)?.anti = anti;
                }
            }
            Ok(())
        }
        FunctionScan { probes, .. } => choose(catalog, probes, false),
        _ => Ok(()),
    }
}

fn choose<C: Statistics>(
    catalog: &mut C,
    probes: &mut [(usize, ScalarProbe<'_>)],
    cache: bool,
) -> Result<(), C::Error> {
    for (_, probe) in probes {
        let ScalarProbe::Rows(row) = probe else {
            continue;
        };
        choose(catalog, &mut row.children, true)?;
        let strategy = ProbeStrategy {
            anti: None,
            semi: None,
            method: method(catalog, row, cache)?,
            fixed_for_scan: cache && fixed_for_scan(row),
            first_match: row.kind == SubqueryKind::Set
                && row.predicates.is_empty()
                && catalog.join_methods().nested_loop,
        };
        row.strategy = Some(Box::new(strategy));
    }
    Ok(())
}

fn method<C: Statistics>(
    catalog: &mut C,
    probe: &RowProbe<'_>,
    cache: bool,
) -> Result<ProbeMethod, C::Error> {
    use ProbeMethod::*;
    let LogicalOperator::Scan {
        table, lock: None, ..
    } = &probe.input
    else {
        return Ok(Evaluate);
    };
    if !probe.children.is_empty()
        || probe.limit.count == Some(0)
        || probe.limit.offset != 0
        || !probe.order.is_empty()
    {
        return Ok(Evaluate);
    }
    if cache && !probe.distinct {
        if let Some(method) = integer_probe(probe) {
            return Ok(method);
        }
    }
    if probe.limit.count.is_some() {
        return Ok(Evaluate);
    }
    match probe.kind {
        SubqueryKind::Array if !probe.distinct && catalog.index_scans_enabled() => {
            let Some((id, outer)) = array_key(probe) else {
                return Ok(Evaluate);
            };
            if !prefer_covering(catalog, probe)? {
                return Ok(Evaluate);
            }
            catalog.prepare_access(table, &[])?;
            if let Some(path) = catalog
                .ordered_access(table, &[id], &[id], true)?
                .filter(|path| !path.fetch_heap && path.positions == [0])
            {
                return Ok(Array {
                    index: path.index,
                    outer: outer.map(Box::new),
                });
            }
        }
        SubqueryKind::Scalar => {
            let Some((id, column, outer, op)) = correlation(probe) else {
                return Ok(Evaluate);
            };
            let Some(reverse) = extrema::direction(catalog, &probe.target.expression)? else {
                return Ok(Evaluate);
            };
            let hash = catalog.hash_aggregation_enabled();
            if catalog.index_scans_enabled() {
                catalog.prepare_access(table, &[])?;
                if let Some(path) = catalog
                    .ordered_access(table, &[id], &[id], true)?
                    .filter(|path| !path.fetch_heap && path.positions == [0])
                {
                    let bounds = values::IndexEndpoint {
                        prefix: vec![],
                        lower: i64::MIN,
                        upper: i64::MAX,
                        parameter: Some((outer, op)),
                        reverse,
                        descending: false,
                        nulls_first: false,
                    };
                    return Ok(Extremum {
                        access: Box::new(Endpoint::Index {
                            index: path.index,
                            bounds,
                        }),
                        hash,
                    });
                }
            }
            // A matching equality makes the extremum constant over the
            // non-NULL matches. A heap path can stop at its first hit.
            if op == Comparison::Eq {
                return Ok(Extremum {
                    access: Box::new(Endpoint::First { column }),
                    hash,
                });
            }
        }
        _ => {}
    }
    Ok(Evaluate)
}

fn integer_probe(probe: &RowProbe<'_>) -> Option<ProbeMethod> {
    let [
        Predicate::Compare {
            operator,
            left,
            right,
            ..
        },
    ] = probe.predicates.as_slice()
    else {
        return None;
    };
    let integer = |expr: &Expr| {
        matches!(
            expr.sql_type()?.builtin()?,
            Oid::INT2 | Oid::INT4 | Oid::INT8
        )
        .then_some(())
    };
    integer(left)?;
    integer(right)?;
    if access::key_comparison(*operator) != Some(Comparison::Eq) {
        return None;
    }
    let (key, column) = if left.references_outer() {
        (left, right)
    } else {
        (right, left)
    };
    if !matches!(column, Expr::Column(ColumnRef::Column(_))) {
        return None;
    }
    match probe.kind {
        SubqueryKind::Set
            if matches!(
                key,
                Expr::OuterColumn {
                    value: ColumnRef::Column(_),
                    ..
                }
            ) =>
        {
            Some(ProbeMethod::Exists)
        }
        SubqueryKind::Scalar
            if matches!(probe.target.expression, Expr::Column(ColumnRef::Column(_)))
                && key.references_outer()
                && !key.references_local_input()
                && !key
                    .exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable) =>
        {
            integer(&probe.target.expression)?;
            Some(ProbeMethod::Lookup {
                key: Box::new(key.clone()),
                column: Box::new(column.clone()),
                first_only: probe.limit.count == Some(1),
            })
        }
        _ => None,
    }
}

fn correlation(probe: &RowProbe<'_>) -> Option<(u64, Expr, Expr, Comparison)> {
    let id = extrema::target_key(&probe.target.expression)?;
    let [
        Predicate::Compare {
            operator,
            left,
            right,
            ..
        },
    ] = probe.predicates.as_slice()
    else {
        return None;
    };
    let op @ (Comparison::Eq | Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge) =
        access::key_comparison(*operator)?
    else {
        return None;
    };
    let (local, outer) = if matches!(left, Expr::OuterColumn { .. }) && op == Comparison::Eq {
        (right, left)
    } else {
        (left, right)
    };
    let Expr::Column(ColumnRef::Column(field)) = local else {
        return None;
    };
    (field.catalog_id()?.0 == id
        && matches!(outer, Expr::OuterColumn { .. })
        && outer.sql_type()?.is_signed_integer())
    .then(|| (id, local.clone(), outer.clone(), op))
}

fn array_key(probe: &RowProbe<'_>) -> Option<(u64, Option<Expr>)> {
    let target = &probe.target.expression;
    let Expr::Column(ColumnRef::Column(var)) = target else {
        return None;
    };
    if !var.column_type.sql_type.is_signed_integer() {
        return None;
    }
    let key = match probe.predicates.as_slice() {
        [
            Predicate::Compare {
                left,
                operator,
                right: outer @ Expr::OuterColumn { .. },
                ..
            },
        ] if left == target
            && access::key_comparison(*operator) == Some(Comparison::Eq)
            && outer.sql_type()?.is_signed_integer() =>
        {
            Some(outer.clone())
        }
        [
            Predicate::Truth(Expr::Call {
                function: query::Function::ArrayComparison { .. },
                operands,
                ..
            }),
        ] => {
            let [mut_subject, Expr::Literal(_)] = operands.as_ref() else {
                return None;
            };
            let mut subject = mut_subject;
            while let Expr::Call {
                function: query::Function::Cast | query::Function::CatalogCast { .. },
                operands,
                ..
            } = subject
            {
                let [item] = operands.as_ref() else {
                    return None;
                };
                subject = item;
            }
            if subject != target {
                return None;
            }
            None
        }
        _ => return None,
    };
    Some((var.catalog_id()?.0, key))
}

fn fixed_for_scan(probe: &crate::RowProbe<'_>) -> bool {
    fn current_row(expr: &query::Expr) -> bool {
        matches!(
            expr,
            query::Expr::OuterColumn { levels: 1, .. }
                | query::Expr::OuterOutput { .. }
                | query::Expr::Subquery { .. }
        ) || expr.any_child(current_row)
    }
    let eligible = match probe.kind {
        query::SubqueryKind::Scalar => matches!(probe.input, LogicalOperator::OneRow),
        query::SubqueryKind::Array => {
            (matches!(probe.input, LogicalOperator::OneRow)
                || matches!(&probe.input, LogicalOperator::Scan { table, lock: None, .. }
                    if table.sampling.is_none()))
                && probe.target.expression.is_immutable()
                && probe.predicates.iter().all(query::Predicate::is_immutable)
        }
        _ => false,
    };
    eligible
        && probe.children.is_empty()
        && probe.order.is_empty()
        && !current_row(&probe.target.expression)
        && !probe.predicates.iter().any(|p| p.any_child(current_row))
}

fn prefer_covering<C: Statistics>(
    catalog: &C,
    probe: &crate::RowProbe<'_>,
) -> Result<bool, C::Error> {
    let crate::LogicalOperator::Scan { table, .. } = &probe.input else {
        return Ok(false);
    };
    if !matches!(
        probe.predicates.as_slice(),
        [query::Predicate::Truth(Expr::Call {
            function: query::Function::ArrayComparison { .. },
            ..
        })]
    ) {
        return Ok(true);
    }
    // A non-sargable expression must visit every index key. Compare
    // estimated heap pages with a descent and 90% full btree leaf pages.
    let Some(n) = catalog.estimated_rows(table)? else {
        return Ok(false);
    };
    let rows = f64::from(n);
    let heap = super::cost::heap_pages(rows, catalog.estimated_payload(table)?);
    Ok(heap > super::cost::index_pages_cost(rows, 8))
}
