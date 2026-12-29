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
use crate::{access, LogicalOperator, Statistics};
use query::{ColumnIdentity, ColumnRef, Expr, RelationIndex, RelationRef};

/// Identity in the row supplied by the loop, before slots are assigned.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CacheKey {
    pub relation: RelationIndex,
    pub column: ColumnIdentity,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Cache {
    Logical {
        key: CacheKey,
        filter: Option<usize>,
    },
    Binary {
        first: CacheKey,
        second: Option<CacheKey>,
    },
}

impl Cache {
    fn catalog(relation: usize, column: u64, filter: Option<usize>) -> Self {
        let key = CacheKey {
            relation: RelationIndex(relation),
            column: ColumnIdentity::Catalog(query::CatalogColumnId(column)),
        };
        if relation == 0 {
            Self::Logical { key, filter }
        } else {
            Self::Binary {
                first: key,
                second: None,
            }
        }
    }
}

pub(super) fn select<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
    first: &LogicalOperator<'_>,
    base: usize,
    filters: &[query::Predicate],
    startup: bool,
) -> Result<Option<Cache>, C::Error> {
    use LogicalOperator::*;
    let Scan { table, lock, .. } = first else {
        return Ok(None);
    };
    let Join {
        right,
        kind,
        conditions,
        on_probes,
        ..
    } = node
    else {
        return Ok(None);
    };
    if !catalog.memoize_enabled() {
        return Ok(None);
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
            return Ok(
                series_key(argument, table, catalog)?.map(|column| Cache::Binary {
                    first: CacheKey {
                        relation: RelationIndex(0),
                        column: ColumnIdentity::Catalog(query::CatalogColumnId(column)),
                    },
                    second: None,
                }),
            );
        }
    }
    let Inline {
        input,
        lateral: true,
        row_presence,
        ..
    } = right.as_ref()
    else {
        return Ok(None);
    };
    if matches!(kind, query::JoinKind::Right | query::JoinKind::Full) {
        return Ok(None);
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
            return Ok(Some(Cache::catalog(0, column, Some(filter))));
        }
    }
    Ok(choose(input, table, base, catalog)?.map(|column| Cache::catalog(base, column, None)))
}

pub(super) fn literal(expression: &Expr) -> bool {
    matches!(
        expression,
        Expr::Null | Expr::SignedInteger { .. } | Expr::Boolean(_) | Expr::Literal(_)
    )
}

/// An append of literal rows repeats a bounded set of values, including
/// the null-extended value produced by a LEFT join.
pub(super) fn constant_append(right: &LogicalOperator<'_>) -> bool {
    use LogicalOperator::*;
    let Inline {
        input,
        lateral: false,
        ..
    } = right
    else {
        return false;
    };
    let Project { input, columns, .. } = input.as_ref() else {
        return false;
    };
    if !columns.iter().enumerate().all(|(slot, field)|
        matches!(&field.expression, Expr::OutputRef { index, .. } if index.0 == slot)) {
        return false;
    }
    let Set {
        operator: sql_types::query::SetOperator::UnionAll,
        branches,
        ..
    } = input.as_ref()
    else {
        return false;
    };
    branches.iter().all(|(arm, _)| matches!(arm, Project { input, columns, .. }
        if matches!(**input, OneRow) && columns.iter().all(|item| {
            literal(&item.expression) || matches!(&item.expression, Expr::Call {
                function: query::Function::Cast, operands, ..
            } if matches!(operands.as_ref(), [arg] if literal(arg)) && item.expression.is_immutable())
        })))
}

/// Account for every outer dependency of a forwarded projection. Plain
/// inner columns and constants add no key. Computations, restrictions and
/// probes can observe other inputs or have effects, so leave them uncached.
pub(super) fn projection(
    right: &LogicalOperator<'_>,
    base: usize,
    width: usize,
    previous_append: bool,
    rescan: bool,
) -> Option<Cache> {
    use LogicalOperator::*;
    let Inline {
        input,
        lateral: true,
        row_presence: false,
        ..
    } = right
    else {
        return None;
    };
    let (projection, limited) = match input.as_ref() {
        Limit { input, limit } if rescan && limit.count == Some(1) => (input.as_ref(), true),
        input if previous_append => (input, false),
        _ => return None,
    };
    let Project { input, columns, .. } = projection else {
        return None;
    };
    let Scan {
        table, lock: None, ..
    } = input.as_ref()
    else {
        return None;
    };
    if table.sampling.is_some() || table.snapshot.is_some() {
        return None;
    }
    let key = |expression: &Expr| {
        let Expr::OuterColumn {
            levels: 1,
            value: ColumnRef::Column(var),
        } = expression
        else {
            return None;
        };
        if !(base..width).contains(&var.relation.0)
            || !matches!(
                var.identity,
                ColumnIdentity::Catalog(_) | ColumnIdentity::Output(_)
            )
        {
            return None;
        }
        let ty = &var.column_type.sql_type;
        if !(ty.is_signed_integer() || limited && ty.builtin() == Some(sql_types::Oid::TEXT)) {
            return None;
        }
        Some(CacheKey {
            relation: var.relation,
            column: var.identity,
        })
    };
    if !limited {
        let [field] = columns.as_slice() else {
            return None;
        };
        let parameter = match &field.expression {
            Expr::Coalesce { operands, .. } => {
                let [first, Expr::Column(ColumnRef::Column(_))] = operands.as_ref() else {
                    return None;
                };
                first
            }
            expression => expression,
        };
        let key = key(parameter)?;
        return (key.relation.0 == width - 1).then_some(Cache::Logical { key, filter: None });
    }
    let mut keys = [None; 2];
    for field in columns {
        let expression = &field.expression;
        if literal(expression) || matches!(expression, Expr::Column(ColumnRef::Column(_))) {
            continue;
        }
        let parameter = key(expression)?;
        if !keys.contains(&Some(parameter)) {
            *keys.iter_mut().find(|item| item.is_none())? = Some(parameter);
        }
    }
    Some(Cache::Binary {
        first: keys[0]?,
        second: keys[1],
    })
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
pub(super) fn sample_repeats<C: Statistics>(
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
