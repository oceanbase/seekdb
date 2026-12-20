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

//! A row comparison reads every field from one scalar probe. Keep the
//! bound expressions for deparsing, but take the execution frequency
//! (InitPlan vs SubPlan) and table identities from the physical plan.
use super::*;

struct Input {
    range: Option<Range>,
    output: Vec<String>,
    filters: Vec<String>,
}

enum Term {
    Simple(String),
    Row {
        left: Vec<String>,
        op: query::Comparison,
        index: usize,
    },
}

pub(in crate::session::explain) struct Labels {
    range: Option<Range>,
    output: Vec<Term>,
    filters: Vec<Term>,
    inputs: Vec<Input>,
    verbose: bool,
}

fn range(q: &Query<'_>) -> Option<Option<Range>> {
    match q.relations.as_slice() {
        [] => Some(None),
        [r] => Some(Some(Range::new(r)?)),
        _ => None,
    }
}
fn scan(range: Option<&Range>, access: &Access<'_>, node: &Node, verbose: bool) -> Option<String> {
    match range {
        Some(range) => range.scan(access, base(node)?, verbose),
        None if matches!(node, Node::OneRow) => Some("Result".into()),
        None => None,
    }
}
fn condition(terms: Vec<String>) -> String {
    if terms.len() == 1 {
        terms.into_iter().next().unwrap()
    } else {
        format!("({})", terms.join(" AND "))
    }
}

impl Term {
    fn render(&self, names: &[String]) -> String {
        let Self::Row { left, op, index } = self else {
            let Self::Simple(term) = self else {
                unreachable!()
            };
            return term.clone();
        };
        let name = &names[*index];
        let rhs = (1..=left.len())
            .map(|i| format!("({name}).col{i}"))
            .collect::<Vec<_>>();
        let label = op.symbol();
        let body = if matches!(op, query::Comparison::Eq | query::Comparison::Ne) {
            let separator = if *op == query::Comparison::Eq {
                " AND "
            } else {
                " OR "
            };
            let terms = left
                .iter()
                .zip(rhs)
                .map(|(a, b)| format!("({a} {label} {b})"))
                .collect::<Vec<_>>();
            format!("({})", terms.join(separator))
        } else {
            format!("(ROW({}) {label} ROW({}))", left.join(", "), rhs.join(", "))
        };
        if name.starts_with("SubPlan ") {
            format!("({body})")
        } else {
            body
        }
    }
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        if q.subqueries.is_empty() || q.subqueries.iter().any(|child| child.projection.len() < 2) {
            return None;
        }
        let mut inputs = Vec::new();
        for child in &q.subqueries {
            let render = |expr| resolver.plan_term(Some(q), child, expr, verbose).ok();
            let output = child
                .projection
                .iter()
                .map(|item| render(&item.expression))
                .collect::<Option<_>>()?;
            let filters = child
                .filter
                .iter()
                .map(|p| {
                    resolver
                        .plan_term(
                            Some(q),
                            child,
                            &Expr::Predicate(Box::new(p.clone())),
                            verbose,
                        )
                        .ok()
                })
                .collect::<Option<_>>()?;
            inputs.push(Input {
                range: range(child)?,
                output,
                filters,
            });
        }
        let mut seen = vec![false; inputs.len()];
        let mut capture = |expr: &Expr| {
            let render = |e| resolver.plan_term(None, q, e, verbose).ok();
            let Expr::Predicate(p) = expr else {
                return Some(Term::Simple(render(expr)?));
            };
            let Predicate::Compare {
                operator,
                left:
                    Expr::Call {
                        function: Function::Record,
                        operands: left,
                        ..
                    },
                right:
                    Expr::Call {
                        function: Function::Record,
                        operands: right,
                        ..
                    },
                ..
            } = p.as_ref()
            else {
                return Some(Term::Simple(render(expr)?));
            };
            let op = codegen::key_comparison(*operator)?;
            let mut id = None;
            for (i, e) in right.iter().enumerate() {
                let Expr::Call {
                    function: Function::Field(slot),
                    operands,
                    ..
                } = e
                else {
                    return None;
                };
                let [Expr::Subquery { index, .. }] = operands.as_ref() else {
                    return None;
                };
                if i != *slot || id.replace(*index).is_some_and(|old| old != *index) {
                    return None;
                }
            }
            let index = id?;
            if left.len() != right.len() || left.len() != inputs.get(index)?.output.len() {
                return None;
            }
            seen[index] = true;
            Some(Term::Row {
                left: left.iter().map(render).collect::<Option<_>>()?,
                op,
                index,
            })
        };
        let output = q
            .projection
            .iter()
            .map(|item| capture(&item.expression))
            .collect::<Option<_>>()?;
        let filters = q
            .filter
            .iter()
            .map(|p| capture(&Expr::Predicate(Box::new(p.clone()))))
            .collect::<Option<_>>()?;
        seen.into_iter().all(|v| v).then_some(Self {
            range: range(q)?,
            output,
            filters,
            inputs,
            verbose,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, mut node: &Node) -> Option<Vec<String>> {
        while let Node::Projection { input, .. } | Node::Filter { input, .. } = node {
            node = input;
        }
        let Node::ScalarApply { outer, probes } = node else {
            return None;
        };
        if probes.len() != self.inputs.len() {
            return None;
        }
        let names = probes
            .iter()
            .enumerate()
            .map(|(i, p)| {
                format!(
                    "{} rowcompare_{}",
                    if p.independent { "InitPlan" } else { "SubPlan" },
                    i + 1
                )
            })
            .collect::<Vec<_>>();
        let mut lines = vec![scan(self.range.as_ref(), access, outer, self.verbose)?];
        if self.verbose {
            let output = self
                .output
                .iter()
                .map(|term| term.render(&names))
                .collect::<Vec<_>>();
            lines.push(format!("  Output: {}", output.join(", ")));
        }
        if !self.filters.is_empty() {
            lines.push(format!(
                "  Filter: {}",
                condition(
                    self.filters
                        .iter()
                        .map(|term| term.render(&names))
                        .collect()
                )
            ));
        }
        for init in [true, false] {
            for ((probe, input), label) in probes.iter().zip(&self.inputs).zip(&names) {
                if probe.independent != init {
                    continue;
                }
                let plan::ProbeKind::Row(types) = &probe.kind else {
                    return None;
                };
                if types.len() != input.output.len() {
                    return None;
                }
                let mut node = &probe.input;
                while let Node::Projection { input, .. }
                | Node::BindOuter { input }
                | Node::Filter { input, .. } = node
                {
                    node = input;
                }
                let child = scan(input.range.as_ref(), access, node, self.verbose)?;
                lines.push(format!("  {label}"));
                lines.push(format!("    ->  {child}"));
                if self.verbose {
                    lines.push(format!("          Output: {}", input.output.join(", ")));
                }
                if !input.filters.is_empty() {
                    lines.push(format!(
                        "          Filter: {}",
                        condition(input.filters.clone())
                    ));
                }
            }
        }
        Some(lines)
    }
}
