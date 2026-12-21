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

//! Labels for an indexed pair joined to a buffered non-null range.
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    ranges: [Range; 3],
    parameter: String,
    test: String,
    bound: String,
    fallback: Option<Box<super::Labels>>,
}

fn pair(test: &Predicate, inner: usize) -> Option<(&Expr, &Expr)> {
    let Predicate::Compare {
        operator,
        left,
        right,
        ..
    } = test
    else {
        return None;
    };
    if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    let (Expr::Column(ColumnRef::Column(x)), Expr::Column(ColumnRef::Column(y))) = (left, right)
    else {
        return None;
    };
    match (x.relation.0, y.relation.0) {
        (0, i) if i == inner => Some((left, right)),
        (i, 0) if i == inner => Some((right, left)),
        _ => None,
    }
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b, c] = q.relations.as_slice() else {
            return None;
        };
        let [Predicate::NullTest {
            operand,
            negated: true,
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if !matches!(operand,Expr::Column(ColumnRef::Column(v)) if v.relation.0==2)
            || q.grouping.is_some()
            || !q.order.is_empty()
        {
            return None;
        }
        let Source::Join {
            kind: JoinKind::Inner,
            left,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [test] = conditions.as_slice() else {
            return None;
        };
        let (x, y) = pair(test, 2)?;
        let Source::Join {
            kind: JoinKind::Inner,
            conditions,
            ..
        } = q.sources.get(*left)?
        else {
            return None;
        };
        let [probe] = conditions.as_slice() else {
            return None;
        };
        let term = |e: &Expr| r.plan_term(None, q, e, true).ok();
        Some(Self {
            ranges: [Range::new(a)?, Range::new(b)?, Range::new(c)?],
            parameter: term(pair(probe, 1)?.0)?,
            test: format!("({} = {})", term(x)?, term(y)?),
            bound: r.local_plan_term(q, 2, operand).ok()?,
            fallback: super::Labels::capture(r, q).map(Box::new),
        })
    }
    fn plan(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, tail, join) = singleton::nested(project(node))?;
        let (scan, probe, lookup) = singleton::nested(outer)?;
        if !lookup.lateral
            || !lookup.predicates.is_empty()
            || join.predicates.len() != 1
            || join.reuse != InnerReuse::Materialize
            || !matches!(
                tail,
                Node::Scan {
                    access: plan::ScanAccess::Secondary {
                        key: plan::IndexSearch::SignedRange {
                            lower: i64::MIN,
                            upper: i64::MAX
                        },
                        ..
                    },
                    ..
                }
            )
        {
            return None;
        }
        let [a, b, c] = &self.ranges;
        let left = scope::join(
            "Nested Loop",
            None,
            vec![a.path(access, scan, false)?],
            lookup_order::lookup(access, b, probe, &self.parameter)?,
        );
        let right = scope::wrap(
            "Materialize",
            vec![
                c.path(access, tail, false)?,
                format!("  Index Cond: ({} IS NOT NULL)", self.bound),
            ],
        );
        Some(scope::join(
            "Nested Loop",
            Some(format!("  Join Filter: {}", self.test)),
            left,
            right,
        ))
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        self.plan(access, node)
            .or_else(|| self.fallback?.render(access, node))
    }
}
