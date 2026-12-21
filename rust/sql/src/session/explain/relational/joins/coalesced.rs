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

//! A prefix filter supplying a later point lookup remains above the
//! bitmap join that created the nullable part of the key.
use super::super::quote;
use super::*;
use executor::plan::{IndexSearch, ScanAccess};
use query::Predicate;

pub(in super::super) struct Labels {
    ranges: [Range; 3],
    range: String,
    filter: String,
    reversed: bool,
    fallback: Option<Box<super::Labels>>,
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b, c] = q.relations.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Left,
            left,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [Predicate::Compare {
            left: Expr::Coalesce { .. },
            ..
        }
        | Predicate::Compare {
            right: Expr::Coalesce { .. },
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Left,
            conditions,
            ..
        } = q.sources.get(*left)?
        else {
            return None;
        };
        let [Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(col)),
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        let [x, y] = q.filter.as_slice() else {
            return None;
        };
        let (eq, range) = if matches!(
            x,
            Predicate::Compare {
                left: Expr::Coalesce { .. },
                ..
            }
        ) {
            (x, y)
        } else {
            (y, x)
        };
        let Predicate::Compare {
            left: Expr::Coalesce { .. },
            ..
        } = eq
        else {
            return None;
        };
        if !q.order.is_empty() || q.grouping.is_some() {
            return None;
        }
        let label = |p: &Predicate, qual| {
            r.plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), qual)
                .ok()
        };
        Some(Self {
            ranges: [Range::new(a)?, Range::new(b)?, Range::new(c)?],
            range: label(range, false)?,
            filter: label(eq, true)?,
            reversed: col.relation.0 == 1,
            fallback: super::Labels::capture(r, q).map(Box::new),
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        self.indexed(access, node)
            .or_else(|| self.fallback?.render(access, node))
    }
    fn indexed(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (prefix, point, last) = singleton::nested(node)?;
        let Node::Filter { input, predicates } = prefix else {
            return None;
        };
        let (start, bitmap, first) = singleton::nested(input)?;
        if predicates.len() != 1
            || !first.lateral
            || last.lateral
            || last.reuse != InnerReuse::Scan
            || [first, last].iter().any(|j| {
                !matches!(j.output, JoinOutput::PreserveLeft { .. })
                    || j.left_nulls.is_some()
                    || j.predicates.len() != 1
            })
        {
            return None;
        }
        let Node::Filter {
            input: driver,
            predicates,
        } = start
        else {
            return None;
        };
        if predicates.len() != 1
            || !matches!(
                driver.as_ref(),
                Node::Scan {
                    access: ScanAccess::Secondary {
                        key: IndexSearch::SignedRange { .. } | IndexSearch::Point(_),
                        ..
                    },
                    ..
                }
            )
        {
            return None;
        }
        let Node::Scan {
            table,
            access:
                ScanAccess::Secondary {
                    index,
                    key: IndexSearch::OuterBitmap(slot),
                },
        } = bitmap
        else {
            return None;
        };
        let Node::Scan {
            access:
                ScanAccess::Secondary {
                    key: IndexSearch::Point(value),
                    ..
                },
            ..
        } = point
        else {
            return None;
        };
        let [a, b, c] = &self.ranges;
        let mut lower = vec![
            "Nested Loop Left Join".into(),
            format!("  Filter: {}", self.filter),
        ];
        child(
            &mut lower,
            vec![
                a.path(access, driver, false)?,
                format!("  Index Cond: {}", self.range),
            ],
        );
        let parameter = format!(
            "{}.{}",
            quote(a.alias.clone()),
            ordered::input_name(access, driver, slot.0)?
        );
        child(
            &mut lower,
            movable::bitmap(access, b, table, *index, parameter, self.reversed)?,
        );
        let (scan, key) = derived_probe::lookup(access, c, point)?;
        let mut lines = vec!["Nested Loop Left Join".into()];
        child(&mut lines, lower);
        child(
            &mut lines,
            vec![
                scan,
                format!("  Index Cond: ({key} = {})", value.as_i64().ok()??),
            ],
        );
        Some(lines)
    }
}
