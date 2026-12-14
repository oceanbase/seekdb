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
use row_data::{Batch, BatchWriter, ColumnReader, ColumnWriter, I64View, Truth, Value};
use scalar::{BinaryOp, Error, EvalContext, IntegerOperation, PhysicalExpr, PhysicalExprKind};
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

fn simple_predicate(expr: &PhysicalExpr) -> bool {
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
    computed: Vec<(usize, &'a PhysicalExpr)>,
    double: Option<(usize, usize, bool)>, // output, input, literal on left
}

impl<'a> Project<'a> {
    pub(super) fn new(projection: &'a Projection) -> Self {
        let mut computed = Vec::new();
        let mut double = None;
        if let Projection::Expressions { items, types, .. } = projection {
            for (out, item) in items.iter().enumerate() {
                if let ProjectionItem::Compute {
                    expr, result_type, ..
                } = item
                {
                    computed.push((out, expr.as_ref()));
                    if types.get(*result_type).is_some_and(|result| {
                        result.physical_type() == scalar::PhysicalType::I64
                            && result.id().is_signed_integer()
                    }) {
                        double = double_input(expr).map(|(slot, reversed)| (out, slot, reversed));
                    }
                }
            }
        }
        if computed.len() != 1 {
            double = None;
        }
        Self {
            projection,
            computed,
            double,
        }
    }

    pub(super) fn apply(
        &self,
        input: Batch,
        params: &[Value],
        eval: EvalContext<'_>,
    ) -> Result<Batch, Error> {
        let (items, types, memo) = match self.projection {
            Projection::Prefix(width) => return Ok(input.prefix(*width)?),
            Projection::Expressions {
                items,
                types,
                memo_slots,
            } => (items, types, *memo_slots),
        };
        let mut out = BatchWriter::with_types(
            input.row_count(),
            items.iter().map(|item| match item {
                ProjectionItem::Compute { result_type, .. } => types.get(*result_type),
                _ => None,
            }),
        );
        for (slot, item) in items.iter().enumerate() {
            eval.check_iteration(slot)?;
            match item {
                ProjectionItem::Forward(src) => out.forward(slot, &input, src.0)?,
                ProjectionItem::Constant(value) => out.attach(
                    slot,
                    ColumnReader::constant(value.to_value(), input.row_count()),
                )?,
                ProjectionItem::Compute { .. } => {}
            }
        }
        if let Some((dst, src, reversed)) = self.double {
            if dense_double(input.column(src)?, out.column(dst)?, reversed, eval)? {
                return Ok(out.finish()?);
            }
        }
        if !self.computed.is_empty() {
            for row in 0..input.row_count() {
                eval.check_iteration(row)?;
                PhysicalExpr::evaluate_projection_into(
                    self.computed.iter().copied(),
                    memo,
                    |slot| Ok(input.column(slot.0)?.get(row)?),
                    params,
                    eval,
                    |slot, value| Ok(out.column(slot)?.set(row, value)?),
                )?;
            }
        }
        Ok(out.finish()?)
    }
}

fn double_input(expr: &PhysicalExpr) -> Option<(usize, bool)> {
    let PhysicalExprKind::Binary(BinaryOp::MulSigned, left, right) = expr.kind() else {
        return None;
    };
    [(left, right, false), (right, left, true)]
        .into_iter()
        .find_map(|(column, literal, reversed)| {
            let slot = column.input_slot()?;
            matches!(literal.kind(), PhysicalExprKind::Constant(Value::Signed(2)))
                .then_some((slot.0, reversed))
        })
}

/// The overflow reduction lets LLVM vectorize the dense loop. Only an
/// overflowing block needs scalar replay to report the first SQL operand pair.
fn dense_double(
    input: &ColumnReader,
    output: &mut ColumnWriter,
    reversed: bool,
    eval: EvalContext<'_>,
) -> Result<bool, Error> {
    let Some(I64View::Dense {
        values,
        validity: None,
    }) = input.i64_view()
    else {
        return Ok(false);
    };
    let Some(dst) = output.i64_output() else {
        return Ok(false);
    };
    for (block, (src, out)) in values
        .chunks(1024)
        .zip(dst.values.chunks_mut(1024))
        .enumerate()
    {
        eval.check_iteration(block * 1024)?;
        let mut overflow = 0_i64;
        for (&x, result) in src.iter().zip(out) {
            *result = x.wrapping_mul(2);
            overflow |= *result ^ x;
        }
        if overflow < 0 {
            let x = *src
                .iter()
                .find(|&&v| v.checked_mul(2).is_none())
                .expect("overflow in block");
            let (left, right) = if reversed { (2, x) } else { (x, 2) };
            return Err(Error::Overflow {
                operation: IntegerOperation::Mul,
                left,
                right,
            });
        }
    }
    Ok(true)
}

pub(super) fn filter(
    input: Batch,
    predicates: &[Arc<PhysicalExpr>],
    params: &[Value],
    eval: EvalContext<'_>,
) -> Result<Batch, Error> {
    let mut selected: Option<Vec<usize>> = None;
    for row in 0..input.row_count() {
        eval.check_iteration(row)?;
        let mut keep = true;
        for predicate in predicates {
            if predicate
                .evaluate_with_borrowed_input(|s| Ok(input.column(s.0)?.get(row)?), params, eval)?
                .truth()?
                != Truth::True
            {
                keep = false;
                break;
            }
        }
        match (&mut selected, keep) {
            (Some(rows), true) => rows.push(row),
            (None, false) => selected = Some((0..row).collect()),
            _ => {}
        }
    }
    match selected {
        Some(rows) => Ok(input.select(rows)?),
        None => Ok(input),
    }
}
