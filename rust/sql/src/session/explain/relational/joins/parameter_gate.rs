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

//! Expose the actual initialization bindings and the parameter scope
//! of a limited lateral consumer after strict join reduction.
use super::super::quote;
use super::*;
use executor::plan::ScalarProbe;
use scalar::PhysicalExprKind as Kind;
use singleton::{items, nested};

pub(in crate::session::explain) struct Labels {
    scan: Range,
    source: Range,
    filter: String,
    restriction: String,
    scalar: String,
    unit: String,
    parameter: String,
    dead: String,
    alias: String,
    field: String,
}
fn output(value: &str) -> String {
    format!("  Output: {value}")
}
fn limit(value: &str, source: &str, test: Option<String>) -> Vec<String> {
    let mut lines = vec!["Limit".into(), output(value)];
    let mut result = vec!["Result".into(), output(source)];
    if let Some(test) = test {
        result.push(format!("  One-Time Filter: ({test})"))
    }
    child(&mut lines, result);
    lines
}
fn filtered(
    range: &Range,
    access: &Access<'_>,
    node: &Node,
    test: &str,
) -> Option<(String, Vec<String>)> {
    let Node::Filter { input, predicates } = node else {
        return None;
    };
    if predicates.len() != 1 {
        return None;
    }
    let fields = parameterized::scan_fields(range, access, super::super::base(input)?)?;
    let rows = vec![
        range.path(access, input, true)?,
        output(&fields),
        format!("  Filter: {test}"),
    ];
    Some((fields, rows))
}
fn limited(node: &Node) -> Option<(&Node, &ProjectionItem)> {
    let Node::Limit {
        input,
        count: 1,
        offset: 0,
    } = node
    else {
        return None;
    };
    let (n, [item]) = items(input)? else {
        return None;
    };
    Some((n, item))
}
fn reference(slot: usize) -> String {
    format!("(InitPlan expr_{}).col1", slot + 1)
}
impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [scan, RangeTableEntry::Derived { query: side, .. }, RangeTableEntry::Derived { query: unit, .. }, RangeTableEntry::Derived {
            query: consumer,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        if !q.order.is_empty()
            || q.grouping.is_some()
            || q.options.distinct
            || !q.projection.iter().all(|t| t.from_star)
        {
            return None;
        }
        let [source, step @ RangeTableEntry::Derived {
            query: limited,
            lateral: true,
            ..
        }] = side.relations.as_slice()
        else {
            return None;
        };
        let [sub] = side.subqueries.as_slice() else {
            return None;
        };
        let [scalar] = sub.projection.as_slice() else {
            return None;
        };
        let [unit] = unit.projection.as_slice() else {
            return None;
        };
        let [parameter] = consumer.projection.as_slice() else {
            return None;
        };
        let [dead] = limited.projection.as_slice() else {
            return None;
        };
        let [filter] = q.filter.as_slice() else {
            return None;
        };
        let [restriction] = side.filter.as_slice() else {
            return None;
        };
        let dead_type = dead.sql_type.as_ref()?;
        Some(Self {
            scan: Range::new(scan)?,
            source: Range::new(source)?,
            filter: r
                .plan_term(None, q, &Expr::Predicate(Box::new(filter.clone())), true)
                .ok()?,
            restriction: r
                .plan_term(
                    Some(q),
                    side,
                    &Expr::Predicate(Box::new(restriction.clone())),
                    true,
                )
                .ok()?,
            scalar: r.result_term(sub, &scalar.expression).ok()?,
            unit: r.result_term(q, &unit.expression).ok()?,
            parameter: r
                .plan_term(Some(q), consumer, &parameter.expression, true)
                .ok()?,
            dead: format!("NULL::{}", r.format_type(dead_type.oid(), None).ok()?),
            alias: quote(String::from_utf8(step.visible_name().to_vec()).ok()?),
            field: quote(String::from_utf8(dead.display_name.to_vec()).ok()?),
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (
            Node::Projection {
                input: driver,
                expressions: Projection::Prefix(0),
            },
            inner,
            top,
        ) = nested(node)?
        else {
            return None;
        };
        let (carrier, body, cross) = nested(inner)?;
        let (Node::ScalarApply { outer, probes }, fields) = items(carrier)? else {
            return None;
        };
        let (scan, consumer, bind) = nested(body)?;
        if top.lateral
            || !cross.lateral
            || !bind.lateral
            || bind.parent_width != fields.len()
            || [top, cross, bind]
                .iter()
                .any(|c| c.output != JoinOutput::Matches || c.reuse != InnerReuse::Scan)
        {
            return None;
        }
        let (Node::Filter { input, predicates }, ProjectionItem::Forward(_)) = limited(consumer)?
        else {
            return None;
        };
        let [test] = predicates.as_slice() else {
            return None;
        };
        let Kind::Truth(field) = test.kind() else {
            return None;
        };
        if !matches!(&**input,Node::BindOuter{input} if matches!(**input,Node::OneRow)) {
            return None;
        }
        let slots = ScalarProbe::shared_slots(probes)?;
        let [ProjectionItem::Forward(result), ProjectionItem::Forward(gate)] =
            fields.last_chunk::<2>()?
        else {
            return None;
        };
        if result.0 + 1 != gate.0 || field.input_slot()?.0 + 1 != fields.len() {
            return None;
        }
        let value = reference(*slots.first()?);
        let guard = reference(*slots.get(gate.0 - result.0)?);
        let dependent = matches!(&**outer, Node::Limit { .. });
        let (source, dead) = if dependent {
            (&**driver, &**outer)
        } else {
            (&**outer, &**driver)
        };
        let (Node::OneRow, ProjectionItem::Constant(v)) = limited(dead)? else {
            return None;
        };
        if !v.is_null() {
            return None;
        }
        let (keys, mut base) = filtered(&self.source, access, source, &self.restriction)?;
        let (fields, scan) = filtered(&self.scan, access, scan, &self.filter)?;
        let forwarded = format!("({})", self.parameter);
        let mut lines = vec![
            "Nested Loop".into(),
            output(&format!("{fields}, {value}, {}, {forwarded}", self.unit)),
        ];
        for (index, probe) in probes.iter().enumerate() {
            probe.literal()?;
            lines.push(format!("  InitPlan expr_{}", index + 1));
            lines.push("    ->  Result".into());
            lines.push(format!("          Output: {}", self.scalar));
        }
        let limit_row = limit(&self.dead, &self.dead, None);
        let (lead, second) = if dependent {
            let mut wrapper = vec![
                format!("Subquery Scan on {}", self.alias),
                output(&format!("{}.{}, {value}", self.alias, self.field)),
            ];
            child(&mut wrapper, limit_row);
            (base, wrapper)
        } else {
            base[1] = output(&format!("{keys}, {value}"));
            (limit_row, base)
        };
        let output = output(&format!("{fields}, {forwarded}"));
        let last = scope::join(
            "Nested Loop",
            Some(output.clone()),
            scan,
            limit(&forwarded, &self.parameter, Some(guard)),
        );
        child(&mut lines, lead);
        child(
            &mut lines,
            scope::join("Nested Loop", Some(output), second, last),
        );
        Some(lines)
    }
}
