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

//! Explain a buffered optional input with a local LATERAL probe.
//! An extra equijoin can consume the probe before its outer match test.
use super::scope::{join, wrap};
use super::*;
use query::Predicate;
use sql_types::postgres::identifier::quote;

pub(in super::super) struct Labels {
    driver: Range,
    left: Range,
    right: Range,
    key: String,
    scan: Range,
    filter: String,
    check: String,
    probe: String,
    cache: Vec<String>,
    extra: Option<(Range, String)>,
}

fn expressions(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Vec<String>> {
    q.projection
        .iter()
        .map(|p| r.plan_term(None, q, &p.expression, true).ok())
        .collect()
}

fn field(e: &Expr, relation: usize) -> Option<usize> {
    let Expr::OuterColumn {
        levels: 1,
        value: ColumnRef::Column(v),
    } = e
    else {
        return None;
    };
    let ColumnIdentity::Output(i) = v.identity else {
        return None;
    };
    (v.relation.0 == relation).then_some(i.0)
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [base, RangeTableEntry::Derived {
            query: pair,
            lateral: false,
            ..
        }, probe, rest @ ..] = q.relations.as_slice()
        else {
            return None;
        };
        let RangeTableEntry::Derived {
            query: sub,
            lateral: true,
            ..
        } = probe
        else {
            return None;
        };
        let [a, b] = pair.relations.as_slice() else {
            return None;
        };
        let [table] = sub.relations.as_slice() else {
            return None;
        };
        let [Predicate::Compare { left, right, .. }] = sub.filter.as_slice() else {
            return None;
        };
        let [projection] = q.projection.as_slice() else {
            return None;
        };
        if !matches!(projection.expression, Expr::Aggregate(_))
            || !q.filter.is_empty()
            || !q.order.is_empty()
        {
            return None;
        }
        let (_, 1, keys) = optional::split(pair, pair.sources.root_id()?, JoinKind::Left)? else {
            return None;
        };
        let Source::Join {
            left: prefix,
            right: branch,
            kind: JoinKind::Left,
            conditions,
            ..
        } = q.sources.get(q.sources.root_id()?)?
        else {
            return None;
        };
        let (_, 1, Predicate::Truth(Expr::Boolean(true))) =
            optional::split(q, *prefix, JoinKind::Left)?
        else {
            return None;
        };
        let [check] = conditions.as_slice() else {
            return None;
        };
        let mut names = vec![vec![], expressions(r, pair)?, expressions(r, sub)?];
        let local = |e: &Expr| {
            if let Some(i) = field(e, 1) {
                let source = &pair.projection.get(i)?.expression;
                let label = names[1].get(i)?.clone();
                Some(if matches!(source, Expr::Column(_)) {
                    label
                } else {
                    format!("({label})")
                })
            } else if matches!(e, Expr::Column(_)) {
                r.plan_term(None, sub, e, false).ok()
            } else {
                None
            }
        };
        let filter = format!("({} = {})", local(left)?, local(right)?);
        let alias = quote(std::str::from_utf8(probe.visible_name()).ok()?.into());
        let extra = match rest {
            [] => {
                for (i, t) in sub.projection.iter().enumerate() {
                    let name = quote(std::str::from_utf8(&t.display_name).ok()?.into());
                    names[2][i] = format!("{alias}.{name}");
                }
                None
            }
            [d] => {
                let (_, 3, Predicate::Compare { left, right, .. }) =
                    optional::split(q, *branch, JoinKind::Inner)?
                else {
                    return None;
                };
                let (outer, inner) = if matches!(left,Expr::Column(ColumnRef::Column(v)) if v.relation.0==3)
                {
                    (left, right)
                } else {
                    (right, left)
                };
                let label = |e| r.input_plan_term(q, &names, e).ok();
                Some((
                    Range::new(d)?,
                    format!("({} = {})", label(outer)?, label(inner)?),
                ))
            }
            _ => return None,
        };
        Some(Self {
            driver: Range::new(base)?,
            left: Range::new(a)?,
            right: Range::new(b)?,
            scan: Range::new(table)?,
            key: r
                .plan_term(None, pair, &Expr::Predicate(Box::new(keys.clone())), true)
                .ok()?,
            check: r
                .input_plan_term(q, &names, &Expr::Predicate(Box::new(check.clone())))
                .ok()?,
            filter,
            probe: alias,
            cache: names[1]
                .iter()
                .zip(&pair.projection)
                .map(|(label, p)| {
                    if matches!(p.expression, Expr::Column(_)) {
                        label.clone()
                    } else {
                        format!("({label})")
                    }
                })
                .collect(),
            extra,
        })
    }

    fn scan(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = project(node) else {
            return None;
        };
        use scalar::PhysicalExprKind as Kind;
        match predicates.first()?.kind() {
            Kind::Call { function, .. } if function.comparison() == Some(query::Comparison::Eq) => {
            }
            Kind::NativeCompare(query::Comparison::Eq, ..) => {}
            _ => return None,
        }
        if predicates.len() != 1 {
            return None;
        }
        let Node::BindOuter { input } = input.as_ref() else {
            return None;
        };
        Some(vec![
            self.scan.path(access, input, false)?,
            format!("  Filter: {}", self.filter),
        ])
    }

    fn probe(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = project(node) else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        let Node::BindOuter { input } = input.as_ref() else {
            return None;
        };
        if let Some((range, key)) = &self.extra {
            let Node::Join {
                outer,
                inner: Inner::Table(table),
                method:
                    JoinMethod::HashPairs {
                        build_left: true,
                        keys,
                        ..
                    },
                condition,
            } = input.as_ref()
            else {
                return None;
            };
            if keys.len() != 1 || condition.output != JoinOutput::Matches {
                return None;
            }
            let mut lines = vec![
                "Hash Join".into(),
                format!("  Hash Cond: {key}"),
                format!("  Join Filter: {}", self.check),
            ];
            child(&mut lines, vec![range.scan(access, table, false)?]);
            child(&mut lines, wrap("Hash", self.scan(access, outer)?));
            Some(lines)
        } else {
            let mut lines = vec![
                format!("Subquery Scan on {}", self.probe),
                format!("  Filter: {}", self.check),
            ];
            child(&mut lines, self.scan(access, input)?);
            Some(lines)
        }
    }

    pub(in super::super) fn render(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Aggregate { input, keys, .. } = node else {
            return None;
        };
        let (driver, branch, top) = singleton::nested(project(input))?;
        let (pair, probe, dep) = singleton::nested(branch)?;
        if !keys.is_empty()
            || top.reuse != InnerReuse::Materialize
            || !dep.lateral
            || !dep.predicates.is_empty()
            || !matches!(top.output, JoinOutput::PreserveLeft { .. })
            || !matches!(dep.output, JoinOutput::PreserveLeft { .. })
        {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            method:
                JoinMethod::Hash { .. }
                | JoinMethod::HashPairs {
                    build_left: false, ..
                },
            condition,
        } = project(pair)
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
        {
            return None;
        }
        let rows = join(
            "Hash Left Join",
            Some(format!("  Hash Cond: {}", self.key)),
            vec![self.left.path(access, outer, false)?],
            wrap("Hash", vec![self.right.scan(access, table, false)?]),
        );
        let mut inner = self.probe(access, probe)?;
        if let InnerReuse::MemoizeBinary { first, second } = dep.reuse {
            let mut keys = vec![self.cache.get(first.0)?.clone()];
            if let Some(slot) = second {
                keys.push(self.cache.get(slot.0)?.clone());
            }
            let mut memo = vec![
                "Memoize".into(),
                format!("  Cache Key: {}", keys.join(", ")),
                "  Cache Mode: binary".into(),
            ];
            child(&mut memo, inner);
            inner = memo;
        }
        let body = join("Nested Loop Left Join", None, rows, inner);
        Some(wrap(
            "Aggregate",
            join(
                "Nested Loop Left Join",
                None,
                vec![self.driver.path(access, driver, false)?],
                wrap("Materialize", body),
            ),
        ))
    }
}
