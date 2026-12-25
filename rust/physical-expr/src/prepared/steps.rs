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

use super::{Call, Error, EvalContext, Kind, Operand, PhysicalExpr, ScalarValue, SqlType, ValueCheck};
use std::sync::Arc;

enum Step {
    Recall { slot: usize, memo: usize, target: usize },
    Remember { slot: usize, memo: usize },
    Load(usize, Operand),
    Assign(usize, ValueCheck),
    NullTest { slot: usize, ty: SqlType, negated: bool },
    Not(usize),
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
    fn lower(&mut self, expr: &PhysicalExpr, base: usize) -> Option<()> {
        if let Some(memo) = expr.projection_slot() {
            // An occurrence in a skipped branch cannot initialize the slot.
            // Only jump over this subtree when an earlier occurrence ran.
            let entry = self.code.len();
            self.code.push(Step::Recall { slot: base, memo, target: 0 });
            self.emit(expr, base)?;
            self.code.push(Step::Remember { slot: base, memo });
            self.code[entry] = Step::Recall { slot: base, memo, target: self.code.len() };
            Some(())
        } else {
            self.emit(expr, base)
        }
    }

    fn emit(&mut self, expr: &PhysicalExpr, base: usize) -> Option<()> {
        if base >= EvalContext::CHECK_INTERVAL {
            return None;
        }
        self.width = self.width.max(base + 1);
        match expr.kind() {
            Kind::Constant(_) | Kind::Parameter { .. } => self.code.push(Step::Load(base, Operand::bind(expr)?)),
            Kind::Call { arguments, function, .. } => {
                if !arguments.is_empty() {
                    self.check(0);
                }
                // Short leaf calls can borrow all their inputs. Only
                // the result needs a slot in the enclosing expression.
                if arguments.len() <= 2 {
                    if let Some(call) = Call::bind(function, arguments) {
                        self.code.push(Step::Direct(base, call));
                        return Some(());
                    }
                }
                // Finish the left expression before fetching a simple
                // right operand. No copy or extra stack slot is needed.
                if let [left, right] = arguments.as_ref() {
                    if let Some(operand) = Operand::bind(right) {
                        self.lower(left, base)?;
                        self.code.push(Step::Apply(base, function.clone(), operand));
                        return Some(());
                    }
                }
                for (index, child) in arguments.iter().enumerate() {
                    self.lower(child, base + index)?;
                }
                self.code.push(Step::Invoke(base, function.clone(), arguments.len()));
            }
            Kind::IsNull(input) | Kind::IsNotNull(input) => {
                self.lower(input, base)?;
                self.code.push(Step::NullTest {
                    slot: base,
                    ty: input.result_type().clone(),
                    negated: matches!(expr.kind(), Kind::IsNotNull(_)),
                });
            }
            Kind::Not(input) if input.result_type().oid() == sql_types::Oid::BOOL => {
                self.lower(input, base)?;
                self.code.push(Step::Not(base));
            }
            Kind::And(inputs) | Kind::Or(inputs) if !inputs.is_empty() => {
                // The first operand initializes the running result. Keep
                // it (including NULL) while evaluating the remaining terms.
                let decisive = matches!(expr.kind(), Kind::Or(_));
                let mut exits = Vec::with_capacity(inputs.len());
                for (index, term) in inputs.iter().enumerate() {
                    if term.result_type().oid() != sql_types::Oid::BOOL {
                        return None;
                    }
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    let input = base + usize::from(index != 0);
                    self.lower(term, input)?;
                    exits.push(self.code.len());
                    self.code.push(Step::Bool { slot: base, input, decisive, target: 0 });
                }
                let end = self.code.len();
                for exit in exits {
                    if let Step::Bool { target, .. } = &mut self.code[exit] {
                        *target = end;
                    }
                }
            }
            Kind::AssignSqlValue { input, target } if input.result_type() == target => {
                self.lower(input, base)?;
                self.code.push(Step::Assign(base, ValueCheck::bind(target)));
            }
            Kind::Case { selector: None, arms, otherwise, text_type: None } => {
                let mut exits = Vec::with_capacity(arms.len());
                for (index, (condition, result)) in arms.iter().enumerate() {
                    if index.is_multiple_of(EvalContext::CHECK_INTERVAL) {
                        self.check(index);
                    }
                    // Boolean and signed guards use the same three-way
                    // test. Other truth conversions stay in the tree.
                    condition.result_type().signed_bounds()?;
                    self.lower(condition, base)?;
                    let guard = self.code.len();
                    self.code.push(Step::Jump(0));
                    self.lower(result, base)?;
                    exits.push(self.code.len());
                    self.code.push(Step::Jump(0));
                    self.code[guard] = Step::JumpUnlessTrue {
                        slot: base,
                        target: self.code.len(),
                    };
                }
                if let Some(otherwise) = otherwise {
                    self.lower(otherwise, base)?;
                } else {
                    self.code.push(Step::Load(base, Operand::Literal(ScalarValue::NULL)));
                }
                for exit in exits {
                    self.code[exit] = Step::Jump(self.code.len());
                }
            }
            _ => return None,
        }
        Some(())
    }
}

pub(super) struct Program {
    code: Box<[Step]>,
    width: usize,
    memo_slots: usize,
}

impl Program {
    pub(super) fn compile(root: &PhysicalExpr, memo_slots: usize) -> Option<Self> {
        // The bitmap distinguishes a cached SQL NULL from an unvisited
        // expression. Larger layouts keep the tree's projection memo.
        if memo_slots > u64::BITS as usize {
            return None;
        }
        let mut builder = Builder::default();
        builder.lower(root, 0)?;
        Some(Self { code: builder.code.into_boxed_slice(), width: builder.width, memo_slots })
    }

    pub(super) fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(self.code.as_ref()) + self.code.iter().map(|step| match step {
            Step::Direct(_, call) => call.retained_bytes(),
            _ => 0,
        }).sum::<usize>()
    }

    pub(super) fn run<'a>(
        &'a self,
        input: impl Fn(usize, &ValueCheck) -> Result<&'a ScalarValue, Error>,
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        let run = |slots: &mut [ScalarValue]| {
            let (slots, memoized) = slots.split_at_mut(self.width);
            let mut present = 0u64;
            let mut pc = 0;
            while let Some(step) = self.code.get(pc) {
                pc += 1;
                match step {
                    Step::Recall { slot, memo, target } => {
                        if present & (1u64 << *memo) != 0 {
                            slots[*slot] = memoized[*memo].clone();
                            pc = *target;
                        }
                    }
                    Step::Remember { slot, memo } => {
                        memoized[*memo] = slots[*slot].clone();
                        present |= 1u64 << *memo;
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
                    Step::Assign(slot, target) => {
                        let value = std::mem::replace(&mut slots[*slot], ScalarValue::NULL);
                        slots[*slot] = target.assign(value, context)?;
                    }
                    Step::Check(index) => context.check_iteration(*index)?,
                    Step::Load(slot, operand) => slots[*slot] = operand.get(&input)?.clone(),
                    Step::Direct(slot, call) => slots[*slot] = call.invoke(&input, context)?,
                    Step::Apply(slot, function, right) => {
                        let left = &mut slots[*slot];
                        *left = function.invoke_binary(left, right.get(&input)?, &context.functions)?;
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
        let width = self.width + self.memo_slots;
        if width <= 2 {
            return run(&mut [const { ScalarValue::NULL }; 2]);
        }
        context.state.with_arguments(0, |slots| {
            slots.resize_with(width, || ScalarValue::NULL);
            run(slots)
        })
    }
}
