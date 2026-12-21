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

//! Describe a filtered projection on the repeated side of a product or
//! a parameterized scan. Read the access method and key from the probe.
use super::super::quote;
use super::*;
use query::Predicate;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    inner: Range,
    output: String,
    filters: Vec<String>,
    parameter: Option<String>,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [outer, RangeTableEntry::Derived {
            query: child,
            lateral: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [inner] = child.relations.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Inner,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        if !q.filter.is_empty()
            || child.filter.is_empty()
            || child
                .filter
                .iter()
                .any(|p| p.any_child(Expr::depends_on_row))
            || !q.projection.iter().all(|p| {
                matches!(p.expression, Expr::SignedInteger { .. })
                    || matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0)
            })
            || !child
                .projection
                .iter()
                .any(|p| matches!(p.expression, Expr::SignedInteger { .. }))
        {
            return None;
        }
        let parameter = match conditions.as_slice() {
            [] | [Predicate::Truth(Expr::Boolean(true))] => None,
            [Predicate::Compare {
                left,
                right,
                operator,
                ..
            }] if codegen::key_comparison(*operator) == Some(query::Comparison::Eq) => {
                let expr = if matches!(left,Expr::Column(ColumnRef::Column(v)) if v.relation.0==1) {
                    right
                } else {
                    left
                };
                Some(r.plan_term(None, q, expr, true).ok()?)
            }
            _ => return None,
        };
        let filters = child
            .filter
            .iter()
            .map(|p| {
                r.plan_term(Some(q), child, &Expr::Predicate(Box::new(p.clone())), true)
                    .ok()
            })
            .collect::<Option<_>>()?;
        let output = q
            .projection
            .iter()
            .map(|p| r.plan_term(None, q, &p.expression, true).ok())
            .collect::<Option<Vec<_>>>()?
            .join(", ");
        Some(Self {
            driver: Range::new(outer)?,
            inner: Range::new(inner)?,
            output,
            filters,
            parameter,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (left, right, c) = singleton::nested(node)?;
        let Node::Filter { input, predicates } = project(right) else {
            return None;
        };
        if predicates.len() != self.filters.len() || c.output != JoinOutput::Matches {
            return None;
        }
        let mut scan = vec![self.inner.path(access, input, true)?];
        match (self.parameter, &**input) {
            (
                Some(parameter),
                Node::Scan {
                    table,
                    access:
                        plan::ScanAccess::Secondary {
                            index,
                            key: plan::IndexSearch::Outer { covered: true, .. },
                        },
                },
            ) if c.lateral && c.predicates.is_empty() => {
                let (_, field) = movable::index(access, table, *index)?;
                let key = format!("{}.{field}", quote(self.inner.alias));
                scan.push(format!("  Output: {key}"));
                scan.push(format!("  Index Cond: ({key} = {parameter})"));
            }
            (
                None,
                Node::Scan {
                    access: plan::ScanAccess::Table(_),
                    ..
                },
            ) if !c.lateral && c.reuse == InnerReuse::Materialize => {}
            _ => return None,
        }
        scan.push(format!("  Filter: {}", conjunction(&self.filters)));
        if c.reuse == InnerReuse::Materialize {
            scan = scope::wrap("Materialize", scan)
        }
        Some(scope::join(
            "Nested Loop",
            Some(format!("  Output: {}", self.output)),
            parameterized::scan(&self.driver, access, project(left))?,
            scan,
        ))
    }
}
