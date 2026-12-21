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

//! Explain retained derived groups, including sets that expand after DISTINCT ON.
use super::*;
use query::{Comparison, Predicate};

pub(in crate::session::explain) struct Labels {
    left: Range,
    right: Range,
    key: String,
    expanded: String,
    underlying: String,
    alias: String,
    targets: Vec<String>,
    fields: Vec<String>,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [table, entry @ RangeTableEntry::Derived {
            query,
            lateral: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [base] = query.relations.as_slice() else {
            return None;
        };
        let expands = query.options.distinct_on > 0
            && query
                .projection
                .iter()
                .any(|p| p.expression.contains_set_returning_call());
        let grouped = query
            .grouping
            .as_ref()
            .is_some_and(|g| !g.sets.is_empty() || g.keys.len() > 1)
            || query.options.distinct
                && query.options.distinct_on == 0
                && query.projection.len() > 1;
        if !(expands || grouped)
            || !q.filter.is_empty()
            || q.grouping.is_some()
            || q.options.distinct
        {
            return None;
        }
        let Source::Join {
            kind: JoinKind::Left,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [Predicate::Compare {
            operator,
            left,
            right,
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(Comparison::Eq) {
            return None;
        }
        let (a, b) = if matches!(left,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0) {
            (left, right)
        } else {
            (right, left)
        };
        let Expr::Column(ColumnRef::Column(v)) = b else {
            return None;
        };
        let ColumnIdentity::Output(index) = v.identity else {
            return None;
        };
        if v.relation.0 != 1 {
            return None;
        }
        let name = std::str::from_utf8(entry.visible_name()).ok()?;
        let text = |e: &Expr| r.plan_term(None, q, e, true).ok();
        Some(Self {
            fields: query
                .projection
                .iter()
                .map(|p| r.plan_term(None, query, &p.expression, true).ok())
                .collect::<Option<_>>()?,
            left: Range::new(table)?,
            right: Range::new(base)?,
            key: text(a)?,
            expanded: text(b)?,
            underlying: r
                .plan_term(
                    None,
                    query,
                    &query.projection.get(index.0)?.expression,
                    true,
                )
                .ok()?,
            alias: super::super::quote(name.to_owned()),
            targets: q
                .projection
                .iter()
                .map(|p| text(&p.expression))
                .collect::<Option<_>>()?,
        })
    }

    fn groups(
        &self,
        access: &Access<'_>,
        outer: &Node,
        inner: &Node,
        method: &JoinMethod,
    ) -> Option<Vec<String>> {
        let left = vec![self.left.path(access, outer, false)?];
        let scan = |n: &Node| Some(vec![self.right.path(access, project(n), false)?]);
        let right = match inner {
            Node::Append { children } if children.len() > 1 => {
                let mut lines = vec!["Append".to_owned()];
                for child_node in children {
                    let (Node::OneRow, items) = singleton::items(child_node)? else {
                        return None;
                    };
                    if !items
                        .iter()
                        .all(|p| matches!(p, ProjectionItem::Constant(_)))
                    {
                        return None;
                    }
                    child(
                        &mut lines,
                        vec!["Result".into(), "  Replaces: Aggregate".into()],
                    );
                }
                lines
            }
            Node::Aggregate {
                input,
                sets,
                input_layout,
                expressions,
                hashed: false,
                keys,
            } if !sets.is_empty() => {
                if !plan::hash_group_keys(sets, input_layout, expressions) || keys.len() != 1 {
                    return None;
                }
                let mut lines = vec!["MixedAggregate".to_owned()];
                for set in sets {
                    lines.push(if set.key_count == 0 {
                        "  Group Key: ()".to_owned()
                    } else {
                        format!("  Hash Key: {}", self.underlying)
                    });
                }
                child(&mut lines, scan(input)?);
                lines
            }
            Node::Aggregate {
                input,
                sets,
                hashed: false,
                keys,
                ..
            } if sets.is_empty() && keys.len() == 1 => {
                let mut lines = vec![
                    "Group".to_owned(),
                    format!("  Group Key: {}", self.underlying),
                ];
                child(&mut lines, scan(input)?);
                lines
            }
            Node::Distinct { input, .. } => {
                let Node::Sort {
                    input,
                    keys,
                    presorted: 0,
                    ..
                } = &**input
                else {
                    return None;
                };
                let keys = ordered::Labels::keys(&self.fields, keys)?;
                scope::wrap("Unique", sorted(scan(input)?, &keys))
            }
            _ => return None,
        };
        match method {
            JoinMethod::MergeFromRight { .. } => Some(scope::join(
                "Merge Right Join",
                Some(format!(
                    "  Merge Cond: ({} = {})",
                    self.underlying, self.key
                )),
                right,
                sorted(left, &self.key),
            )),
            JoinMethod::Hash { .. } => Some(scope::join(
                "Hash Left Join",
                Some(format!(
                    "  Hash Cond: ({} = ({}))",
                    self.key, self.underlying
                )),
                left,
                scope::wrap("Hash", right),
            )),
            _ => None,
        }
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (node, order) = if let Node::Sort {
            keys,
            input,
            presorted: 0,
            ..
        } = node
        {
            (
                project(input),
                Some(ordered::Labels::keys(&self.targets, keys)?),
            )
        } else {
            (project(node), None)
        };
        let Node::Join {
            outer,
            inner: Inner::Query(plan),
            condition,
            method,
        } = node
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
            || condition.predicates.len() != 1
            || condition.lateral
        {
            return None;
        }
        if !matches!(plan.root, Node::ProjectSet { .. }) {
            let lines = self.groups(access, outer, &plan.root, method)?;
            return Some(if let Some(key) = order {
                sorted(lines, &key)
            } else {
                lines
            });
        }
        let Node::ProjectSet { input, .. } = &plan.root else {
            return None;
        };
        let Node::Distinct { input, .. } = &**input else {
            return None;
        };
        let scan = vec![self.right.path(access, project(input), false)?];
        let sets = scope::wrap("ProjectSet", scope::wrap("Unique", scan));
        let left = vec![self.left.path(access, outer, false)?];
        let lines = match method {
            JoinMethod::Hash { .. } => scope::join(
                "Hash Left Join",
                Some(format!("  Hash Cond: ({} = {})", self.key, self.expanded)),
                left,
                scope::wrap(
                    "Hash",
                    scope::wrap(&format!("Subquery Scan on {}", self.alias), sets),
                ),
            ),
            JoinMethod::Merge { .. } => scope::join(
                "Merge Left Join",
                Some(format!(
                    "  Merge Cond: ({} = {})",
                    self.key, self.underlying
                )),
                sorted(left, &self.key),
                scope::wrap("Materialize", sets),
            ),
            _ => return None,
        };
        Some(if let Some(order) = order {
            sorted(lines, &order)
        } else {
            lines
        })
    }
}
