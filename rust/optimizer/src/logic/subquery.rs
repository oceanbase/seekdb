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

//! Bind scalar probes and quantified filters to their own query scopes.
use super::{
    build::{logical_plan, row_limit, source},
    LogicalPlan, ScalarProbe, SubqueryTest, Unsupported,
};
use query::{Expr, Predicate, Query, RangeTableEntry, Source, SubqueryKind};

// Only quantified comparisons require the separate set-filter path.
// Scalar, ARRAY and EXISTS results are lazy slots in the current row.
pub(super) fn probe_kinds(query: &Query<'_>) -> Vec<Option<SubqueryKind>> {
    let mut kinds = vec![None; query.subqueries.len()];
    if kinds.is_empty() {
        return kinds;
    }
    for target in &query.projection {
        collect_expr(&target.expression, &mut kinds);
    }
    for predicate in &query.filter {
        collect_predicate(predicate, &mut kinds);
    }
    kinds
}

fn collect_predicate(predicate: &Predicate, kinds: &mut [Option<SubqueryKind>]) {
    predicate.for_each_child(|expr| collect_expr(expr, kinds));
}

fn collect_expr(expr: &Expr, kinds: &mut [Option<SubqueryKind>]) {
    // Quantified predicates consume a set and require a subquery filter.
    if matches!(expr, Expr::Quantified { .. }) {
        return;
    }
    if let Expr::Subquery {
        index,
        width: 1,
        kind,
        ..
    } = expr
    {
        if let Some(slot) = kinds.get_mut(*index) {
            *slot = Some(*kind);
        }
    } else {
        expr.for_each_child(|child| collect_expr(child, kinds));
    }
}

pub(super) fn plan_probes<'sql>(
    query: &mut Query<'sql>,
    kinds: Vec<Option<SubqueryKind>>,
) -> Result<Vec<ScalarProbe<'sql>>, Unsupported> {
    std::mem::take(&mut query.subqueries)
        .into_iter()
        .zip(kinds)
        .map(|(mut child, kind)| {
            let kind = kind.ok_or(Unsupported)?;
            let nested = probe_kinds(&child);
            let children = plan_probes(&mut child, nested)?;
            let order = std::mem::take(&mut child.order);
            let limit = child.limit.take().map(row_limit).transpose()?.unwrap_or_default();
            if !simple_subquery(&child) || child.options.distinct || child.projection.len() != 1 {
                return Err(Unsupported);
            }
            let mut target = child.projection.pop().ok_or(Unsupported)?;
            if kind == SubqueryKind::Set {
                // EXISTS tests row presence, so never evaluate its SELECT list.
                if matches!(target.expression, Expr::Aggregate(_) | Expr::Window(_)) {
                    return Err(Unsupported);
                }
                target.expression = Expr::Boolean(true);
                target.sql_type = target.expression.try_return_type().cloned();
            }
            // An independent scalar subquery has one result for the whole
            // statement, even if its projection calls a volatile function.
            let independent = children.is_empty()
                && !target.expression.references_outer()
                && !order.iter().any(|key| key.expression.references_outer())
                && !child.filter.iter().any(|p| p.any_child(Expr::references_outer))
                && child.sources.nodes.iter().all(|(_, source)| match source {
                    Source::Table(_) => true,
                    Source::Join { conditions, .. } => {
                        !conditions.iter().any(|p| p.any_child(Expr::references_outer))
                    }
                })
                && child.relations.iter().all(|relation| match relation {
                    RangeTableEntry::Table(_) => true,
                    RangeTableEntry::Generator { argument, .. } => !argument.references_outer(),
                    _ => false,
                });
            Ok(ScalarProbe {
                kind,
                children,
                order,
                limit,
                independent,
                input: source(&mut child)?,
                predicates: child.filter,
                target,
            })
        })
        .collect()
}

fn simple_subquery(child: &Query<'_>) -> bool {
    child.limit.is_none()
        && child.grouping.is_none()
        && child.having.is_empty()
        && child.lock.is_none()
        && child.set.is_none()
        && child.order.is_empty()
        && child.subqueries.is_empty()
        && child.common_tables.is_empty()
        && child.output_target.is_none()
        && !child.options.calc_found_rows
}

// A set predicate in WHERE only needs to know whether the outer row
// survives. Keep both blocks' column identities intact until slot assignment.
pub(super) fn subquery_filter<'sql>(query: &mut Query<'sql>) -> Result<LogicalPlan<'sql>, Unsupported> {
    use query::Predicate;
    let [mut child] = std::mem::take(&mut query.subqueries)
        .try_into()
        .map_err(|_| Unsupported)?;
    let set = child.set.take();
    if !simple_subquery(&child) {
        return Err(Unsupported);
    }
    let mut inner = if set.is_none() {
        Some(source(&mut child)?)
    } else {
        None
    };
    let mut test = None;
    let mut remaining = Vec::new();
    for predicate in std::mem::take(&mut query.filter) {
        let check = match predicate {
            Predicate::Exists {
                query: Expr::Subquery { index: 0, .. },
                negated,
            } => {
                // A plain EXISTS never evaluates its target list. An aggregate
                // could change the number of rows even without GROUP BY.
                if !child.projection.iter().all(|c| {
                    matches!(
                        c.expression,
                        Expr::Column(_)
                            | Expr::OuterColumn { .. }
                            | Expr::Null
                            | Expr::Boolean(_)
                            | Expr::SignedInteger { .. }
                            | Expr::UnsignedInteger { .. }
                            | Expr::Literal(_)
                    )
                }) {
                    return Err(Unsupported);
                }
                SubqueryTest::Exists { negated }
            }
            Predicate::Compare {
                left,
                operator,
                right: Expr::Quantified { query, any },
                ..
            } => {
                // Substitute the projected value, preserving any implicit cast
                // selected for the right operand of ANY or ALL.
                let mut right = *query;
                let mut input = &mut right;
                while let Expr::Call {
                    function:
                        query::Function::CatalogCast { .. }
                        | query::Function::Cast
                        | query::Function::AssignmentCast,
                    operands,
                    ..
                } = input
                {
                    let [operand] = operands.as_mut() else {
                        return Err(Unsupported);
                    };
                    input = operand;
                }
                if !matches!(
                    input,
                    Expr::Subquery {
                        index: 0,
                        width: 1,
                        ..
                    }
                ) {
                    return Err(Unsupported);
                }
                *input = child.projection.first().ok_or(Unsupported)?.expression.clone();
                SubqueryTest::Quantified {
                    left,
                    operator,
                    right,
                    any,
                }
            }
            other => {
                remaining.push(other);
                continue;
            }
        };
        if test.replace(check).is_some() {
            return Err(Unsupported);
        }
    }
    query.filter = remaining;
    let predicates = std::mem::take(&mut child.filter);
    if let Some(set) = set {
        child.set = Some(set);
        inner = Some(LogicalPlan::Inline {
            lateral: false,
            input: Box::new(logical_plan(child)?),
            schema: Vec::new(),
            name: Vec::new(),
            alias: Vec::new(),
        });
    }
    Ok(LogicalPlan::SubqueryFilter {
        outer: Box::new(source(query)?),
        inner: Box::new(inner.ok_or(Unsupported)?),
        predicates,
        test: Box::new(test.ok_or(Unsupported)?),
    })
}
