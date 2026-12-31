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

//! One interpreter for SQL expressions. Every child receives the active
//! subset of its parent's batch. Only operator-owned workspaces may retain
//! column references, and those references expire with the evaluation.

mod call;
mod composite;
mod condition;
mod input;

use crate::{
    assignment, evaluate,
    expression::ResultTarget,
    record,
    workspace::{Memo, Shared},
    Error, EvalContext, ExpressionWorkspace, PhysicalExpr, PhysicalExprKind, PreparedComparison,
};
use column_batch::{ColumnWriter, DataChunk, RowSet, Vector, VectorCache, VectorRef};
pub use input::matches_filter;
use input::Source;
use sql_types::{
    postgres::routines::{SessionFunction, Volatility},
    SqlType,
};
use std::sync::Arc;
use values::{ScalarValue, ScalarValueView, Truth};

pub struct ColumnEvaluation<'a> {
    input: Source<'a>,
    parameters: &'a [ScalarValue],
    context: EvalContext<'a>,
    cache: VectorCache,
    workspace: Option<&'a ExpressionWorkspace>,
    nested: bool,
}

impl Drop for ColumnEvaluation<'_> {
    fn drop(&mut self) {
        if let Some(workspace) = self.workspace {
            if let Some(memo) = self.memo() {
                memo.clear()
            }
            workspace.slices.borrow_mut().clear();
            if !self.nested {
                workspace.active.set(false);
            }
        }
    }
}

impl PhysicalExpr {
    /// A subtree with observable effects must complete one row before the
    /// next one starts. Callers cannot infer purity from the result type.
    pub fn independent(&self) -> bool {
        use PhysicalExprKind::*;
        match self.kind() {
            Input(_) | OuterInput(_) | Parameter { .. } | Constant(_) => true,
            Call {
                arguments,
                volatility: Volatility::Immutable,
                ..
            } => arguments.iter().all(|arg| arg.independent()),
            SessionCall {
                function:
                    SessionFunction::Wasm {
                        independent: true, ..
                    },
                arguments,
                ..
            } => arguments.iter().all(|arg| arg.independent()),
            Not(input)
            | Truth(input)
            | IsNull(input)
            | IsNotNull(input)
            | IsTruth { input, .. }
            | RecordNull { input, .. }
            | Collate { input, .. }
            | BinaryCast { input }
            | AssignFloating { input, .. }
            | AssignCharacter { input, .. }
            | AssignBinary { input, .. }
            | AssignText { input, .. }
            | CastInteger { input, .. }
            | AssignDecimal { input, .. }
            | ToBinary(input) => input.independent(),
            AssignSqlValue { input, target } => {
                input.independent() && target == input.result_type()
            }
            Convert { .. } if self.borrows_text_literal() => true,
            Convert { input } => {
                input.independent()
                    && !self.result_type().is_domain()
                    && (input.result_type().is_null()
                        || self.result_type().is_integer()
                        || matches!(
                            self.result_type().oid(),
                            sql_types::Oid::FLOAT8 | sql_types::Oid::FLOAT4
                        ))
            }
            And(inputs) | Or(inputs) | Xor(inputs) | FirstNonNull { inputs, .. } => {
                inputs.iter().all(|expr| expr.independent())
            }
            Case {
                selector,
                arms,
                otherwise,
                ..
            } => {
                selector.as_ref().is_none_or(|selector| {
                    selector.input.independent()
                        && selector.comparisons.iter().all(|test| {
                            !matches!(test.comparison, PreparedComparison::UserComparison(_))
                        })
                }) && arms
                    .iter()
                    .all(|(test, value)| test.independent() && value.independent())
                    && otherwise.as_ref().is_none_or(|expr| expr.independent())
            }
            NativeCompare(_, _, left, right) => {
                !left.result_type().is_composite()
                    && !right.result_type().is_composite()
                    && left.independent()
                    && right.independent()
            }
            Like {
                input,
                pattern,
                escape,
                ..
            } => input.independent() && pattern.independent() && escape.independent(),
            MinMax { inputs, .. } => inputs.iter().all(|value| value.independent()),
            Between {
                operators,
                input,
                lower,
                upper,
                ..
            } => {
                input.independent()
                    && lower.independent()
                    && upper.independent()
                    && operators.iter().all(|test| {
                        test.cast.is_none()
                            && !matches!(test.comparison, PreparedComparison::UserComparison(_))
                    })
            }
            In {
                operator,
                input,
                members,
                ..
            } => {
                !matches!(operator, PreparedComparison::UserComparison(_))
                    && input.independent()
                    && members.iter().all(|member| member.independent())
            }
            NullIf(test, left, right) => {
                !matches!(test, PreparedComparison::UserComparison(_))
                    && left.independent()
                    && right.independent()
            }
            _ => false,
        }
    }
}

