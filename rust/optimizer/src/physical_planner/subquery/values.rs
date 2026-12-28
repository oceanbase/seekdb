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

//! Compare unique VALUES keys against heap probes before compiling any
//! equality rechecks. A regular join retains every duplicate input row.
use crate::{LogicalOperator, Statistics, SubqueryTest, access};
use query::{ColumnRef, Expr};
use sql_types::Oid;

#[derive(Clone, Copy)]
pub enum Deduplicate {
    Hash,
    Sort,
    Presorted,
}
pub struct ValuesProbe {
    pub index: Oid,
    pub column: u64,
    pub unique: Deduplicate,
    pub ordered: bool,
}
fn count(node: &LogicalOperator<'_>, width: usize) -> Option<usize> {
    use LogicalOperator::*;
    match node {
        Values { cells } if width > 0 && cells.len().is_multiple_of(width) => {
            Some(cells.len() / width)
        }
        Set {
            values: true,
            branches,
            ..
        } => Some(branches.len()),
        Order { input, .. }
        | Inline {
            input,
            lateral: false,
            ..
        } => count(input, width),
        Project { input, columns, .. } => count(input, columns.len()),
        Limit { input, limit, .. } => Some(
            count(input, width)?
                .saturating_sub(limit.offset as usize)
                .min(limit.count.unwrap_or(u64::MAX) as usize),
        ),
        _ => None,
    }
}

fn selective<C: Statistics>(
    catalog: &C,
    table: &crate::ScanBinding<'_>,
    column: u64,
    n: usize,
) -> Result<bool, C::Error> {
    let Some(rows) = catalog.estimated_rows(table)? else {
        return Ok(false);
    };
    let Some(groups) = catalog.estimated_groups(table, column)? else {
        return Ok(false);
    };
    // One descent plus random heap visits per distinct driving key.
    Ok(n > 0 && (n as f32) * (1. + rows / groups.max(1.)) * 4. < rows)
}

fn field(expr: &Expr, index: usize) -> bool {
    let output = match expr {
        Expr::OutputRef { index, .. } => index.0,
        Expr::Column(ColumnRef::Column(v)) => match v.identity {
            query::ColumnIdentity::Output(i) => i.0,
            _ => return false,
        },
        _ => return false,
    };
    output == index && expr.sql_type().is_some_and(|t| t.is_signed_integer())
}
fn base(expr: &Expr) -> Option<u64> {
    let Expr::Column(ColumnRef::Column(v)) = expr else {
        return None;
    };
    (v.relation.0 == 0 && v.column_type.sql_type.is_signed_integer()).then_some(v.catalog_id()?.0)
}

