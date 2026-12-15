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

use crate::plan::{Projection, ProjectionItem};
use values::{DataChunk, DataChunkWriter, ScalarValue, Vector};
use scalar::{BinaryOp, Error, EvalContext, PhysicalExpr, PhysicalExprKind};
use std::sync::Arc;
#[cfg(test)]
mod tests;

// Two diagnostic-producing stages must finish the first row before starting
// the second. In particular a later input error must not hide an earlier
// projection error, or emit warnings past that error.
pub(super) fn needs_row_order<T, I>(mut node: &crate::plan::PhysicalNode<T, I>) -> bool {
    use crate::plan::PhysicalNode::*;
    let mut earlier = false;
    loop {
        let may_report = match node {
            Projection {
                expressions: crate::plan::Projection::Expressions { items, .. },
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
            IndexNestedLoopJoin(join) => return needs_row_order(&join.outer),
            NestedLoop { outer, .. } => return needs_row_order(outer),
            SubqueryFilter { outer, .. } => return earlier || needs_row_order(outer),
            Projection { .. } => false,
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
pub(super) fn scan_slots<T, I>(mut node: &crate::plan::PhysicalNode<T, I>) -> Option<Vec<usize>> {
    use crate::plan::PhysicalNode;
    let mut selected = None;
    loop {
        match node {
            PhysicalNode::Projection { expressions, .. } => {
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
            PhysicalNode::Filter { predicates, .. } => {
                if let Some(slots) = &mut selected {
                    for expr in predicates {
                        expr.visit_inputs(&mut |slot| slots.push(slot.0));
                    }
                }
            }
            PhysicalNode::Scan { .. } => {
                let mut slots = selected?;
                slots.sort_unstable();
                slots.dedup();
                return Some(slots);
            }
            PhysicalNode::IndexNestedLoopJoin(join) => return scan_slots(&join.outer),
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
        Binary(BinaryOp::Compare(_), l, r) => operand(l) && operand(r),
        IsNull(e) | IsNotNull(e) => operand(e),
        Truth(e) | Not(e) => simple_predicate(e),
        And(args) | Or(args) => args.iter().all(|arg| simple_predicate(arg)),
        _ => false,
    }
}

pub(super) struct Project<'a> {
    projection: &'a Projection,
    pub(super) variable_scale: bool,
    computed: Vec<(usize, &'a PhysicalExpr)>,
}

impl<'a> Project<'a> {
    pub(super) fn new(projection: &'a Projection) -> Self {
        let computed = match projection {
            Projection::Expressions { items, .. } => items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    if let ProjectionItem::Compute { expr, .. } = item {
                        Some((index, expr.as_ref()))
                    } else {
                        None
                    }
                })
                .collect(),
            Projection::Prefix(_) => Vec::new(),
        };
        let variable_scale = matches!(projection, Projection::Expressions { items, .. }
            if items.iter().any(|item| matches!(item, ProjectionItem::Compute { result_type: None, .. })));
        Self {
            variable_scale,
            projection,
            computed,
        }
    }

    pub(super) fn apply(
        &self,
        input: DataChunk,
        params: &[ScalarValue],
        eval: EvalContext<'_>,
    ) -> Result<DataChunk, Error> {
        let (items, memo) = match self.projection {
            Projection::Prefix(width) => return Ok(input.prefix(*width)?),
            Projection::Expressions { items, memo_slots } => (items, *memo_slots),
        };
        let mut out = DataChunkWriter::with_types(
            input.row_count(),
            items.iter().map(|item| match item {
                ProjectionItem::Compute { result_type, .. } => result_type.as_ref(),
                _ => None,
            }),
        );
        for (slot, item) in items.iter().enumerate() {
            eval.check_iteration(slot)?;
            match item {
                ProjectionItem::Forward(src) => out.forward(slot, &input, src.0)?,
                ProjectionItem::Constant(value) => {
                    out.attach(slot, Vector::constant(value.clone(), input.row_count()))?
                }
                ProjectionItem::Compute { .. } => {}
            }
        }
        PhysicalExpr::evaluate_batch(&self.computed, memo, &input, params, eval, &mut out)?;
        Ok(out.finish()?)
    }
}

pub(super) fn filter(
    input: DataChunk,
    predicates: &[Arc<PhysicalExpr>],
    params: &[ScalarValue],
    eval: EvalContext<'_>,
) -> Result<DataChunk, Error> {
    PhysicalExpr::filter_batch(input, predicates, params, eval)
}