impl<'a> ColumnEvaluation<'a> {
    fn memo(&self) -> Option<&Memo> {
        let workspace = self.workspace?;
        Some(if self.nested {
            &workspace.nested
        } else {
            &workspace.shared
        })
    }

    pub fn evaluate(&self, expr: &'a PhysicalExpr) -> Result<Vector, Error> {
        // Complete volatile calls, notices and assignment warnings in SQL
        // order. Narrow the domain before evaluating any child.
        let rows = self.rows();
        if rows.len(self.length()) > 1 && !expr.independent() {
            return self.write_rows(expr.result_type(), rows, |output, position| {
                let column = self.single(position)?.evaluate(expr)?;
                Ok(output.append_from(&column, 0)?)
            });
        }
        self.evaluate_on(expr, rows)
    }

    /// A parent target may already have completed a sibling's result.
    /// A value for a conditional subset must not stand for the full input.
    pub fn completed(&self, expr: &PhysicalExpr) -> Option<Vector> {
        self.memoized(expr, self.rows())
    }

    fn memoized(&self, expr: &PhysicalExpr, rows: &RowSet) -> Option<Vector> {
        let index = expr.projection_slot()?;
        let shared = self.memo()?.entries.borrow();
        let entry = shared.get(index)?.as_ref()?;
        let physical = self.length();
        (&entry.declaration == expr.result_type()
            && entry.rows.iter(physical).eq(rows.iter(physical)))
        .then(|| entry.vector.clone())
    }

    fn evaluate_on(&self, expr: &'a PhysicalExpr, rows: &RowSet) -> Result<Vector, Error> {
        self.context.functions.control.check()?;
        if rows.len(self.length()) == 0 {
            return Ok(Vector::Constant(ScalarValue::NULL));
        }
        let Some((index, memo)) = expr.projection_slot().zip(self.memo()) else {
            return self.compute(expr, rows);
        };
        if let Some(result) = self.memoized(expr, rows) {
            return Ok(result);
        }
        let old = memo
            .entries
            .borrow_mut()
            .get_mut(index)
            .ok_or(Error::InvalidProgram)?
            .take();
        if old.is_none() {
            memo.touched.borrow_mut().push(index);
        }
        drop(old);
        let result = self.compute(expr, rows)?;
        memo.entries.borrow_mut()[index] = Some(Shared {
            rows: rows.clone(),
            declaration: expr.result_type().clone(),
            vector: result.clone(),
        });
        Ok(result)
    }

    fn operand(&self, argument: &'a PhysicalExpr, rows: &RowSet) -> Result<Vector, Error> {
        let column = self.evaluate_on(argument, rows)?;
        if argument.input_slot().is_some() {
            // Stored input slots were checked when read, even as a root.
            return Ok(column);
        }
        self.check_records(column, argument.result_type(), rows)
    }

    fn check_records(
        &self,
        column: Vector,
        declaration: &SqlType,
        rows: &RowSet,
    ) -> Result<Vector, Error> {
        let base = declaration.base_type();
        if base.is_composite() || base.record_element().is_some() {
            let view = VectorRef::new(&column, declaration, rows, self.length())?;
            for index in 0..view.len() {
                self.context.check_iteration(index)?;
                if let Some(bytes) = view.bytes(index)? {
                    crate::record::check_stored(bytes)?;
                }
            }
        }
        Ok(column)
    }

    fn collect(
        &self,
        declaration: &SqlType,
        rows: &RowSet,
        mut value: impl FnMut(usize) -> Result<ScalarValue, Error>,
    ) -> Result<Vector, Error> {
        // A one-position predicate (for example, a join candidate) has
        // a single truth value. Avoid allocating two Arrow bitmaps just
        // to read that value back. A sparse multi-row input keeps its mask.
        if declaration.oid() == sql_types::Oid::BOOL && self.length() == 1 && rows.len(1) == 1 {
            self.context.check_iteration(0)?;
            return Ok(Vector::Constant(value(0)?.with_type(declaration)?));
        }
        self.write_rows(declaration, rows, |output, position| {
            Ok(output.append(&value(position)?)?)
        })
    }

