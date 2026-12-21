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

//! Label a lateral scan whose table-free scalar probes read the preceding
//! VALUES input. Only probes with no local dependency are InitPlans.
use super::*;

pub(in crate::session::explain) struct Labels {
    alias: String,
    table: Range,
    filters: Vec<String>,
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        if verbose || q.filter.is_empty() {
            return None;
        }
        let [RangeTableEntry::Derived { query: values, .. }, RangeTableEntry::Derived {
            query,
            alias,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [table] = query.relations.as_slice() else {
            return None;
        };
        if !values.options.values_list || query.subqueries.is_empty() {
            return None;
        }
        let filters = q
            .filter
            .iter()
            .map(|p| {
                resolver
                    .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), true)
                    .ok()
            })
            .collect::<Option<_>>()?;
        Some(Self {
            alias: quote(String::from_utf8(alias.to_vec()).ok()?),
            table: Range::new(table)?,
            filters,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Query(child),
            condition,
            method: plan::JoinMethod::NestedLoop { probe: None },
        } = node
        else {
            return None;
        };
        if !matches!(**outer, Node::Values { .. })
            || !matches!(condition.output, plan::JoinOutput::Matches)
            || !condition.lateral
            || !condition.predicates.is_empty()
            || condition.reuse != InnerReuse::Scan
        {
            return None;
        }
        let Node::Filter { input, predicates } = &child.root else {
            return None;
        };
        if predicates.len() != self.filters.len() {
            return None;
        }
        let Node::Projection { input, .. } = input.as_ref() else {
            return None;
        };
        let Node::ScalarApply { outer, probes } = input.as_ref() else {
            return None;
        };
        let Node::BindOuter { input } = outer.as_ref() else {
            return None;
        };
        let scan = self.table.scan(access, base(input)?, false)?;
        let filter = if self.filters.len() == 1 {
            self.filters[0].clone()
        } else {
            format!("({})", self.filters.join(" AND "))
        };
        let mut lines = vec![
            "Nested Loop".into(),
            "  ->  Values Scan on \"*VALUES*\"".into(),
            format!("  ->  Subquery Scan on {}", self.alias),
            format!("        Filter: {filter}"),
            format!("        ->  {scan}"),
        ];
        for (index, probe) in probes.iter().enumerate() {
            if !matches!(probe.kind, plan::ProbeKind::Scalar) {
                return None;
            }
            let Node::Projection { input, .. } = &probe.input else {
                return None;
            };
            if !matches!(input.as_ref(),Node::BindOuter {input} if matches!(**input,Node::OneRow)) {
                return None;
            }
            let kind = if probe.independent {
                "InitPlan"
            } else {
                "SubPlan"
            };
            lines.push(format!("              {kind} expr_{}", index + 1));
            lines.push("                ->  Result".into());
        }
        Some(lines)
    }
}

/// Keep the labels of each LATERAL append arm separate. A filter
/// referencing an outer value belongs to the arm that evaluates it.
pub(in crate::session::explain) struct Branches {
    table: Range,
    output: Vec<String>,
    left: Vec<String>,
    filters: Vec<String>,
    arms: Vec<Arm>,
    verbose: bool,
}

struct Arm {
    targets: Vec<String>,
    filters: Vec<String>,
    source: Option<(String, Vec<String>)>,
}

