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

//! Typed kernels and row-ordered evaluation for a positional batch.
use crate::{
    BinaryOp, Error, EvalContext, IntegerOperation, PhysicalExpr, PhysicalExprKind, Truth,
    TypedValue,
};
use row_data::{ColumnarBatch, ColumnarBatchWriter, I64View, Vector, VectorWriter};
use std::sync::Arc;

impl PhysicalExpr {
    pub fn has_batch_kernel(&self) -> bool {
        double_input(self).is_some()
    }

    /// Compute only the supplied output slots. Forwarded and constant vectors
    /// have already been attached by the operator. Multiple expressions share
    /// one memo per logical row, preserving short circuit and diagnostic order.
    pub fn evaluate_batch(
        expressions: &[(usize, &Self)],
        memo_slots: usize,
        input: &ColumnarBatch,
        parameters: &[TypedValue],
        eval: EvalContext<'_>,
        out: &mut ColumnarBatchWriter,
    ) -> Result<(), Error> {
        if expressions.is_empty() {
            return Ok(());
        }
        if let [(dst, expr)] = expressions {
            if let Some((src, reversed)) = double_input(expr) {
                if double_vector(input.column(src)?, out.column(*dst)?, reversed, eval)? {
                    return Ok(());
                }
            }
        }
        for row_index in 0..input.row_count() {
            eval.check_iteration(row_index)?;
            let row = input.row(row_index)?;
            Self::evaluate_projection_into(
                expressions.iter().copied(),
                memo_slots,
                |slot| Ok(row.value(slot.0)?),
                parameters,
                eval,
                |slot, value| Ok(out.column(slot)?.set(row_index, value)?),
            )?;
        }
        Ok(())
    }

    /// Preserve logical row order and share the backing buffers when filtering.
    pub fn filter_batch(
        input: ColumnarBatch,
        predicates: &[Arc<PhysicalExpr>],
        params: &[TypedValue],
        eval: EvalContext<'_>,
    ) -> Result<ColumnarBatch, Error> {
        let mut selected: Option<Vec<usize>> = None;
        for row in 0..input.row_count() {
            eval.check_iteration(row)?;
            let mut keep = true;
            for predicate in predicates {
                if predicate
                    .evaluate_with_borrowed_input(
                        |s| Ok(input.column(s.0)?.get(row)?),
                        params,
                        eval,
                    )?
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
}

fn double_input(expr: &PhysicalExpr) -> Option<(usize, bool)> {
    let PhysicalExprKind::Binary(BinaryOp::MulSigned, left, right) = expr.kind() else {
        return None;
    };
    [(left, right, false), (right, left, true)]
        .into_iter()
        .find_map(|(column, literal, reversed)| {
            let slot = column.input_slot()?;
            matches!(literal.kind(), PhysicalExprKind::Constant(value) if value.as_i64() == Ok(Some(2)))
                .then_some((slot.0, reversed))
        })
}

/// The overflow reduction lets LLVM vectorize the dense loop. Only an
/// overflowing block needs scalar replay to report the first SQL operand pair.
fn double_vector(
    input: &Vector,
    output: &mut VectorWriter,
    reversed: bool,
    eval: EvalContext<'_>,
) -> Result<bool, Error> {
    let Some(source) = input.i64_view() else {
        return Ok(false);
    };
    if !output
        .logical_type()
        .is_some_and(|t| *t == crate::LogicalType::BIGINT)
    {
        return Ok(false);
    }
    let Some(mut dst) = output.i64_output() else {
        return Ok(false);
    };
    let I64View::Dense {
        values,
        validity: None,
    } = source
    else {
        // Resolve visibility before arithmetic: a filtered row or a null slot
        // cannot raise overflow, even when its backing word would overflow.
        for row_index in 0..input.row_count() {
            eval.check_iteration(row_index)?;
            let value = match &source {
                I64View::Dense { values, validity } => validity
                    .as_ref()
                    .is_none_or(|b| b.is_valid(row_index))
                    .then(|| values[row_index]),
                I64View::Indexed {
                    values,
                    validity,
                    indices,
                } => {
                    let position = indices[row_index];
                    validity
                        .is_none_or(|b| b.is_valid(position))
                        .then(|| values[position])
                }
                I64View::Constant(v) => *v,
            };
            if let Some(x) = value {
                dst.values[row_index] = x
                    .checked_mul(2)
                    .ok_or_else(|| overflow_error(x, reversed))?;
            } else {
                dst.set_valid(row_index, false)?;
            }
        }
        return Ok(true);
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
            return Err(overflow_error(x, reversed));
        }
    }
    Ok(true)
}

fn overflow_error(x: i64, reversed: bool) -> Error {
    let (left, right) = if reversed { (2, x) } else { (x, 2) };
    Error::Overflow {
        operation: IntegerOperation::Mul,
        left,
        right,
    }
}