    fn write_rows(
        &self,
        declaration: &SqlType,
        rows: &RowSet,
        mut write: impl FnMut(&mut ColumnWriter<'_>, usize) -> Result<(), Error>,
    ) -> Result<Vector, Error> {
        let length = self.length();
        let mut output = ColumnWriter::for_rows(declaration, length, rows.clone(), &self.cache)?;
        for (ordinal, position) in rows.iter(length).enumerate() {
            self.context.check_iteration(ordinal)?;
            write(&mut output, position)?;
        }
        Ok(output.seal()?)
    }

    /// Content predicates have no use for the source's storage width. Keep
    /// the resolved type for validation, including bounded strings and domains.
    fn byte_view<'v>(
        column: &'v Vector,
        declaration: &'v SqlType,
        position: usize,
    ) -> Result<ScalarValueView<'v>, Error> {
        let base = declaration.base_type();
        if let Vector::Constant(value) = column {
            return Ok(value.view(base)?);
        }
        Ok(match column.bytes(declaration, position)? {
            Some(bytes) => ScalarValueView::try_bytes(base, bytes)?,
            None => ScalarValueView::Null(base),
        })
    }

    fn unary(
        &self,
        result: &SqlType,
        rows: &RowSet,
        input: &'a PhysicalExpr,
        apply: impl Fn(ScalarValue, EvalContext<'_>) -> Result<ScalarValue, Error>,
    ) -> Result<Vector, Error> {
        let values = self.operand(input, rows)?;
        let convert = |values: &Vector, position| {
            apply(
                values.read(input.result_type(), position)?,
                self.at(position),
            )
        };
        if rows.len(self.length()) == 1 {
            // Release a wide source before reserving the destination.
            let position = rows.iter(self.length()).next().ok_or(Error::InvalidRow)?;
            let converted = convert(&values, position)?;
            if matches!(&values, Vector::Constant(value) if value.shares_payload(&converted)) {
                return Ok(Vector::Constant(converted));
            }
            drop(values);
            let mut writer =
                ColumnWriter::for_rows(result, self.length(), rows.clone(), &self.cache)?;
            writer.append(&converted)?;
            return Ok(writer.seal()?);
        }
        self.collect(result, rows, |position| convert(&values, position))
    }

    /// Apply one predicate to the rows not already rejected. Recheck counts
    /// belong to the first rejecting predicate, including UNKNOWN.
    pub fn select(
        &self,
        predicates: &'a [Arc<PhysicalExpr>],
        mut rejected: impl FnMut(usize, usize),
    ) -> Result<RowSet, Error> {
        let length = self.length();
        if self.rows().len(length) > 1 && predicates.iter().any(|test| !test.independent()) {
            // An observable sibling cannot start until this position's
            // predicates have finished or rejected it.
            let mut counts = vec![0; predicates.len()];
            let selected = self.rows().filter(length, &self.cache, |position| {
                let frame = self.single(position)?;
                let remaining =
                    frame.select_on(predicates, &mut |index, count| counts[index] += count)?;
                Ok::<_, Error>(remaining.len(frame.length()) != 0)
            })?;
            for (index, count) in counts.into_iter().enumerate() {
                rejected(index, count);
            }
            return Ok(selected);
        }
        self.select_on(predicates, &mut rejected)
    }

    fn select_on(
        &self,
        predicates: &'a [Arc<PhysicalExpr>],
        rejected: &mut dyn FnMut(usize, usize),
    ) -> Result<RowSet, Error> {
        let length = self.length();
        let mut rows = self.rows().clone();
        for (index, predicate) in predicates.iter().enumerate() {
            let before = rows.len(length);
            if before == 0 {
                break;
            }
            rows = if let Some((op, left, right)) = predicate.integer_operands() {
                let left = self.operand(left, &rows)?;
                let right = self.operand(right, &rows)?;
                left.filter_integers(&right, &rows, length, &self.cache, |a, b| op.test(a.cmp(&b)))?
            } else {
                let vector = self.evaluate_on(predicate, &rows)?;
                rows.filter(length, &self.cache, |position| {
                    Ok::<_, Error>(
                        vector.read(predicate.result_type(), position)?.truth()? == Truth::True,
                    )
                })?
            };
            rejected(index, before - rows.len(length));
        }
        Ok(rows)
    }

    fn compute(&self, expr: &'a PhysicalExpr, rows: &RowSet) -> Result<Vector, Error> {
        use PhysicalExprKind::*;
        let length = self.length();
        let result = expr.result_type();
        // Wide sibling intermediates can be released between positions. A
        // guest must keep its original call domain and aggregate output cap.
        if expr.expanding_operand && !expr.guest && rows.len(length) > 1 {
            return self.write_rows(result, rows, |output, position| {
                let column = self.single(position)?.compute(expr, &RowSet::All)?;
                Ok(output.append_from(&column, 0)?)
            });
        }
        match expr.kind() {
            // A direct RETURNING column must fail before its write commits.
            // Validate only positions selected by this expression.
            Input(slot) => self.check_records(self.column(*slot, result)?, result, rows),
            OuterInput(slot) => self
                .context
                .outer
                .ok_or(Error::MissingInput)?
                .value(slot.0)
                .map(Vector::Constant),
            Constant(value) => Ok(Vector::Constant(value.clone())),
            Parameter { slot } => self
                .parameters
                .get(*slot)
                .cloned()
                .map(Vector::Constant)
                .ok_or(Error::MissingInput),
            InvalidAttribute { number, current } => {
                Err(evaluate::invalid_attribute(*number, *current, result))
            }
            StatementTimestamp { utc, precision } => Ok(Vector::Constant(evaluate::timestamp(
                *utc,
                *precision,
                self.context,
            )?)),
            Call {
                function,
                arguments,
                ..
            } => self.call(result, rows, arguments, function.as_ref()),
            SessionCall {
                function,
                arguments,
                ..
            } => self.call(result, rows, arguments, function),
            SqlCall {
                arguments,
                body,
                strict,
                assertions,
                notices,
                function,
                plpgsql,
                ..
            } => self.sql_call(
                result, rows, arguments, body, *strict, assertions, notices, *function, *plpgsql,
            ),
            IsNull(input) | IsNotNull(input) => {
                let value = self.operand(input, rows)?;
                let negated = matches!(expr.kind(), IsNotNull(_));
                self.collect(result, rows, |position| {
                    Ok(ScalarValue::boolean(value.is_null(position)? ^ negated))
                })
            }
            Not(input) | Truth(input) | IsTruth { input, .. } => {
                let value = self.operand(input, rows)?;
                self.collect(result, rows, |position| {
                    let truth = value.read(input.result_type(), position)?.truth()?;
                    Ok(match expr.kind() {
                        Not(_) => truth.negated().into(),
                        IsTruth {
                            expected, negated, ..
                        } => ScalarValue::boolean((truth == *expected) ^ *negated),
                        _ => truth.into(),
                    })
                })
            }
            And(children) | Or(children) | Xor(children) => self.logic(expr, rows, children),
            Case { .. } | FirstNonNull { .. } => self.branches(expr, rows),
            NativeCompare(operation, collation, left, right) => {
                self.native_compare(*operation, *collation, left, right, rows)
            }
            NullIf(comparison, left, right) => self.null_if(result, comparison, left, right, rows),
            Between {
                operators,
                input,
                lower,
                upper,
                negated,
            } => self.compare_members(
                rows,
                input,
                [lower, upper]
                    .into_iter()
                    .zip(operators)
                    .map(|(bound, test)| (bound, &test.comparison, test.cast.as_deref())),
                !negated,
                false,
                false,
            ),
            In {
                index: None,
                evaluate_list,
                operator,
                input,
                members,
                all,
            } => self.compare_members(
                rows,
                input,
                members.iter().map(|member| (member, operator, None)),
                *all,
                !matches!(operator, PreparedComparison::UserComparison(_)),
                *evaluate_list,
            ),
            In {
                index: Some(index),
                evaluate_list: _,
                operator,
                input,
                members,
                all,
            } => self.hashed_members(rows, input, index, operator, members, *all),
            Like {
                input,
                pattern,
                escape,
                binary,
                insensitive,
                collation,
            } => {
                let value = self.operand(input, rows)?;
                let patterns = self.operand(pattern, rows)?;
                let escapes = self.operand(escape, rows)?;
                let bytes = |column, declaration, position| {
                    let view = Self::byte_view(column, declaration, position)?;
                    match view {
                        ScalarValueView::Null(_) => Ok::<_, Error>(None),
                        _ => Ok(view.as_bytes()?),
                    }
                };
                self.collect(result, rows, |position| {
                    Ok(sql_function::match_like(
                        bytes(&value, input.result_type(), position)?,
                        bytes(&patterns, pattern.result_type(), position)?,
                        bytes(&escapes, escape.result_type(), position)?,
                        *binary,
                        *insensitive,
                        *collation,
                    )?)
                })
            }
            MinMax {
                inputs,
                greatest,
                collation,
            } => self.minmax(result, rows, inputs, *greatest, *collation),
            RecordNull {
                input,
                negated,
                row_width,
            } => self.unary(result, rows, input, |value, _| {
                Ok(ScalarValue::boolean(record::null_test(
                    value.as_bytes()?,
                    *negated,
                    *row_width,
                )?))
            }),
            Field { input, slot, ty } => self.unary(result, rows, input, |value, _| {
                record::field(value, *slot, ty.clone())
            }),
            Record { inputs, types } => self.construct(result, rows, inputs, |values, _| {
                record::construct(values, types)
            }),
            Range { inputs } => self.construct(result, rows, inputs, |values, context| {
                evaluate::range(&values, result, context)
            }),
            Array { inputs, element } => self.array(result, rows, inputs, *element),
            Subscript {
                array,
                bounds,
                spec,
            } => self.subscript(result, rows, array, bounds, spec),
            ArrayAccess {
                array,
                key,
                ty,
                membership,
            } => {
                let arrays = self.operand(array, rows)?;
                let keys = self.operand(key, rows)?;
                // Correlated subplans use input slots. Their cache must not
                // collide with parameter slots and rechecks bytes on rescan.
                let slot = match array.kind() {
                    Parameter { slot } => Some(*slot),
                    Input(slot) => Some(!slot.0),
                    _ => None,
                };
                self.collect(result, rows, |position| {
                    evaluate::array_access(
                        arrays.read(array.result_type(), position)?,
                        keys.read(key.result_type(), position)?,
                        array.result_type(),
                        slot,
                        *ty,
                        *membership,
                        self.at(position),
                    )
                })
            }
            ArrayComparison {
                input,
                array,
                function,
                all,
            } => self.array_compare(result, rows, input, array, function, *all),
            Convert { input } if expr.borrows_text_literal() => self.operand(input, rows),
            Convert { input } => self.unary(result, rows, input, |value, context| {
                if result.record_fields() == Some(&[])
                    && input.result_type().record_fields().is_some()
                {
                    Ok(value.with_record_type(input.result_type())?)
                } else {
                    Ok(sql_function::conversion::convert_value(
                        &context.functions,
                        value,
                        input.result_type(),
                        result,
                    )?)
                }
            }),
            BinaryCast { input } => self.unary(result, rows, input, |value, _| {
                evaluate::binary_cast(value, input.result_type(), result)
            }),
            Collate { input, target } => self.unary(result, rows, input, |value, _| {
                if !value.is_null()
                    && input.result_type().text_collation() != target.text_collation()
                {
                    return Err(Error::TypeMismatch);
                }
                value.validate_type(target)?;
                Ok(value)
            }),
            AssignFloating {
                input,
                target,
                overflow,
            } => self.unary(result, rows, input, |value, _| {
                evaluate::assign_floating(value.view(input.result_type())?, target, *overflow)
            }),
            AssignCharacter {
                input,
                target,
                overflow,
            } => self.unary(result, rows, input, |value, _| {
                match value.view(input.result_type())? {
                    ScalarValueView::Null(_) => Ok(value),
                    ScalarValueView::Text { collation, .. }
                        if target
                            .text_collation()
                            .is_some_and(|r| r.charset() == collation.charset()) =>
                    {
                        evaluate::assign_character(value.into_bytes()?, target, *overflow)
                    }
                    _ => Err(Error::TypeMismatch),
                }
            }),
            AssignText {
                input,
                target,
                overflow,
            } => self.unary(result, rows, input, |value, _| {
                match value.view(input.result_type())? {
                    ScalarValueView::Null(_) => Ok(value),
                    view @ ScalarValueView::Text { collation, .. }
                        if target
                            .text_collation()
                            .is_some_and(|r| r.charset() == collation.charset()) =>
                    {
                        evaluate::assign_text(view, target, *overflow)
                    }
                    _ => Err(Error::TypeMismatch),
                }
            }),
            AssignBinary {
                input,
                max_bytes,
                overflow,
            } => self.unary(result, rows, input, |value, _| {
                evaluate::assign_binary(value, input.result_type(), *max_bytes, *overflow)
            }),
            ToBinary(input) => self.unary(result, rows, input, |value, _| {
                evaluate::to_binary(value, input.result_type())
            }),
            ConvertCharset { input, target } => {
                self.unary(result, rows, input, |value, context| {
                    evaluate::convert_charset(value, input.result_type(), *target, context)
                })
            }
            CastInteger {
                input,
                target,
                overflow,
            } => self.unary(result, rows, input, |value, _| {
                evaluate::cast_integer(*target, value.view(input.result_type())?, *overflow)
            }),
            AssignSqlValue { input, target } => {
                self.unary(result, rows, input, |value, context| {
                    assignment::apply(value, input.result_type(), target, context)
                })
            }
            AssignDecimal {
                input,
                target,
                overflow,
            } => self.unary(result, rows, input, |value, context| {
                evaluate::assign_decimal(value, input.result_type(), target, *overflow, context)
            }),
        }
    }
}
