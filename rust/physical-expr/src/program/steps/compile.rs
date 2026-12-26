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

use super::{ComparisonInput, ComparisonTest, Extremum, Step, Steps};
use crate::program::{
    array::Constructor,
    coercion::{Action, Coercion},
    comparison::{Choice, RowPair},
    operation::{Operation, SessionCall},
    Call, Operand, ValueCheck,
};
use crate::{
    Error, EvalContext, PhysicalExpr, PhysicalExprKind as Kind, PreparedComparison,
    PreparedSubjectComparison, ScalarValue,
};
use sql_types::{postgres::Comparison, SqlType};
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
                comparison: predicate.comparison.clone(),
                left: ty.clone(),
                right: right.result_type().clone(),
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
                if !arguments.is_empty() {
                    self.check(0);
                }
                // Short leaf calls can borrow all their inputs. Only
                // the result needs a slot in the enclosing expression.
                if arguments.len() <= 2 {
                    if let Some(call) = Call::bind(function, arguments, self.sources) {
                        self.code.push(Step::Direct(base, call));
                        return;
                    }
                }
                // Finish the left expression before fetching a simple
                // right operand. No copy or extra stack slot is needed.
                if let [left, right] = arguments.as_ref() {
                    if let Some(operand) = Operand::bind(right, self.sources) {
                        self.lower(left, base);
                        self.code.push(Step::Apply(base, function.clone(), operand));
                        return;
                    }
                }
                // Keep short calls inside branches in one result slot too.
                // The widest branch determines scratch space even when skipped.
                if let Some(pair) = crate::program::Composition::bind(function, arguments, self.sources) {
                    self.code.push(Step::Compose(base, Box::new(pair)));
                    return;
                }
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
            Kind::Like {
                input,
                pattern,
                escape,
                cache,
                insensitive,
            } => {
                self.lower(input, base);
                self.lower(pattern, base + 1);
                self.lower(escape, base + 2);
                self.operation(
                    base,
                    3,
                    Operation::Like {
                        cache: cache.clone(),
                        insensitive: *insensitive,
                    },
                );
            }
            Kind::Array { inputs, element } => {
                self.code.push(Step::BeginArray(Box::new(Constructor {
                    element: *element,
                    target: expr.result_type().oid(),
                    inputs: inputs
                        .iter()
                        .map(|input| input.result_type().clone())
                        .collect(),
                })));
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
                let ty = array.result_type().base_type();
                if ty.oid() == sql_types::Oid::JSONB {
                    if let [key] = bounds.as_ref() {
                        self.lower(key, base + 1);
                        self.code.push(Step::JsonSubscript(base));
                    } else {
                        self.code.push(Step::Fail(Box::new(Error::InvalidProgram)));
                    }
                } else {
                    let mut exits = Vec::with_capacity(bounds.len());
                    for (index, key) in bounds.iter().enumerate() {
                        self.lower(key, base + 1 + index);
                        exits.push(self.code.len());
                        self.code.push(Step::Jump(0));
                    }
                    let storage = if ty.record_element().is_some() {
                        expr.result_type()
                            .base_type()
                            .builtin()
                            .and_then(sql_types::Oid::array_type)
                            .unwrap_or(sql_types::Oid::TEXT_ARRAY)
                    } else {
                        ty.oid()
                    };
                    self.code.push(Step::Subscript {
                        array: base,
                        keys: bounds.len(),
                        storage,
                        spec: *spec,
                    });
                    for (index, exit) in exits.into_iter().enumerate() {
                        self.code[exit] = Step::Bound {
                            array: base,
                            key: base + 1 + index,
                            target: self.code.len(),
                        };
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
                        ty: array.result_type().clone(),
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
                // ScalarApply appends subquery results after ordinary inputs.
                // Membership rechecks the current type and bytes on every probe.
                let cache = match (*membership, array.kind()) {
                    (true, Kind::Parameter { slot }) => Some(*slot),
                    (true, Kind::Input(slot)) => Some(!slot.0),
                    _ => None,
                };
                self.operation(
                    base,
                    2,
                    Operation::ArrayAccess {
                        element: array.result_type().enum_element().cloned(),
                        ty: *ty,
                        membership: *membership,
                        cache,
                    },
                );
            }
            Kind::Range { inputs } => {
                self.arguments(inputs, base);
                let domain = expr
                    .result_type()
                    .range_subtype()
                    .filter(|id| *id != sql_types::Oid::INT4);
                self.operation(base, inputs.len(), Operation::Range { domain });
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
            Kind::MinMax {
                inputs,
                greatest,
                collation,
            } if !inputs.is_empty()
                && expr.result_type().oid() != sql_types::Oid::RECORD_ARRAY
                && inputs
                    .iter()
                    .all(|input| input.result_type() == expr.result_type()) =>
            {
                use std::cmp::Ordering;
                let ty = expr.result_type();
                let prefer = if *greatest {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
                for (index, input) in inputs.iter().enumerate() {
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    if index == 0 {
                        self.lower(input, base);
                    } else {
                        let input = self.comparison_input(input, base + 1);
                        self.code.push(Step::MinMax {
                            slot: base,
                            choice: Box::new(Extremum {
                                input,
                                ty: ty.clone(),
                                collation: *collation,
                                prefer,
                            }),
                        });
                    }
                }
            }
            Kind::MinMax {
                inputs,
                greatest,
                collation,
            } => {
                use std::cmp::Ordering;
                let op = Arc::new(Choice {
                    types: inputs
                        .iter()
                        .map(|expr| expr.result_type().clone())
                        .collect(),
                    prefer: if *greatest {
                        Ordering::Greater
                    } else {
                        Ordering::Less
                    },
                    collation: *collation,
                    records: expr.result_type().oid() == sql_types::Oid::RECORD_ARRAY,
                });
                self.code
                    .push(Step::Load(base, Operand::Literal(ScalarValue::NULL)));
                for (index, input) in inputs.iter().enumerate() {
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    self.lower(input, base + 2);
                    self.code.push(Step::Choose {
                        slot: base,
                        op: op.clone(),
                        index,
                    });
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
                operator,
                input,
                members,
                all,
            } => {
                self.lower(input, base);
                let skip =
                    (!matches!(operator, PreparedComparison::UserComparison(_))).then(|| {
                        let pos = self.code.len();
                        self.code.push(Step::Jump(0));
                        pos
                    });
                let predicate = PreparedSubjectComparison::from(operator.clone());
                self.boolean_list(base + 1, members.len(), !*all, |builder, index, slot| {
                    builder.compare(
                        &predicate,
                        (base, input.result_type()),
                        &members[index],
                        slot,
                    )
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
            Kind::AssignSqlValue { input, target } if input.result_type() == target => {
                self.lower(input, base);
                self.code.push(Step::Assign(base, ValueCheck::bind(target)));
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
                    comparison: crate::PreparedComparison::Native(*op, *collation),
                    left: left.result_type().clone(),
                    right: right.result_type().clone(),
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
                    comparison: comparison.clone(),
                    left: left.result_type().clone(),
                    right: right.result_type().clone(),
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
            Kind::AssignFloating {
                input,
                target,
                overflow,
            } => self.coerce(
                base,
                input,
                Action::AssignFloating(target.clone(), *overflow),
            ),
            Kind::AssignCharacter {
                input,
                target,
                overflow,
            } => self.coerce(
                base,
                input,
                Action::AssignCharacter(target.clone(), *overflow),
            ),
            Kind::AssignText {
                input,
                target,
                overflow,
            } => self.coerce(base, input, Action::AssignText(target.clone(), *overflow)),
            Kind::AssignBinary {
                input,
                max_bytes,
                overflow,
            } => self.coerce(base, input, Action::AssignBinary(*max_bytes, *overflow)),
            Kind::ToBinary(input) => self.coerce(base, input, Action::ToBinary),
            Kind::ConvertCharset { input, target } => {
                self.coerce(base, input, Action::ConvertCharset(*target))
            }
            Kind::CastInteger {
                input,
                target,
                overflow,
            } => self.coerce(base, input, Action::CastInteger(*target, *overflow)),
            Kind::AssignSqlValue { input, target } => {
                self.coerce(base, input, Action::AssignSqlValue(target.clone()))
            }
            Kind::AssignDecimal {
                input,
                target,
                overflow,
            } => self.coerce(
                base,
                input,
                Action::AssignDecimal(target.clone(), *overflow),
            ),
        }
    }
}

impl Steps {
    pub(in crate::program) fn compile(root: &PhysicalExpr, sources: &[usize]) -> Self {
        let mut builder = Builder { sources, ..Builder::default() };
        builder.lower(root, 0);
        Self {
            code: builder.code.into_boxed_slice(),
            width: builder.width,
        }
    }
}
