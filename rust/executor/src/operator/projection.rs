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

use physical_plan::{Projection, ProjectionItem};
use values::ScalarValue;
use physical_expr::{Error, EvalContext, ExpressionGroup, ExpressionWorkspace, PhysicalExprKind};

// Two diagnostic-producing stages must finish the first row before starting
// the second. In particular a later input error must not hide an earlier
// projection error, or emit warnings past that error.
pub(super) fn needs_row_order<T, I>(node: &physical_plan::Operator<T, I>) -> bool {
    check_stages(node, false)
}

fn check_stages<T, I>(mut node: &physical_plan::Operator<T, I>, mut earlier: bool) -> bool {
    use physical_plan::{Inner, Operator::*};
    loop {
        let mut input = node.unary_input();
        let may_report = match node {
            // Each transition can fail before the next input is evaluated.
            Aggregate { keys, sets, .. } if keys.is_empty() && sets.is_empty() => true,
            Projection {
                expressions: physical_plan::Projection::Expressions { items, .. },
                ..
            } => items
                .iter()
                .any(|item| matches!(item, ProjectionItem::Compute { .. })),
            Filter { predicates, .. } => predicates.iter().any(|expr| !simple_predicate(expr)),
            Values { rows } => {
                return earlier
                    && rows
                        .iter()
                        .flatten()
                        .any(|expr| !matches!(expr.kind(), PhysicalExprKind::Constant(_)))
            }
            Append { children } | ValueRows { children } => {
                return earlier && children.iter().any(|child| check_stages(child, true));
            }
            ScalarApply { outer, .. } => {
                input = Some(outer);
                false
            }
            Join { outer, inner: Inner::Query(plan), condition, .. } if condition.lateral => {
                if needs_row_order(outer) { return true; }
                input = Some(&plan.root);
                condition.predicates.iter().any(|expr| !simple_predicate(expr))
            }
            IndexNestedLoopJoin(join) => return needs_row_order(&join.outer),
            Join { outer, .. } => return needs_row_order(outer),
            SubqueryFilter { outer, .. } => return earlier || needs_row_order(outer),
            Projection { .. } | BindOuter { .. } | Limit { .. } => false,
            _ => {
                earlier = false;
                false
            }
        };
        if earlier && may_report {
            return true;
        }
        earlier |= may_report;
        let Some(child) = input else {
            return false;
        };
        node = child;
    }
}

pub(super) use physical_plan::scan_slots;
use physical_plan::simple_predicate;

pub(crate) trait ProjectionExt {
    fn workspace(&self) -> ExpressionWorkspace;

    fn project(
        &self, rows: Vec<Vec<ScalarValue>>, params: &[ScalarValue], eval: EvalContext<'_>,
        workspace: &ExpressionWorkspace,
    ) -> Result<Vec<Vec<ScalarValue>>, Error>;
}

impl ProjectionExt for Projection {
    fn workspace(&self) -> ExpressionWorkspace {
        match self {
            Self::Prefix(_) => ExpressionWorkspace::default(),
            Self::Expressions { layout, memo_slots, .. } => layout.workspace(*memo_slots),
        }
    }

    fn project(
        &self, mut rows: Vec<Vec<ScalarValue>>, params: &[ScalarValue], eval: EvalContext<'_>,
        workspace: &ExpressionWorkspace,
    ) -> Result<Vec<Vec<ScalarValue>>, Error> {
        let prefix = self.prefix_width();
        for (index, row) in rows.iter_mut().enumerate() {
            eval.check_iteration(index)?;
            if let Some(width) = prefix {
                if width > row.len() {
                    return Err(Error::InvalidRow);
                }
                row.truncate(width);
            } else {
                *row = project_slots(self, |slot| row.get(slot).ok_or(Error::MissingInput), params, eval, workspace)?;
            }
        }
        Ok(rows)
    }
}

pub(super) fn project_slots<'v>(
    projection: &Projection,
    get: impl Fn(usize) -> Result<&'v ScalarValue, Error>,
    params: &[ScalarValue],
    eval: EvalContext<'_>,
    workspace: &ExpressionWorkspace,
) -> Result<Vec<ScalarValue>, Error> {
    let mut result = Vec::new();
    project_into(projection, get, params, &eval, workspace, &mut result)?;
    Ok(result)
}

/// The caller may reuse the output storage after consuming all its values.
/// Keep the input row live until every computed output has been evaluated.
fn project_into<'v>(
    projection: &Projection,
    get: impl Fn(usize) -> Result<&'v ScalarValue, Error>,
    params: &[ScalarValue],
    eval: &EvalContext<'_>,
    workspace: &ExpressionWorkspace,
    result: &mut Vec<ScalarValue>,
) -> Result<(), Error> {
    result.clear();
    let items = match projection {
        Projection::Prefix(width) => {
            for i in 0..*width { result.push(get(i)?.clone()); }
            return Ok(());
        }
        Projection::Expressions { items, .. } => items,
    };
    // Materialized rows are charged by capacity. Avoid spare slots on
    // narrow rows when the projection already tells us the exact width.
    result.reserve_exact(items.len());
    // The input operator owns any work needed to supply forwarded
    // columns. Append all outputs in a single pass over the target list.
    let row = workspace.row(eval)?;
    for (index, item) in items.iter().enumerate() {
        result.push(project_item(item, index, &get, params, eval, &row)?);
    }
    Ok(())
}

/// Evaluate an output under the current row's memo and interruption policy.
#[inline]
fn project_item<'v>(
    item: &ProjectionItem,
    index: usize,
    get: impl Fn(usize) -> Result<&'v ScalarValue, Error>,
    params: &[ScalarValue],
    eval: &EvalContext<'_>,
    row: &physical_expr::ExpressionRow<'_>,
) -> Result<ScalarValue, Error> {
    Ok(match item {
        ProjectionItem::Forward(slot) => get(slot.0)?.clone(),
        ProjectionItem::Constant(value) => value.clone(),
        ProjectionItem::Compute { expr, .. } => {
            let (slot, value) = row.evaluate_output_with_values(
                expr, |slot| get(slot.0), params, eval,
            )?;
            if slot != index {
                return Err(Error::InvalidProgram);
            }
            expr.validate_output(&value)?;
            value
        }
    })
}

pub(super) fn filter(
    mut rows: Vec<Vec<ScalarValue>>,
    predicates: &ExpressionGroup,
    params: &[ScalarValue],
    eval: EvalContext<'_>,
    workspace: &ExpressionWorkspace,
    mut rejected: impl FnMut(usize),
) -> Result<Vec<Vec<ScalarValue>>, Error> {
    let mut selected = 0;
    for index in 0..rows.len() {
        eval.check_iteration(index)?;
        if predicates.matches_observed(&rows[index], params, eval, workspace, &mut rejected)? {
            rows.swap(selected, index);
            selected += 1;
        }
    }
    rows.truncate(selected);
    Ok(rows)
}
