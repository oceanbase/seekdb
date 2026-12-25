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
use super::{expressions, sort_key, Access, AggregateExpr, Label, Slots};
use optimizer::physical_planner::TargetOrigin;
use physical_expr::InputSlot;
use sql_types::RowLayout;
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Weak},
};

// The executor materializes aggregate arguments and FILTER guards in private
// slots. PostgreSQL shows grouping expressions and referenced Vars in the
// scan target, while the consuming Aggref displays the actual arguments.
type ScanTargets = (Vec<String>, Vec<(usize, Label)>);

pub(super) fn scan_targets(
    access: &Access<'_>,
    projection: &physical_plan::Projection,
    qualified: &Slots,
    columns: &Slots,
    groups: &[physical_plan::SortKey],
    outer: Option<&Slots>,
) -> Option<ScanTargets> {
    use physical_plan::{Projection, ProjectionItem};
    let Projection::Expressions { items, .. } = projection else { return None };
    let mut output = Vec::new();
    let mut labels = Vec::new();
    let mut vars = Vec::new();
    let mut add = |slot| if !vars.contains(&slot) { vars.push(slot); };
    for (i, item) in items.iter().enumerate() {
        let grouped = groups.iter().any(|k| k.slot.0 == i);
        match item {
            ProjectionItem::Compute { expr, .. } if grouped => {
                let value = expressions::term(access, expr, columns, outer, 0)?;
                let key = expressions::term(access, expr, qualified, outer, 0)?;
                output.push(value.clone());
                labels.push((i, Label::Target { output: format!("({value})"), key, expression: Some(value) }));
            }
            ProjectionItem::Compute { expr, .. } => expr.visit_inputs(&mut add),
            ProjectionItem::Forward(slot) => {
                add(*slot);
                labels.push((i, Label::Target {
                    output: columns.get(slot.0)?.as_ref()?.text()?.to_owned(),
                    key: qualified.get(slot.0)?.as_ref()?.text()?.to_owned(),
                    expression: None,
                }));
            }
            ProjectionItem::Constant(_) => (),
        }
    }
    for slot in vars {
        output.push(columns.get(slot.0)?.as_ref()?.text()?.to_owned());
    }
    Some((output, labels))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Simple,
    Partial,
    Finalize,
}

impl Phase {
    fn transition(expr: &AggregateExpr) -> Option<Self> {
        use physical_plan::TransitionPhase;
        use AggregateExpr::*;
        Some(match expr {
            GroupKey(_) | Dependent(_) | Grouping(_) => return None,
            PartialString { .. } | PartialArray { .. } => Self::Partial,
            CombineString(_) | CombineArray { .. } => Self::Finalize,
            Call(c) if c.is_partial() => Self::Partial,
            Call(c) if c.is_combine() => Self::Finalize,
            User { program, .. } => match program.phase {
                TransitionPhase::Partial => Self::Partial,
                TransitionPhase::Combine => Self::Finalize,
                TransitionPhase::Splittable(_) | TransitionPhase::Serial => Self::Simple,
            },
            OrderedSet(_)
            | Ordered { .. }
            | SharedFinal { .. }
            | Call(_)
            | CountAll
            | Extremum { .. }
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

    pub fn json_transition(&self, layout: &Arc<RowLayout>) -> bool {
        self.0.borrow().iter().any(|t| {
            t.layout.as_ptr() == Arc::as_ptr(layout)
                && sql_types::postgres::builtins::procedure::json_aggregate(t.procedure).is_some()
        })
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
                // A combining transition consumes a binary worker state,
                // not a new SQL argument. Follow its physical input slot.
                let phase = Phase::transition(expr);
                if phase == Some(Phase::Finalize) {
                    let slot = match expr {
                        Call(call) => call.unary_input()?,
                        User { slot, .. } | CombineString(slot) | CombineArray { slot, .. } => {
                            *slot
                        }
                        _ => return None,
                    };
                    let Label::Partial { call, .. } = slots.get(slot.0)?.as_ref()? else {
                        return None;
                    };
                    return Some(Some(Label::Plain(call.clone())));
                }
                let call = self.call(access, layout, slots, expr, InputSlot(i), outer)?;
                Some(Some(if phase == Some(Phase::Partial) {
                    let call = call.text()?.to_owned();
                    Label::Partial {
                        output: format!("PARTIAL {call}"),
                        call,
                    }
                } else {
                    call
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
    ) -> Option<Label> {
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
        let json_fields = if let JsonAgg { key, slot, .. } = expr {
            let mut fields = Vec::with_capacity(2);
            if let Some(key) = key {
                let key = argument(*key)?;
                fields.push(key.strip_suffix("::text").or_else(|| key.strip_suffix("::character varying"))
                    .filter(|s| s.starts_with(char::from(39))).unwrap_or(key).to_owned());
            }
            fields.push(argument(*slot)?.to_owned());
            Some(fields)
        } else { None };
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
        let order_start = arguments.len();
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
                        Label::Target { output, .. } => output.clone(),
                        _ => slot.key(&layout.column(key.slot.0)?.sql_type)?,
                    };
                    sort_key(key, term)
                })
                .collect::<Option<Vec<_>>>()?;
            arguments.push_str(&keys.join(", "));
        }
        let suffix = if let Some(s) = filter { format!(" FILTER (WHERE {})", value(s)?) } else { String::new() };
        let call = format!("{name}({arguments}){suffix}");
        Some(match json_fields {
            Some(fields) => Label::JsonAggregate(Box::new(expressions::JsonAggregate {
                call, fields, order: arguments[order_start..].to_owned(), suffix,
            })),
            None => Label::Plain(call),
        })
    }
}
