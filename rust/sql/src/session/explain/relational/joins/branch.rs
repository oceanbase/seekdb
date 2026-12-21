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

//! Follow a quantified comparison through the projected key of a
//! right semi join. The filter belongs above all null extensions.
use super::*;
use query::Predicate;

pub(in super::super) struct Labels {
    outer: Range,
    tree: Branch,
    filter: String,
    key: String,
}

enum Branch {
    Scan(Range),
    Left {
        a: Box<Self>,
        b: Box<Self>,
        key: String,
    },
}

impl Branch {
    fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>, id: SourceId) -> Option<Self> {
        match q.sources.get(id)? {
            Source::Table(i) => Some(Self::Scan(Range::new(q.relations.get(i.0)?)?)),
            Source::Join {
                kind: JoinKind::Left,
                left,
                right,
                conditions,
                ..
            } => {
                let [p] = conditions.as_slice() else {
                    return None;
                };
                Some(Self::Left {
                    a: Box::new(Self::capture(r, q, *left)?),
                    b: Box::new(Self::capture(r, q, *right)?),
                    key: r
                        .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), true)
                        .ok()?,
                })
            }
            _ => None,
        }
    }

    fn render(
        &self,
        access: &Access<'_>,
        node: &Node,
        filter: Option<&str>,
    ) -> Option<Vec<String>> {
        let node = project(node);
        let Self::Left { a, b, key } = self else {
            let Self::Scan(range) = self else { return None };
            return Some(vec![range.path(access, node, false)?]);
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
        {
            return None;
        }
        let (name, buffer) = match method {
            JoinMethod::Hash { outer, .. } if outer.len() == 1 => ("Hash", "Hash"),
            JoinMethod::Merge { keys }
                if keys.len() == 1 && condition.reuse == InnerReuse::Materialize =>
            {
                ("Merge", "Materialize")
            }
            _ => return None,
        };
        let mut lines = vec![format!("{name} Left Join"), format!("  {name} Cond: {key}")];
        if let Some(p) = filter {
            lines.push(format!("  Filter: {p}"));
        }
        child(&mut lines, a.render(access, outer, None)?);
        child(
            &mut lines,
            scope::wrap(buffer, b.render(access, &plan.root, None)?),
        );
        Some(lines)
    }
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [outer] = q.relations.as_slice() else {
            return None;
        };
        let [inner] = q.subqueries.as_slice() else {
            return None;
        };
        let [p] = inner.filter.as_slice() else {
            return None;
        };
        let [item] = inner.projection.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            operator,
            left,
            right: Expr::Quantified { any: true, .. },
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if !q.order.is_empty()
            || q.limit.is_some()
            || !(4..=64).contains(&inner.relations.len())
            || codegen::key_comparison(*operator) != Some(query::Comparison::Eq)
        {
            return None;
        }
        let root = inner.sources.root_id()?;
        let Source::Join {
            left: a, right: b, ..
        } = inner.sources.get(root)?
        else {
            return None;
        };
        if ![a, b]
            .iter()
            .all(|id| matches!(inner.sources.get(**id), Some(Source::Join { .. })))
        {
            return None;
        }
        let probe = r.plan_term(None, inner, &item.expression, true).ok()?;
        let build = r.plan_term(None, q, left, true).ok()?;
        Some(Self {
            outer: Range::new(outer)?,
            tree: Branch::capture(r, inner, root)?,
            key: format!("({probe} = {build})"),
            filter: r
                .plan_term(None, inner, &Expr::Predicate(Box::new(p.clone())), true)
                .ok()?,
        })
    }

    pub(in super::super) fn render(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (node, aggregate) = match node {
            Node::Aggregate { input, keys, .. } if keys.is_empty() => (project(input), true),
            _ => (node, false),
        };
        let Node::Join {
            outer,
            inner: Inner::Query(build),
            condition,
            method: JoinMethod::HashRightSemi { keys, .. },
        } = node
        else {
            return None;
        };
        let Node::Filter { input, predicates } = project(outer) else {
            return None;
        };
        if keys.len() != 1 || condition.output != JoinOutput::Semi || predicates.len() != 1 {
            return None;
        }
        let lines = scope::join(
            "Hash Right Semi Join",
            Some(format!("  Hash Cond: {}", self.key)),
            self.tree.render(access, input, Some(&self.filter))?,
            scope::wrap("Hash", vec![self.outer.path(access, &build.root, false)?]),
        );
        Some(if aggregate {
            scope::wrap("Aggregate", lines)
        } else {
            lines
        })
    }
}
