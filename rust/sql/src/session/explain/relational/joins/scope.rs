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

pub(super) fn join(name: &str, detail: Option<String>, left: Vec<String>, right: Vec<String>) -> Vec<String> {
    let mut lines = vec![name.to_owned()];
    lines.extend(detail);
    child(&mut lines, left);
    child(&mut lines, right);
    lines
}

pub(super) fn wrap(name: &str, branch: Vec<String>) -> Vec<String> {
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

    fn hash(
        &self,
        access: &Access<'_>,
        node: &Node,
        grouped: bool,
        marker: Option<&Marker>,
    ) -> Option<Vec<String>> {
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
            if !c.lateral
                || c.output != JoinOutput::Matches
                || (marker.is_none() && !c.predicates.is_empty())
            {
                return None;
            }
            let probe = if let Some(m) = marker {
                m.scan(access, one, c.reuse)?
            } else {
                result(one)?
            };
            join("Nested Loop", None, self.prefix(access, prefix)?, probe)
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
                self.hash(access, group, true, None)?,
            )
        } else {
            self.hash(access, base, false, None)?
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

pub(in super::super) struct Marker {
    labels: Labels,
    source: Range,
    tail: Range,
    field: usize,
    key: String,
}

impl Marker {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b, sub, c, d] = q.relations.as_slice() else {
            return None;
        };
        let RangeTableEntry::Derived {
            query,
            lateral: true,
            ..
        } = sub
        else {
            return None;
        };
        let [table] = query.relations.as_slice() else {
            return None;
        };
        let [Predicate::NullTest {
            operand: Expr::Column(ColumnRef::Column(v)),
            negated: true,
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if v.relation.0 != 2 || !q.order.is_empty() || q.grouping.is_some() {
            return None;
        }
        let ColumnIdentity::Output(marker) = v.identity else {
            return None;
        };
        let (hash, 4, Predicate::Truth(Expr::Boolean(true))) =
            optional::split(q, q.sources.root_id()?, JoinKind::Inner)?
        else {
            return None;
        };
        let (dependent, 3, Predicate::Compare { left, right, .. }) =
            optional::split(q, hash, JoinKind::Left)?
        else {
            return None;
        };
        let (pair, 2, Predicate::Truth(Expr::Boolean(true))) =
            optional::split(q, dependent, JoinKind::Left)?
        else {
            return None;
        };
        optional::split(q, pair, JoinKind::Left)?;
        let (param, probe) = if matches!(left,Expr::Column(ColumnRef::Column(v)) if v.relation.0==2)
        {
            (left, right)
        } else {
            (right, left)
        };
        let Expr::Column(ColumnRef::Column(p)) = param else {
            return None;
        };
        let ColumnIdentity::Output(field) = p.identity else {
            return None;
        };
        let Expr::OuterColumn { levels: 1, value } = &query.projection.get(field.0)?.expression
        else {
            return None;
        };
        let key = r
            .plan_term(None, q, &Expr::Column(value.clone()), true)
            .ok()?;
        let marker = &query.projection.get(marker.0)?.expression;
        let literal = r.plan_term(None, query, marker, false).ok()?;
        let labels = Labels {
            driver: Range::new(a)?,
            optional: Range::new(b)?,
            probe: Range::new(c)?,
            key: r.plan_term(None, q, probe, true).ok()?,
            parameter: format!("({key})"),
            filter: format!("({literal} IS NOT NULL)"),
        };
        Some(Self {
            labels,
            source: Range::new(table)?,
            tail: Range::new(d)?,
            key,
            field: field.0,
        })
    }

    fn scan(&self, access: &Access<'_>, node: &Node, reuse: InnerReuse) -> Option<Vec<String>> {
        use scalar::PhysicalExprKind as Kind;
        let (guard, items) = singleton::items(node)?;
        let Node::Filter { input, predicates } = guard else {
            return None;
        };
        let [test] = predicates.as_slice() else {
            return None;
        };
        if !matches!(test.kind(), Kind::IsNotNull(e) if matches!(e.kind(),Kind::Constant(_))) {
            return None;
        }
        let Node::BindOuter { input } = input.as_ref() else {
            return None;
        };
        let scan = vec![
            self.source.path(access, input, false)?,
            format!("  Filter: {}", self.labels.filter),
        ];
        match reuse {
            InnerReuse::Scan => Some(scan),
            InnerReuse::MemoizeBinary {
                first,
                second: None,
            } if matches!(items.get(self.field),Some(ProjectionItem::Forward(k)) if *k==first) => {
                let mut lines = vec![
                    "Memoize".into(),
                    format!("  Cache Key: {}", self.key),
                    "  Cache Mode: binary".into(),
                ];
                child(&mut lines, scan);
                Some(lines)
            }
            _ => None,
        }
    }

    pub(in super::super) fn render(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        } = node
        else {
            return None;
        };
        if condition.output != JoinOutput::Matches || condition.lateral {
            return None;
        }
        let mut tail = vec![self.tail.scan(access, table, false)?];
        match condition.reuse {
            InnerReuse::Scan => {}
            InnerReuse::Materialize => tail = wrap("Materialize", tail),
            _ => return None,
        }
        Some(join(
            "Nested Loop",
            None,
            self.labels.hash(access, outer, false, Some(self))?,
            tail,
        ))
    }
}
