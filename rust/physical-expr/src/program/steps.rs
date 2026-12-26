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

//! Ordered evaluation of reusable SQL scalars. Jump destinations and
//! scratch slots are fixed at prepare time. Values never live in the plan.

use super::{array::{Constructor, PartialArray}, comparison::{Choice, RowPair}, coercion::{Action, Coercion}, operation::Operation, InputValue, Frame, Call, Error, EvalContext, Kind, Operand, PhysicalExpr, ScalarValue, SqlType, ValueCheck};
use std::sync::Arc;
use crate::{PreparedComparison, PreparedSubjectComparison, SubjectCast};
use values::Truth;
use sql_types::postgres::Comparison;

struct ComparisonTest {
    comparison: crate::PreparedComparison,
    left: SqlType,
    right: SqlType,
}

enum Step {
    Compare { left: usize, right: usize, output: usize, test: Box<ComparisonTest> },
    CastSubject { source: usize, output: usize, ty: SqlType, cast: Arc<SubjectCast> },
    NullIf { slot: usize, test: Box<ComparisonTest> },
    Truth(usize, SqlType),
    Membership { slot: usize, table: Arc<crate::IntegerMembership>, all: bool },
    Validate(usize, SqlType),
    RowPair { slot: usize, pair: Box<RowPair>, target: usize },
    Choose { slot: usize, op: Arc<Choice>, index: usize },
    Text(usize, SqlType, charset::TextCollation),
    Xor { slot: usize, target: usize },
    Fail(Box<Error>),
    BeginArray(Box<Constructor>),
    Append(usize),
    FinishArray(usize),
    Bound { array: usize, key: usize, target: usize },
    Subscript { array: usize, keys: usize, storage: sql_types::Oid, spec: sql_types::postgres::ArraySubscripts },
    JsonSubscript(usize),
    Operation { base: usize, count: usize, operation: Box<Operation> },
    Recall { slot: usize, memo: usize, target: usize },
    Remember { slot: usize, memo: usize },
    Load(usize, Operand),
    Assign(usize, ValueCheck),
    Convert(usize, Box<Coercion>),
    NullTest { slot: usize, ty: SqlType, negated: bool },
    Not(usize),
    TestTruth { slot: usize, expected: values::Truth, negated: bool },
    JumpNull { slot: usize, negated: bool, target: usize },
    TakeNext(usize),
    MinMax {
        slot: usize,
        ty: SqlType,
        collation: Option<charset::TextCollation>,
        prefer: std::cmp::Ordering,
    },
    Bool { slot: usize, input: usize, decisive: bool, target: usize },
    Check(usize),
    Direct(usize, Call),
    Apply(usize, Arc<sql_function::FunctionInfo>, Operand),
    Invoke(usize, Arc<sql_function::FunctionInfo>, usize),
    JumpUnlessTrue { slot: usize, target: usize },
    Jump(usize),
}

#[derive(Default)]
struct Builder {
    code: Vec<Step>,
    width: usize,
}

