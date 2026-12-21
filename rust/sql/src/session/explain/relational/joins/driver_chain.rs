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

//! Follow a filtered driving scan through a left-deep nest of inner joins.
//! Each link retains its own comparisons, including empty products.
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    unique: bool,
    filters: Vec<String>,
    output: String,
    links: Vec<(Range, Vec<String>)>,
}
impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        if q.relations.len()<2 || q.filter.is_empty() || !q.filter.iter().all(|p|matches!(p,
            Predicate::NullTest{negated:true,operand:Expr::Column(ColumnRef::Column(v))} if v.relation.0==0))
            || !q.projection.iter().all(|t|matches!(&t.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0))
            || q.grouping.is_some() || !q.order.is_empty() || !q.subqueries.is_empty(){return None}
        let text = |p: &Predicate| {
            r.plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), true)
                .ok()
        };
        let mut links = vec![];
        let mut root = q.sources.single_root()?;
        while let Source::Join {
            kind: JoinKind::Inner,
            left,
            right,
            conditions,
            ..
        } = root
        {
            let Source::Table(i) = q.sources.get(*right)? else {
                return None;
            };
            links.push((
                Range::new(q.relations.get(i.0)?)?,
                conditions.iter().map(text).collect::<Option<_>>()?,
            ));
            root = q.sources.get(*left)?;
        }
        if !matches!(root,Source::Table(i) if i.0==0) || links.len() + 1 != q.relations.len() {
            return None;
        }
        let output = q
            .projection
            .iter()
            .map(|p| r.plan_term(None, q, &p.expression, true).ok())
            .collect::<Option<Vec<_>>>()?
            .join(", ");
        let unique = if let ([t], RangeTableEntry::Table(table)) =
            (q.projection.as_slice(), &q.relations[0])
        {
            let Expr::Column(ColumnRef::Column(v)) = &t.expression else {
                return None;
            };
            r.strict_join_key(table.id, table.only, &[v.catalog_id()?.0])
                .ok()?
        } else {
            false
        };
        Some(Self {
            unique,
            driver: Range::new(&q.relations[0])?,
            filters: q.filter.iter().map(text).collect::<Option<_>>()?,
            output,
            links,
        })
    }
    pub(in super::super) fn render(
        self,
        access: &Access<'_>,
        mut node: &Node,
    ) -> Option<Vec<String>> {
        if let ([(probe, on)], Some((outer, inner, c))) =
            (self.links.as_slice(), singleton::nested(node))
        {
            if c.output != JoinOutput::Matches
                || c.reuse != InnerReuse::Materialize
                || c.predicates.len() != 1
                || on.len() != 1
            {
                return None;
            }
            let (Node::Filter { input, predicates }, [ProjectionItem::Forward(_)]) =
                singleton::items(inner)?
            else {
                return None;
            };
            if predicates.len() != self.filters.len() {
                return None;
            }
            let output = format!("  Output: {}", self.output);
            let mut lines = vec!["Nested Loop".into(), output.clone()];
            if self.unique {
                lines.push("  Inner Unique: true".into())
            }
            lines.push(format!("  Join Filter: {}", on[0]));
            child(&mut lines, parameterized::scan(probe, access, outer)?);
            let mut buffer = vec!["Materialize".into(), output.clone()];
            child(
                &mut buffer,
                vec![
                    self.driver.path(access, input, true)?,
                    output,
                    format!("  Filter: {}", conjunction(&self.filters)),
                ],
            );
            child(&mut lines, buffer);
            return Some(lines);
        }
        let mut joins = vec![];
        for (rhs, on) in self.links {
            let Node::Join {
                outer,
                inner: Inner::Table(id),
                condition: c,
                method: JoinMethod::NestedLoop { probe: None },
            } = node
            else {
                return None;
            };
            if c.output != JoinOutput::Matches
                || c.left_nulls.is_some()
                || c.lateral
                || c.predicates.len() != on.len()
            {
                return None;
            }
            let mut lines = vec!["Nested Loop".into(), format!("  Output: {}", self.output)];
            if !on.is_empty() {
                lines.push(format!("  Join Filter: {}", conjunction(&on)))
            }
            let mut right = vec![
                rhs.scan(access, id, true)?,
                format!(
                    "  Output: {}",
                    parameterized::scan_fields(&rhs, access, id)?
                ),
            ];
            match c.reuse {
                InnerReuse::Materialize => right = scope::wrap("Materialize", right),
                InnerReuse::Scan => {}
                _ => return None,
            }
            joins.push((lines, right));
            node = outer;
        }
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        if predicates.len() != self.filters.len() {
            return None;
        }
        let mut scan = parameterized::scan(&self.driver, access, input)?;
        scan.push(format!("  Filter: {}", conjunction(&self.filters)));
        for (mut lines, right) in joins.into_iter().rev() {
            child(&mut lines, scan);
            child(&mut lines, right);
            scan = lines;
        }
        Some(scan)
    }
}
