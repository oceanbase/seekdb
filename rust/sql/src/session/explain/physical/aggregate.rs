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

//! Associate a physical transition with its bound routine and output slot.
//! The same inputs describe calls in a group and in a window frame.
use physical_plan::OperatorKind;
use super::{expressions, sort_key, Access, AggregateExpr, BindingId, Label, Node, Operator, Slots};
use optimizer::physical_planner::TargetOrigin;
use physical_expr::InputSlot;
use physical_plan::TransitionPhase;
use sql_types::RowLayout;
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Weak},
};

// A zero-row Values node has no expressions. Keep only the discarded
// projection and its source names, keyed by the surviving input layout.
pub(super) struct EmptyGroup {
    layout: Weak<RowLayout>,
    source: GroupSource,
    projection: physical_plan::Projection,
}

enum GroupSource {
    Scan(BindingId),
    Join(Vec<String>, Slots),
}

impl EmptyGroup {
    pub fn capture(origins: &super::Origins, layout: &Arc<RowLayout>, input: &Node) -> Option<Self> {
        let input = match input {
            Node { kind: OperatorKind::Sort { input, .. }, .. } => input.as_ref(),
            node => node,
        };
        let Node { kind: OperatorKind::Projection { input, expressions }, .. } = input else {
            return None;
        };
        let source = match input.as_ref() {
            Node { kind: OperatorKind::Filter { input, .. }, .. } => input.as_ref(),
            node => node,
        };
        let source = if let Node { kind: OperatorKind::Scan { table, .. }, .. } = source {
            GroupSource::Scan(*table)
        } else {
            let (names, slots) = origins.join_inputs(source)?;
            GroupSource::Join(names, slots)
        };
        Some(Self {
            layout: Arc::downgrade(layout),
            source,
            projection: expressions.clone(),
        })
    }

    pub fn matches(&self, layout: &Arc<RowLayout>) -> bool {
        self.layout.as_ptr() == Arc::as_ptr(layout)
    }

    pub fn describe(
        &self,
        origins: &super::Origins,
        access: &Access<'_>,
        verbose: bool,
        outer: Option<&Slots>,
    ) -> Option<(Operator, Slots)> {
        let (op, input) = match &self.source {
            GroupSource::Scan(id) => {
                let relation = origins.relation(id)?;
                let slots = relation.slots(&relation.alias, verbose || origins.ranges > 1);
                (Operator::EmptyScan(relation.alias.clone()), slots)
            }
            GroupSource::Join(names, slots) => (Operator::replacement(names), slots.clone()),
        };
        let (mut slots, _) = expressions::project(access, &self.projection, input, outer)?;
        origins.targets.prepare(access, &self.layout.upgrade()?, &mut slots)?;
        Some((op, slots))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Simple,
    Partial,
    Finalize,
}

impl Phase {
    fn from_transition(phase: &TransitionPhase) -> Self {
        match phase {
            TransitionPhase::Partial => Self::Partial,
            TransitionPhase::Combine => Self::Finalize,
            TransitionPhase::Splittable(_) | TransitionPhase::Serial => Self::Simple,
        }
    }

    fn transition(expr: &AggregateExpr) -> Option<Self> {
        use AggregateExpr::*;
        Some(match expr {
            GroupKey(_) | Dependent(_) | Grouping(_) => return None,
            PartialString { .. } | PartialArray { .. } => Self::Partial,
            CombineString(_) | CombineArray { .. } => Self::Finalize,
            Call(c) if c.is_partial() => Self::Partial,
            Call(c) if c.is_combine() => Self::Finalize,
            User { program, .. } => Self::from_transition(&program.phase),
            Extremum { phase, .. } => Self::from_transition(phase),
            OrderedSet(_)
            | Ordered { .. }
            | SharedFinal { .. }
            | Call(_)
            | CountAll
            | JsonAgg { .. }
            | ArrayAgg { .. }
            | StringAgg { .. }
            | Count(_)
            | CountDistinct(_)
            | NumericSum(_)
            | Sum { .. } => Self::Simple,
        })
    }

    pub fn of(expressions: &[AggregateExpr]) -> Option<Self> {
        let mut phases = expressions.iter().filter_map(Self::transition);
        let first = phases.next().unwrap_or(Self::Simple);
        phases.all(|p| p == first).then_some(first)
    }
}

struct Target {
    layout: Weak<RowLayout>,
    slot: InputSlot,
    procedure: sql_types::Oid,
    origin: TargetOrigin,
}

#[derive(Default)]
pub(super) struct Origins(Rc<RefCell<Vec<Target>>>);

impl Origins {
    pub fn observer(&self) -> optimizer::physical_planner::TargetObserver {
        let targets = self.0.clone();
        Rc::new(move |layout, slot, procedure, origin| {
            targets.borrow_mut().push(Target {
                layout: Arc::downgrade(layout),
                slot,
                procedure,
                origin,
            });
        })
    }

