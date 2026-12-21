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

//! Attribute a parameterized index range to the nullable projection
//! which supplied it, carrying its label through empty inner scans.
use super::super::quote;
use super::*;
use executor::plan::{IndexSearch, ScanAccess};
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    build: Range,
    range: Range,
    empty: Vec<(Range, String)>,
    probe: String,
    key: String,
    value: String,
    field: String,
    output: String,
    unique: bool,
}

fn label(range: &Range, name: &[u8]) -> Option<String> {
    Some(format!(
        "{}.{}",
        quote(range.alias.clone()),
        quote(std::str::from_utf8(name).ok()?.to_owned())
    ))
}
fn output(s: &str) -> String {
    format!("  Output: {s}")
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, RangeTableEntry::Derived {
            query: b,
            lateral: false,
            ..
        }, middle @ .., end] = q.relations.as_slice()
        else {
            return None;
        };
        if !q.filter.is_empty()
            || !q.order.is_empty()
            || q.grouping.is_some()
            || !b.filter.is_empty()
        {
            return None;
        }
        let [entry @ RangeTableEntry::Table(table)] = b.relations.as_slice() else {
            return None;
        };
        let driver = Range::new(a)?;
        let build = Range::new(entry)?;
        let range = Range::new(end)?;
        let field = |i| {
            let mut entries = q.projection.iter().filter(
                |p| matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==i),
            );
            let entry = entries.next()?;
            (entries.next().is_none() && !entry.explicit_alias)
                .then_some(entry.display_name.as_ref())
        };
        let Source::Join {
            left,
            conditions,
            kind: JoinKind::Left,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(l)),
            right: Expr::Column(ColumnRef::Column(h)),
            operator,
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        if !matches!(
            codegen::key_comparison(*operator)?,
            query::Comparison::Lt
                | query::Comparison::Le
                | query::Comparison::Gt
                | query::Comparison::Ge
        ) {
            return None;
        }
        let (param, indexed) = if l.relation.0 == 1 { (l, h) } else { (h, l) };
        if param.relation.0 != 1 || indexed.relation.0 + 1 != q.relations.len() {
            return None;
        }
        let ColumnIdentity::Output(slot) = param.identity else {
            return None;
        };
        let value = r
            .plan_term(None, b, &b.projection.get(slot.0)?.expression, true)
            .ok()?;
        let mut empty = vec![];
        let mut join = q.sources.get(*left)?;
        for (i, entry) in middle.iter().enumerate().rev() {
            let Source::Join {
                left,
                conditions,
                kind: JoinKind::Left,
                ..
            } = join
            else {
                return None;
            };
            if !matches!(
                conditions.as_slice(),
                [Predicate::Truth(Expr::Boolean(false))]
            ) {
                return None;
            }
            let rel = Range::new(entry)?;
            let name = label(&rel, field(i + 2)?)?;
            empty.push((rel, name));
            join = q.sources.get(*left)?;
        }
        let Source::Join {
            conditions,
            kind: JoinKind::Left,
            ..
        } = join
        else {
            return None;
        };
        let [Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(l)),
            right: Expr::Column(ColumnRef::Column(h)),
            operator,
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        if codegen::key_comparison(*operator)? != query::Comparison::Eq {
            return None;
        }
        let (probe, inner) = if l.relation.0 == 0 { (l, h) } else { (h, l) };
        if probe.relation.0 != 0 || inner.relation.0 != 1 {
            return None;
        }
        let ColumnIdentity::Output(k) = inner.identity else {
            return None;
        };
        let projected = b.projection.get(k.0)?;
        let Expr::Column(ColumnRef::Column(v)) = &projected.expression else {
            return None;
        };
        let unique = r
            .strict_join_key(table.id, table.only, &[v.catalog_id()?.0])
            .ok()?;
        let key = if projected.explicit_alias {
            r.plan_term(None, b, &projected.expression, true).ok()?
        } else {
            label(&build, &projected.display_name)?
        };
        if !q.projection.iter().any(|p| {
            matches!(&p.expression, Expr::Column(ColumnRef::Column(v))
            if v.relation == probe.relation && v.identity == probe.identity)
        }) {
            return None;
        }
        let probe = label(&driver, field(0)?)?;
        let target = label(&range, field(indexed.relation.0)?)?;
        let output = q
            .projection
            .iter()
            .map(|p| {
                let Expr::Column(ColumnRef::Column(v)) = &p.expression else {
                    return None;
                };
                match v.relation.0 {
                    0 => Some(probe.clone()),
                    1 if v.identity == inner.identity => Some(key.clone()),
                    1 if v.identity == param.identity => Some(format!("({value})")),
                    i if i == indexed.relation.0 => Some(target.clone()),
                    i => Some(empty.get(q.relations.len().checked_sub(i + 2)?)?.1.clone()),
                }
            })
            .collect::<Option<Vec<_>>>()?
            .join(", ");
        Some(Self {
            driver,
            build,
            range,
            empty,
            probe,
            key,
            value,
            field: target,
            output,
            unique,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (mut outer, scan, condition) = singleton::nested(node)?;
        let Node::Scan {
            access:
                ScanAccess::Secondary {
                    key: IndexSearch::OuterRange { slot, comparison },
                    ..
                },
            ..
        } = scan
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. }) || !condition.lateral {
            return None;
        }
        let mut lookup = vec![
            self.range.path(access, scan, true)?,
            output(&self.field),
            format!(
                "  Index Cond: ({} {} ({}))",
                self.field,
                comparison.symbol(),
                self.value
            ),
        ];
        match condition.reuse {
            InnerReuse::MemoizeBinary {
                first,
                second: None,
            } if first == *slot => {
                let mut cache = vec![
                    "Memoize".into(),
                    output(&self.field),
                    format!("  Cache Key: ({})", self.value),
                    "  Cache Mode: binary".into(),
                ];
                child(&mut cache, lookup);
                lookup = cache;
            }
            InnerReuse::Scan => (),
            _ => return None,
        }
        for _ in &self.empty {
            let Node::Join {
                outer: left,
                inner: Inner::Table(_),
                condition,
                method: JoinMethod::NestedLoop { probe: None },
            } = outer
            else {
                return None;
            };
            if condition.reuse != InnerReuse::Empty
                || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            {
                return None;
            }
            outer = left;
        }
        let Node::Join {
            outer: driver,
            inner: Inner::Query(b),
            method:
                JoinMethod::Hash { .. }
                | JoinMethod::HashPairs {
                    build_left: false, ..
                },
            condition,
        } = outer
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. }) {
            return None;
        }
        let (build, items) = singleton::items(&b.root)?;
        if !items
            .iter()
            .any(|i| matches!(i, ProjectionItem::Constant(_)))
        {
            return None;
        }
        let mut hash = vec![
            "Hash".into(),
            output(&format!("{}, ({})", self.key, self.value)),
        ];
        child(
            &mut hash,
            vec![
                self.build.path(access, build, true)?,
                output(&format!("{}, {}", self.key, self.value)),
            ],
        );
        let mut fields = format!("{}, {}, ({})", self.probe, self.key, self.value);
        let mut lines = vec!["Hash Left Join".into(), output(&fields)];
        if self.unique {
            lines.push("  Inner Unique: true".into())
        }
        lines.push(format!("  Hash Cond: ({} = {})", self.probe, self.key));
        child(
            &mut lines,
            vec![self.driver.path(access, driver, true)?, output(&self.probe)],
        );
        child(&mut lines, hash);
        for (rel, name) in self.empty.into_iter().rev() {
            fields.push_str(&format!(", {name}"));
            let mut join = vec![
                "Nested Loop Left Join".into(),
                output(&fields),
                "  Join Filter: false".into(),
            ];
            child(&mut join, lines);
            child(
                &mut join,
                vec![
                    "Result".into(),
                    output(&name),
                    format!("  Replaces: Scan on {}", quote(rel.alias)),
                    "  One-Time Filter: false".into(),
                ],
            );
            lines = join;
        }
        Some(scope::join(
            "Nested Loop Left Join",
            Some(output(&self.output)),
            lines,
            lookup,
        ))
    }
}
