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

use physical_plan::{validate_projection_result, Projection, ProjectionItem};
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
        if rows.len() > 1 {
            if let (Projection::Expressions { items, .. }, Some(slot)) = (self, self.extension_batch_slot()) {
                project_extension(items, slot, &mut rows, eval)?;
                return Ok(rows);
            }
        }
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

fn projection_row<'v>(
    items: &[ProjectionItem],
    get: impl Fn(usize) -> Result<&'v ScalarValue, Error>,
) -> Result<Vec<ScalarValue>, Error> {
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        result.push(match item {
            ProjectionItem::Forward(slot) => get(slot.0)?.clone(),
            ProjectionItem::Constant(value) => value.clone(),
            ProjectionItem::Compute { .. } => ScalarValue::NULL,
        });
    }
    Ok(result)
}

pub(super) fn project_slots<'v>(
    projection: &Projection,
    get: impl Fn(usize) -> Result<&'v ScalarValue, Error>,
    params: &[ScalarValue],
    eval: EvalContext<'_>,
    workspace: &ExpressionWorkspace,
) -> Result<Vec<ScalarValue>, Error> {
    let items = match projection {
        Projection::Prefix(width) => return (0..*width).map(|i| get(i).cloned()).collect(),
        Projection::Expressions { items, .. } => items,
    };
    let mut result = projection_row(items, &get)?;
    workspace.evaluate_projection_with_values_into(
        items.iter().filter_map(|item| match item {
            ProjectionItem::Compute { expr, .. } => Some(expr.as_ref()),
            _ => None,
        }),
        |slot| get(slot.0),
        params,
        eval,
        |slot, value| {
            let Some(ProjectionItem::Compute { expr, result_type }) = items.get(slot) else {
                return Err(Error::InvalidProgram);
            };
            validate_projection_result(&value, expr.result_type(), result_type)?;
            result[slot] = value;
            Ok(())
        },
    )?;
    Ok(result)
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

fn project_extension(
    items: &[ProjectionItem],
    slot: usize,
    rows: &mut [Vec<ScalarValue>],
    eval: EvalContext<'_>,
) -> Result<(), Error> {
    use sql_types::postgres::routines::SessionFunction;
    let ProjectionItem::Compute { expr, result_type } = &items[slot] else {
        return Err(Error::InvalidProgram);
    };
    let PhysicalExprKind::SessionCall {
        function: SessionFunction::Extension(oid), arguments, ..
    } = expr.kind() else { return Err(Error::InvalidProgram) };

    const BATCH: usize = 256;
    let capacity = rows.len().min(BATCH);
    let mut columns = Vec::from_iter(arguments.iter().map(|_| Vec::with_capacity(capacity)));
    let mut positions = Vec::with_capacity(capacity);
    let mut values = Vec::with_capacity(capacity);
    for chunk in rows.chunks_mut(BATCH) {
        positions.clear();
        for col in &mut columns { col.clear(); }
        for (i, row) in chunk.iter().enumerate() {
            eval.check_iteration(i)?;
            let mut valid = true;
            for (arg, column) in arguments.iter().zip(&mut columns) {
                let value = match arg.kind() {
                    PhysicalExprKind::Input(input) => row.get(input.0).ok_or(Error::MissingInput)?,
                    PhysicalExprKind::Constant(value) => value,
                    _ => return Err(Error::InvalidProgram),
                };
                let Some(value) = value.as_float()? else {
                    valid = false;
                    break;
                };
                column.push(value);
            }
            if valid {
                positions.push(i);
            } else {
                for col in &mut columns { col.truncate(positions.len()); }
            }
        }
        values.resize(chunk.len(), ScalarValue::NULL);
        if !positions.is_empty() {
            let inputs = columns.iter().map(Vec::as_slice).collect::<Vec<_>>();
            eval.functions.services.extension_batch(*oid, &inputs, &positions, &mut values)?;
            eval.check_iteration(0)?;
        }
        for (row, value) in chunk.iter_mut().zip(values.drain(..)) {
            validate_projection_result(&value, expr.result_type(), result_type)?;
            let mut result = projection_row(items, |i| row.get(i).ok_or(Error::MissingInput))?;
            result[slot] = value;
            *row = result;
        }
    }
    Ok(())
}
