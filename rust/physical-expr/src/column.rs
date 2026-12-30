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

//! The plan fixes call sites and memo slots; only a batch guard can own
//! column references in those slots. The row domain is always a subset of
//! the caller's visible positions and never crosses a batch boundary.

use crate::{
    evaluate::text_result, expression::ResultTarget, workspace::Evaluation, Error, EvalContext,
    ExpressionWorkspace, PhysicalExpr, PhysicalExprKind, PreparedComparison, WorkspaceLayout,
};
use column_batch::{ColumnWriter, DataChunk, RowSet, Vector, VectorCache, VectorRef};
use sql_function::{FunctionInput, ScalarFunction};
use sql_types::{
    postgres::routines::{SessionFunction, Volatility},
    SqlType,
};
use std::{
    cell::{Cell, RefCell},
    sync::Arc,
};
use values::{ScalarValue, Truth};

#[derive(Default)]
pub(super) struct ColumnSlots {
    arguments: Vec<RefCell<Vec<Vector>>>,
    shared: RefCell<Vec<Option<Shared>>>,
    single: RefCell<Vec<Option<Shared>>>,
    touched: RefCell<Vec<usize>>,
    slices: RefCell<std::collections::HashMap<usize, Vector>>,
    active: Cell<bool>,
}

struct Shared {
    rows: RowSet,
    declaration: SqlType,
    vector: Vector,
}

impl ColumnSlots {
    pub(super) fn new(layout: &WorkspaceLayout, memo_slots: usize) -> Self {
        Self {
            arguments: layout
                .arities()
                .iter()
                .map(|&arity| RefCell::new(Vec::with_capacity(arity)))
                .collect(),
            shared: RefCell::new((0..memo_slots).map(|_| None).collect()),
            single: RefCell::new((0..memo_slots).map(|_| None).collect()),
            slices: RefCell::default(),
            touched: RefCell::new(Vec::with_capacity(memo_slots)),
            active: Cell::new(false),
        }
    }
}

// Release the RefCell borrow before evaluating children. Always return
// just the empty allocation, including on cancellation or a partial write.
struct Arguments<'a> {
    slot: Option<&'a RefCell<Vec<Vector>>>,
    columns: Vec<Vector>,
}

impl Drop for Arguments<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot {
            self.columns.clear();
            slot.replace(std::mem::take(&mut self.columns));
        }
    }
}

pub struct ColumnEvaluation<'a> {
    input: &'a DataChunk,
    parameters: &'a [ScalarValue],
    context: EvalContext<'a>,
    cache: &'a VectorCache,
    workspace: &'a ExpressionWorkspace,
    position: Option<usize>,
}

impl ExpressionWorkspace {
    pub fn batch<'a>(
        &'a self,
        input: &'a DataChunk,
        parameters: &'a [ScalarValue],
        context: EvalContext<'a>,
        cache: &'a VectorCache,
    ) -> Result<ColumnEvaluation<'a>, Error> {
        if self.columns.active.replace(true) {
            return Err(Error::InvalidProgram);
        }
        Ok(ColumnEvaluation {
            input,
            parameters,
            context,
            cache,
            workspace: self,
            position: None,
        })
    }
}

