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

//! Label physical function scans and their parent operators with bound SQL
//! expressions. Scan order and pushed-down predicates come from the plan.
use super::{Expr, Function, Inner, InnerReuse, Node, Query, RangeTableEntry, plan, quote};

pub(super) struct Labels {
    scans: Vec<String>,
    predicates: Vec<String>,
    outputs: Vec<String>,
}

impl Labels {
    pub(super) fn capture(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        if q.relations.is_empty() || (q.relations.len() == 1 && !q.options.distinct) {
            return None;
        }
        let mut scans = Vec::new();
        for relation in &q.relations {
            let RangeTableEntry::Generator {
                argument:
                    Expr::Call {
                        function: Function::Procedure(p),
                        ..
                    },
                alias,
                ..
            } = relation
            else {
                return None;
            };
            let name = resolver.function_label(p.oid).ok()?;
            let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
            scans.push(if name == alias {
                name
            } else {
                format!("{name} {alias}")
            });
        }
        let predicates = q
            .filter
            .iter()
            .map(|p| {
                resolver
                    .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), false)
                    .ok()
            })
            .collect::<Option<_>>()?;
        let outputs = q
            .projection
            .iter()
            .map(|t| resolver.plan_term(None, q, &t.expression, q.relations.len() > 1).ok())
            .collect::<Option<_>>()?;
        Some(Self {
            scans,
            predicates,
            outputs,
        })
    }
    pub(super) fn render(&self, node: &Node) -> Option<Vec<String>> {
        let mut lines = Vec::new();
        self.walk(node, 0, &mut lines)?;
        Some(lines)
    }
    fn walk(&self, mut node: &Node, depth: usize, lines: &mut Vec<String>) -> Option<()> {
        let label = |name: &str| {
            if depth == 0 {
                name.to_owned()
            } else {
                format!("{}->  {name}", " ".repeat(depth * 6 - 4))
            }
        };
        let indent = " ".repeat(depth * 6 + 2);
        while let Node::Projection { input, .. } = node {
            node = input;
        }
        match node {
            Node::Sort { input, keys, .. } => {
                lines.push(label("Sort"));
                let terms = keys
                    .iter()
                    .map(|key| {
                        let mut s = format!("({})", self.outputs.get(key.slot.0)?);
                        if key.descending {
                            s.push_str(" DESC");
                        }
                        if key.nulls_first != key.descending {
                            s.push_str(if key.nulls_first {
                                " NULLS FIRST"
                            } else {
                                " NULLS LAST"
                            });
                        }
                        Some(s)
                    })
                    .collect::<Option<Vec<_>>>()?;
                lines.push(format!("{indent}Sort Key: {}", terms.join(", ")));
                self.walk(input, depth + 1, lines)
            }
            Node::Distinct { input, .. } => {
                lines.push(label("Unique"));
                self.walk(input, depth + 1, lines)
            }
            Node::Aggregate {
                hashed:false,
                input,
                input_layout,
                keys,
                sets,
                expressions,
            } if sets.len() == 1 && plan::hash_group_keys(sets, input_layout, expressions) => {
                lines.push(label("HashAggregate"));
                let terms = keys
                    .iter()
                    .map(|key| self.outputs.get(key.slot.0).map(String::as_str))
                    .collect::<Option<Vec<_>>>()?;
                lines.push(format!("{indent}Group Key: {}", terms.join(", ")));
                self.walk(input, depth + 1, lines)
            }
            Node::Join {
                outer,
                inner: Inner::Query(inner),
                method: plan::JoinMethod::NestedLoop { probe: None },
                condition,
            } if condition.predicates.is_empty()
                && matches!(condition.output, plan::JoinOutput::Matches) =>
            {
                lines.push(label("Nested Loop"));
                self.walk(outer, depth + 1, lines)?;
                let materialized = condition.reuse == InnerReuse::Materialize;
                if materialized {
                    lines.push(format!("{indent}->  Materialize"));
                }
                self.walk(&inner.root, depth + 1 + usize::from(materialized), lines)
            }
            Node::FunctionScan { source: None, .. } if self.scans.len() == 1 && self.predicates.is_empty() => {
                lines.push(label(&format!("Function Scan on {}", self.scans[0])));
                Some(())
            }
            Node::FunctionScan { .. } | Node::Filter { .. } => {
                let (scan, count) = match node {
                    Node::Filter { input, predicates } => (input.as_ref(), predicates.len()),
                    _ => (node, 0),
                };
                let Node::FunctionScan {
                    source: Some((pos, indices)),
                    ..
                } = scan
                else {
                    return None;
                };
                if count != indices.len() {
                    return None;
                }
                lines.push(label(&format!(
                    "Function Scan on {}",
                    self.scans.get(*pos)?
                )));
                if count != 0 {
                    let conditions = indices
                        .iter()
                        .map(|i| self.predicates.get(*i).map(String::as_str))
                        .collect::<Option<Vec<_>>>()?;
                    let mut clause = conditions.join(" AND ");
                    if count > 1 {
                        clause = format!("({clause})");
                    }
                    lines.push(format!("{indent}Filter: {clause}"));
                }
                Some(())
            }
            _ => None,
        }
    }
}