    pub fn has_window_name(&self, layout: &Arc<RowLayout>, candidate: &str) -> bool {
        self.0.borrow().iter().any(|target| {
            target.layout.as_ptr() == Arc::as_ptr(layout)
                && matches!(&target.origin, TargetOrigin::Window(Some(name)) if name == candidate.as_bytes())
        })
    }

    pub fn window_name(&self, layout: &Arc<RowLayout>, slot: InputSlot) -> Option<String> {
        let targets = self.0.borrow();
        let target = targets
            .iter()
            .find(|t| t.slot == slot && t.layout.as_ptr() == Arc::as_ptr(layout))?;
        let TargetOrigin::Window(Some(name)) = &target.origin else {
            return None;
        };
        Some(sql_types::postgres::identifier::quote(
            std::str::from_utf8(name).ok()?.to_owned(),
        ))
    }

    pub fn prepare(
        &self,
        access: &Access<'_>,
        layout: &Arc<RowLayout>,
        slots: &mut Slots,
    ) -> Option<()> {
        for target in self.0.borrow().iter().filter(|t| {
            t.layout.as_ptr() == Arc::as_ptr(layout) && matches!(t.origin, TargetOrigin::Window(_))
        }) {
            // Window destinations occupy typed NULL placeholders until their layer writes them.
            *slots.get_mut(target.slot.0)? = None;
        }
        for (i, slot) in slots.iter_mut().enumerate() {
            if let Some(label @ Label::Constant(..)) = slot {
                label.resolve_constant(access, &layout.column(i)?.sql_type)?;
            }
        }
        Some(())
    }

    pub fn aggregate_outputs(
        &self,
        access: &Access<'_>,
        layout: &Arc<RowLayout>,
        slots: &Slots,
        expressions: &[AggregateExpr],
        outer: Option<&Slots>,
    ) -> Option<Slots> {
        use AggregateExpr::*;
        expressions
            .iter()
            .enumerate()
            .map(|(i, expr)| {
                let expr = match expr {
                    GroupKey(s) | Dependent(s) => return slots.get(s.0).cloned(),
                    // A second finalizer has its own routine but reads the first
                    // transition's arguments, FILTER and ordering.
                    SharedFinal { source, .. } => {
                        let first @ User { .. } = expressions.get(..i)?.get(*source)? else {
                            return None;
                        };
                        first
                    }
                    _ => expr,
                };
                // A combining transition consumes a worker state, which
                // for MIN and MAX is the unmodified winning value.
                let phase = Phase::transition(expr);
                if phase == Some(Phase::Finalize) {
                    let slot = match expr {
                        Call(call) => call.unary_input()?,
                        User { slot, .. }
                        | Extremum { slot, .. }
                        | CombineString(slot)
                        | CombineArray { slot, .. } => *slot,
                        _ => return None,
                    };
                    let Label::Partial { call, .. } = slots.get(slot.0)?.as_ref()? else {
                        return None;
                    };
                    return Some(Some(Label::Plain(call.clone())));
                }
                let call = self.call(access, layout, slots, expr, InputSlot(i), outer)?;
                Some(Some(if phase == Some(Phase::Partial) {
                    Label::Partial {
                        output: format!("PARTIAL {call}"),
                        call,
                    }
                } else if matches!(expr, Grouping(_)) {
                    Label::Call(call)
                } else {
                    Label::Plain(call)
                }))
            })
            .collect()
    }

