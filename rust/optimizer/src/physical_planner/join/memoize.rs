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

//! Prove complete parameter sets and expected reuse before selecting a cache.
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnRef, Expr, RelationRef};

#[derive(Clone, Copy, Default)]
pub enum Cache {
    #[default]
    None,
    Series(u64),
    Sample,
    Lateral {
        column: u64,
        filter: Option<usize>,
    },
}

pub(super) fn select<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
    first: &LogicalOperator<'_>,
    base: usize,
    filters: &[query::Predicate],
    startup: bool,
) -> Result<Cache, C::Error> {
    use LogicalOperator::*;
    let Scan { table, lock, .. } = first else {
        return Ok(Cache::None);
    };
    let Join {
        right,
        kind,
        conditions,
        on_probes,
        ..
    } = node
    else {
        return Ok(Cache::None);
    };
    if !catalog.memoize_enabled() {
        return Ok(Cache::None);
    }
    if let FunctionScan {
        argument, probes, ..
    } = right.as_ref()
    {
        if base == 0
            && *kind == query::JoinKind::Inner
            && !startup
            && filters.is_empty()
            && conditions.is_empty()
            && probes.is_empty()
            && on_probes.is_empty()
        {
            return Ok(series_key(argument, table, catalog)?.map_or(Cache::None, Cache::Series));
        }
    }
    let Inline {
        input,
        lateral: true,
        row_presence,
        ..
    } = right.as_ref()
    else {
        return Ok(Cache::None);
    };
    if base == 0
        && *kind == query::JoinKind::Inner
        && !startup
        && sample_repeats(input, table, conditions, catalog)?
    {
        return Ok(Cache::Sample);
    }
    if base == 0
        && *kind == query::JoinKind::Left
        && lock.is_none()
        && !*row_presence
        && on_probes.is_empty()
        && !filters.is_empty()
        && table.sampling.is_none()
    {
        if let Some((column, filter)) =
            filtered_projection(input, table, conditions, filters, catalog)?
        {
            return Ok(Cache::Lateral {
                column,
                filter: Some(filter),
            });
        }
    }
    Ok(
        choose(input, table, base, catalog)?.map_or(Cache::None, |column| Cache::Lateral {
            column,
            filter: None,
        }),
    )
}

#[derive(Default)]
struct Parameter {
    column: Option<u64>,
    relation: usize,
}

impl Parameter {
    fn accepts(&mut self, expr: &Expr) -> bool {
        match expr {
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(var),
            } if var.relation.0 == self.relation
                && var.column_type.sql_type.is_signed_integer() =>
            {
                let Some(id) = var.catalog_id() else {
                    return false;
                };
                *self.column.get_or_insert(id.0) == id.0
            }
            Expr::OuterColumn { .. } | Expr::OuterOutput { .. } | Expr::Subquery { .. } => false,
            _ => !expr.any_child(|child| !self.accepts(child)),
        }
    }

    fn visit(&mut self, plan: &LogicalOperator<'_>, in_cte: bool) -> bool {
        match plan {
            LogicalOperator::Project { columns, input, .. } => {
                columns
                    .iter()
                    .all(|t| (in_cte || t.expression.is_immutable()) && self.accepts(&t.expression))
                    && self.visit(input, in_cte)
            }
            LogicalOperator::Filter { predicates, input } => {
                predicates.iter().all(|p| {
                    (in_cte || p.is_immutable()) && !p.any_child(|expr| !self.accepts(expr))
                }) && self.visit(input, in_cte)
            }
            LogicalOperator::Inline {
                lateral: false,
                input,
                ..
            } if !in_cte => {
                self.visit(input, true) && matches!(**input, LogicalOperator::Recursive { .. })
            }
            // The CTE is materialized once per parameter. Its own volatile
            // expressions run when populating it, unlike a volatile target
            // of the parent lateral subquery which runs for every left row.
            LogicalOperator::Recursive {
                anchor,
                filter,
                projection,
                ..
            } if in_cte => {
                projection.iter().all(|t| self.accepts(&t.expression))
                    && filter
                        .iter()
                        .all(|p| !p.any_child(|expr| !self.accepts(expr)))
                    && self.visit(&anchor.input, true)
            }
            LogicalOperator::Scan {
                table, lock: None, ..
            } if self.relation > 0 && !in_cte => {
                table.sampling.is_none() && table.snapshot.is_none()
            }
            LogicalOperator::Limit { input, .. } if self.relation > 0 && !in_cte => {
                self.visit(input, false)
            }
            LogicalOperator::OneRow => in_cte,
            _ => false,
        }
    }
}

fn choose<C: Statistics>(
    plan: &LogicalOperator<'_>,
    table: &RelationRef<'_>,
    relation: usize,
    catalog: &C,
) -> Result<Option<u64>, C::Error> {
    let mut key = Parameter {
        relation,
        ..Default::default()
    };
    if !key.visit(plan, false) {
        return Ok(None);
    }
    repeated_key(key, table, catalog)
}

fn repeated_key<C: Statistics>(
    key: Parameter,
    table: &RelationRef<'_>,
    catalog: &C,
) -> Result<Option<u64>, C::Error> {
    let Some(column) = key.column else {
        return Ok(None);
    };
    Ok(
        match (
            catalog.estimated_rows(table)?,
            catalog.estimated_groups(table, column)?,
        ) {
            (Some(rows), Some(groups)) if groups > 0.0 && groups < rows => Some(column),
            _ => None,
        },
    )
}

