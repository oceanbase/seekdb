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

//! A one-row lateral projection may be attached to the caller or kept
//! inside its own hash join. Follow the physical tree to distinguish them.
use super::*;
use query::Predicate;

pub(in super::super) struct Labels {
    driver: Range,
    optional: Range,
    probe: Range,
    parameter: String,
    key: String,
    filter: String,
}

fn parameters(
    r: catalog::Resolver<'_, '_>,
    q: &Query<'_>,
    entry: &RangeTableEntry<'_>,
) -> Option<Vec<String>> {
    let RangeTableEntry::Derived {
        query,
        lateral: true,
        ..
    } = entry
    else {
        return None;
    };
    if !query.relations.is_empty() || !query.filter.is_empty() {
        return None;
    }
    query
        .projection
        .iter()
        .map(|p| {
            let Expr::OuterColumn { levels: 1, value } = &p.expression else {
                return None;
            };
            let field = r
                .plan_term(None, q, &Expr::Column(value.clone()), true)
                .ok()?;
            Some(format!("({field})"))
        })
        .collect()
}

fn result(node: &Node) -> Option<Vec<String>> {
    let (bound, items) = singleton::items(node)?;
    if !items
        .iter()
        .all(|item| matches!(item, ProjectionItem::Forward(_)))
        || !matches!(bound, Node::BindOuter {input} if matches!(**input,Node::OneRow))
    {
        return None;
    }
    Some(vec!["Result".into()])
}

fn join(name: &str, detail: Option<String>, left: Vec<String>, right: Vec<String>) -> Vec<String> {
    let mut lines = vec![name.to_owned()];
    lines.extend(detail);
    child(&mut lines, left);
    child(&mut lines, right);
    lines
}

fn wrap(name: &str, branch: Vec<String>) -> Vec<String> {
    let mut lines = vec![name.to_owned()];
    child(&mut lines, branch);
    lines
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b, one, c, two] = q.relations.as_slice() else {
            return None;
        };
        let [prefix, group, _] = q.sources.roots.as_slice() else {
            return None;
        };
        let [filter] = q.filter.as_slice() else {
            return None;
        };
        if !q.order.is_empty() || q.limit.is_some() {
            return None;
        }
        let (_, 1, Predicate::Truth(Expr::Boolean(true))) =
            optional::split(q, *prefix, JoinKind::Left)?
        else {
            return None;
        };
        let Source::Join { conditions, .. } = q.sources.get(*group)? else {
            return None;
        };
        let [Predicate::Compare { left, right, .. }] = conditions.as_slice() else {
            return None;
        };
        let (param, key) = match (left, right) {
            (Expr::Column(ColumnRef::Column(x)), Expr::Column(ColumnRef::Column(y)))
                if x.relation.0 == 2 && y.relation.0 == 3 =>
            {
                (left, right)
            }
            (Expr::Column(ColumnRef::Column(x)), Expr::Column(ColumnRef::Column(y)))
                if x.relation.0 == 3 && y.relation.0 == 2 =>
            {
                (right, left)
            }
            _ => return None,
        };
        let names = vec![
            vec![],
            vec![],
            parameters(r, q, one)?,
            vec![],
            parameters(r, q, two)?,
        ];
        let label = |e| r.input_plan_term(q, &names, e).ok();
        Some(Self {
            driver: Range::new(a)?,
            optional: Range::new(b)?,
            probe: Range::new(c)?,
            parameter: label(param)?,
            key: label(key)?,
            filter: label(&Expr::Predicate(Box::new(filter.clone())))?,
        })
    }

    fn prefix(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        } = node
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. }) || condition.lateral {
            return None;
        }
        let mut inner = vec![self.optional.scan(access, table, false)?];
        match condition.reuse {
            InnerReuse::Materialize => inner = wrap("Materialize", inner),
            InnerReuse::Scan => {}
            _ => return None,
        }
        Some(join(
            "Nested Loop Left Join",
            None,
            vec![self.driver.path(access, outer, false)?],
            inner,
        ))
    }

    fn hash(&self, access: &Access<'_>, node: &Node, grouped: bool) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            method,
            condition,
        } = node
        else {
            return None;
        };
        let reversed = match method {
            JoinMethod::HashPairs {
                build_left, keys, ..
            } if keys.len() == 1 => *build_left,
            JoinMethod::Hash { outer, .. } if outer.len() == 1 => false,
            _ => return None,
        };
        let name = match (condition.output, condition.left_nulls.is_some(), reversed) {
            (JoinOutput::Matches, false, _) => "Hash Join",
            (JoinOutput::PreserveLeft { .. }, true, _) => "Hash Full Join",
            (JoinOutput::PreserveLeft { .. }, false, false) => "Hash Left Join",
            (JoinOutput::PreserveLeft { .. }, false, true) => "Hash Right Join",
            _ => return None,
        };
        let left = if grouped {
            result(outer)?
        } else {
            let (prefix, one, c) = singleton::nested(outer)?;
            if !c.lateral || c.output != JoinOutput::Matches || !c.predicates.is_empty() {
                return None;
            }
            join(
                "Nested Loop",
                None,
                self.prefix(access, prefix)?,
                result(one)?,
            )
        };
        let right = vec![self.probe.scan(access, table, false)?];
        let (a, b, probe, build) = if reversed {
            (&self.key, &self.parameter, right, left)
        } else {
            (&self.parameter, &self.key, left, right)
        };
        Some(join(
            name,
            Some(format!("  Hash Cond: ({a} = {b})")),
            probe,
            wrap("Hash", build),
        ))
    }

    pub(in super::super) fn render(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (filter, aggregate) = match node {
            Node::Aggregate { input, keys, .. } if keys.is_empty() => (project(input), true),
            _ => (node, false),
        };
        let Node::Filter { input, predicates } = filter else {
            return None;
        };
        let (base, tail, c) = singleton::nested(input)?;
        if predicates.len() != 1
            || !c.lateral
            || c.output != JoinOutput::Matches
            || !c.predicates.is_empty()
        {
            return None;
        }
        let outer = if let Some((prefix, group, c)) = singleton::nested(base) {
            if !c.lateral || c.output != JoinOutput::Matches || !c.predicates.is_empty() {
                return None;
            }
            join(
                "Nested Loop",
                None,
                self.prefix(access, prefix)?,
                self.hash(access, group, true)?,
            )
        } else {
            self.hash(access, base, false)?
        };
        let lines = join(
            "Nested Loop",
            Some(format!("  Join Filter: {}", self.filter)),
            outer,
            result(tail)?,
        );
        Some(if aggregate {
            wrap("Aggregate", lines)
        } else {
            lines
        })
    }
}
