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

//! Window output slots are reserved by projection and populated in place.
use super::aggregate::Origins;
use super::{
    expressions, sort_keys, Access, Description, Input, Label, Node, Operator, Slots, Source,
};
use physical_expr::InputSlot;
use physical_plan::{WindowCondition, WindowFrame, WindowInput, WindowValue};
use sql_types::RowLayout;

fn value(slots: &Slots, slot: InputSlot) -> Option<&str> {
    slots.get(slot.0)?.as_ref()?.text()
}

fn function(
    access: &Access<'_>,
    op: &WindowValue,
    slots: &Slots,
    outer: Option<&Slots>,
) -> Option<String> {
    let input = |arg: &WindowInput| match arg {
        WindowInput::Column { slot, .. } => Some(value(slots, *slot)?.to_owned()),
        WindowInput::Deferred { expression, .. } => {
            expressions::term(access, expression, slots, outer, 0)
        }
    };
    let nulls = |arg: &WindowInput| match arg {
        WindowInput::Column { ignore_nulls, .. } | WindowInput::Deferred { ignore_nulls, .. } => {
            if *ignore_nulls {
                " IGNORE NULLS"
            } else {
                ""
            }
        }
    };
    use WindowValue::*;
    Some(match op {
        RowNumber => "row_number()".to_owned(),
        Rank => "rank()".to_owned(),
        DenseRank => "dense_rank()".to_owned(),
        PercentRank => "percent_rank()".to_owned(),
        CumeDist => "cume_dist()".to_owned(),
        Ntile(n) => format!("ntile({})", value(slots, *n)?),
        Lag(v) => format!("lag({})", value(slots, *v)?),
        Offset {
            value: v,
            offset,
            default,
            lead,
        } => {
            let name = if *lead { "lead" } else { "lag" };
            let mut args = vec![input(v)?];
            if let Some(offset) = offset {
                args.push(value(slots, *offset)?.to_owned());
            }
            if let Some(default) = default {
                args.push(input(default)?);
            }
            format!("{name}({}){}", args.join(", "), nulls(v))
        }
        First(v) => format!("first_value({}){}", input(v)?, nulls(v)),
        Last(v) => format!("last_value({}){}", input(v)?, nulls(v)),
        Nth(v, n) => format!(
            "nth_value({}, {}){}",
            input(v)?,
            value(slots, *n)?,
            nulls(v)
        ),
    })
}

fn frame_text(frame: &WindowFrame, slots: &Slots, layout: &RowLayout) -> Option<String> {
    use sql_types::query::{FrameBound::*, FrameExclusion, FrameUnit};
    let unit = match frame.unit {
        FrameUnit::Rows => "ROWS",
        FrameUnit::Range => "RANGE",
        FrameUnit::Groups => "GROUPS",
    };
    let bound = |b, i: usize| {
        Some(match b {
            CurrentRow => "CURRENT ROW".to_owned(),
            UnboundedPreceding => "UNBOUNDED PRECEDING".to_owned(),
            UnboundedFollowing => "UNBOUNDED FOLLOWING".to_owned(),
            Preceding | Following => {
                let slot = frame.offsets[i]?;
                let direction = if b == Preceding {
                    "PRECEDING"
                } else {
                    "FOLLOWING"
                };
                let label = slots.get(slot.0)?.as_ref()?;
                let ty = &layout.column(slot.0)?.sql_type;
                let offset = match label {
                    Label::Integer(s) => {
                        format!("'{s}'::{}", ty.oid().display_name())
                    }
                    _ => label.text()?.to_owned(),
                };
                format!("{offset} {direction}")
            }
        })
    };
    let exclude = match frame.exclusion {
        FrameExclusion::NoOthers => "",
        FrameExclusion::CurrentRow => " EXCLUDE CURRENT ROW",
        FrameExclusion::Group => " EXCLUDE GROUP",
        FrameExclusion::Ties => " EXCLUDE TIES",
    };
    Some(format!(
        "{unit} BETWEEN {} AND {}{exclude}",
        bound(frame.start, 0)?,
        bound(frame.end, 1)?
    ))
}

fn tests(conditions: &[WindowCondition], slots: &Slots) -> Option<Vec<String>> {
    conditions
        .iter()
        .map(|c| {
            let label = value(slots, c.slot)?;
            let op = c.operator.symbol();
            let n = c.bound;
            Some(if c.bound_first {
                format!("({n} {op} {label})")
            } else {
                format!("({label} {op} {n})")
            })
        })
        .collect()
}