impl Builder {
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
            self.code.push(Step::Recall { slot: base, memo, target: 0 });
            self.emit(expr, base);
            self.code.push(Step::Remember { slot: base, memo });
            self.code[entry] = Step::Recall { slot: base, memo, target: self.code.len() };
        } else {
            self.emit(expr, base)
        }
    }

    fn compare(
        &mut self, predicate: &PreparedSubjectComparison,
        subject: (usize, &SqlType), right: &PhysicalExpr, output: usize,
    ) {
        // A distinct slot preserves the original subject for later bounds.
        // Coercion errors precede any side effects in the right argument.
        let (left, ty, argument) = if let Some(cast) = &predicate.cast {
            self.code.push(Step::CastSubject {
                source: subject.0, output, ty: subject.1.clone(), cast: cast.clone(),
            });
            (output, &cast.target, output + 1)
        } else {
            (subject.0, subject.1, output)
        };
        self.lower(right, argument);
        self.code.push(Step::Compare {
            left, right: argument, output,
            test: Box::new(ComparisonTest {
                comparison: predicate.comparison.clone(), left: ty.clone(), right: right.result_type().clone(),
            }),
        });
    }

    fn truth(&mut self, input: &PhysicalExpr, slot: usize) {
        self.lower(input, slot);
        if input.result_type().oid() != sql_types::Oid::BOOL {
            self.code.push(Step::Truth(slot, input.result_type().clone()));
        }
    }

    fn result(&mut self, input: &PhysicalExpr, slot: usize, text: Option<charset::TextCollation>) {
        self.lower(input, slot);
        if let Some(collation) = text {
            self.code.push(Step::Text(slot, input.result_type().clone(), collation));
        }
    }

    // The first term initializes the running result. Keep it, including NULL,
    // until a decisive term ends the list (false for AND, true for OR).
    fn boolean_list(
        &mut self, base: usize, count: usize, decisive: bool,
        mut emit: impl FnMut(&mut Self, usize, usize),
    ) {
        if count == 0 {
            self.width = self.width.max(base + 1);
            self.code.push(Step::Load(base, Operand::Literal(ScalarValue::boolean(!decisive))));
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
            self.code[exit] = Step::Bool { slot: base, input, decisive, target };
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
        self.code.push(Step::Operation { base, count, operation: Box::new(operation) });
    }

    fn row_compare(&mut self, base: usize, test: Comparison, left: &[Arc<PhysicalExpr>], right: &[Arc<PhysicalExpr>]) {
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
            self.code.push(Step::Validate(base + 1, lhs.result_type().clone()));
            self.lower(rhs, base + 2);
            exits.push(self.code.len());
            let pair = RowPair { test, left: lhs.result_type().clone(), right: rhs.result_type().clone() };
            self.code.push(Step::RowPair { slot: base, pair: Box::new(pair), target: 0 });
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
        let operation = Coercion { source: input.result_type().clone(), action };
        self.code.push(Step::Convert(slot, Box::new(operation)));
    }

    fn emit(&mut self, expr: &PhysicalExpr, base: usize) {
        self.width = self.width.max(base + 1);
        match expr.kind() {
            Kind::Input(slot) => self.code.push(Step::Load(base, Operand::Input(*slot, expr.result_type().clone()))),
            Kind::OuterInput(slot) => self.code.push(Step::Load(base, Operand::Outer(*slot))),
            Kind::Constant(value) => self.code.push(Step::Load(base, Operand::Literal(value.clone()))),
            Kind::Parameter { slot } => self.code.push(Step::Load(base, Operand::Parameter(*slot, ValueCheck::bind(expr.result_type())))),
            Kind::Call { arguments, function, .. } => {
                if !arguments.is_empty() {
                    self.check(0);
                }
                // Short leaf calls can borrow all their inputs. Only
                // the result needs a slot in the enclosing expression.
                if arguments.len() <= 2 {
                    if let Some(call) = Call::bind(function, arguments) {
                        self.code.push(Step::Direct(base, call));
                        return;
                    }
                }
                // Finish the left expression before fetching a simple
                // right operand. No copy or extra stack slot is needed.
                if let [left, right] = arguments.as_ref() {
                    if let Some(operand) = Operand::bind(right) {
                        self.lower(left, base);
                        self.code.push(Step::Apply(base, function.clone(), operand));
                        return;
                    }
                }
                self.arguments(arguments, base);
                self.code.push(Step::Invoke(base, function.clone(), arguments.len()));
            }
            Kind::SqlCall { arguments, body, strict, assertions, notices, function, procedural, .. } => {
                self.arguments(arguments, base);
                self.operation(base, arguments.len(), Operation::Sql {
                    body: body.clone(), strict: *strict, assertions: assertions.clone().into(),
                    notices: notices.clone().into(), function: *function, procedural: *procedural,
                });
            }
            Kind::SessionCall { function, arguments, .. } => {
                self.arguments(arguments, base);
                self.operation(base, arguments.len(), Operation::Session {
                    function: *function, result: expr.result_type().clone(),
                });
            }
            Kind::StatementTimestamp { utc, precision } => {
                self.operation(base, 0, Operation::Timestamp { utc: *utc, precision: *precision });
            }
            Kind::InvalidAttribute { number, current } => self.operation(base, 0, Operation::Attribute {
                number: *number, actual: *current, expected: expr.result_type().oid(),
            }),
            Kind::Like { input, pattern, escape, cache, insensitive } => {
                self.lower(input, base);
                self.lower(pattern, base + 1);
                self.lower(escape, base + 2);
                self.operation(base, 3, Operation::Like { cache: cache.clone(), insensitive: *insensitive });
            }
            Kind::Array { inputs, element } => {
                self.code.push(Step::BeginArray(Box::new(Constructor {
                    element: *element, target: expr.result_type().oid(),
                    inputs: inputs.iter().map(|input| input.result_type().clone()).collect(),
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
            Kind::Subscript { array, bounds, spec } => {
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
                        expr.result_type().base_type().builtin().and_then(sql_types::Oid::array_type).unwrap_or(sql_types::Oid::TEXT_ARRAY)
                    } else { ty.oid() };
                    self.code.push(Step::Subscript { array: base, keys: bounds.len(), storage, spec: *spec });
                    for (index, exit) in exits.into_iter().enumerate() {
                        self.code[exit] = Step::Bound { array: base, key: base + 1 + index, target: self.code.len() };
                    }
                }
                self.code[skip] = Step::JumpNull { slot: base, negated: false, target: self.code.len() };
            }
            Kind::ArrayComparison { input, array, function, all } => {
                self.lower(input, base);
                self.lower(array, base + 1);
                self.operation(base, 2, Operation::ArrayComparison {
                    ty: array.result_type().clone(), function: function.clone(), all: *all,
                });
            }
            Kind::ArrayAccess { array, key, ty, membership } => {
                self.lower(array, base);
                self.lower(key, base + 1);
                // ScalarApply appends subquery results after ordinary inputs.
                // Membership rechecks the current type and bytes on every probe.
                let cache = match (*membership, array.kind()) {
                    (true, Kind::Parameter { slot }) => Some(*slot),
                    (true, Kind::Input(slot)) => Some(!slot.0),
                    _ => None,
                };
                self.operation(base, 2, Operation::ArrayAccess {
                    element: array.result_type().enum_element().cloned(), ty: *ty, membership: *membership, cache,
                });
            }
            Kind::Range { inputs } => {
                self.arguments(inputs, base);
                let domain = expr.result_type().range_subtype().filter(|id| *id != sql_types::Oid::INT4);
                self.operation(base, inputs.len(), Operation::Range { domain });
            }
            Kind::Record { inputs, types } => {
                self.arguments(inputs, base);
                self.operation(base, inputs.len(), Operation::Record { types: types.clone().into() });
            }
            Kind::Field { input, slot, ty } => {
                self.lower(input, base);
                self.operation(base, 1, Operation::Field { slot: *slot, ty: ty.clone() });
            }
            Kind::RecordNull { input, negated, row_width } => {
                self.lower(input, base);
                self.operation(base, 1, Operation::RecordNull { negated: *negated, row_width: *row_width });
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
            Kind::IsTruth { input, expected, negated } => {
                self.truth(input, base);
                self.code.push(Step::TestTruth { slot: base, expected: *expected, negated: *negated });
            }
            Kind::MinMax { inputs, greatest, collation }
                if !inputs.is_empty() && expr.result_type().oid() != sql_types::Oid::RECORD_ARRAY
                    && inputs.iter().all(|input| input.result_type() == expr.result_type()) =>
            {
                use std::cmp::Ordering;
                let ty = expr.result_type();
                let prefer = if *greatest { Ordering::Greater } else { Ordering::Less };
                for (index, input) in inputs.iter().enumerate() {
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    self.lower(input, base + usize::from(index != 0));
                    if index != 0 {
                        self.code.push(Step::MinMax {
                            slot: base, ty: ty.clone(), collation: *collation, prefer,
                        });
                    }
                }
            }
            Kind::MinMax { inputs, greatest, collation } => {
                use std::cmp::Ordering;
                let op = Arc::new(Choice {
                    types: inputs.iter().map(|expr| expr.result_type().clone()).collect(),
                    prefer: if *greatest { Ordering::Greater } else { Ordering::Less },
                    collation: *collation, records: expr.result_type().oid() == sql_types::Oid::RECORD_ARRAY,
                });
                self.code.push(Step::Load(base, Operand::Literal(ScalarValue::NULL)));
                for (index, input) in inputs.iter().enumerate() {
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    self.lower(input, base + 2);
                    self.code.push(Step::Choose { slot: base, op: op.clone(), index });
                }
            }
            Kind::FirstNonNull { inputs, text_type } => {
                if inputs.is_empty() {
                    self.code.push(Step::Load(base, Operand::Literal(ScalarValue::NULL)));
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
                    self.code[exit] = Step::JumpNull { slot: base, negated: true, target: self.code.len() };
                }
            }
            Kind::And(inputs) | Kind::Or(inputs) => {
                let decisive = matches!(expr.kind(), Kind::Or(_));
                self.boolean_list(base, inputs.len(), decisive, |builder, index, slot| {
                    builder.truth(&inputs[index], slot)
                });
            }
            Kind::Xor(inputs) => {
                self.code.push(Step::Load(base, Operand::Literal(ScalarValue::boolean(false))));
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
                    self.code[exit] = Step::Xor { slot: base, target: self.code.len() };
                }
            }
            Kind::In { index: Some(table), input, all, .. } => {
                self.lower(input, base);
                self.code.push(Step::Membership { slot: base, table: table.clone(), all: *all });
            }
            Kind::In { index: None, operator, input, members, all } => {
                self.lower(input, base);
                let skip = (!matches!(operator, PreparedComparison::UserComparison(_))).then(|| {
                    let pos = self.code.len();
                    self.code.push(Step::Jump(0));
                    pos
                });
                let predicate = PreparedSubjectComparison::from(operator.clone());
                self.boolean_list(base + 1, members.len(), !*all, |builder, index, slot| {
                    builder.compare(&predicate, (base, input.result_type()), &members[index], slot)
                });
                self.code.push(Step::TakeNext(base));
                if let Some(skip) = skip {
                    self.code[skip] = Step::JumpNull { slot: base, negated: false, target: self.code.len() };
                }
            }
            Kind::Between { operators, input, lower, upper, negated } => {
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
                if let (Kind::Record { inputs: lhs, .. }, Kind::Record { inputs: rhs, .. }) = (left.kind(), right.kind()) {
                    if left.result_type().record_fields().is_some() && right.result_type().record_fields().is_some() {
                        return self.row_compare(base, *op, lhs, rhs);
                    }
                    if left.result_type().is_composite() && left.result_type() == right.result_type()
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
                self.lower(right, base + 1);
                let test = ComparisonTest {
                    comparison: crate::PreparedComparison::Native(*op, *collation),
                    left: left.result_type().clone(),
                    right: right.result_type().clone(),
                };
                self.code.push(Step::Compare { left: base, right: base + 1, output: base, test: Box::new(test) });
                if let Some(guard) = guard {
                    self.code[guard] = Step::JumpNull { slot: base, negated: false, target: self.code.len() };
                }
            }
            Kind::NullIf(comparison, left, right) => {
                self.lower(left, base);
                self.lower(right, base + 1);
                let test = ComparisonTest {
                    comparison: comparison.clone(), left: left.result_type().clone(), right: right.result_type().clone(),
                };
                self.code.push(Step::NullIf { slot: base, test: Box::new(test) });
            }
            Kind::Case { selector, arms, otherwise, text_type } => {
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
                        self.compare(predicate, (base, selector.input.result_type()), condition, test);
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
                    self.code.push(Step::Load(base, Operand::Literal(ScalarValue::NULL)));
                }
                for exit in exits {
                    self.code[exit] = Step::Jump(self.code.len());
                }
            }
            Kind::BinaryCast { input } => self.coerce(base, input, Action::BinaryCast(expr.result_type().clone())),
            Kind::Convert { input } => self.coerce(base, input, Action::Convert(expr.result_type().clone())),
            Kind::Collate { input, target } => self.coerce(base, input, Action::Collate(target.clone())),
            Kind::AssignFloating { input, target, overflow } => self.coerce(base, input, Action::AssignFloating(target.clone(), *overflow)),
            Kind::AssignCharacter { input, target, overflow } => self.coerce(base, input, Action::AssignCharacter(target.clone(), *overflow)),
            Kind::AssignText { input, target, overflow } => self.coerce(base, input, Action::AssignText(target.clone(), *overflow)),
            Kind::AssignBinary { input, max_bytes, overflow } => self.coerce(base, input, Action::AssignBinary(*max_bytes, *overflow)),
            Kind::ToBinary(input) => self.coerce(base, input, Action::ToBinary),
            Kind::ConvertCharset { input, target } => self.coerce(base, input, Action::ConvertCharset(*target)),
            Kind::CastInteger { input, target, overflow } => self.coerce(base, input, Action::CastInteger(*target, *overflow)),
            Kind::AssignSqlValue { input, target } => self.coerce(base, input, Action::AssignSqlValue(target.clone())),
            Kind::AssignDecimal { input, target, overflow } => self.coerce(base, input, Action::AssignDecimal(target.clone(), *overflow)),
        }
    }
}

pub(crate) struct Steps {
    code: Box<[Step]>,
    pub(super) width: usize,
}

impl Steps {
    pub(super) fn compile(root: &PhysicalExpr) -> Self {
        let mut builder = Builder::default();
        builder.lower(root, 0);
        Self { code: builder.code.into_boxed_slice(), width: builder.width }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(self.code.as_ref()) + self.code.iter().map(|step| match step {
            Step::Direct(_, call) => call.retained_bytes(),
            Step::Load(_, arg) | Step::Apply(_, _, arg) => arg.retained_bytes(),
            Step::Convert(..) => size_of::<Coercion>(),
            Step::Compare { .. } | Step::NullIf { .. } => size_of::<ComparisonTest>(),
            Step::Fail(..) => size_of::<Error>(),
            Step::BeginArray(plan) => size_of::<Constructor>() + size_of_val(plan.inputs.as_ref()),
            Step::RowPair { .. } => size_of::<RowPair>(),
            Step::Choose { op, index: 0, .. } => size_of::<Choice>() + size_of_val(op.types.as_ref()),
            Step::Operation { operation, .. } => operation.retained_bytes(),
            _ => 0,
        }).sum::<usize>()
    }

    pub(super) fn run<'a, V: InputValue>(
        &'a self,
        input: impl Fn(&'a Operand) -> Result<V, Error>,
        context: &EvalContext<'_>,
        frame: Frame<'_>,
    ) -> Result<ScalarValue, Error> {
        let local;
        let projection = match frame {
            Frame::Local(0) => None,
            Frame::Local(count) => {
                local = std::cell::RefCell::new(vec![None; count]);
                Some(&local)
            }
            Frame::Projection(memo) => Some(memo),
            Frame::Row(workspace) => workspace.memo.as_ref(),
        };
        let mut arrays = Vec::new();
        let mut run = |slots: &mut [ScalarValue]| {
            let mut pc = 0;
            while let Some(step) = self.code.get(pc) {
                pc += 1;
                match step {
                    Step::Recall { slot, memo, target } => {
                        if let Some(values) = projection {
                            let values = values.borrow();
                            if let Some(value) = values.get(*memo).ok_or(Error::InvalidRow)? {
                                slots[*slot] = value.clone();
                                pc = *target;
                            }
                        }
                    }
                    Step::Remember { slot, memo } => {
                        if let Some(values) = projection {
                            values.borrow_mut()[*memo] = Some(slots[*slot].clone());
                        }
                    }
                    Step::Compare { left, right, output, test } => {
                        let right = std::mem::replace(&mut slots[*right], ScalarValue::NULL);
                        slots[*output] = test.comparison.test(
                            &slots[*left], right, &test.left, &test.right, *context,
                        )?.into();
                    }
                    Step::CastSubject { source, output, ty, cast } => {
                        let left = &slots[*source];
                        slots[*output] = match &cast.function {
                            Some(function) => function.invoke(std::slice::from_ref(left), &context.functions)?,
                            None => sql_function::conversion::convert_value(
                                &context.functions, left.clone(), ty, &cast.target,
                            )?,
                        };
                    }
                    Step::NullIf { slot, test } => {
                        // NULL prevents the equality call, never either input.
                        let right = std::mem::replace(&mut slots[*slot + 1], ScalarValue::NULL);
                        let left = &slots[*slot];
                        if !left.is_null() && !right.is_null() && test.comparison.test(
                            left, right, &test.left, &test.right, *context,
                        )? == Truth::True {
                            slots[*slot] = ScalarValue::NULL;
                        }
                    }
                    Step::Membership { slot, table, all } => {
                        slots[*slot] = table.probe(&slots[*slot], *all, context)?;
                    }
                    Step::Choose { slot, op, index } => op.consider(&mut slots[*slot..], *index)?,
                    Step::Validate(slot, ty) => { slots[*slot].view(ty)?; }
                    Step::RowPair { slot, pair, target } => {
                        if pair.decisive(&mut slots[*slot..])? {
                            pc = *target;
                        }
                    }
                    Step::Truth(slot, ty) => slots[*slot] = slots[*slot].view(ty)?.truth()?.into(),
                    Step::Text(slot, ty, collation) => {
                        let value = std::mem::replace(&mut slots[*slot], ScalarValue::NULL);
                        slots[*slot] = crate::evaluate::text_result(value, ty, Some(*collation))?;
                    }
                    Step::Xor { slot, target } => {
                        match slots[*slot + 1].truth()? {
                            Truth::Unknown => {
                                slots[*slot] = ScalarValue::NULL;
                                pc = *target;
                            }
                            Truth::True => slots[*slot] = slots[*slot].truth()?.negated().into(),
                            Truth::False => {}
                        }
                    }
                    Step::Fail(error) => return Err(*error.clone()),
                    Step::BeginArray(plan) => arrays.push(PartialArray::new(plan)),
                    Step::Append(slot) => arrays.last_mut().ok_or(Error::InvalidProgram)?.push(&slots[*slot])?,
                    Step::FinishArray(slot) => {
                        slots[*slot] = arrays.pop().ok_or(Error::InvalidProgram)?.finish()?;
                    }
                    Step::JsonSubscript(slot) => {
                        slots[*slot] = crate::json_subscript::read(&slots[*slot], &slots[*slot + 1])?;
                    }
                    Step::Bound { array, key, target } => {
                        if slots[*key].as_i64()?.is_none() {
                            slots[*array] = ScalarValue::NULL;
                            pc = *target;
                        }
                    }
                    Step::Subscript { array, keys, storage, spec } => {
                        let mut values = [0; 2 * sql_types::postgres::Array::MAX_DIMENSIONS];
                        let values = values.get_mut(..*keys).ok_or(Error::InvalidProgram)?;
                        for (i, value) in values.iter_mut().enumerate() {
                            *value = slots[*array + 1 + i].as_i64()?.ok_or(Error::InvalidProgram)?;
                        }
                        slots[*array] = crate::subscript::read(&slots[*array], *storage, spec, values)?;
                    }
                    Step::Operation { base, count, operation } => {
                        slots[*base] = operation.apply(&mut slots[*base..*base + *count], context)?;
                    }
                    Step::Jump(target) => pc = *target,
                    Step::JumpUnlessTrue { slot, target } => {
                        if slots[*slot].as_i64()?.unwrap_or(0) == 0 {
                            pc = *target;
                        }
                    }
                    Step::NullTest { slot, ty, negated } => {
                        slots[*slot] = ScalarValue::boolean(slots[*slot].view(ty)?.is_null() ^ negated);
                    }
                    Step::MinMax { slot, ty, collation, prefer } => {
                        let best = &slots[*slot];
                        let next = &slots[*slot + 1];
                        if !next.is_null() && (best.is_null()
                            || crate::evaluate::compare_choice(next.view(ty)?, best.view(ty)?, *collation)? == *prefer)
                        {
                            slots[*slot] = std::mem::replace(&mut slots[*slot + 1], ScalarValue::NULL);
                        }
                    }
                    Step::TakeNext(slot) => {
                        slots[*slot] = std::mem::replace(&mut slots[*slot + 1], ScalarValue::NULL);
                    }
                    Step::JumpNull { slot, negated, target } => {
                        if slots[*slot].is_null() ^ negated {
                            pc = *target;
                        }
                    }
                    Step::TestTruth { slot, expected, negated } => {
                        let actual = slots[*slot].truth()?;
                        slots[*slot] = ScalarValue::boolean((actual == *expected) ^ negated);
                    }
                    Step::Not(slot) => {
                        if let Some(value) = slots[*slot].as_i64()? {
                            slots[*slot] = ScalarValue::boolean(value == 0);
                        }
                    }
                    Step::Bool { slot, input, decisive, target } => {
                        match slots[*input].as_i64()? {
                            Some(value) if (value != 0) == *decisive => {
                                slots[*slot] = ScalarValue::boolean(*decisive);
                                pc = *target;
                            }
                            None => slots[*slot] = ScalarValue::NULL,
                            _ => {}
                        }
                    }
                    Step::Convert(slot, coercion) => {
                        let value = std::mem::replace(&mut slots[*slot], ScalarValue::NULL);
                        slots[*slot] = coercion.apply(value, context)?;
                    }
                    Step::Assign(slot, target) => {
                        let value = std::mem::replace(&mut slots[*slot], ScalarValue::NULL);
                        slots[*slot] = target.assign(value, context)?;
                    }
                    Step::Check(index) => context.check_iteration(*index)?,
                    Step::Load(slot, operand) => slots[*slot] = input(operand)?.materialize(),
                    Step::Direct(slot, call) => slots[*slot] = call.invoke(&input, context)?,
                    Step::Apply(slot, function, right) => {
                        let left = &mut slots[*slot];
                        *left = function.invoke_binary(left, &*input(right)?, &context.functions)?;
                    }
                    Step::Invoke(slot, function, arity) => {
                        slots[*slot] = function.invoke(&slots[*slot..slot + arity], &context.functions)?;
                    }
                }
            }
            Ok(std::mem::replace(&mut slots[0], ScalarValue::NULL))
        };
        // One binary call's worth of scratch fits on the stack. Wider
        // plans borrow execution-local storage, including on error paths.
        let width = self.width;
        let result = if width <= 2 {
            run(&mut [const { ScalarValue::NULL }; 2])
        } else {
            let scratch = match frame {
                Frame::Row(workspace) => &workspace.scratch,
                _ => &context.state.scratch,
            };
            scratch.run(width, context, run)
        };
        result.map_err(|error| arrays.iter().rev().fold(error, |e, array| array.element_error(e)))
    }
}
