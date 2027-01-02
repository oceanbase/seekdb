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

//! Lower physical expressions to instructions. Only the compiler walks
//! child nodes. Every emitted branch targets an instruction boundary, and
//! sibling expressions share slots only after the previous value is dead.

use super::{ComparisonInput, ComparisonTest, Step, Steps};
use crate::program::{
    comparison::{Choice, RowPair},
    operation::{Operation, SessionCall},
    Operand,
};
use crate::{
    Error, EvalContext, PhysicalExpr, PhysicalExprKind as Kind, PreparedComparison,
    PreparedSubjectComparison, ScalarValue,
};
use sql_types::{postgres::Comparison, SqlType};
use sql_function::array::{ArrayReader, Constructor};
use sql_function::conversion::{Action, Coercion};
use std::sync::Arc;

#[derive(Default)]
struct Builder<'a> {
    sources: &'a [usize],
    code: Vec<Step>,
    width: usize,
}

impl Builder<'_> {
    // Entry checks precede the first operation. An uninterrupted chain
    // of child calls also needs just one check. Keep periodic checks
    // inside wide expressions even when the caller throttles probes.
    fn check(&mut self, index: usize) {
        if index == 0 && matches!(self.code.last(), None | Some(Step::Check(_))) {
            return;
        }
        self.code.push(Step::Check(index));
    }

    // Each subtree leaves one value above its live siblings. Alternative
    // branches reuse that slot, regardless of the number of CASE arms.
    fn lower(&mut self, expr: &PhysicalExpr, base: usize) {
        self.value(expr, base);
        // Keep the check inside the selected branch and before the next operand.
        if super::super::needs_record_check(expr) {
            self.code.push(Step::CheckRecord(base));
        }
    }

    fn value(&mut self, expr: &PhysicalExpr, base: usize) {
        if let Some(memo) = expr.projection_slot() {
            // An occurrence in a skipped branch cannot initialize the slot.
            // Only jump over this subtree when an earlier occurrence ran.
            let entry = self.code.len();
            self.code.push(Step::Recall {
                slot: base,
                memo,
                target: 0,
            });
            self.emit(expr, base);
            self.code.push(Step::Remember { slot: base, memo });
            self.code[entry] = Step::Recall {
                slot: base,
                memo,
                target: self.code.len(),
            };
        } else {
            self.emit(expr, base)
        }
    }

    /// An unshared leaf can be borrowed at comparison time. Lower a
    /// computed operand first, after any cast of the left argument.
    fn comparison_input(&mut self, expr: &PhysicalExpr, slot: usize) -> ComparisonInput {
        if let Some(input) = Operand::bind(expr, self.sources) {
            return ComparisonInput::Leaf(input);
        }
        self.lower(expr, slot);
        ComparisonInput::Slot(slot)
    }

    fn compare(
        &mut self,
        predicate: &PreparedSubjectComparison,
        subject: (usize, &SqlType),
        right: &PhysicalExpr,
        output: usize,
    ) {
        // A distinct slot preserves the original subject for later bounds.
        // Coercion errors precede any side effects in the right argument.
        let (left, ty, argument) = if let Some(cast) = &predicate.cast {
            self.code.push(Step::CastSubject {
                source: subject.0,
                output,
                ty: subject.1.clone(),
                cast: cast.clone(),
            });
            (output, &cast.target, output + 1)
        } else {
            (subject.0, subject.1, output)
        };
        self.width = self.width.max(output + 1);
        let input = self.comparison_input(right, argument);
        self.code.push(Step::Compare {
            left,
            output,
            test: Box::new(ComparisonTest {
                input,
                comparison: predicate.comparison.clone().bind(ty, right.result_type()),
            }),
        });
    }

    fn truth(&mut self, input: &PhysicalExpr, slot: usize) {
        self.lower(input, slot);
        if input.result_type().oid() != sql_types::Oid::BOOL {
            self.code
                .push(Step::Truth(slot, input.result_type().clone()));
        }
    }

    fn result(&mut self, input: &PhysicalExpr, slot: usize, text: Option<charset::TextCollation>) {
        self.lower(input, slot);
        if let Some(collation) = text {
            self.code
                .push(Step::Text(slot, input.result_type().clone(), collation));
        }
    }

    // The first term initializes the running result. Keep it, including NULL,
    // until a decisive term ends the list (false for AND, true for OR).
    fn boolean_list(
        &mut self,
        base: usize,
        count: usize,
        decisive: bool,
        mut emit: impl FnMut(&mut Self, usize, usize),
    ) {
        if count == 0 {
            self.width = self.width.max(base + 1);
            self.code.push(Step::Load(
                base,
                Operand::Literal(ScalarValue::boolean(!decisive)),
            ));
            return;
        }
        let mut exits = Vec::with_capacity(count);
        for index in 0..count {
            if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                self.check(index);
            }
            let input = base + usize::from(index != 0);
            emit(self, index, input);
            exits.push((self.code.len(), input));
            self.code.push(Step::Jump(0));
        }
        let target = self.code.len();
        for (exit, input) in exits {
            self.code[exit] = Step::Bool {
                slot: base,
                input,
                decisive,
                target,
            };
        }
    }

    fn arguments(&mut self, inputs: &[Arc<PhysicalExpr>], base: usize) {
        for (index, input) in inputs.iter().enumerate() {
            if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                self.check(index);
            }
            self.lower(input, base + index);
        }
    }

    fn operation(&mut self, base: usize, count: usize, operation: Operation) {
        self.code.push(Step::Operation {
            base,
            count,
            operation: Box::new(operation),
        });
    }

    fn row_compare(
        &mut self,
        base: usize,
        test: Comparison,
        left: &[Arc<PhysicalExpr>],
        right: &[Arc<PhysicalExpr>],
    ) {
        if left.len() != right.len() {
            self.code.push(Step::Fail(Box::new(Error::TypeMismatch)));
            return;
        }
        let initial = ScalarValue::boolean(test.test(std::cmp::Ordering::Equal));
        self.code.push(Step::Load(base, Operand::Literal(initial)));
        let mut exits = Vec::with_capacity(left.len());
        for (index, (lhs, rhs)) in left.iter().zip(right).enumerate() {
            if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                self.check(index);
            }
            self.lower(lhs, base + 1);
            self.code
                .push(Step::Validate(base + 1, lhs.result_type().clone()));
            self.lower(rhs, base + 2);
            exits.push(self.code.len());
            let pair = RowPair {
                test,
                left: lhs.result_type().clone(),
                right: rhs.result_type().clone(),
            };
            self.code.push(Step::RowPair {
                slot: base,
                pair: Box::new(pair),
                target: 0,
            });
        }
        let end = self.code.len();
        for index in exits {
            if let Step::RowPair { target, .. } = &mut self.code[index] {
                *target = end;
            }
        }
    }

    fn coerce(&mut self, slot: usize, input: &PhysicalExpr, action: Action) {
        self.lower(input, slot);
        let operation = Coercion {
            source: input.result_type().clone(),
            action,
        };
        self.code.push(Step::Convert(slot, Box::new(operation)));
    }

    fn emit(&mut self, expr: &PhysicalExpr, base: usize) {
        self.width = self.width.max(base + 1);
        match expr.kind() {
            Kind::Input(slot) => self.code.push(Step::Load(
                base,
                Operand::Input(*slot, expr.result_type().clone()),
            )),
            Kind::OuterInput(slot) => self.code.push(Step::Load(base, Operand::Outer(*slot))),
            Kind::Constant(value) => self
                .code
                .push(Step::Load(base, Operand::Literal(value.clone()))),
            Kind::Parameter { slot } => self.code.push(Step::Load(
                base,
                Operand::bind_parameter(*slot, expr.result_type(), self.sources),
            )),
            Kind::Call {
                arguments,
                function,
                ..
            } => {
                self.arguments(arguments, base);
                self.code
                    .push(Step::Invoke(base, function.clone(), arguments.len()));
            }
            Kind::SqlCall {
                arguments,
                body,
                strict,
                assertions,
                notices,
                function,
                procedural,
                ..
            } => {
                self.arguments(arguments, base);
                self.operation(
                    base,
                    arguments.len(),
                    Operation::Sql {
                        body: body.clone(),
                        strict: *strict,
                        assertions: assertions.clone().into(),
                        notices: notices.clone().into(),
                        function: *function,
                        procedural: *procedural,
                    },
                );
            }
            Kind::SessionCall {
                function,
                arguments,
                ..
            } => {
                self.arguments(arguments, base);
                self.operation(
                    base,
                    arguments.len(),
                    Operation::Session(SessionCall {
                        function: *function,
                        result: expr.result_type().clone(),
                    }),
                );
            }
            Kind::StatementTimestamp { utc, precision } => {
                self.operation(
                    base,
                    0,
                    Operation::Timestamp {
                        utc: *utc,
                        precision: *precision,
                    },
                );
            }
            Kind::InvalidAttribute { number, current } => self.operation(
                base,
                0,
                Operation::Attribute {
                    number: *number,
                    actual: *current,
                    expected: expr.result_type().oid(),
                },
            ),
            Kind::Array { inputs, element } => {
                let types = inputs.iter().map(|input| input.result_type().clone()).collect();
                let plan = Constructor::new(*element, expr.result_type().oid(), types);
                self.code.push(Step::BeginArray(Box::new(plan)));
                for (index, input) in inputs.iter().enumerate() {
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    self.lower(input, base);
                    self.code.push(Step::Append(base));
                }
                self.code.push(Step::FinishArray(base));
            }
            Kind::Subscript {
                array,
                bounds,
                spec,
            } => {
                self.lower(array, base);
                let skip = self.code.len();
                self.code.push(Step::Jump(0));
                match crate::subscript::Subscript::bind(
                    array.result_type(), expr.result_type(), *spec, bounds.len(),
                ) {
                    Err(error) => self.code.push(Step::Fail(Box::new(error))),
                    Ok(access) => {
                        let mut exits = Vec::new();
                        for (index, key) in bounds.iter().enumerate() {
                            self.lower(key, base + 1 + index);
                            // A null bound skips all remaining key expressions.
                            if index + 1 < bounds.len() {
                                exits.push(self.code.len());
                                self.code.push(Step::Jump(0));
                            }
                        }
                        self.operation(base, 1 + bounds.len(), Operation::Subscript(access));
                        for (index, exit) in exits.into_iter().enumerate() {
                            self.code[exit] = Step::Bound {
                                array: base,
                                key: base + 1 + index,
                                target: self.code.len(),
                            };
                        }
                    }
                }
                self.code[skip] = Step::JumpNull {
                    slot: base,
                    negated: false,
                    target: self.code.len(),
                };
            }
            Kind::ArrayComparison {
                input,
                array,
                function,
                all,
            } => {
                self.lower(input, base);
                self.lower(array, base + 1);
                self.operation(
                    base,
                    2,
                    Operation::ArrayComparison {
                        reader: ArrayReader::bind(array.result_type()),
                        function: function.clone(),
                        all: *all,
                    },
                );
            }
            Kind::ArrayAccess {
                array,
                key,
                ty,
                membership,
            } => {
                self.lower(array, base);
                self.lower(key, base + 1);
                let operation = if *membership {
                    // Parameter slots and ordinary input slots have distinct cache keys.
                    let cache = match array.kind() {
                        Kind::Parameter { slot } => Some(*slot),
                        Kind::Input(slot) => Some(!slot.0),
                        _ => None,
                    };
                    Operation::ArrayMember { ty: *ty, cache }
                } else {
                    Operation::ArrayElement(ArrayReader::bind(array.result_type()))
                };
                self.operation(base, 2, operation);
            }
            Kind::Range { inputs } => {
                self.arguments(inputs, base);
                let subtype = expr.result_type().range_subtype();
                self.operation(base, inputs.len(), Operation::Range { subtype });
            }
            Kind::Record { inputs, types } => {
                self.arguments(inputs, base);
                self.operation(
                    base,
                    inputs.len(),
                    Operation::Record {
                        types: types.clone().into(),
                    },
                );
            }
            Kind::Field { input, slot, ty } => {
                self.lower(input, base);
                self.operation(
                    base,
                    1,
                    Operation::Field {
                        slot: *slot,
                        ty: ty.clone(),
                    },
                );
            }
            Kind::RecordNull {
                input,
                negated,
                row_width,
            } => {
                self.lower(input, base);
                self.operation(
                    base,
                    1,
                    Operation::RecordNull {
                        negated: *negated,
                        row_width: *row_width,
                    },
                );
            }
            Kind::IsNull(input) | Kind::IsNotNull(input) => {
                self.lower(input, base);
                self.code.push(Step::NullTest {
                    slot: base,
                    ty: input.result_type().clone(),
                    negated: matches!(expr.kind(), Kind::IsNotNull(_)),
                });
            }
            Kind::Not(input) => {
                self.truth(input, base);
                self.code.push(Step::Not(base));
            }
            Kind::Truth(input) => self.truth(input, base),
            Kind::IsTruth {
                input,
                expected,
                negated,
            } => {
                self.truth(input, base);
                self.code.push(Step::TestTruth {
                    slot: base,
                    expected: *expected,
                    negated: *negated,
                });
            }
            Kind::MinMax { inputs, greatest } => {
                // Common coercions are part of the inputs. The result slot
                // always holds a value of the declared result type.
                let op = Arc::new(Choice::bind(expr.result_type(), *greatest));
                for (index, input) in inputs.iter().enumerate() {
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    if index == 0 {
                        self.lower(input, base);
                    } else {
                        let candidate = self.comparison_input(input, base + 1);
                        self.code.push(Step::Choose {
                            slot: base,
                            op: op.clone(),
                            first: index == 1,
                            input: Box::new(candidate),
                        });
                    }
                }
            }
            Kind::FirstNonNull { inputs, text_type } => {
                if inputs.is_empty() {
                    self.code
                        .push(Step::Load(base, Operand::Literal(ScalarValue::NULL)));
                }
                let mut exits = Vec::new();
                for (index, term) in inputs.iter().enumerate() {
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    self.result(term, base, *text_type);
                    if index + 1 < inputs.len() {
                        exits.push(self.code.len());
                        self.code.push(Step::Jump(0));
                    }
                }
                for exit in exits {
                    self.code[exit] = Step::JumpNull {
                        slot: base,
                        negated: true,
                        target: self.code.len(),
                    };
                }
            }
            Kind::And(inputs) | Kind::Or(inputs) => {
                let decisive = matches!(expr.kind(), Kind::Or(_));
                self.boolean_list(base, inputs.len(), decisive, |builder, index, slot| {
                    builder.truth(&inputs[index], slot)
                });
            }
            Kind::Xor(inputs) => {
                self.code.push(Step::Load(
                    base,
                    Operand::Literal(ScalarValue::boolean(false)),
                ));
                let mut exits = Vec::new();
                for (index, input) in inputs.iter().enumerate() {
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    self.truth(input, base + 1);
                    exits.push(self.code.len());
                    self.code.push(Step::Jump(0));
                }
                for exit in exits {
                    self.code[exit] = Step::Xor {
                        slot: base,
                        target: self.code.len(),
                    };
                }
            }
            Kind::In {
                index: Some(table),
                input,
                all,
                ..
            } => {
                self.lower(input, base);
                self.code.push(Step::Membership {
                    slot: base,
                    table: table.clone(),
                    all: *all,
                });
            }
            Kind::In {
                index: None,
                evaluate_list,
                operator,
                input,
                members,
                all,
            } => {
                self.lower(input, base);
                // A CASE list builds its array before comparisons can short circuit.
                // Reserve the subject and the two boolean accumulator slots.
                let first = base + 3;
                if *evaluate_list {
                    self.arguments(members, first);
                }
                let skip =
                    (!matches!(operator, PreparedComparison::UserComparison(_))).then(|| {
                        let pos = self.code.len();
                        self.code.push(Step::Jump(0));
                        pos
                    });
                let predicate = PreparedSubjectComparison::from(operator.clone());
                self.boolean_list(base + 1, members.len(), !*all, |builder, index, slot| {
                    if *evaluate_list {
                        builder.code.push(Step::Compare {
                            left: base,
                            output: slot,
                            test: Box::new(ComparisonTest {
                                input: ComparisonInput::Slot(first + index),
                                comparison: operator.clone().bind(
                                    input.result_type(), members[index].result_type(),
                                ),
                            }),
                        });
                    } else {
                        builder.compare(&predicate, (base, input.result_type()), &members[index], slot);
                    }
                });
                self.code.push(Step::TakeNext(base));
                if let Some(skip) = skip {
                    self.code[skip] = Step::JumpNull {
                        slot: base,
                        negated: false,
                        target: self.code.len(),
                    };
                }
            }
            Kind::Between {
                operators,
                input,
                lower,
                upper,
                negated,
            } => {
                self.lower(input, base);
                self.boolean_list(base + 1, 2, *negated, |builder, index, slot| {
                    let bound = if index == 0 { lower } else { upper };
                    builder.compare(&operators[index], (base, input.result_type()), bound, slot)
                });
                self.code.push(Step::TakeNext(base));
            }
            Kind::NativeCompare(op, collation, left, right) => {
                if let (Kind::Record { inputs: lhs, .. }, Kind::Record { inputs: rhs, .. }) =
                    (left.kind(), right.kind())
                {
                    if left.result_type().record_fields().is_some()
                        && right.result_type().record_fields().is_some()
                    {
                        return self.row_compare(base, *op, lhs, rhs);
                    }
                    if left.result_type().is_composite()
                        && left.result_type() == right.result_type()
                        && matches!(op, Comparison::Eq | Comparison::Ne)
                    {
                        self.row_compare(base, Comparison::NullSafeEq, lhs, rhs);
                        if *op == Comparison::Ne {
                            self.code.push(Step::Not(base));
                        }
                        return;
                    }
                }
                self.lower(left, base);
                // Only null-safe equality needs its right operand for a NULL left input.
                let guard = (*op != sql_types::postgres::Comparison::NullSafeEq).then(|| {
                    let guard = self.code.len();
                    self.code.push(Step::Jump(0));
                    guard
                });
                let test = ComparisonTest {
                    input: self.comparison_input(right, base + 1),
                    comparison: crate::PreparedComparison::Native(*op, *collation)
                        .bind(left.result_type(), right.result_type()),
                };
                self.code.push(Step::Compare {
                    left: base,
                    output: base,
                    test: Box::new(test),
                });
                if let Some(guard) = guard {
                    self.code[guard] = Step::JumpNull {
                        slot: base,
                        negated: false,
                        target: self.code.len(),
                    };
                }
            }
            Kind::NullIf(comparison, left, right) => {
                self.lower(left, base);
                let test = ComparisonTest {
                    input: self.comparison_input(right, base + 1),
                    comparison: comparison.clone()
                        .bind(left.result_type(), right.result_type()),
                };
                self.code.push(Step::NullIf {
                    slot: base,
                    test: Box::new(test),
                });
            }
            Kind::Case {
                selector,
                arms,
                otherwise,
                text_type,
            } => {
                // Preserve the selector until a matching branch has been chosen.
                let test = base + usize::from(selector.is_some());
                if let Some(selector) = selector {
                    self.lower(&selector.input, base);
                }
                let mut exits = Vec::with_capacity(arms.len());
                for (index, (condition, result)) in arms.iter().enumerate() {
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    if let Some(selector) = selector {
                        let Some(predicate) = selector.comparisons.get(index) else {
                            self.code.push(Step::Fail(Box::new(Error::InvalidProgram)));
                            break;
                        };
                        self.compare(
                            predicate,
                            (base, selector.input.result_type()),
                            condition,
                            test,
                        );
                    } else {
                        self.truth(condition, test);
                    }
                    let guard = self.code.len();
                    self.code.push(Step::Jump(0));
                    self.result(result, base, *text_type);
                    exits.push(self.code.len());
                    self.code.push(Step::Jump(0));
                    self.code[guard] = Step::JumpUnlessTrue {
                        slot: test,
                        target: self.code.len(),
                    };
                }
                if let Some(otherwise) = otherwise {
                    self.result(otherwise, base, *text_type);
                } else {
                    self.code
                        .push(Step::Load(base, Operand::Literal(ScalarValue::NULL)));
                }
                for exit in exits {
                    self.code[exit] = Step::Jump(self.code.len());
                }
            }
            Kind::BinaryCast { input } => {
                self.coerce(base, input, Action::BinaryCast(expr.result_type().clone()))
            }
            Kind::Convert { input } => {
                self.coerce(base, input, Action::Convert(expr.result_type().clone()))
            }
            Kind::Collate { input, target } => {
                self.coerce(base, input, Action::Collate(target.clone()))
            }
            Kind::Assign { input, operation, overflow } => {
                self.coerce(base, input, Action::Assign(operation.clone(), *overflow))
            }
            Kind::ToBinary(input) => self.coerce(base, input, Action::ToBinary),
            Kind::ConvertCharset { input, target } => {
                self.coerce(base, input, Action::ConvertCharset(*target))
            }
        }
    }
}

impl Steps {
    pub(in crate::program) fn compile(root: &PhysicalExpr, sources: &[usize]) -> Self {
        let mut builder = Builder { sources, ..Builder::default() };
        // A stored input is read even at the root. A bare parameter, however,
        // can be carrying the prior record layout to the storage boundary.
        if matches!(root.kind(), Kind::Input(_)) {
            builder.lower(root, 0);
        } else {
            builder.value(root, 0);
        }
        Self {
            code: builder.code.into_boxed_slice(),
            width: builder.width,
        }
    }
}
