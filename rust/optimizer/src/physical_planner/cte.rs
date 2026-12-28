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

//! Joint access for a single materialized CTE and its membership consumer.
//! Producer and consumer borrow separate authorized catalogs. Neither
//! side is lowered until the two access decisions have been made.
use super::{
    scan::{AccessMethod, IndexKey, ScanStrategy},
    search::{Alternatives, Step},
};
use crate::{LogicalOperator, LogicalPlan, ScanBinding, Statistics, SubqueryTest, access};
use query::{ColumnRef, Comparison, Expr};
use sql_types::Oid;

pub enum Method {
    Hash,
    Merge,
    Probe,
}

pub struct Membership {
    pub index: Oid,
    pub method: Method,
}
struct Candidate {
    index: Oid,
    rows: f32,
}

fn covering<C: Statistics>(
    catalog: &mut C,
    table: &ScanBinding<'_>,
    column: u64,
) -> Result<Option<Candidate>, C::Error> {
    if table.sampling.is_some() || table.index_hints.is_some() || !catalog.index_scans_enabled() {
        return Ok(None);
    }
    let meta = catalog.scan_metadata(table)?;
    if !meta.ordinary
        || !meta
            .columns
            .iter()
            .any(|entry| entry.id == column && std::str::from_utf8(&entry.name).is_ok())
    {
        return Ok(None);
    }
    catalog.prepare_access(table, &[])?;
    let Some(path) = catalog
        .ordered_access(table, &[column], &[column], true)?
        .filter(|index| !index.fetch_heap && index.positions == [0])
    else {
        return Ok(None);
    };
    Ok(Some(Candidate {
        index: path.index,
        rows: catalog.analyzed_rows(table)?.unwrap_or(1000.),
    }))
}

fn producer<C: Statistics>(
    catalog: &mut C,
    plan: &LogicalPlan<'_>,
) -> Result<Option<(Candidate, bool)>, C::Error> {
    use LogicalOperator::*;
    let (project, order) = match plan.root() {
        Order { input, keys, .. } => (input.as_ref(), keys.as_slice()),
        input => (input, &[][..]),
    };
    let Project { input, columns, .. } = project else {
        return Ok(None);
    };
    let (
        Scan {
            table, lock: None, ..
        },
        [field],
    ) = (input.as_ref(), columns.as_slice())
    else {
        return Ok(None);
    };
    let Expr::Column(ColumnRef::Column(key)) = &field.expression else {
        return Ok(None);
    };
    let Some(id) = key.catalog_id() else {
        return Ok(None);
    };
    let ordered = match order {
        [] => false,
        [sort]
            if !sort.descending
                && !sort.nulls_first
                && matches!(sort.comparison, sql_types::query::SortComparison::Default)
                && (matches!(sort.expression,Expr::OutputRef{index,..} if index.0==0)
                    || matches!(&sort.expression,Expr::Column(ColumnRef::Column(var)) if var.catalog_id()==Some(id))) =>
        {
            true
        }
        _ => return Ok(None),
    };
    Ok(covering(catalog, table, id.0)?.map(|path| (path, ordered)))
}

fn consumer<C: Statistics>(
    catalog: &mut C,
    plan: &LogicalPlan<'_>,
) -> Result<Option<Candidate>, C::Error> {
    use LogicalOperator::*;
    let Aggregate {
        input,
        keys,
        sets,
        having,
        columns,
        ..
    } = plan.root()
    else {
        return Ok(None);
    };
    if !keys.is_empty()
        || !sets.is_empty()
        || !having.is_empty()
        || columns
            .iter()
            .any(|field| field.expression.references_input())
    {
        return Ok(None);
    }
    let SubqueryFilter {
        outer,
        inner,
        test,
        negated: false,
        predicates,
        ..
    } = input.as_ref()
    else {
        return Ok(None);
    };
    let (
        Scan {
            table, lock: None, ..
        },
        Scan {
            table: cte,
            lock: None,
            ..
        },
    ) = (outer.as_ref(), inner.as_ref())
    else {
        return Ok(None);
    };
    let SubqueryTest::Quantified {
        left,
        operator,
        right,
        any: true,
    } = test.as_ref()
    else {
        return Ok(None);
    };
    let Expr::Column(ColumnRef::Column(var)) = left else {
        return Ok(None);
    };
    let Some(key) = var.catalog_id() else {
        return Ok(None);
    };
    if !predicates.is_empty()
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || ![left, right].iter().all(|expr| {
            matches!(
                expr.sql_type().and_then(|t| t.builtin()),
                Some(Oid::INT2 | Oid::INT4 | Oid::INT8)
            )
        })
        || !matches!(
            right,
            Expr::Column(ColumnRef::Column(_)) | Expr::OutputRef { .. }
        )
        || !catalog.common_input(cte, 0)?
    {
        return Ok(None);
    }
    covering(catalog, table, key.0)
}

pub(crate) fn choose<C: Statistics, P: Statistics<Error = C::Error>>(
    source: Option<(&LogicalPlan<'_>, &mut P)>,
    main: &LogicalPlan<'_>,
    catalog: &mut C,
) -> Result<(Option<Alternatives>, Option<Alternatives>), C::Error> {
    let Some(out) = consumer(catalog, main)? else {
        return Ok((None, None));
    };
    let methods = catalog.join_methods();
    let probe = methods.nested_loop && catalog.hash_aggregation_enabled();
    let (input, method) = if let Some((plan, source)) = source {
        let Some((candidate, ordered)) = producer(source, plan)? else {
            return Ok((None, None));
        };
        let probes = candidate.rows.max(1.) * (out.rows.max(2.).log2() + 1.);
        let method = if probes < out.rows && probe {
            Method::Probe
        } else if ordered && methods.merge {
            Method::Merge
        } else if methods.hash {
            Method::Hash
        } else {
            return Ok((None, None));
        };
        let mut scan = ScanStrategy::primary(values::PrimaryKeySelection::Full);
        scan.access = AccessMethod::Index {
            storage: candidate.index,
            value: IndexKey::Tuple(values::TupleSearch {
                heap: None,
                comparison: Comparison::Eq,
                bound: vec![],
                bitmap: false,
            }),
        };
        if ordered {
            scan.input_order.push(0);
        }
        (Some(Alternatives::rule(Step::Scan(Box::new(scan)))), method)
    } else if probe && out.rows > 1. {
        (None, Method::Probe)
    } else {
        return Ok((None, None));
    };
    Ok((
        input,
        Some(Alternatives::rule(Step::Membership(Membership {
            index: out.index,
            method,
        }))),
    ))
}
