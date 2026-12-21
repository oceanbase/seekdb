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

//! A pulled-up product has three different column orders: physical
//! scan order, hash output, and the outer row consumed by LATERAL.
use super::*;
use query::Predicate;

pub(in super::super) struct Labels {
    ranges: [Range; 5],
    fields: [Vec<String>; 5],
    key: String,
    filters: [String; 2],
    scan: Vec<String>,
    targets: Vec<String>,
}

fn output(columns: &[String]) -> String {
    format!("  Output: {}", columns.join(", "))
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b, RangeTableEntry::Derived {
            query: pair,
            lateral: false,
            ..
        }, RangeTableEntry::Derived {
            query: probe,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [c, d] = pair.relations.as_slice() else {
            return None;
        };
        let [e] = probe.relations.as_slice() else {
            return None;
        };
        let [filter] = q.filter.as_slice() else {
            return None;
        };
        let [base, _] = q.sources.roots.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Left,
            right,
            conditions,
            ..
        } = q.sources.get(*base)?
        else {
            return None;
        };
        let [key] = conditions.as_slice() else {
            return None;
        };
        let (_, 2, Predicate::Compare { left, right, .. }) =
            optional::split(q, *right, JoinKind::Inner)?
        else {
            return None;
        };
        let b_key = [left, right]
            .into_iter()
            .find(|e| matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0==1))?;
        let mut pushed = filter.clone();
        pushed.for_each_child_mut(|e| {
            if matches!(e, Expr::Column(_)) {
                *e = b_key.clone()
            }
        });
        let mut fields: [Vec<String>; 5] = Default::default();
        let mut outputs = vec![];
        let mut params = vec![];
        for t in &pair.projection {
            let label = r.plan_term(None, pair, &t.expression, true).ok()?;
            let group = match &t.expression {
                Expr::Column(ColumnRef::Column(v)) => 2 + v.relation.0,
                Expr::SignedInteger { .. } => 4,
                _ => return None,
            };
            fields.get_mut(group)?.push(label.clone());
            params.push(if group == 4 {
                format!("({label})")
            } else {
                label.clone()
            });
            outputs.push(label);
        }
        let mut names = vec![vec![], vec![], params];
        let mut scan = vec![];
        for t in &probe.projection {
            let Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(v),
            } = &t.expression
            else {
                return None;
            };
            let e = Expr::Column(ColumnRef::Column(v.clone()));
            let label = r.input_plan_term(q, &names, &e).ok()?;
            if v.relation.0 < 2 {
                fields[v.relation.0].push(label.clone());
            }
            scan.push(label);
        }
        if fields.iter().take(4).any(Vec::is_empty) {
            return None;
        }
        names[2] = outputs;
        let label = |p: &Predicate| {
            r.input_plan_term(q, &names, &Expr::Predicate(Box::new(p.clone())))
                .ok()
        };
        let key = label(key)?;
        let filters = [label(&pushed)?, label(filter)?];
        names.push(scan.iter().map(|s| format!("({s})")).collect());
        let targets = q
            .projection
            .iter()
            .map(|p| r.input_plan_term(q, &names, &p.expression).ok())
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            ranges: [
                Range::new(a)?,
                Range::new(b)?,
                Range::new(c)?,
                Range::new(d)?,
                Range::new(e)?,
            ],
            fields,
            key,
            filters,
            scan,
            targets,
        })
    }

    fn restricted(
        &self,
        access: &Access<'_>,
        node: &Node,
        i: usize,
        filter: &str,
    ) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        Some(vec![
            self.ranges[i].path(access, input, true)?,
            output(&self.fields[i]),
            format!("  Filter: {filter}"),
        ])
    }

    pub(in super::super) fn render(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (prefix, last, bind) = singleton::nested(node)?;
        if !bind.lateral || !bind.predicates.is_empty() || bind.output != JoinOutput::Matches {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Table(build),
            method: JoinMethod::Hash { .. },
            condition,
        } = project(prefix)
        else {
            return None;
        };
        if condition.output != JoinOutput::Matches || condition.predicates.len() != 1 {
            return None;
        }
        let Node::Join {
            outer: cross,
            inner: Inner::Table(driver),
            method: JoinMethod::NestedLoop { probe: None },
            condition: extend,
        } = outer.as_ref()
        else {
            return None;
        };
        let (b, d, pair) = singleton::nested(cross)?;
        if [extend, pair].iter().any(|c| {
            c.output != JoinOutput::Matches
                || !c.predicates.is_empty()
                || c.reuse != InnerReuse::Scan
        }) {
            return None;
        }
        let fields = |order: &[usize]| {
            output(
                &order
                    .iter()
                    .flat_map(|i| self.fields[*i].iter().cloned())
                    .collect::<Vec<_>>(),
            )
        };
        let mut restricted = vec!["Nested Loop".into(), fields(&[1, 3])];
        child(
            &mut restricted,
            self.restricted(access, b, 1, &self.filters[0])?,
        );
        child(
            &mut restricted,
            self.restricted(access, d, 3, &self.filters[1])?,
        );
        let mut outer = vec!["Nested Loop".into(), fields(&[1, 3, 0])];
        child(&mut outer, restricted);
        child(
            &mut outer,
            vec![self.ranges[0].scan(access, driver, true)?, fields(&[0])],
        );
        let mut inner = vec!["Hash".into(), fields(&[2])];
        child(
            &mut inner,
            vec![self.ranges[2].scan(access, build, true)?, fields(&[2])],
        );
        let mut hash = vec![
            "Hash Join".into(),
            fields(&[0, 2, 1, 3, 4]),
            format!("  Hash Cond: {}", self.key),
        ];
        child(&mut hash, outer);
        child(&mut hash, inner);
        let Node::Limit { input, .. } = last else {
            return None;
        };
        let (bound, items) = singleton::items(input)?;
        let Node::BindOuter { input } = bound else {
            return None;
        };
        if items.len() != self.scan.len()
            || !items
                .iter()
                .all(|i| matches!(i, ProjectionItem::Forward(_)))
        {
            return None;
        }
        let mut limit = vec![
            "Limit".into(),
            output(
                &self
                    .scan
                    .iter()
                    .map(|s| format!("({s})"))
                    .collect::<Vec<_>>(),
            ),
        ];
        child(
            &mut limit,
            vec![
                self.ranges[4].path(access, input, true)?,
                output(&self.scan),
            ],
        );
        let mut lines = vec!["Nested Loop".into(), output(&self.targets)];
        child(&mut lines, hash);
        child(&mut lines, limit);
        Some(lines)
    }
}
