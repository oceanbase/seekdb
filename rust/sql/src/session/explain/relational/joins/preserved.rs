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

//! Explain filtering of a prefix below a preserved singleton.
use super::*;
use query::Predicate;

pub(in super::super) struct Labels {
    driver: Range,
    optional: Range,
    product: Range,
    between: String,
    test: String,
    scan: String,
}

fn constant(e: &RangeTableEntry<'_>) -> Option<String> {
    let RangeTableEntry::Derived { query, .. } = e else {
        return None;
    };
    let [item] = query.projection.as_slice() else {
        return None;
    };
    let Expr::SignedInteger { value, .. } = item.expression else {
        return None;
    };
    query.relations.is_empty().then(|| value.to_string())
}

pub(super) fn replay(lines: Vec<String>, reuse: InnerReuse) -> Option<Vec<String>> {
    match reuse {
        InnerReuse::Scan => Some(lines),
        InnerReuse::Materialize => {
            let mut rows = vec!["Materialize".into()];
            child(&mut rows, lines);
            Some(rows)
        }
        _ => None,
    }
}
impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        if !q.filter.is_empty() || !q.order.is_empty() || q.grouping.is_some() {
            return None;
        }
        let (prefix, last, restriction) =
            optional::split(q, q.sources.root_id()?, JoinKind::Right)?;
        let (middle, extra, guard) = optional::split(q, prefix, JoinKind::Inner)?;
        let (pair, one, empty) = optional::split(q, middle, JoinKind::Left)?;
        let (first, b, test) = optional::split(q, pair, JoinKind::Left)?;
        let Source::Table(a) = q.sources.get(first)? else {
            return None;
        };
        if !matches!(
            empty,
            Predicate::Truth(
                Expr::Null
                    | Expr::Call {
                        function: query::Function::Cast,
                        ..
                    }
            )
        ) {
            return None;
        }
        let mut aliases = vec![vec![]; q.relations.len()];
        *aliases.get_mut(one)? = vec![format!("({})", constant(q.relations.get(one)?)?)];
        let between = r
            .input_plan_term(q, &aliases, &Expr::Predicate(Box::new(guard.clone())))
            .ok()?;
        let mut scan = restriction.clone();
        let RangeTableEntry::Derived { query, .. } = q.relations.get(last)? else {
            return None;
        };
        let value = &query.projection.first()?.expression;
        scan.for_each_child_mut(|e| {
            if matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0==last) {
                *e = value.clone()
            }
        });
        Some(Self {
            driver: Range::new(q.relations.get(a.0)?)?,
            optional: Range::new(q.relations.get(b)?)?,
            product: Range::new(q.relations.get(extra)?)?,
            between,
            test: r
                .plan_term(None, q, &Expr::Predicate(Box::new(test.clone())), true)
                .ok()?,
            scan: r
                .plan_term(None, q, &Expr::Predicate(Box::new(scan)), false)
                .ok()?,
        })
    }

    fn branch(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        let (pair, one, middle) = singleton::nested(input)?;
        if predicates.len() != 1
            || middle.reuse != InnerReuse::Empty
            || !matches!(project(one), Node::OneRow)
        {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = pair
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.predicates.len() != 1
        {
            return None;
        }
        let Node::Filter { input, predicates } = outer.as_ref() else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        let mut lines = vec![
            "Nested Loop Left Join".into(),
            format!("  Join Filter: {}", self.test),
        ];
        child(
            &mut lines,
            vec![
                self.driver.path(access, input, false)?,
                format!("  Filter: {}", self.scan),
            ],
        );
        child(
            &mut lines,
            replay(
                vec![self.optional.scan(access, table, false)?],
                condition.reuse,
            )?,
        );
        let mut rows = vec![
            "Nested Loop Left Join".into(),
            "  Join Filter: NULL::boolean".into(),
            format!("  Filter: {}", self.between),
        ];
        child(&mut rows, lines);
        child(
            &mut rows,
            vec!["Result".into(), "  One-Time Filter: false".into()],
        );
        Some(rows)
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (one, body, top) = singleton::nested(node)?;
        if !matches!(project(one), Node::OneRow)
            || !matches!(top.output, JoinOutput::PreserveLeft { .. })
            || !top.predicates.is_empty()
        {
            return None;
        }
        let Node::Join {
            outer,
            inner,
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = project(body)
        else {
            return None;
        };
        if !condition.predicates.is_empty() || condition.output != JoinOutput::Matches {
            return None;
        }
        let (lhs, rhs) = match inner {
            Inner::Table(table) => (
                self.branch(access, outer)?,
                vec![self.product.scan(access, table, false)?],
            ),
            Inner::Query(plan) => (
                vec![self.product.path(access, outer, false)?],
                self.branch(access, &plan.root)?,
            ),
        };
        let mut product = vec!["Nested Loop".into()];
        child(&mut product, lhs);
        child(&mut product, replay(rhs, condition.reuse)?);
        let mut rows = vec!["Nested Loop Left Join".into()];
        child(&mut rows, vec!["Result".into()]);
        child(&mut rows, product);
        Some(rows)
    }
}

pub(in crate::session::explain) struct Gate {
    left: Range,
    right: Range,
    filter: String,
}

impl Gate {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [p] = q.filter.as_slice() else {
            return None;
        };
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Right,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        if !matches!(
            conditions.as_slice(),
            [query::Predicate::Truth(Expr::Boolean(true))]
        ) || !q.order.is_empty()
            || p.any_child(Expr::depends_on_row)
        {
            return None;
        }
        let a = match a {
            RangeTableEntry::Derived { query, .. } if query.relations.len() == 1 => {
                &query.relations[0]
            }
            table => table,
        };
        let filter = r
            .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), true)
            .ok()?;
        Some(Self {
            left: Range::new(a)?,
            right: Range::new(b)?,
            filter,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        let [test] = predicates.as_slice() else {
            return None;
        };
        let (outer, inner, c) = singleton::nested(input)?;
        if !scalar::startup_test(test)
            || !matches!(c.output, JoinOutput::PreserveLeft { .. })
            || !c.predicates.is_empty()
            || c.left_nulls.is_some()
            || c.reuse != InnerReuse::Materialize
        {
            return None;
        }
        let mut rows = vec![
            "Result".to_owned(),
            format!("  One-Time Filter: {}", self.filter),
        ];
        let preserved = vec![self.right.path(access, outer, false)?];
        let buffered = scope::wrap(
            "Materialize",
            vec![self.left.path(access, project(inner), false)?],
        );
        child(
            &mut rows,
            scope::join("Nested Loop Left Join", None, preserved, buffered),
        );
        Some(rows)
    }
}