impl Drop for ColumnEvaluation<'_> {
    fn drop(&mut self) {
        let slots = &self.workspace.columns;
        if self.position.is_some() {
            let mut single = slots.single.borrow_mut();
            for index in slots.touched.borrow_mut().drain(..) {
                single[index] = None;
            }
            slots.slices.borrow_mut().clear();
        } else {
            slots.shared.borrow_mut().fill_with(|| None);
            slots.active.set(false);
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

impl ColumnEvaluation<'_> {
    fn memo(&self) -> &RefCell<Vec<Option<Shared>>> {
        let slots = &self.workspace.columns;
        if self.position.is_some() {
            &slots.single
        } else {
            &slots.shared
        }
    }

    fn length(&self) -> usize {
        if self.position.is_some() {
            1
        } else {
            self.input.physical_len()
        }
    }

    // A single-position frame uses dense length-one temporaries. Slice just
    // the referenced input columns, keeping the original index for errors.
    // Its Drop releases every memoized sibling before the next position.
    fn single(&self, position: usize) -> ColumnEvaluation<'_> {
        ColumnEvaluation {
            input: self.input,
            parameters: self.parameters,
            context: self.context,
            cache: self.cache,
            workspace: self.workspace,
            position: Some(position),
        }
    }

    pub fn evaluate(&self, expr: &PhysicalExpr) -> Result<Vector, Error> {
        let rows = if self.position.is_some() {
            &RowSet::All
        } else {
            self.input.rows()
        };
        self.evaluate_on(expr, rows)
    }

    /// Evaluate one expanding projection row before the caller decides
    /// whether the batch has space for another. A guest keeps its full domain.
    pub fn evaluate_position<'a>(
        &mut self,
        position: usize,
        expressions: impl Iterator<Item = (usize, &'a PhysicalExpr, bool)>,
        mut emit: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.position.is_some() || !self.input.rows().contains(position, self.length()) {
            return Err(Error::InvalidRow);
        }
        let frame = self.single(position);
        // A root can also be an operand in another target. Keep only
        // those shared roots as accounted columns until their last reader
        // finishes. Never accumulate a row of decoded result payloads.
        let mut shared = Vec::new();
        for (slot, expr, nested) in expressions {
            if expr.guest {
                return Err(Error::InvalidProgram);
            }
            if nested {
                shared.push((slot, expr.result_type(), frame.evaluate(expr)?));
            } else {
                frame.context.functions.control.check()?;
                let value = frame
                    .compute(expr, &RowSet::All)?
                    .read(expr.result_type(), 0)?;
                emit(slot, value)?;
            }
        }
        drop(frame);
        for (slot, declaration, column) in shared {
            let value = column.read(declaration, 0)?;
            drop(column);
            emit(slot, value)?;
        }
        Ok(())
    }

    /// A parent target may already have completed a sibling's result.
    /// A value for a conditional subset must not stand for the full input.
    pub fn completed(&self, expr: &PhysicalExpr) -> Option<Vector> {
        self.memoized(expr, self.input.rows())
    }

    fn memoized(&self, expr: &PhysicalExpr, rows: &RowSet) -> Option<Vector> {
        let index = expr.projection_slot()?;
        let shared = self.memo().borrow();
        let entry = shared.get(index)?.as_ref()?;
        let physical = self.length();
        (&entry.declaration == expr.result_type()
            && entry.rows.iter(physical).eq(rows.iter(physical)))
        .then(|| entry.vector.clone())
    }

    fn evaluate_on(&self, expr: &PhysicalExpr, rows: &RowSet) -> Result<Vector, Error> {
        self.context.functions.control.check()?;
        let Some(index) = expr.projection_slot() else {
            return self.compute(expr, rows);
        };
        if let Some(result) = self.memoized(expr, rows) {
            return Ok(result);
        }
        let shared = self.memo();
        if index >= shared.borrow().len() {
            return Err(Error::InvalidProgram);
        }
        if shared.borrow_mut()[index].take().is_none() && self.position.is_some() {
            self.workspace.columns.touched.borrow_mut().push(index);
        }
        let result = self.compute(expr, rows)?;
        shared.borrow_mut()[index] = Some(Shared {
            rows: rows.clone(),
            declaration: expr.result_type().clone(),
            vector: result.clone(),
        });
        Ok(result)
    }

    fn operand(&self, argument: &PhysicalExpr, rows: &RowSet) -> Result<Vector, Error> {
        let column = self.evaluate_on(argument, rows)?;
        let declaration = argument.result_type();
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
        let length = self.length();
        let mut output = ColumnWriter::for_rows(declaration, length, rows.clone(), self.cache)?;
        for (ordinal, position) in rows.iter(length).enumerate() {
            self.context.check_iteration(ordinal)?;
            output.append(&value(position)?)?;
        }
        Ok(output.seal()?)
    }

    fn call(
        &self,
        expression: &PhysicalExpr,
        rows: &RowSet,
        arguments: &[Arc<PhysicalExpr>],
        function: &impl ScalarFunction,
        strict: bool,
    ) -> Result<Vector, Error> {
        let length = self.length();
        let slot = match arguments.first().map(|expr| expr.target()) {
            Some(ResultTarget::FunctionArgument { site, .. }) => Some(
                self.workspace
                    .columns
                    .arguments
                    .get(site)
                    .ok_or(Error::InvalidProgram)?,
            ),
            None => None,
            _ => return Err(Error::InvalidProgram),
        };
        let mut frame = Arguments {
            slot,
            columns: slot.map(RefCell::take).unwrap_or_default(),
        };
        for (index, argument) in arguments.iter().enumerate() {
            self.context.check_iteration(index)?;
            frame.columns.push(self.operand(argument, rows)?);
        }
        let rows = if strict {
            rows.filter(length, self.cache, |position| {
                for argument in &frame.columns {
                    if argument.is_null(position)? {
                        return Ok::<_, Error>(false);
                    }
                }
                Ok(true)
            })?
        } else {
            rows.clone()
        };
        let mut output =
            ColumnWriter::for_rows(expression.result_type(), length, rows.clone(), self.cache)?;
        if rows.len(length) > 0 {
            let views = frame
                .columns
                .iter()
                .zip(arguments)
                .map(|(column, expression)| {
                    VectorRef::new(column, expression.result_type(), &rows, length)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let original;
            let input = if let Some(position) = self.position {
                original = RowSet::Range(position..position + 1);
                FunctionInput::new(&views, &original, position + 1, self.cache)?
            } else {
                FunctionInput::new(&views, &rows, length, self.cache)?
            };
            function.execute(&self.context.functions, input, &mut output)?;
        }
        Ok(output.seal()?)
    }

    /// Apply one predicate to the rows not already rejected. Recheck counts
    /// belong to the first rejecting predicate, including UNKNOWN.
    pub fn select(
        &self,
        predicates: &[Arc<PhysicalExpr>],
        mut rejected: impl FnMut(usize, usize),
    ) -> Result<RowSet, Error> {
        let length = self.length();
        let mut rows = self.input.rows().clone();
        for (index, predicate) in predicates.iter().enumerate() {
            let before = rows.len(length);
            if before == 0 {
                break;
            }
            let vector = self.evaluate_on(predicate, &rows)?;
            rows = rows.filter(length, self.cache, |position| {
                Ok::<_, Error>(
                    vector.read(predicate.result_type(), position)?.truth()? == Truth::True,
                )
            })?;
            rejected(index, before - rows.len(length));
        }
        Ok(rows)
    }

    fn compute(&self, expr: &PhysicalExpr, rows: &RowSet) -> Result<Vector, Error> {
        use PhysicalExprKind::*;
        let length = self.length();
        let result = expr.result_type();
        // Decide before any operand is evaluated. A guest must see its
        // original call domain and a single output limit across segments.
        if expr.expanding_operand && !expr.guest && rows.len(length) > 1 {
            // Bound the lifetime of expanding sibling columns to one position.
            // Keep the column evaluator, including argument sharing and the
            // memory account, for this narrower domain.
            return self.collect(result, rows, |position| {
                Ok(self
                    .single(position)
                    .compute(expr, &RowSet::All)?
                    .read(result, 0)?)
            });
        }
        match expr.kind() {
            Input(slot) => self
                .input
                .columns()
                .get(slot.0)
                .map(|column| match self.position {
                    Some(index) => self
                        .workspace
                        .columns
                        .slices
                        .borrow_mut()
                        .entry(slot.0)
                        .or_insert_with(|| column.slice(index, 1))
                        .clone(),
                    None => column.clone(),
                })
                .ok_or(Error::MissingInput),
            OuterInput(slot) => self
                .context
                .outer
                .and_then(|row| row.get(slot.0))
                .cloned()
                .map(Vector::Constant)
                .ok_or(Error::MissingInput),
            Constant(value) => Ok(Vector::Constant(value.clone())),
            Parameter { slot } => self
                .parameters
                .get(*slot)
                .cloned()
                .map(Vector::Constant)
                .ok_or(Error::MissingInput),
            Call {
                function,
                arguments,
                ..
            } => self.call(
                expr,
                rows,
                arguments,
                function.as_ref(),
                function.is_strict(),
            ),
            SessionCall {
                function,
                arguments,
                ..
            } => self.call(expr, rows, arguments, function, function.strict()),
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
            NativeCompare(operation, collation, left, right)
                if !left.result_type().is_composite() =>
            {
                let lhs = self.operand(left, rows)?;
                let selected = if *operation == sql_types::postgres::Comparison::NullSafeEq {
                    rows.clone()
                } else {
                    rows.filter(length, self.cache, |i| Ok::<_, Error>(!lhs.is_null(i)?))?
                };
                if selected.len(length) == 0 {
                    return Ok(Vector::Constant(ScalarValue::NULL));
                }
                let rhs = self.operand(right, &selected)?;
                let comparison = PreparedComparison::Native(*operation, *collation);
                self.collect(result, &selected, |position| {
                    Ok(comparison
                        .test(
                            &lhs.read(left.result_type(), position)?,
                            rhs.read(right.result_type(), position)?,
                            left.result_type(),
                            right.result_type(),
                            self.context,
                        )?
                        .into())
                })
            }
            NullIf(comparison, left, right) => {
                let lhs = self.operand(left, rows)?;
                let rhs = self.operand(right, rows)?;
                let null_if = |position| -> Result<ScalarValue, Error> {
                    let value = lhs.read(left.result_type(), position)?;
                    let other = rhs.read(right.result_type(), position)?;
                    if !value.is_null()
                        && !other.is_null()
                        && comparison.test(
                            &value,
                            other,
                            left.result_type(),
                            right.result_type(),
                            self.context,
                        )? == values::Truth::True
                    {
                        Ok(ScalarValue::NULL)
                    } else {
                        Ok(value)
                    }
                };
                if rows.len(length) == 1 && left.result_type() == result {
                    let position = rows.iter(length).next().ok_or(Error::InvalidRow)?;
                    return Ok(if null_if(position)?.is_null() {
                        Vector::Constant(ScalarValue::NULL)
                    } else {
                        lhs
                    });
                }
                self.collect(result, rows, null_if)
            }
            // The row implementation owns the SQL cast/assignment rules.
            // Only its operand is evaluated ahead, on this arm's positions.
            Convert { input }
            | BinaryCast { input }
            | Collate { input, .. }
            | RecordNull { input, .. }
            | AssignFloating { input, .. }
            | AssignCharacter { input, .. }
            | AssignBinary { input, .. }
            | AssignText { input, .. }
            | AssignSqlValue { input, .. }
            | CastInteger { input, .. }
            | AssignDecimal { input, .. }
            | ToBinary(input) => {
                let values = self.operand(input, rows)?;
                let convert = |values: &Vector, position| {
                    expr.eval_kind(
                        &|_, _| Err(Error::MissingInput),
                        self.parameters,
                        self.context
                            .at(self.position.unwrap_or(position), self.cache),
                        Evaluation::Bound(self.workspace),
                        Some(&|child| {
                            if !std::ptr::eq(child, input.as_ref()) {
                                return Err(Error::InvalidProgram);
                            }
                            Ok(values.read(child.result_type(), position)?)
                        }),
                    )
                };
                if rows.len(length) == 1 {
                    // Once conversion has consumed the only value, its source
                    // can be released before reserving the destination bytes.
                    let position = rows.iter(length).next().ok_or(Error::InvalidRow)?;
                    let converted = convert(&values, position)?;
                    drop(values);
                    let mut writer =
                        ColumnWriter::for_rows(result, length, rows.clone(), self.cache)?;
                    writer.append(&converted)?;
                    Ok(writer.seal()?)
                } else {
                    self.collect(result, rows, |position| convert(&values, position))
                }
            }
            Like {
                input,
                pattern,
                escape,
                ..
            } => self.eager(expr, rows, [input, pattern, escape]),
            MinMax { inputs, .. } => self.eager(expr, rows, inputs),
            Between {
                operators,
                input,
                lower,
                upper,
                negated,
            } => self.compare_members(
                expr,
                rows,
                input,
                [lower, upper],
                !negated,
                |step, value, other, declaration| {
                    operators[step].test(
                        value,
                        || Ok(other),
                        input.result_type(),
                        declaration,
                        self.context,
                    )
                },
            ),
            In {
                index: None,
                operator,
                input,
                members,
                all,
            } => self.compare_members(
                expr,
                rows,
                input,
                members,
                *all,
                |_, value, other, declaration| {
                    operator.test(value, other, input.result_type(), declaration, self.context)
                },
            ),
            In {
                index: Some(_),
                input,
                ..
            } => {
                // Hashed IN has literal candidates. Preserve its bucket
                // lookup, but evaluate the subject over the full domain.
                let subject = self.operand(input, rows)?;
                self.collect(result, rows, |position| {
                    expr.eval_kind(
                        &|_, _| Err(Error::MissingInput),
                        self.parameters,
                        self.context
                            .at(self.position.unwrap_or(position), self.cache),
                        Evaluation::Bound(self.workspace),
                        Some(&|child| {
                            if std::ptr::eq(child, input.as_ref()) {
                                subject
                                    .read(child.result_type(), position)
                                    .map_err(Error::from)
                            } else {
                                child.evaluate_without_row(self.parameters, self.context)
                            }
                        }),
                    )
                })
            }
            _ => Err(Error::InvalidProgram),
        }
    }

    /// All children of LIKE and GREATEST/LEAST are required. Reuse their
    /// scalar comparison and collation rules after evaluating each column.
    fn eager<'a>(
        &self,
        expr: &PhysicalExpr,
        rows: &RowSet,
        arguments: impl IntoIterator<Item = &'a Arc<PhysicalExpr>>,
    ) -> Result<Vector, Error> {
        if rows.len(self.length()) == 1 {
            // A large winning argument must be released before encoding
            // the result. Read each operand once, as the comparison needs it.
            let position = rows.iter(self.length()).next().ok_or(Error::InvalidRow)?;
            let value = expr.eval_kind(
                &|_, _| Err(Error::MissingInput),
                self.parameters,
                self.context
                    .at(self.position.unwrap_or(position), self.cache),
                Evaluation::Bound(self.workspace),
                Some(&|child| {
                    Ok(self
                        .operand(child, rows)?
                        .read(child.result_type(), position)?)
                }),
            )?;
            let mut writer = ColumnWriter::for_rows(
                expr.result_type(),
                self.length(),
                rows.clone(),
                self.cache,
            )?;
            writer.append(&value)?;
            return Ok(writer.seal()?);
        }
        let columns = arguments
            .into_iter()
            .map(|child| self.operand(child, rows))
            .collect::<Result<Vec<_>, _>>()?;
        self.collect(expr.result_type(), rows, |position| {
            let values = Cell::new(columns.as_slice());
            expr.eval_kind(
                &|_, _| Err(Error::MissingInput),
                self.parameters,
                self.context
                    .at(self.position.unwrap_or(position), self.cache),
                Evaluation::Bound(self.workspace),
                Some(&|child| {
                    let (column, remaining) =
                        values.get().split_first().ok_or(Error::InvalidProgram)?;
                    values.set(remaining);
                    Ok(column.read(child.result_type(), position)?)
                }),
            )
        })
    }

    /// Evaluate the next comparison only at still undecided positions.
    /// UNKNOWN can be overridden by a later decisive TRUE (OR) or FALSE (AND).
    fn compare_members<'a>(
        &self,
        expr: &PhysicalExpr,
        rows: &RowSet,
        input: &PhysicalExpr,
        members: impl IntoIterator<Item = &'a Arc<PhysicalExpr>>,
        all: bool,
        test: impl Fn(usize, &ScalarValue, ScalarValue, &SqlType) -> Result<Truth, Error>,
    ) -> Result<Vector, Error> {
        let length = self.length();
        let subject = self.operand(input, rows)?;
        let single = if rows.len(length) == 1 {
            let index = rows.iter(length).next().ok_or(Error::InvalidRow)?;
            Some(subject.read(input.result_type(), index)?)
        } else {
            None
        };
        let mut result = vec![Truth::from(all); length];
        let mut pending = rows.clone();
        if matches!(expr.kind(), PhysicalExprKind::In { .. }) {
            pending = pending.filter(length, self.cache, |position| {
                let null = subject.is_null(position)?;
                if null {
                    result[position] = Truth::Unknown;
                }
                Ok::<_, Error>(!null)
            })?;
        }
        for (step, member) in members.into_iter().enumerate() {
            if pending.len(length) == 0 {
                break;
            }
            self.context.check_iteration(step)?;
            let column = self.operand(member, &pending)?;
            pending = pending.filter(length, self.cache, |position| {
                let decoded;
                let current = test(
                    step,
                    match &single {
                        Some(value) => value,
                        None => {
                            decoded = subject.read(input.result_type(), position)?;
                            &decoded
                        }
                    },
                    column.read(member.result_type(), position)?,
                    member.result_type(),
                )?;
                if current != Truth::from(all) {
                    result[position] = current;
                }
                Ok::<_, Error>(current != Truth::from(!all))
            })?;
        }
        self.collect(expr.result_type(), rows, |index| Ok(result[index].into()))
    }

    fn logic(
        &self,
        expr: &PhysicalExpr,
        rows: &RowSet,
        inputs: &[Arc<PhysicalExpr>],
    ) -> Result<Vector, Error> {
        let length = self.length();
        let conjunction = matches!(expr.kind(), PhysicalExprKind::And(_));
        let xor = matches!(expr.kind(), PhysicalExprKind::Xor(_));
        let mut pending = rows.clone();
        let mut unknown = [0u64; column_batch::MAX_ROWS / 64];
        let mut truth = [if conjunction { u64::MAX } else { 0 }; column_batch::MAX_ROWS / 64];
        for input in inputs {
            if pending.len(length) == 0 {
                break;
            }
            let values = self.operand(input, &pending)?;
            pending = pending.filter(length, self.cache, |i| {
                let bit = 1 << (i % 64);
                let word = i / 64;
                let value = values.read(input.result_type(), i)?.truth()?;
                if value == Truth::Unknown {
                    unknown[word] |= bit;
                    return Ok::<_, Error>(!xor);
                }
                if xor {
                    if value == Truth::True {
                        truth[word] ^= bit;
                    }
                    return Ok(true);
                }
                if value == Truth::from(!conjunction) {
                    unknown[word] &= !bit;
                    truth[word] ^= bit;
                    return Ok(false);
                }
                Ok(true)
            })?;
        }
        self.collect(expr.result_type(), rows, |i| {
            let bit = 1 << (i % 64);
            Ok(if unknown[i / 64] & bit != 0 {
                ScalarValue::NULL
            } else {
                ScalarValue::boolean(truth[i / 64] & bit != 0)
            })
        })
    }

    fn branches(&self, expr: &PhysicalExpr, rows: &RowSet) -> Result<Vector, Error> {
        let length = self.length();
        // At most one non-empty arm per physical position. Store the winning
        // column number instead of scattering variable-width payloads.
        let mut winners = vec![u16::MAX; length];
        let mut columns = Vec::new();
        let mut pending = rows.clone();
        let text_type = match expr.kind() {
            PhysicalExprKind::Case {
                selector,
                arms,
                otherwise,
                text_type,
            } => {
                let subject = selector
                    .as_ref()
                    .map(|selector| self.operand(&selector.input, &pending))
                    .transpose()?;
                for (index, (condition, result)) in arms.iter().enumerate() {
                    if pending.len(length) == 0 {
                        break;
                    }
                    self.context.check_iteration(index)?;
                    let tests = self.operand(condition, &pending)?;
                    let chosen = pending.filter(length, self.cache, |position| {
                        let value = || Ok(tests.read(condition.result_type(), position)?);
                        let truth = match selector.as_ref().zip(subject.as_ref()) {
                            None => value()?.truth()?,
                            Some((selector, subject)) => {
                                let declaration = selector.input.result_type();
                                selector
                                    .comparisons
                                    .get(index)
                                    .ok_or(Error::InvalidProgram)?
                                    .test(
                                        &subject.read(declaration, position)?,
                                        value,
                                        declaration,
                                        condition.result_type(),
                                        self.context,
                                    )?
                            }
                        };
                        Ok::<_, Error>(truth == Truth::True)
                    })?;
                    if chosen.len(length) != 0 {
                        let column = self.operand(result, &chosen)?;
                        for position in chosen.iter(length) {
                            winners[position] = columns.len() as u16;
                        }
                        columns.push((column, result.result_type()));
                        pending = pending.filter(length, self.cache, |i| {
                            Ok::<_, Error>(winners[i] == u16::MAX)
                        })?;
                    }
                }
                if let Some(result) = otherwise {
                    if pending.len(length) != 0 {
                        let column = self.operand(result, &pending)?;
                        for position in pending.iter(length) {
                            winners[position] = columns.len() as u16;
                        }
                        columns.push((column, result.result_type()));
                    }
                }
                *text_type
            }
            PhysicalExprKind::FirstNonNull { inputs, text_type } => {
                for input in inputs {
                    if pending.len(length) == 0 {
                        break;
                    }
                    let column = self.operand(input, &pending)?;
                    let before = pending.len(length);
                    pending = pending.filter(length, self.cache, |position| {
                        if column.is_null(position)? {
                            return Ok::<_, Error>(true);
                        }
                        winners[position] = columns.len() as u16;
                        Ok(false)
                    })?;
                    if pending.len(length) != before {
                        columns.push((column, input.result_type()));
                    }
                }
                *text_type
            }
            _ => return Err(Error::InvalidProgram),
        };
        if let [(column, declaration)] = columns.as_slice() {
            if *declaration == expr.result_type()
                && text_type.is_none_or(|target| {
                    declaration
                        .text_collation()
                        .is_some_and(|source| source.charset() == target.charset())
                })
                && rows.iter(length).all(|position| winners[position] == 0)
            {
                return Ok(column.clone());
            }
        }
        self.collect(expr.result_type(), rows, |position| {
            match columns.get(winners[position] as usize) {
                None => Ok(ScalarValue::NULL),
                Some((column, declaration)) => {
                    text_result(column.read(declaration, position)?, declaration, text_type)
                }
            }
        })
    }
}