impl Branches {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let [table, RangeTableEntry::Derived {
            query: sub,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let set = sub.set.as_ref()?;
        let query::SetInput::Compound(branches) = &set.input else {
            return None;
        };
        if set.operator != sql_types::query::SetOperator::UnionAll || !q.order.is_empty() {
            return None;
        }
        let mut arms = Vec::new();
        for branch in branches {
            let arm = &branch.query;
            let term = |expr: &Expr| resolver.plan_term(Some(q), arm, expr, true).ok();
            let source = match arm.relations.as_slice() {
                [] => None,
                [RangeTableEntry::Derived {
                    alias,
                    query: child,
                    ..
                }] if child.relations.is_empty() => {
                    let output = child
                        .projection
                        .iter()
                        .map(|item| resolver.plan_term(None, child, &item.expression, true).ok())
                        .collect::<Option<_>>()?;
                    Some((quote(String::from_utf8(alias.to_vec()).ok()?), output))
                }
                _ => return None,
            };
            arms.push(Arm {
                source,
                targets: arm
                    .projection
                    .iter()
                    .map(|item| term(&item.expression))
                    .collect::<Option<_>>()?,
                filters: arm
                    .filter
                    .iter()
                    .map(|p| term(&Expr::Predicate(Box::new(p.clone()))))
                    .collect::<Option<_>>()?,
            });
        }
        let term = |expr: &Expr| resolver.plan_term(None, q, expr, true).ok();
        let filters = q
            .filter
            .iter()
            .map(|p| term(&Expr::Predicate(Box::new(p.clone()))))
            .collect::<Option<_>>()?;
        let mut output = vec![];
        let mut left = vec![];
        for target in &q.projection {
            let Expr::Column(query::ColumnRef::Column(v)) = &target.expression else {
                return None;
            };
            if v.relation.0 == 1 {
                let query::ColumnIdentity::Output(index) = v.identity else {
                    return None;
                };
                output.push(format!("({})", arms.first()?.targets.get(index.0)?));
            } else {
                let label = term(&target.expression)?;
                left.push(label.clone());
                output.push(label);
            }
        }
        Some(Self {
            table: Range::new(table)?,
            output,
            left,
            filters,
            arms,
            verbose,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Query(child),
            condition,
            method: plan::JoinMethod::NestedLoop { probe: None },
        } = node
        else {
            return None;
        };
        if !condition.lateral
            || condition.output != plan::JoinOutput::Matches
            || !condition.predicates.is_empty()
        {
            return None;
        }
        let Node::Append { children } = &child.root else {
            return None;
        };
        if self.arms.len() != children.len() {
            return None;
        }
        let mut tree = Tree {
            lines: vec![],
            pad: String::new(),
            verbose: self.verbose,
        };
        tree.node("Nested Loop", &self.output);
        let scan = strip_filters(outer, &self.filters)?;
        tree.node(&self.table.path(access, scan, self.verbose)?, &self.left);
        tree.filter("Filter", &self.filters);
        tree.pad.clear();
        tree.node("Append", &[]);
        let indent = tree.pad.len();
        for (node, arm) in children.iter().zip(self.arms) {
            tree.pad.truncate(indent);
            let Node::Projection { input, .. } = node else {
                return None;
            };
            let Node::BindOuter { input } = strip_filters(input, &arm.filters)? else {
                return None;
            };
            match (&**input, arm.source) {
                (Node::OneRow, None) => {
                    tree.node("Result", &arm.targets);
                    tree.filter("One-Time Filter", &arm.filters);
                }
                (Node::Sort { input, keys, .. }, Some((alias, labels))) => {
                    let Node::Projection { input, .. } = &**input else {
                        return None;
                    };
                    let Node::BindOuter { input } = &**input else {
                        return None;
                    };
                    if !matches!(&**input, Node::OneRow) {
                        return None;
                    }
                    tree.node(&format!("Subquery Scan on {alias}"), &arm.targets);
                    tree.filter("Filter", &arm.filters);
                    let sorted = labels.iter().map(|s| format!("({s})")).collect::<Vec<_>>();
                    tree.node("Sort", &sorted);
                    tree.attr("Sort Key", &ordered::Labels::keys(&sorted, keys)?);
                    tree.node("Result", &labels);
                }
                _ => return None,
            }
        }
        Some(tree.lines)
    }
}

fn strip_filters<'a>(node: &'a Node, labels: &[String]) -> Option<&'a Node> {
    match node {
        Node::Filter { input, predicates } if predicates.len() == labels.len() => Some(input),
        _ if labels.is_empty() => Some(node),
        _ => None,
    }
}