    pub fn call(
        &self,
        access: &Access<'_>,
        layout: &Arc<RowLayout>,
        slots: &Slots,
        expression: &AggregateExpr,
        output: InputSlot,
        outer: Option<&Slots>,
    ) -> Option<String> {
        use AggregateExpr::*;
        let targets = self.0.borrow();
        let target = targets
            .iter()
            .find(|t| t.slot == output && t.layout.as_ptr() == Arc::as_ptr(layout));
        let (mut filter, star, order) = match target.map(|t| &t.origin) {
            Some(TargetOrigin::Aggregate {
                filter,
                star,
                order,
            }) => (*filter, *star, order.as_deref()?),
            _ => (None, false, &[][..]),
        };
        let mut distinct = false;
        let mut base = 0;
        let expr = match expression {
            Ordered {
                call,
                start,
                distinct: unique,
                filter: condition,
                ..
            } => {
                base = start.0;
                distinct = *unique;
                filter = *condition;
                call.as_ref()
            }
            expr => expr,
        };
        let mut args = Vec::new();
        let builtin = || {
            Some(
                sql_types::postgres::builtins::procedure::signature(target?.procedure)?
                    .name()
                    .to_owned(),
            )
        };
        let name = match expr {
            Grouping(inputs) => {
                args.extend(inputs);
                "GROUPING".to_owned()
            }
            CountAll => "count".to_owned(),
            Count(s) | CountDistinct(s) => {
                distinct |= matches!(expr, CountDistinct(_));
                args.push(*s);
                "count".to_owned()
            }
            Sum { slot, .. } | NumericSum(slot) => {
                args.push(*slot);
                "sum".to_owned()
            }
            Call(call) if call.is_row_count() => "count".to_owned(),
            User {
                program,
                slot,
                filter: condition,
                distinct: unique,
                ..
            } => {
                args.extend((0..program.arity).map(|i| InputSlot(slot.0 + i)));
                filter = *condition;
                distinct = *unique;
                access
                    .resolver()
                    .ok()?
                    .function_label(target?.procedure)
                    .ok()?
            }
            Call(call) if !call.is_combine() => {
                args.extend(call.inputs());
                builtin()?
            }
            Extremum { slot, .. } => {
                args.push(*slot);
                builtin()?
            }
            ArrayAgg {
                slot,
                filter: condition,
                distinct: unique,
                ..
            } => {
                args.push(*slot);
                filter = *condition;
                distinct = *unique;
                builtin()?
            }
            JsonAgg {
                key,
                slot,
                filter: condition,
                distinct: unique,
                ..
            } => {
                args.extend(key);
                args.push(*slot);
                filter = *condition;
                distinct = *unique;
                builtin()?
            }
            PartialArray { slot, .. } => {
                args.push(*slot);
                builtin()?
            }
            PartialString { slot, delimiter } | StringAgg { slot, delimiter } => {
                args.extend([*slot, *delimiter]);
                builtin()?
            }
            OrderedSet(call) => {
                filter = call.filter;
                builtin()?
            }
            CombineString(_)
            | CombineArray { .. }
            | Call(_)
            | GroupKey(_)
            | Dependent(_)
            | Ordered { .. }
            | SharedFinal { .. } => return None,
        };
        let value = |s: InputSlot| slots.get(s.0)?.as_ref()?.text();
        let argument = |s: InputSlot| {
            let label = slots.get(base + s.0)?.as_ref()?;
            if let Label::Guarded { argument, .. } = label {
                if filter.is_some() {
                    return Some(argument.as_str());
                }
            }
            label.text()
        };
        let mut arguments = if let OrderedSet(call) = expr {
            let direct = call
                .group_slots
                .iter()
                .map(|s| slots.get(s.0).cloned())
                .collect::<Option<_>>()?;
            call.direct
                .iter()
                .map(|e| expressions::term(access, e, &direct, outer, 0))
                .collect::<Option<Vec<_>>>()?
                .join(", ")
        } else if star || (name == "count" && args.is_empty()) {
            "*".to_owned()
        } else {
            args.into_iter()
                .map(argument)
                .collect::<Option<Vec<_>>>()?
                .join(", ")
        };
        if distinct {
            arguments.insert_str(0, "DISTINCT ");
        }
        if !order.is_empty() {
            if matches!(expr, OrderedSet(_)) {
                arguments.push_str(") WITHIN GROUP (");
            } else {
                arguments.push(' ');
            }
            arguments.push_str("ORDER BY ");
            let keys = order
                .iter()
                .map(|key| {
                    let slot = slots.get(key.slot.0)?.as_ref()?;
                    let term = match slot {
                        Label::Guarded { argument, .. } if filter.is_some() => argument.clone(),
                        _ => slot.key(&layout.column(key.slot.0)?.sql_type)?,
                    };
                    sort_key(key, term)
                })
                .collect::<Option<Vec<_>>>()?;
            arguments.push_str(&keys.join(", "));
        }
        let mut result = format!("{name}({arguments})");
        if let Some(s) = filter {
            result.push_str(&format!(" FILTER (WHERE {})", value(s)?));
        }
        Some(result)
    }
}
