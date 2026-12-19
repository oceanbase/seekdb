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

use crate::plan::{validate_projection_result, Projection, ProjectionItem};
use crate::plan::{FilterOperator, ProjectionOperator};
use scalar::{Error, EvalContext, ExpressionWorkspace, PhysicalExpr, PhysicalExprKind};
use values::ScalarValue;
#[cfg(test)]
mod tests;

// Two diagnostic-producing stages must finish the first row before starting
// the second. In particular a later input error must not hide an earlier
// projection error, or emit warnings past that error.
pub(super) fn needs_row_order<T, I>(mut node: &crate::plan::Operator<T, I>) -> bool {
    use crate::plan::{Operator, Operator::*};
    let mut earlier = false;
    loop {
        let may_report = match node {
            Operator::Projection(ProjectionOperator {
                expressions: crate::plan::Projection::Expressions { items, .. },
                ..
            }) => items
                .iter()
                .any(|item| matches!(item, ProjectionItem::Compute { .. })),
            Operator::Filter(FilterOperator { predicates, .. }) => {
                predicates.iter().any(|expr| !simple_predicate(expr))
            }
            Values { rows } => {
                return earlier
                    && rows
                        .iter()
                        .flatten()
                        .any(|expr| !matches!(expr.kind(), PhysicalExprKind::Constant(_)))
            }
            IndexNestedLoopJoin(join) => return needs_row_order(&join.outer),
            NestedLoop { outer, .. } => return needs_row_order(outer),
            SubqueryFilter { outer, .. } => return earlier || needs_row_order(outer),
            Operator::Projection(_) => false,
            _ => {
                earlier = false;
                false
            }
        };
        if earlier && may_report {
            return true;
        }
        earlier |= may_report;
        let Some(child) = node.unary_input() else {
            return false;
        };
        node = child;
    }
}

// Only the projection nearest the scan and filters below it name table slots.
// A blocking operator or join in between needs the complete input layout.
pub(super) fn scan_slots<T, I>(mut node: &crate::plan::Operator<T, I>) -> Option<Vec<usize>> {
    use crate::plan::Operator;
    let mut selected = None;
    loop {
        match node {
            Operator::Projection(ProjectionOperator { expressions, .. }) => {
                let mut slots = Vec::new();
                match expressions {
                    Projection::Prefix(width) => slots.extend(0..*width),
                    Projection::Expressions { items, .. } => {
                        for item in items {
                            match item {
                                ProjectionItem::Forward(slot) => slots.push(slot.0),
                                ProjectionItem::Constant(_) => (),
                                ProjectionItem::Compute { expr, .. } => {
                                    expr.visit_inputs(&mut |slot| slots.push(slot.0));
                                }
                            }
                        }
                    }
                }
                selected = Some(slots);
            }
            Operator::Filter(FilterOperator { predicates, .. }) => {
                if let Some(slots) = &mut selected {
                    for expr in predicates {
                        expr.visit_inputs(&mut |slot| slots.push(slot.0));
                    }
                }
            }
            Operator::TableScan(_) => {
                let mut slots = selected?;
                slots.sort_unstable();
                slots.dedup();
                return Some(slots);
            }
            Operator::IndexNestedLoopJoin(join) => return scan_slots(&join.outer),
            _ => selected = None,
        }
        node = node.unary_input()?;
    }
}

pub(crate) fn simple_predicate(expr: &PhysicalExpr) -> bool {
    use PhysicalExprKind::*;
    let operand = |e: &PhysicalExpr| matches!(e.kind(), Input(_) | Constant(_));
    match expr.kind() {
        Input(_) | Constant(_) => true,
        NativeCompare(_, _, l, r) => operand(l) && operand(r),
        IsNull(e) | IsNotNull(e) => operand(e),
        Truth(e) | Not(e) => simple_predicate(e),
        And(args) | Or(args) => args.iter().all(|arg| simple_predicate(arg)),
        _ => false,
    }
}

pub(super) struct Project<'a> {
    projection: &'a Projection,
    workspace: ExpressionWorkspace,
}

impl<'a> Project<'a> {
    pub(super) fn new(projection: &'a Projection) -> Self {
        let workspace = match projection {
            Projection::Expressions {
                layout, memo_slots, ..
            } => layout.workspace(*memo_slots),
            Projection::Prefix(_) => ExpressionWorkspace::default(),
        };
        Self {
            projection,
            workspace,
        }
    }

    pub(crate) fn project_into(
        &self,
        row: &[ScalarValue],
        params: &[ScalarValue],
        eval: EvalContext<'_>,
        output: &mut Vec<ScalarValue>,
    ) -> Result<(), Error> {
        if let Projection::Prefix(width) = self.projection {
            output.clear();
            output.extend_from_slice(row.get(..*width).ok_or(Error::InvalidRow)?);
            return Ok(());
        }
        self.project_with(
            |slot| row.get(slot).ok_or(Error::MissingInput),
            params,
            eval,
            output,
        )
    }

    pub(super) fn project_slots<'v>(
        &self,
        get: impl Fn(usize) -> Result<&'v ScalarValue, Error>,
        params: &[ScalarValue],
        eval: EvalContext<'_>,
    ) -> Result<Vec<ScalarValue>, Error> {
        let mut output = Vec::new();
        self.project_with(get, params, eval, &mut output)?;
        Ok(output)
    }

    fn project_with<'v>(
        &self,
        get: impl Fn(usize) -> Result<&'v ScalarValue, Error>,
        params: &[ScalarValue],
        eval: EvalContext<'_>,
        output: &mut Vec<ScalarValue>,
    ) -> Result<(), Error> {
        output.clear();
        let result = (|| {
            let items = match self.projection {
                Projection::Prefix(width) => {
                    output.reserve(*width);
                    for slot in 0..*width {
                        output.push(get(slot)?.clone());
                    }
                    return Ok(());
                }
                Projection::Expressions { items, .. } => items,
            };
            output.reserve(items.len());
            // Forwarded slots may themselves invoke a lazy scalar subquery.
            // Resolve them first so a later calculation cannot mask its error.
            for item in items {
                output.push(match item {
                    ProjectionItem::Forward(slot) => get(slot.0)?.clone(),
                    ProjectionItem::Constant(value) => value.clone(),
                    ProjectionItem::Compute { .. } => ScalarValue::NULL,
                });
            }
            let row = self.workspace.row();
            for (index, item) in items.iter().enumerate() {
                if let ProjectionItem::Compute { expr, result_type } = item {
                    let (column, value) = row.evaluate_output(
                        expr,
                        |slot, declaration| Ok(get(slot.0)?.view(declaration)?),
                        params,
                        eval,
                    )?;
                    if column != index {
                        return Err(Error::InvalidRow);
                    }
                    validate_projection_result(&value, expr.result_type(), result_type)?;
                    output[column] = value;
                }
            }
            Ok(())
        })();
        if result.is_err() {
            output.clear();
        }
        result
    }
}
