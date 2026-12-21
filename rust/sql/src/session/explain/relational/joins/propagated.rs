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

//! Preserve relation and expression names through the permutation of
//! a projected equality chain. Render only the physical driving path.
use super::{super::quote, *};
use parameterized::{scan, scan_fields};
use query::Predicate;
use singleton::nested;

pub(in crate::session::explain) struct Labels {
    ranges: [Range; 5],
    key: [String; 4],
    residual: String,
    other: String,
    domain: String,
    base: String,
    local: String,
    source: String,
    fields: Vec<String>,
    values: Vec<String>,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b, c, d, RangeTableEntry::Derived { query: sub, .. }] = q.relations.as_slice()
        else {
            return None;
        };
        let [driver, RangeTableEntry::Derived {
            query: result,
            lateral: true,
            alias,
            column_aliases,
            ..
        }] = sub.relations.as_slice()
        else {
            return None;
        };
        let [field] = sub.projection.as_slice() else {
            return None;
        };
        let Expr::Call {
            function: query::Function::DomainCast(..),
            return_type,
            ..
        } = &field.expression
        else {
            return None;
        };
        let [out] = q.projection.as_slice() else {
            return None;
        };
        if !matches!(&out.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==4) {
            return None;
        }
        let [filter @ Predicate::Compare { left, right, .. }] = q.filter.as_slice() else {
            return None;
        };
        let term = |e: &Expr| r.plan_term(None, q, e, true).ok();
        let var = |e: &Expr| match e {
            Expr::Column(ColumnRef::Column(v)) => Some(v.relation.0),
            _ => None,
        };
        let other = term(if var(left)? == 0 { left } else { right })?;
        let mut key = [None, None, None, None];
        for (_, source) in &q.sources.nodes {
            let Source::Join { conditions, .. } = source else {
                continue;
            };
            let [Predicate::Compare { left, right, .. }] = conditions.as_slice() else {
                return None;
            };
            for e in [left, right] {
                if let Some(entry) = key.get_mut(var(e)?) {
                    *entry = Some(term(e)?)
                }
            }
        }
        let [Some(a_key), Some(b_key), Some(c_key), Some(d_key)] = key else {
            return None;
        };
        let source = quote(String::from_utf8(alias.to_vec()).ok()?);
        let mut fields = Vec::new();
        let mut values = Vec::new();
        for (i, col) in result.projection.iter().enumerate() {
            let name = column_aliases.get(i).unwrap_or(&col.display_name);
            fields.push(format!(
                "{source}.{}",
                quote(String::from_utf8(name.to_vec()).ok()?)
            ));
            values.push(r.plan_term(Some(sub), result, &col.expression, true).ok()?);
        }
        let [p] = sub.filter.as_slice() else {
            return None;
        };
        Some(Self {
            ranges: [
                Range::new(a)?,
                Range::new(b)?,
                Range::new(c)?,
                Range::new(d)?,
                Range::new(driver)?,
            ],
            key: [a_key, b_key, c_key, d_key],
            residual: term(&Expr::Predicate(Box::new(filter.clone())))?,
            other,
            source,
            fields,
            values,
            domain: r.plan_term(Some(q), sub, &field.expression, true).ok()?,
            base: r.format_type(return_type.base_type().oid(), None).ok()?,
            local: r
                .plan_term(Some(q), sub, &Expr::Predicate(Box::new(p.clone())), true)
                .ok()?,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (driver, branch, drive) = nested(project(node))?;
        let (pair, last, _) = nested(branch)?;
        let (joined, local, join) = nested(pair)?;
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            method: JoinMethod::HashPairs {
                build_left: true, ..
            },
            ..
        } = joined
        else {
            return None;
        };
        let (seed, probe, lookup) = nested(outer)?;
        let Node::Scan {
            table: id,
            access:
                plan::ScanAccess::Secondary {
                    key: plan::IndexSearch::Outer { .. },
                    ..
                },
        } = probe
        else {
            return None;
        };
        if !drive.lateral || !lookup.lateral || join.predicates.len() != 1 {
            return None;
        }
        let (result, _) = singleton::items(seed)?;
        let (bound, items) = singleton::items(result)?;
        if !matches!(bound, Node::BindOuter { .. }) || items.len() != self.values.len() {
            return None;
        }
        let [a, b, c, d, e] = &self.ranges;
        let [x, y, z, w] = &self.key;
        let Self {
            other,
            domain,
            base,
            source,
            mut fields,
            ..
        } = self;
        fields.push(domain.clone());
        let mut result = vec![
            format!("Subquery Scan on {source}"),
            format!("  Output: {}", fields.join(", ")),
        ];
        child(
            &mut result,
            vec![
                "Result".into(),
                format!("  Output: {}", self.values.join(", ")),
            ],
        );
        let fact = vec![
            a.path(access, probe, true)?,
            format!("  Output: {}", scan_fields(a, access, id)?),
            format!("  Index Cond: ({x} = (({domain}))::{base})"),
        ];
        let mut probe = vec!["Nested Loop".into(), format!("  Output: {x}, {other}")];
        child(&mut probe, result);
        child(&mut probe, fact);
        let mut build = vec!["Hash".into(), format!("  Output: {x}, {other}")];
        child(&mut build, probe);
        let mut hash = vec![
            "Hash Join".into(),
            format!("  Output: {x}, {other}, {y}"),
            format!("  Hash Cond: ({y} = {x})"),
        ];
        child(
            &mut hash,
            vec![
                b.scan(access, table, true)?,
                format!("  Output: {}", scan_fields(b, access, table)?),
            ],
        );
        child(&mut hash, build);
        let filtered = |range: &Range, node: &Node, test: String| {
            let Node::Filter { input, predicates } = node else {
                return None;
            };
            if predicates.len() != 1 {
                return None;
            }
            let mut lines = scan(range, access, input)?;
            lines.push(format!("  Filter: {test}"));
            Some(lines)
        };
        let mut pair = vec![
            "Nested Loop".into(),
            format!("  Output: {x}, {y}, {w}"),
            format!("  Join Filter: {}", self.residual),
        ];
        child(&mut pair, hash);
        child(
            &mut pair,
            filtered(d, local, format!("({w} = ({domain})::{base})"))?,
        );
        let mut tail = vec!["Nested Loop".into(), format!("  Output: {x}, {y}")];
        child(&mut tail, pair);
        child(
            &mut tail,
            filtered(c, last, format!("({z} = ({domain})::{base})"))?,
        );
        let mut root = vec!["Nested Loop".into(), format!("  Output: {domain}")];
        child(&mut root, filtered(e, driver, self.local)?);
        child(&mut root, tail);
        Some(root)
    }
}
