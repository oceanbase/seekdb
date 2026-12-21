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

//! Track restrictions through an independent nullable branch and a
//! filtered lateral probe. Show each filter at its physical location.
use super::*;
use query::Predicate;
use sql_types::postgres::identifier::quote;

struct Restriction {
    name: String,
    test: String,
}

pub(in super::super) struct Labels {
    ranges: [Range; 5],
    left: Restriction,
    right: Restriction,
    propagated: Restriction,
    link: String,
    alias: String,
    probe: Restriction,
    output: String,
}

fn column(p: &Predicate, index: usize) -> Option<&Expr> {
    let Predicate::Compare { left, right, .. } = p else {
        return None;
    };
    [left, right]
        .into_iter()
        .find(|e| matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0==index))
}

fn filtered(
    range: &Range,
    access: &Access<'_>,
    node: &Node,
    key: &Restriction,
) -> Option<Vec<String>> {
    let Node::Filter { input, predicates } = node else {
        return None;
    };
    if predicates.len() != 1 {
        return None;
    }
    Some(vec![
        range.path(access, input, true)?,
        format!("  Output: {}", key.name),
        format!("  Filter: {}", key.test),
    ])
}

fn nested(
    out: &str,
    left: Vec<String>,
    right: Vec<String>,
    preserve: bool,
    test: Option<&str>,
) -> Vec<String> {
    let mut lines = vec![
        if preserve {
            "Nested Loop Left Join".into()
        } else {
            "Nested Loop".into()
        },
        format!("  Output: {out}"),
    ];
    if let Some(t) = test {
        lines.push(format!("  Join Filter: {t}"))
    }
    child(&mut lines, left);
    child(&mut lines, right);
    lines
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b, c, d, sub] = q.relations.as_slice() else {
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
        let [target] = query.projection.as_slice() else {
            return None;
        };
        let Expr::OuterColumn {
            levels: 1,
            value: ColumnRef::Column(v),
        } = &target.expression
        else {
            return None;
        };
        if v.relation.0 != 3
            || query.limit.is_none()
            || !q.order.is_empty()
            || q.grouping.is_some()
            || q.projection.iter().any(|p| p.expression.depends_on_row())
        {
            return None;
        }
        let [test] = q.filter.as_slice() else {
            return None;
        };
        let (prefix, 3, link) = optional::split(q, *q.sources.roots.first()?, JoinKind::Left)?
        else {
            return None;
        };
        let (pair, 2, right) = optional::split(q, prefix, JoinKind::Left)? else {
            return None;
        };
        let (_, 1, left) = optional::split(q, pair, JoinKind::Inner)? else {
            return None;
        };
        let label = |e: &Expr| r.plan_term(None, q, e, true).ok();
        let restrict = |test: &Predicate, field: &Expr| {
            let mut p = test.clone();
            p.for_each_child_mut(|e| {
                if matches!(e, Expr::Column(_)) {
                    *e = field.clone()
                }
            });
            Some(Restriction {
                name: label(field)?,
                test: label(&Expr::Predicate(Box::new(p)))?,
            })
        };
        let propagated = column(link, 3)?;
        if !matches!(propagated,Expr::Column(ColumnRef::Column(key)) if key.catalog_id()==v.catalog_id())
        {
            return None;
        }
        Some(Self {
            ranges: [
                Range::new(a)?,
                Range::new(b)?,
                Range::new(c)?,
                Range::new(d)?,
                Range::new(table)?,
            ],
            left: restrict(left, column(left, 0)?)?,
            right: restrict(right, column(right, 2)?)?,
            propagated: restrict(right, propagated)?,
            link: label(&Expr::Predicate(Box::new(link.clone())))?,
            alias: quote(std::str::from_utf8(sub.visible_name()).ok()?.into()),
            probe: restrict(left, column(test, 4)?)?,
            output: q
                .projection
                .iter()
                .map(|p| label(&p.expression))
                .collect::<Option<Vec<_>>>()?
                .join(", "),
        })
    }

    pub(in super::super) fn render(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let [a, b, c, d, e] = &self.ranges;
        let (base, probe, lateral) = singleton::nested(node)?;
        let InnerReuse::MemoizeBinary {
            first,
            second: None,
        } = lateral.reuse
        else {
            return None;
        };
        let (pair, branch, outer) = singleton::nested(base)?;
        let (left, right, inner) = singleton::nested(branch)?;
        if !matches!(outer.output, JoinOutput::PreserveLeft { .. })
            || !matches!(inner.output, JoinOutput::PreserveLeft { .. })
            || outer.reuse != InnerReuse::Materialize
            || !outer.predicates.is_empty()
            || inner.predicates.len() != 1
            || !lateral.lateral
            || !lateral.predicates.is_empty()
        {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Table(b_table),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        } = pair
        else {
            return None;
        };
        if !condition.predicates.is_empty() || !matches!(condition.output, JoinOutput::Matches) {
            return None;
        }
        let alias = quote(b.alias.clone());
        let labels = access
            .binding(b_table)
            .ok()?
            .table
            .codec()
            .columns()
            .iter()
            .filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible)
            .map(|c| {
                Some(format!(
                    "{alias}.{}",
                    quote(String::from_utf8(c.name.clone()).ok()?)
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        let pair = nested(
            &self.left.name,
            filtered(a, access, outer, &self.left)?,
            vec![
                b.scan(access, b_table, true)?,
                format!("  Output: {}", labels.join(", ")),
            ],
            false,
            None,
        );
        let key = &self.propagated.name;
        let branch = nested(
            key,
            filtered(c, access, left, &self.right)?,
            filtered(d, access, right, &self.propagated)?,
            true,
            Some(&self.link),
        );
        let mut material = vec!["Materialize".into(), format!("  Output: {key}")];
        child(&mut material, branch);
        let prefix = nested(
            &format!("{}, {key}", self.left.name),
            pair,
            material,
            true,
            None,
        );

        let Node::Filter { input, predicates } = probe else {
            return None;
        };
        let Node::Limit {
            input, count: 1, ..
        } = input.as_ref()
        else {
            return None;
        };
        let (bound, items) = singleton::items(input)?;
        if predicates.len() != 1 || !matches!(items,[ProjectionItem::Forward(slot)] if *slot==first)
        {
            return None;
        }
        let Node::BindOuter { input } = bound else {
            return None;
        };
        let mut limit = vec!["Limit".into(), format!("  Output: ({key})")];
        child(
            &mut limit,
            vec![e.path(access, input, true)?, format!("  Output: {key}")],
        );
        let output = format!("  Output: {}", self.probe.name);
        let mut scan = vec![
            format!("Subquery Scan on {}", self.alias),
            output.clone(),
            format!("  Filter: {}", self.probe.test),
        ];
        child(&mut scan, limit);
        let mut memo = vec![
            "Memoize".into(),
            output,
            format!("  Cache Key: {key}"),
            "  Cache Mode: binary".into(),
        ];
        child(&mut memo, scan);
        Some(nested(&self.output, prefix, memo, false, None))
    }
}