pub(super) fn membership<C: Statistics>(
    catalog: &mut C,
    outer: &LogicalOperator<'_>,
    inner: &LogicalOperator<'_>,
    test: &SubqueryTest,
    projection: Option<&[query::TargetEntry<'_>]>,
    order: &[query::SortKey],
) -> Result<Option<ValuesProbe>, C::Error> {
    use LogicalOperator::*;
    let Scan {
        table, lock: None, ..
    } = outer
    else {
        return Ok(None);
    };
    let Inline {
        input,
        lateral: false,
        ..
    } = inner
    else {
        return Ok(None);
    };
    let SubqueryTest::Quantified {
        left,
        right,
        operator,
        any: true,
    } = test
    else {
        return Ok(None);
    };
    if !catalog.index_scans_enabled()
        || !catalog.join_methods().nested_loop
        || access::key_comparison(*operator) != Some(query::Comparison::Eq)
    {
        return Ok(None);
    }
    let (key, width) = match (left, right) {
        (Expr::Row(a), Expr::Row(b))
            if a.len() == 2
                && b.len() == 2
                && base(&a[1]).is_some()
                && field(&b[0], 0)
                && field(&b[1], 1) =>
        {
            (&a[0], 2)
        }
        (key, expr) if field(expr, 0) => (key, 1),
        _ => return Ok(None),
    };
    let Some(column) = base(key) else {
        return Ok(None);
    };
    let Some(n) = count(input, width) else {
        return Ok(None);
    };
    if !selective(catalog, table, column, n)? {
        return Ok(None);
    }
    catalog.prepare_access(table, &[])?;
    let Some(index) = catalog.positive_access(table, column)? else {
        return Ok(None);
    };
    let presorted = matches!(input.as_ref(),Order{input,keys,..} if keys.len()==width && matches!(input.as_ref(),Project{columns,..} if columns.len()==width && keys.iter().enumerate().all(|(i,key)| !key.descending && !key.nulls_first && crate::key_output(columns,&key.expression)==Some(i))));
    let unique = if presorted {
        Deduplicate::Presorted
    } else if !catalog.hash_aggregation_enabled() || n > 1 && catalog.sort_enabled() {
        Deduplicate::Sort
    } else {
        Deduplicate::Hash
    };
    let ordered = !matches!(unique, Deduplicate::Hash)
        && matches!(order,[term] if !term.descending && !term.nulls_first && projection.is_some_and(|columns|{
            let expression=match &term.expression{
                Expr::OutputRef{index,..}=>columns.get(index.0).map(|target|&target.expression),
                e=>Some(e),
            };
            expression==Some(key)
        }));
    Ok(Some(ValuesProbe {
        index,
        column,
        unique,
        ordered,
    }))
}

pub(crate) fn direct<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    filters: &[query::Predicate],
) -> Result<Option<Oid>, C::Error> {
    if !matches!(
        node,
        LogicalOperator::Join {
            kind: query::JoinKind::Inner,
            ..
        }
    ) {
        return Ok(None);
    }
    let LogicalOperator::Join {
        lock: None,
        left,
        right,
        conditions,
        on_probes,
        ..
    } = node
    else {
        return Ok(None);
    };
    let LogicalOperator::Scan {
        table, lock: None, ..
    } = left.as_ref()
    else {
        return Ok(None);
    };
    let LogicalOperator::Inline {
        lateral: false,
        input,
        ..
    } = right.as_ref()
    else {
        return Ok(None);
    };
    let [
        query::Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(a)),
            right: Expr::Column(ColumnRef::Column(b)),
            operator,
            ..
        },
    ] = filters
    else {
        return Ok(None);
    };
    if !matches!(
        input.as_ref(),
        LogicalOperator::Project { .. } | LogicalOperator::Values { .. }
    ) || !conditions.is_empty()
        || !on_probes.is_empty()
        || !catalog.index_scans_enabled()
        || !catalog.join_methods().nested_loop
        || access::key_comparison(*operator) != Some(query::Comparison::Eq)
    {
        return Ok(None);
    }
    let (base, value) = match (a.relation.0, b.relation.0) {
        (0, 1) => (a, b),
        (1, 0) => (b, a),
        _ => return Ok(None),
    };
    if base.column_type.sql_type.builtin() != Some(Oid::NAME)
        || !matches!(
            value.column_type.sql_type.builtin(),
            Some(Oid::TEXT | Oid::NAME)
        )
        || value.identity != query::ColumnIdentity::Output(query::OutputOrdinal(0))
    {
        return Ok(None);
    }
    let Some(query::CatalogColumnId(column)) = base.catalog_id() else {
        return Ok(None);
    };

    let LogicalOperator::Project { columns, input, .. } = input.as_ref() else {
        return Ok(None);
    };
    if columns.len() != 1 || !matches!(input.as_ref(), LogicalOperator::Values { .. }) {
        return Ok(None);
    }
    let Some(n) = count(input, 1) else {
        return Ok(None);
    };
    if !selective(catalog, table, column, n)? {
        return Ok(None);
    }
    catalog.prepare_access(table, &[])?;
    Ok(catalog
        .ordered_access(table, &[column], &[], true)?
        .filter(|index| index.positions == [0])
        .map(|index| index.index))
}
