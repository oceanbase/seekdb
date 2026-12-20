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

//! Describe correlated grouped function scans in joins and expression subplans.
use super::{
    ordered, plan, quote, Expr, Function, Inner, InnerReuse, Node, Query, RangeTableEntry, Tree,
};

struct Scan {
    relation: String,
    call: String,
    outputs: Vec<String>,
}

impl Scan {
    fn capture(
        resolver: catalog::Resolver<'_, '_>,
        parent: Option<&Query<'_>>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let RangeTableEntry::Generator {
            argument,
            alias,
            columns,
            ordinality: false,
            ..
        } = q.relations.first()?
        else {
            return None;
        };
        let Expr::Call {
            function: Function::Procedure(p),
            ..
        } = argument
        else {
            return None;
        };
        let mut relation = resolver.function_label(p.oid).ok()?;
        let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
        let aliased = relation != alias;
        if verbose {
            relation = resolver.qualified_function_label(p.oid).ok()?;
        }
        if aliased {
            relation.push(' ');
            relation.push_str(&alias);
        }
        let outputs = columns
            .iter()
            .map(|c| {
                Some(format!(
                    "{alias}.{}",
                    quote(String::from_utf8(c.clone()).ok()?)
                ))
            })
            .collect::<Option<_>>()?;
        let call = resolver.plan_term(parent, q, argument, true).ok()?;
        Some(Self {
            relation,
            call,
            outputs,
        })
    }

    fn render(&self, tree: &mut Tree, node: &Node, outputs: &[String]) -> Option<()> {
        let Node::FunctionScan {
            source: None,
            ordinality: false,
            ..
        } = node
        else {
            return None;
        };
        tree.node(&format!("Function Scan on {}", self.relation), outputs);
        if tree.verbose {
            tree.attr("Function Call", &self.call);
        }
        Some(())
    }
}

pub(in super::super) struct Labels {
    outer: Scan,
    inner: Scan,
    lateral: bool,
    outputs: Vec<String>,
    grouped: Vec<String>,
    upper: Vec<String>,
    keys: Vec<String>,
    verbose: bool,
}

fn strip(mut node: &Node) -> &Node {
    while let Node::Projection { input, .. } = node {
        node = input;
    }
    node
}

fn sort<'a>(tree: &mut Tree, node: &'a Node, labels: &[String]) -> Option<&'a Node> {
    let Node::Sort {
        input,
        keys,
        input_layout,
        presorted: 0,
        ..
    } = node
    else {
        return Some(node);
    };
    if input_layout.columns().len() != labels.len() {
        return None;
    }
    tree.node("Sort", labels);
    tree.attr("Sort Key", &ordered::Labels::keys(labels, keys)?);
    Some(strip(input))
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let (child, lateral, outputs) = match q.relations.as_slice() {
            [_, RangeTableEntry::Derived {
                query,
                lateral: true,
                ..
            }] => {
                let labels = q
                    .projection
                    .iter()
                    .map(|t| resolver.expanded_plan_term(q, &t.expression, true).ok())
                    .collect::<Option<Vec<_>>>()?;
                (query.as_ref(), true, labels)
            }
            [_] if q.projection.len() == 1 && q.subqueries.len() == 1 => {
                let Expr::Subquery {
                    index,
                    kind: query::SubqueryKind::Array,
                    ..
                } = q.projection[0].expression
                else {
                    return None;
                };
                (
                    q.subqueries.get(index)?,
                    false,
                    vec![format!("ARRAY(SubPlan array_{})", index + 1)],
                )
            }
            _ => return None,
        };
        let group = child.grouping.as_ref()?;
        if child.relations.len() != 1
            || !group.sets.is_empty()
            || group.keys.is_empty()
            || !child.filter.is_empty()
            || !child.having.is_empty()
            || !q.filter.is_empty()
        {
            return None;
        }
        let outer = Scan::capture(resolver, None, q, verbose)?;
        let inner = Scan::capture(resolver, Some(q), child, verbose)?;
        let term = |e| resolver.plan_term(Some(q), child, e, true).ok();
        let mut grouped = Vec::new();
        let mut upper = Vec::new();
        for item in &child.projection {
            let label = term(&item.expression)?;
            upper.push(if matches!(item.expression, Expr::Column(_)) {
                label.clone()
            } else {
                format!("({label})")
            });
            grouped.push(label);
        }
        let mut keys = Vec::new();
        for key in &group.keys {
            let label = match &key.expression {
                Expr::OutputRef { index, .. } => grouped.get(index.0)?.clone(),
                e => term(e)?,
            };
            if !child.order.is_empty() && !grouped.contains(&label) {
                grouped.push(label.clone());
                upper.push(label.clone());
            }
            keys.push(label);
        }
        Some(Self {
            outer,
            inner,
            lateral,
            outputs,
            grouped,
            upper,
            keys,
            verbose,
        })
    }

    pub(super) fn render(&self, node: &Node) -> Option<Vec<String>> {
        let mut tree = Tree {
            lines: Vec::new(),
            pad: String::new(),
            verbose: self.verbose,
        };
        let node = sort(&mut tree, node, &self.outputs)?;
        let child = match node {
            Node::Join {
                outer,
                inner: Inner::Query(inner),
                method: plan::JoinMethod::NestedLoop { probe: None },
                condition,
            } if self.lateral
                && condition.predicates.is_empty()
                && condition.reuse == InnerReuse::Scan
                && matches!(condition.output, plan::JoinOutput::Matches) =>
            {
                tree.node("Nested Loop", &self.outputs);
                let pad = tree.pad.clone();
                self.outer.render(&mut tree, outer, &self.outer.outputs)?;
                tree.pad = pad;
                &inner.root
            }
            Node::ScalarApply { outer, probes } if !self.lateral => {
                let [probe] = probes.as_slice() else {
                    return None;
                };
                if probe.independent || !matches!(probe.kind, plan::ProbeKind::Array(_)) {
                    return None;
                }
                self.outer.render(&mut tree, outer, &self.outputs)?;
                tree.lines.push(format!("{}  SubPlan array_1", tree.pad));
                tree.pad.push_str("  ");
                &probe.input
            }
            _ => return None,
        };
        let node = sort(&mut tree, strip(child), &self.upper)?;
        let Node::Aggregate {
            input,
            keys,
            hashed: true,
            sets,
            expressions,
            ..
        } = node
        else {
            return None;
        };
        if !sets.is_empty()
            || keys.len() != self.keys.len()
            || expressions.len() != self.grouped.len()
        {
            return None;
        }
        tree.node("HashAggregate", &self.grouped);
        tree.attr("Group Key", &ordered::Labels::keys(&self.keys, keys)?);
        let Node::BindOuter { input } = strip(input) else {
            return None;
        };
        self.inner.render(&mut tree, input, &self.inner.outputs)?;
        Some(tree.lines)
    }
}
