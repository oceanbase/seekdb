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

//! Explain a product with two independent restrictions after join
//! reordering. Intermediate outputs follow the physical scan order.
use super::*;
use query::Predicate;

struct Scan {
    range: Range,
    fields: Vec<String>,
}

pub(in super::super) struct Labels {
    scans: [Scan; 4],
    targets: Vec<String>,
    key: String,
    a_filter: String,
    b_filter: String,
}

pub(super) fn split<'a>(
    q: &'a Query<'_>,
    id: SourceId,
    expected: JoinKind,
) -> Option<(SourceId, usize, &'a Predicate)> {
    let Source::Join {
        kind,
        left,
        right,
        conditions,
        ..
    } = q.sources.get(id)?
    else {
        return None;
    };
    if *kind != expected {
        return None;
    }
    let Source::Table(i) = q.sources.get(*right)? else {
        return None;
    };
    let [p] = conditions.as_slice() else {
        return None;
    };
    Some((*left, i.0, p))
}

fn output(fields: &[String]) -> String {
    format!("  Output: {}", fields.join(", "))
}

impl Scan {
    fn rows(&self, access: &Access<'_>, node: &Node, filter: Option<&str>) -> Option<Vec<String>> {
        let (node, test) = match node {
            Node::Filter { input, predicates } if predicates.len() == 1 => {
                (input.as_ref(), Some(filter?))
            }
            _ if filter.is_none() => (node, None),
            _ => return None,
        };
        let mut lines = vec![self.range.path(access, node, true)?, output(&self.fields)];
        if let Some(test) = test {
            lines.push(format!("  Filter: {test}"));
        }
        Some(lines)
    }
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        if q.relations.len() != 4
            || !q.order.is_empty()
            || !q.filter.is_empty()
            || q.grouping.is_some()
        {
            return None;
        }
        let (right, d, key) = split(q, q.sources.root_id()?, JoinKind::Left)?;
        let (pair, c, f) = split(q, right, JoinKind::Right)?;
        let (first, b, g) = split(q, pair, JoinKind::Inner)?;
        let Source::Table(a) = q.sources.get(first)? else {
            return None;
        };
        let mut scans = q
            .relations
            .iter()
            .map(|e| {
                Some(Scan {
                    range: Range::new(e)?,
                    fields: vec![],
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let mut targets = vec![];
        for p in &q.projection {
            let Expr::Column(ColumnRef::Column(v)) = &p.expression else {
                return None;
            };
            let label = r.plan_term(None, q, &p.expression, true).ok()?;
            scans.get_mut(v.relation.0)?.fields.push(label.clone());
            targets.push(label);
        }
        if scans.iter().any(|s| s.fields.is_empty()) {
            return None;
        }
        let mut inputs = scans.into_iter().map(Some).collect::<Vec<_>>();
        let mut take = |i: usize| inputs.get_mut(i)?.take();
        let term = |p: &Predicate| {
            r.plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), true)
                .ok()
        };
        Some(Self {
            scans: [take(a.0)?, take(b)?, take(c)?, take(d)?],
            targets,
            key: term(key)?,
            a_filter: term(f)?,
            b_filter: term(g)?,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (driver, body, top) = singleton::nested(node)?;
        if top.reuse != InnerReuse::Materialize
            || !top.predicates.is_empty()
            || !matches!(top.output, JoinOutput::PreserveLeft { .. })
        {
            return None;
        }
        let (joined, tail, product) = singleton::nested(body)?;
        if !product.predicates.is_empty()
            || product.output != JoinOutput::Matches
            || product.reuse != InnerReuse::Scan
        {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = joined
        else {
            return None;
        };
        if condition.predicates.len() != 1
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.reuse != InnerReuse::Scan
        {
            return None;
        }
        let [a, b, c, d] = self.scans;
        let mut fields = b.fields.clone();
        fields.extend_from_slice(&d.fields);
        let mut pair = vec![
            "Nested Loop Left Join".into(),
            output(&fields),
            format!("  Join Filter: {}", self.key),
        ];
        child(&mut pair, b.rows(access, outer, Some(&self.b_filter))?);
        child(
            &mut pair,
            vec![d.range.scan(access, table, true)?, output(&d.fields)],
        );
        fields.extend_from_slice(&a.fields);
        let mut cross = vec!["Nested Loop".into(), output(&fields)];
        child(&mut cross, pair);
        child(&mut cross, a.rows(access, tail, Some(&self.a_filter))?);
        let mut replay = vec!["Materialize".into(), output(&fields)];
        child(&mut replay, cross);
        let mut rows = vec!["Nested Loop Left Join".into(), output(&self.targets)];
        child(&mut rows, c.rows(access, driver, None)?);
        child(&mut rows, replay);
        Some(rows)
    }
}
