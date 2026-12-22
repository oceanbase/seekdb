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

//! Associate group and sort expressions with the scans below each
//! physical aggregate. One alias space is shared by all append branches.
use super::{
    joins::{child, conjunction},
    ordered, quote, Access, Node, Query, Range,
};
use executor::plan::AggregateExpr as Agg;
use query::Expr;

pub(in crate::session::explain) struct Labels {
    range: Range,
    keys: Vec<String>,
    targets: Vec<String>,
    having: Vec<String>,
    filters: Vec<String>,
    ordered: Vec<String>,
}

impl Labels {
    pub(in crate::session::explain) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let [entry] = q.relations.as_slice() else {
            return None;
        };
        let range = Range::new(entry)?;
        let term = |e: &Expr| r.expanded_plan_term(q, e, true).ok();
        let key = |e: &Expr| match e {
            Expr::OutputRef { index, .. } => term(&q.projection.get(index.0)?.expression),
            e => term(e),
        };
        let mut keys = q
            .grouping
            .as_ref()?
            .keys
            .iter()
            .map(|s| key(&s.expression))
            .collect::<Option<Vec<_>>>()?;
        if keys.is_empty() {
            return None;
        }
        let mut targets = vec![];
        let mut ordered = vec![];
        for t in &q.projection {
            let mut s = term(&t.expression)?;
            if let Expr::Aggregate(agg) = &t.expression {
                s = format!("({s})");
                for k in &agg.order {
                    ordered.push(key(&k.expression)?)
                }
                if agg.distinct {
                    for arg in &agg.arguments {
                        ordered.push(term(arg)?)
                    }
                }
            }
            targets.push(s)
        }
        let mut prefix = 0;
        for sort in &q.order {
            let label = key(&sort.expression)?;
            let Some(i) = keys.iter().position(|k| *k == label) else {
                break;
            };
            if i >= prefix {
                let k = keys.remove(i);
                keys.insert(prefix, k);
                prefix += 1
            }
        }
        let having = q
            .having
            .iter()
            .map(|p| term(&Expr::Predicate(Box::new(p.clone()))))
            .collect::<Option<_>>()?;
        let filters = q
            .filter
            .iter()
            .map(|p| {
                r.plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), false)
                    .ok()
            })
            .collect::<Option<_>>()?;
        Some(Self {
            range,
            keys,
            targets,
            having,
            filters,
            ordered,
        })
    }

    pub(in crate::session::explain) fn render(
        &self,
        access: &Access<'_>,
        node: &Node,
    ) -> Option<Vec<String>> {
        let mut next = 0;
        self.walk(access, node, &mut next, true)
    }
    fn alias(&self, i: usize) -> String {
        if i == 0 {
            self.range.alias.clone()
        } else {
            format!("{}_{i}", self.range.alias)
        }
    }
    fn qualify(&self, text: &str, i: usize) -> String {
        let old = quote(self.range.alias.clone());
        text.replace(&format!("{old}."), &format!("{}.", quote(self.alias(i))))
    }
    fn group_key(&self, i: usize) -> String {
        self.qualify(&self.keys.join(", "), i)
    }
    fn walk(
        &self,
        access: &Access<'_>,
        node: &Node,
        next: &mut usize,
        output: bool,
    ) -> Option<Vec<String>> {
        let n = *next;
        let mut lines = vec![];
        let input = match node {
            Node::Projection { input, .. } => return self.walk(access, input, next, output),
            Node::Limit { input, .. } => {
                lines.push("Limit".into());
                input
            }
            Node::Filter { input, predicates } => {
                let mut rows = self.walk(access, input, next, output)?;
                let tests = if matches!(input.as_ref(), Node::Aggregate { .. }) {
                    &self.having
                } else {
                    &self.filters
                };
                if tests.is_empty() || tests.len() != predicates.len() {
                    return None;
                }
                let i = rows
                    .iter()
                    .position(|s| s.starts_with("  ->"))
                    .unwrap_or(rows.len());
                rows.insert(
                    i,
                    format!("  Filter: {}", self.qualify(&conjunction(tests), n)),
                );
                return Some(rows);
            }
            Node::Sort { input, keys, .. } => {
                let name = if output {
                    ordered::Labels::keys(&self.targets, keys)?
                } else {
                    let mut terms = self.keys.clone();
                    for extra in &self.ordered {
                        if terms.len() < keys.len() && !terms.contains(extra) {
                            terms.push(extra.clone())
                        }
                    }
                    self.qualify(&terms.join(", "), n)
                };
                lines.push("Sort".into());
                lines.push(format!("  Sort Key: {name}"));
                let rows = self.walk(access, input, next, false)?;
                child(&mut lines, rows);
                return Some(lines);
            }
            Node::Aggregate {
                hashed,
                expressions,
                keys,
                sets,
                input,
                ..
            } => {
                let empty = matches!(input.as_ref(),Node::Values{rows} if rows.is_empty());
                let mode = if expressions
                    .iter()
                    .any(|e| matches!(e,Agg::Call(c) if c.is_partial()))
                {
                    "Partial "
                } else if expressions
                    .iter()
                    .any(|e| matches!(e,Agg::Call(c) if c.is_combine()))
                {
                    "Finalize "
                } else {
                    ""
                };
                if !sets.is_empty() && !hashed {
                    return None;
                }
                let title = if !sets.is_empty() {
                    "MixedAggregate"
                } else if *hashed {
                    "HashAggregate"
                } else if expressions.iter().all(|a| matches!(a, Agg::GroupKey(_))) {
                    "Group"
                } else {
                    "GroupAggregate"
                };
                lines.push(format!("{mode}{title}"));
                if empty {
                    if *hashed {
                        let key = self
                            .group_key(0)
                            .replace(&format!("{}.", quote(self.range.alias.clone())), "");
                        lines.push(format!("  Group Key: {key}"));
                    }
                    child(
                        &mut lines,
                        vec![
                            "Result".into(),
                            format!("  Replaces: Scan on {}", quote(self.range.alias.clone())),
                            "  One-Time Filter: false".into(),
                        ],
                    );
                    return Some(lines);
                }
                if !sets.is_empty() {
                    for set in sets {
                        if set.key_count == 0 {
                            lines.push("  Group Key: ()".into())
                        } else {
                            lines.push(format!("  Hash Key: {}", self.group_key(n)))
                        }
                    }
                } else if !keys.is_empty() {
                    lines.push(format!("  Group Key: {}", self.group_key(n)))
                }
                let rows = self.walk(access, input, next, false)?;
                child(&mut lines, rows);
                return Some(lines);
            }
            Node::Append { children } => {
                return self.append(access, children.iter().collect(), next, false)
            }
            Node::MergeAppend { .. } => {
                let mut nodes = vec![];
                collect(node, &mut nodes);
                return self.append(access, nodes, next, true);
            }
            Node::Scan { table, .. } => {
                let b = access.binding(table).ok()?;
                if !b.table.is_partitioned() || b.leaves().count() != 1 {
                    return None;
                }
                let range = Range {
                    schema: self.range.schema.clone(),
                    alias: self.alias(n),
                };
                *next += 1;
                return Some(vec![range.path(access, node, false)?]);
            }
            _ => return None,
        };
        child(&mut lines, self.walk(access, input, next, output)?);
        Some(lines)
    }

    fn append(
        &self,
        access: &Access<'_>,
        children: Vec<&Node>,
        next: &mut usize,
        merge: bool,
    ) -> Option<Vec<String>> {
        let mut lines = if merge {
            vec![
                "Merge Append".into(),
                format!("  Sort Key: {}", self.group_key(*next)),
            ]
        } else {
            vec!["Append".into()]
        };
        let raw = children
            .iter()
            .all(|child| matches!(child,Node::Scan{..}|Node::Filter{..} if !grouped(child)));
        if raw && *next == 0 {
            *next += 1
        }
        for branch in children {
            if !raw && has_append(branch) {
                *next += 1
            }
            child(&mut lines, self.walk(access, branch, next, false)?);
        }
        Some(lines)
    }
}
fn grouped(mut node: &Node) -> bool {
    while let Node::Filter { input, .. } | Node::Projection { input, .. } = node {
        node = input
    }
    matches!(node, Node::Aggregate { .. })
}
fn has_append(mut node: &Node) -> bool {
    while let Node::Filter { input, .. }
    | Node::Projection { input, .. }
    | Node::Sort { input, .. }
    | Node::Aggregate { input, .. } = node
    {
        node = input
    }
    matches!(node, Node::Append { .. } | Node::MergeAppend { .. })
}
fn collect<'a>(node: &'a Node, children: &mut Vec<&'a Node>) {
    if let Node::MergeAppend { children: pair, .. } = node {
        for n in pair.iter() {
            collect(n, children)
        }
    } else {
        children.push(node)
    }
}