// Only plain integer comparisons are safe to bypass when a row fails
// the copied predicate. In particular, do not suppress a volatile ON
// call or an error produced by another qualification.
fn simple_test(p: &query::Predicate) -> bool {
    let atom = |e: &Expr| match e {
        Expr::Column(ColumnRef::Column(v)) => v.column_type.sql_type.is_signed_integer(),
        Expr::SignedInteger { .. } => true,
        _ => false,
    };
    match p {
        query::Predicate::Truth(Expr::Boolean(_)) => true,
        query::Predicate::Compare {
            left,
            right,
            operator,
            ..
        } => atom(left) && atom(right) && access::key_comparison(*operator).is_some(),
        _ => false,
    }
}

// Cache the filtered projection, before ON is evaluated for each caller.
// Keep the original WHERE equality above the LEFT join. It rejects a
// null-extended row even when no projected row passed the copied test.
fn filtered_projection<C: Statistics>(
    input: &LogicalOperator<'_>,
    table: &RelationRef<'_>,
    on: &[query::Predicate],
    filters: &[query::Predicate],
    catalog: &C,
) -> Result<Option<(u64, usize)>, C::Error> {
    let LogicalOperator::Project { columns, input, .. } = input else {
        return Ok(None);
    };
    let LogicalOperator::Scan {
        table: base,
        lock: None,
        ..
    } = &**input
    else {
        return Ok(None);
    };
    if base.sampling.is_some()
        || base.snapshot.is_some()
        || !on.iter().chain(filters).all(simple_test)
    {
        return Ok(None);
    }
    let mut key = Parameter::default();
    if !columns.iter().all(|item| {
        let e = &item.expression;
        e.is_immutable()
            && !e.contains_window()
            && !e.contains_aggregate()
            && !e.contains_set_returning_call()
            && key.accepts(e)
    }) {
        return Ok(None);
    }
    let output = |expr: &Expr| {
        let Expr::Column(ColumnRef::Column(v)) = expr else {
            return None;
        };
        let query::ColumnIdentity::Output(slot) = v.identity else {
            return None;
        };
        if v.relation.0 != 1 {
            return None;
        }
        Some(&columns.get(slot.0)?.expression)
    };
    let selective = |left: &Expr, right: &Expr| {
        matches!(output(left), Some(e) if e.references_outer() && !e.depends_on_row())
            && matches!(output(right), Some(Expr::Column(ColumnRef::Column(_))))
    };
    let Some(test) = filters.iter().position(|p| {
        matches!(p,
            query::Predicate::Compare { left, right, operator, .. }
                if access::key_comparison(*operator) == Some(query::Comparison::Eq)
                    && (selective(left, right) || selective(right, left))
        )
    }) else {
        return Ok(None);
    };
    Ok(repeated_key(key, table, catalog)?.map(|id| (id, test)))
}

/// A sampled scan may carry an additional rate parameter. If the
/// equality key is already distinct, no pair of parameters can repeat.
fn sample_repeats<C: Statistics>(
    input: &LogicalOperator<'_>,
    table: &RelationRef<'_>,
    on: &[query::Predicate],
    catalog: &C,
) -> Result<bool, C::Error> {
    if !matches!(input,LogicalOperator::Project{input,..} if matches!(**input,LogicalOperator::Sample{..}))
    {
        return Ok(false);
    }
    let [query::Predicate::Compare { left, right, .. }] = on else {
        return Ok(false);
    };
    let key = [left, right].into_iter().find_map(|e| match e {
        Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 0 => v.catalog_id(),
        _ => None,
    });
    let Some(column) = key else { return Ok(false) };
    Ok(
        matches!((catalog.estimated_rows(table)?,catalog.estimated_join_keys(table,column.0)?),(Some(rows),Some(n)) if n>0.0 && n<rows),
    )
}

/// Binary caching needs a complete key. Accept a single repeated signed
/// column with only constant arguments around it in an integer series.
fn series_key<C: Statistics>(
    expr: &Expr,
    table: &RelationRef<'_>,
    catalog: &C,
) -> Result<Option<u64>, C::Error> {
    use sql_types::postgres::builtins::procedure::*;
    let Expr::Call {
        function: query::Function::Procedure(p),
        operands,
        ..
    } = expr
    else {
        return Ok(None);
    };
    if !matches!(
        p.oid,
        GENERATE_SERIES
            | GENERATE_SERIES_STEP
            | GENERATE_SERIES_BIGINT
            | GENERATE_SERIES_BIGINT_STEP
    ) {
        return Ok(None);
    }
    let mut column = None;
    for arg in operands {
        match arg {
            Expr::Column(ColumnRef::Column(v))
                if v.relation.0 == 0 && v.column_type.sql_type.is_signed_integer() =>
            {
                let Some(id) = v.catalog_id() else {
                    return Ok(None);
                };
                if *column.get_or_insert(id.0) != id.0 {
                    return Ok(None);
                }
            }
            Expr::SignedInteger { .. } | Expr::Literal(_) => {}
            _ => return Ok(None),
        }
    }
    let Some(id) = column else { return Ok(None) };
    Ok(
        matches!((catalog.estimated_rows(table)?,catalog.estimated_join_keys(table,id)?),
        (Some(rows),Some(keys)) if keys>0.0 && keys<rows)
        .then_some(id),
    )
}