impl<'a> Description<'a> {
    pub(super) fn window(
        &mut self,
        access: &Access<'_>,
        node: &'a Node,
        mut input: Input,
        origins: &Origins,
        outer: Option<&Slots>,
    ) -> Option<Input> {
        let (layout, partition, peers, conditions, rows, frame, aggregates, outputs) = match node {
            Node::WindowAggregates {
                input_layout,
                partition,
                peers,
                conditions,
                expressions,
                outputs,
                ..
            } => (
                input_layout,
                partition,
                peers,
                conditions,
                &[][..],
                None,
                expressions.as_slice(),
                outputs.as_slice(),
            ),
            Node::WindowRows {
                input_layout,
                partition,
                peers,
                conditions,
                outputs,
                frame,
                ..
            } => {
                let (aggs, dest) = frame.as_ref().map_or((&[][..], &[][..]), |f| {
                    (f.expressions.as_slice(), f.outputs.as_slice())
                });
                (
                    input_layout,
                    partition,
                    peers,
                    conditions,
                    outputs.as_slice(),
                    frame.as_deref(),
                    aggs,
                    dest,
                )
            }
            _ => return None,
        };
        if outputs.len() != aggregates.len() {
            return None;
        }
        let mut references = rows
            .iter()
            .map(|(s, _)| s)
            .chain(outputs)
            .filter_map(|&slot| origins.window_name(layout, slot));
        self.windows += 1;
        let name = match references.next() {
            Some(first) if references.all(|name| name == first) => first,
            _ => format!("w{}", self.windows),
        };
        let slots = &input.slots;
        let mut parts = vec![];
        if !partition.is_empty() {
            parts.push(format!(
                "PARTITION BY {}",
                sort_keys(partition, layout, slots)?.join(", ")
            ));
        }
        let transition = origins.json_transition(layout);
        if !peers.is_empty() {
            // A WindowAgg compares peers for equality. Its child sort
            // describes the direction and NULL positioning.
            let order = if transition {
                peers.iter().map(|k| slots.get(k.slot.0)?.as_ref()?.key(
                    &layout.column(k.slot.0)?.sql_type)).collect::<Option<Vec<_>>>()?
            } else {
                sort_keys(peers, layout, slots)?
            };
            parts.push(format!("ORDER BY {}", order.join(", ")));
        }
        if let Some(frame) = frame {
            parts.push(frame_text(frame, slots, layout)?);
        } else if aggregates.is_empty()
            && rows.iter().all(|(_, op)| {
                matches!(
                    op,
                    WindowValue::RowNumber
                        | WindowValue::Rank
                        | WindowValue::DenseRank
                        | WindowValue::PercentRank
                        | WindowValue::CumeDist
                        | WindowValue::Ntile(_)
                )
            })
        {
            parts.push("ROWS UNBOUNDED PRECEDING".to_owned());
        }
        let definition = format!("{name} AS ({})", parts.join(" "));
        // Read every argument from the incoming layout before overwriting
        // the first result slot, including offsets and deferred defaults.
        let mut values = Vec::with_capacity(rows.len() + outputs.len());
        for (slot, op) in rows {
            values.push((*slot, Label::Plain(function(access, op, slots, outer)?)));
        }
        for (slot, expr) in outputs.iter().zip(aggregates) {
            values.push((
                *slot,
                origins.call(access, layout, slots, expr, *slot, outer)?,
            ));
        }
        for (slot, call) in values {
            *input.slots.get_mut(slot.0)? = Some(match call {
                Label::JsonAggregate(mut label) => {
                    label.suffix.push_str(&format!(" OVER {name}"));
                    label.call.push_str(&format!(" OVER {name}"));
                    Label::JsonAggregate(label)
                }
                other => Label::Plain(format!("{} OVER {name}",other.text()?)),
            });
        }
        let run = tests(&conditions.stop, &input.slots)?;
        let filter = if conditions.pass_through {
            vec![]
        } else {
            tests(&conditions.recheck, &input.slots)?
        };
        let op = Operator::Window {
            definition,
            run,
            pass: conditions.pass_through,
        };
        let child = input.id;
        input.id = self.step(op, Source::Node(node), vec![child]);
        let step = &mut self.steps[input.id.0];
        step.filter = filter;
        if self.verbose && transition {
            self.forward_output(input.id, child);
            for slot in outputs.iter().chain(rows.iter().map(|(s, _)| s)) {
                self.steps[input.id.0].output.push(input.slots.get(slot.0)?.as_ref()?.text()?.to_owned());
            }
        } else if self.verbose {
            step.output = input
                .slots
                .iter()
                .flatten()
                .map(|v| Some(v.text()?.to_owned()))
                .collect::<Option<_>>()?;
        }
        Some(input)
    }
}
