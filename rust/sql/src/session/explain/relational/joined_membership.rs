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

//! Describe the merge inputs of a quantified subquery, including the
//! filter that protects a nullable key from null extension.
use super::*;
use plan::{JoinMethod, JoinOutput};

pub(in crate::session::explain) struct Labels {
    parent: Range,
    sources: Vec<Range>,
    key: String,
    qualified: String,
    projected: String,
}

fn column(range: &Range, access: &Access<'_>, table: &BindingId, slot: usize) -> Option<String> {
    let binding = access.binding(table).ok()?;
    let (_, leaf) = binding.leaves().next()?;
    let name = &leaf.codec().columns().get(slot)?.name;
    Some(format!(
        "{}.{}",
        quote(range.alias.clone()),
        quote(String::from_utf8(name.clone()).ok()?)
    ))
}

fn sorted(lines: &mut Vec<String>, pad: &str, key: &str, scan: &str) {
    lines.extend([
        format!("{pad}->  Sort"),
        format!("{pad}      Sort Key: {key}"),
        format!("{pad}      ->  {scan}"),
    ]);
}

fn merge(
    lines: &mut Vec<String>,
    access: &Access<'_>,
    sources: &[Range],
    node: &Node,
    pad: &str,
) -> Option<()> {
    if let Node::Join {
        outer,
        inner: Inner::Table(table),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    } = node
    {
        let [a, b, c] = sources else { return None };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || !matches!(condition.reuse, InnerReuse::Materialize)
            || !condition.on_probes.is_empty()
        {
            return None;
        }
        lines.push(format!("{pad}->  Nested Loop Left Join"));
        merge_pair(lines, access, a, b, outer, &format!("{pad}      "))?;
        lines.push(format!("{pad}      ->  Materialize"));
        lines.push(format!(
            "{pad}            ->  {}",
            c.scan(access, table, false)?
        ));
        return Some(());
    }
    let [a, b] = sources else { return None };
    merge_pair(lines, access, a, b, node, pad)
}

fn merge_pair(
    lines: &mut Vec<String>,
    access: &Access<'_>,
    a: &Range,
    b: &Range,
    node: &Node,
    pad: &str,
) -> Option<()> {
    let Node::Join {
        outer,
        inner: Inner::Table(rhs),
        method: JoinMethod::Merge { keys },
        condition,
    } = node
    else {
        return None;
    };
    let [(l, r)] = keys.as_slice() else {
        return None;
    };
    let join = match condition.output {
        JoinOutput::Matches => "Merge Join",
        JoinOutput::PreserveLeft { .. } => "Merge Left Join",
        _ => return None,
    };
    let (scan, filter) = match &**outer {
        Node::Filter { input, predicates } => {
            let [predicate] = predicates.as_slice() else {
                return None;
            };
            let scalar::PhysicalExprKind::IsNotNull(value) = predicate.kind() else {
                return None;
            };
            (base(input)?, Some(value.input_slot()?))
        }
        _ => (base(outer)?, None),
    };
    let left = column(a, access, scan, l.0)?;
    let right = column(b, access, rhs, r.0)?;
    lines.push(format!("{pad}->  {join}"));
    let pad = format!("{pad}      ");
    lines.push(format!("{pad}Merge Cond: ({left} = {right})"));
    sorted(lines, &pad, &left, &a.scan(access, scan, false)?);
    if let Some(slot) = filter {
        let key = column(a, access, scan, slot.0)?;
        let name = key.strip_prefix(&format!("{}.", quote(a.alias.clone())))?;
        lines.push(format!("{pad}            Filter: ({name} IS NOT NULL)"));
    }
    sorted(lines, &pad, &right, &b.scan(access, rhs, false)?);
    Some(())
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let [parent] = q.relations.as_slice() else {
            return None;
        };
        let [child] = q.subqueries.as_slice() else {
            return None;
        };
        let [item] = child.projection.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left,
            operator,
            right: Expr::Quantified { any: false, .. },
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if verbose
            || !matches!(child.relations.len(), 2 | 3)
            || codegen::key_comparison(*operator) != Some(query::Comparison::Ne)
        {
            return None;
        }
        Some(Self {
            parent: Range::new(parent)?,
            sources: child
                .relations
                .iter()
                .map(Range::new)
                .collect::<Option<_>>()?,
            key: resolver.plan_term(None, q, left, false).ok()?,
            qualified: resolver.plan_term(None, q, left, true).ok()?,
            projected: resolver
                .plan_term(None, child, &item.expression, true)
                .ok()?,
        })
    }
    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let mut lines = vec![];
        let (plan, pad) = match node {
            Node::Join {
                outer,
                inner: Inner::Query(plan),
                method,
                condition,
            } if condition.output == JoinOutput::Anti => {
                let scan = self.parent.scan(access, base(outer)?, false)?;
                let cond = format!("({} = {})", self.qualified, self.projected);
                match method {
                    JoinMethod::Hash { .. } => {
                        lines.extend([
                            "Hash Anti Join".into(),
                            format!("  Hash Cond: {cond}"),
                            format!("  ->  {scan}"),
                            "  ->  Hash".into(),
                        ]);
                        (plan, "        ")
                    }
                    JoinMethod::Merge { .. } => {
                        lines.extend(["Merge Anti Join".into(), format!("  Merge Cond: {cond}")]);
                        sorted(&mut lines, "  ", &self.qualified, &scan);
                        (plan, "  ")
                    }
                    _ => return None,
                }
            }
            Node::SubqueryFilter {
                outer,
                inner: Inner::Query(plan),
                test:
                    SubqueryTest::Quantified {
                        membership: Some(_),
                        any: false,
                        ..
                    },
                ..
            } => {
                lines.extend([
                    self.parent.scan(access, base(outer)?, false)?,
                    format!(
                        "  Filter: (NOT (ANY ({} = (hashed SubPlan any_1).col1)))",
                        self.key
                    ),
                    "  SubPlan any_1".into(),
                ]);
                (plan, "    ")
            }
            _ => return None,
        };
        let Node::Projection { input, .. } = &plan.root else {
            return None;
        };
        merge(&mut lines, access, &self.sources, input, pad)?;
        Some(lines)
    }
}
