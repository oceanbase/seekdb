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

//! Show quantified expressions over constant row sources. Inspect the
//! physical probe to distinguish tuple materialization from hashed inputs.
use super::*;
use scalar::PhysicalExprKind;
use sql_types::Oid;

pub(in crate::session::explain) struct Labels {
    subject: String,
    rows: Vec<String>,
    verbose: bool,
}

fn literal(expr: &Expr) -> Option<String> {
    let value = select::constant_value(expr)?;
    let ty = expr.sql_type()?;
    if ty.record_fields().is_some() {
        let bytes = value.as_bytes().ok()??;
        let raw = std::str::from_utf8(bytes).ok()?;
        return Some(format!("'{}'::record", raw.replace('\'', "''")));
    }
    let oid = ty.builtin()?;
    if value.is_null() {
        return Some(format!("NULL::{}", oid.display_name()));
    }
    let raw = scalar::type_output(&value, oid).ok()?;
    Some(if oid == Oid::INT4 {
        raw
    } else {
        format!("'{}'::{}", raw.replace('\'', "''"), oid.display_name())
    })
}

fn singleton(q: &Query<'_>) -> Option<String> {
    let [target] = q.projection.as_slice() else {
        return None;
    };
    if !q.relations.is_empty() || !q.filter.is_empty() || q.set.is_some() {
        return None;
    }
    literal(&target.expression)
}

fn result(node: &Node) -> bool {
    matches!(node,Node::Projection{input,..} if matches!(input.as_ref(),Node::OneRow))
}

impl Labels {
    pub(super) fn capture(q: &Query<'_>, verbose: bool) -> Option<Self> {
        let [child] = q.subqueries.as_slice() else {
            return None;
        };
        let [item] = q.projection.as_slice() else {
            return None;
        };
        if !q.relations.is_empty() || !q.filter.is_empty() {
            return None;
        }
        let Expr::Predicate(p) = &item.expression else {
            return None;
        };
        let Predicate::Compare {
            left,
            operator,
            right: Expr::Quantified { any: true, .. },
            ..
        } = p.as_ref()
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return None;
        }
        let subject = literal(left)?;
        let rows = match child.set.as_deref() {
            Some(query::SetOperation {
                operator: sql_types::query::SetOperator::UnionAll,
                input: query::SetInput::Compound(branches),
            }) => branches
                .iter()
                .map(|b| singleton(&b.query))
                .collect::<Option<_>>()?,
            None => vec![singleton(child)?],
            _ => return None,
        };
        Some(Self {
            subject,
            rows,
            verbose,
        })
    }

    pub(super) fn render(self, root: &Node, node: &Node) -> Option<Vec<String>> {
        let Node::ScalarApply { outer, probes } = node else {
            return None;
        };
        let [probe] = probes.as_slice() else {
            return None;
        };
        if !matches!(outer.as_ref(), Node::OneRow) {
            return None;
        }
        let (hashed, materialize) = match &probe.kind {
            plan::ProbeKind::Array(_) if probe.independent => {
                let Node::Projection {
                    expressions: plan::Projection::Expressions { items, .. },
                    ..
                } = root
                else {
                    return None;
                };
                let [plan::ProjectionItem::Compute { expr, .. }] = items.as_slice() else {
                    return None;
                };
                let PhysicalExprKind::Truth(subject) = expr.kind() else {
                    return None;
                };
                let PhysicalExprKind::ArrayAccess {
                    array,
                    membership: true,
                    ..
                } = subject.kind()
                else {
                    return None;
                };
                array.input_slot()?;
                (true, false)
            }
            plan::ProbeKind::RowTest {
                materialize_singleton: true,
                any: true,
                ..
            } => (false, true),
            _ => return None,
        };
        let name = "SubPlan any_1";
        let mut lines = vec!["Result".to_string()];
        if self.verbose {
            let strategy = if hashed { "hashed " } else { "" };
            lines.push(format!(
                "  Output: (ANY ({} = ({strategy}{name}).col1))",
                self.subject
            ));
        }
        lines.push(format!("  {name}"));
        let indent = match &probe.input {
            Node::Append { children }
                if children.len() == self.rows.len() && children.iter().all(result) =>
            {
                lines.push("    ->  Append".into());
                "          "
            }
            node if result(node) && self.rows.len() == 1 => {
                if materialize {
                    lines.push("    ->  Materialize".into());
                    if self.verbose {
                        lines.push(format!("          Output: {}", self.rows[0]));
                    }
                    "          "
                } else {
                    "    "
                }
            }
            _ => return None,
        };
        for value in self.rows {
            lines.push(format!("{indent}->  Result"));
            if self.verbose {
                lines.push(format!("{indent}      Output: {value}"));
            }
        }
        Some(lines)
    }
}
