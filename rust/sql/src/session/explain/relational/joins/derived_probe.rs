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

//! Explain a correlated index probe below a projected left join.
use super::*;
use executor::plan::{IndexSearch, ScanAccess};
use query::Predicate;

pub(in super::super) struct Labels {
    outer: Range,
    inner: Range,
    filter: String,
    row_key: String,
    reversed: bool,
}

pub(super) fn lookup(access: &Access<'_>, range: &Range, node: &Node) -> Option<(String, String)> {
    let Node::Scan {
        table,
        access: ScanAccess::Secondary { index, .. },
    } = node
    else {
        return None;
    };
    let binding = access.binding(table).ok()?;
    let id = binding.table.logical_indexes().find(|i| i.oid == *index)?.column;
    let slot = binding
        .table
        .codec()
        .columns()
        .iter()
        .position(|c| c.id == id)?;
    Some((
        range.scan_path(access, node, false, true)?,
        ordered::input_name(access, node, slot)?,
    ))
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, RangeTableEntry::Derived {
            query: b,
            lateral: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [table, RangeTableEntry::Derived {
            query: row,
            lateral: false,
            ..
        }] = b.relations.as_slice()
        else {
            return None;
        };
        if !row.relations.is_empty()
            || !matches!(
                q.sources.single_root()?,
                Source::Join {
                    kind: JoinKind::Left,
                    ..
                }
            )
        {
            return None;
        }
        let Source::Join {
            kind: JoinKind::Left,
            conditions,
            ..
        } = b.sources.single_root()?
        else {
            return None;
        };
        let [Predicate::Compare {
            left,
            right,
            operator,
            ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return None;
        }
        let reversed = matches!(left,Expr::Column(ColumnRef::Column(v)) if v.relation.0==1);
        let expr = if reversed { right } else { left };
        let row_key = r.plan_term(None, b, expr, true).ok()?;
        let ([Predicate::Truth(test), Predicate::Compare { .. }]
        | [Predicate::Compare { .. }, Predicate::Truth(test)]) = q.filter.as_slice()
        else {
            return None;
        };
        let filter = r.expanded_plan_term(q, test, true).ok()?;
        Some(Self {
            outer: Range::new(a)?,
            inner: Range::new(table)?,
            filter,
            row_key,
            reversed,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        let (outer, inner, cond) = singleton::nested(input)?;
        if !cond.lateral
            || predicates.len() != 1
            || !matches!(cond.output, JoinOutput::PreserveLeft { .. })
        {
            return None;
        }
        let Node::Filter {
            input: scan,
            predicates,
        } = outer
        else {
            return None;
        };
        let Node::Scan {
            access:
                ScanAccess::Secondary {
                    key: IndexSearch::Point(point),
                    ..
                },
            ..
        } = scan.as_ref()
        else {
            return None;
        };
        let (probe, row, sub) = singleton::nested(project(inner))?;
        if predicates.len() != 1
            || !matches!(sub.output, JoinOutput::PreserveLeft { .. })
            || sub.predicates.len() != 1
        {
            return None;
        }
        let Node::Scan {
            access:
                ScanAccess::Secondary {
                    key:
                        IndexSearch::Outer {
                            slot,
                            covered: false,
                            ..
                        },
                    ..
                },
            ..
        } = probe
        else {
            return None;
        };
        let (Node::OneRow, [ProjectionItem::Constant(k)]) = singleton::items(row)? else {
            return None;
        };
        let key = k.as_i64().ok()??;
        let lhs = &self.row_key;
        let clause = if self.reversed {
            format!("{key} = {lhs}")
        } else {
            format!("{lhs} = {key}")
        };
        let (driver, id) = lookup(access, &self.outer, scan)?;
        let (index, field) = lookup(access, &self.inner, probe)?;
        let parameter = ordered::input_name(access, scan, slot.0)?;
        let mut lines = vec![
            "Nested Loop Left Join".into(),
            format!("  Filter: {}", self.filter),
        ];
        child(
            &mut lines,
            vec![
                driver,
                format!("  Index Cond: ({id} = {})", point.as_i64().ok()??),
            ],
        );
        let mut plan = vec![
            "Nested Loop Left Join".into(),
            format!("  Join Filter: ({clause})"),
        ];
        child(
            &mut plan,
            vec![
                index,
                format!(
                    "  Index Cond: ({field} = {}.{parameter})",
                    super::super::quote(self.outer.alias)
                ),
            ],
        );
        child(&mut plan, vec!["Result".into()]);
        child(&mut lines, plan);
        Some(lines)
    }
}

/// Labels for an optional input made mandatory by a strict local filter.
pub(in crate::session::explain) struct Reverse {
    lookup: Range,
    driver: Range,
    source_filter: String,
    lookup_filter: String,
}
impl Reverse {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [left, RangeTableEntry::Derived {
            query: sub,
            lateral: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [right] = sub.relations.as_slice() else {
            return None;
        };
        if !matches!(
            q.sources.single_root()?,
            Source::Join {
                kind: JoinKind::Left,
                ..
            }
        ) {
            return None;
        }
        let [a, b] = q.filter.as_slice() else {
            return None;
        };
        let local = |p: &Predicate| {
            matches!(p,Predicate::Compare{left:Expr::Column(ColumnRef::Column(v)),right:Expr::Column(ColumnRef::Column(w)),..}
            if v.relation.0==1 && w.relation.0==1)
        };
        let (projected, base) = if local(a) {
            (a, b)
        } else if local(b) {
            (b, a)
        } else {
            return None;
        };
        let names = sub
            .projection
            .iter()
            .map(|p| r.plan_term(Some(q), sub, &p.expression, false).ok())
            .collect::<Option<Vec<_>>>()?;
        let pred = |p: &Predicate| Expr::Predicate(Box::new(p.clone()));
        Some(Self {
            lookup: Range::new(left)?,
            driver: Range::new(right)?,
            source_filter: r
                .input_plan_term(q, &[vec![], names], &pred(projected))
                .ok()?,
            lookup_filter: r.local_plan_term(q, 0, &pred(base)).ok()?,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, inner, c) = singleton::nested(node)?;
        if !c.lateral || !c.predicates.is_empty() || !matches!(c.output, JoinOutput::Matches) {
            return None;
        }
        let Node::Filter {
            input: source,
            predicates: left,
        } = outer
        else {
            return None;
        };
        let Node::Filter {
            input: scan,
            predicates: right,
        } = inner
        else {
            return None;
        };
        if left.len() != 1 || right.len() != 1 {
            return None;
        }
        let Node::Scan {
            access:
                ScanAccess::Secondary {
                    key:
                        IndexSearch::Outer {
                            slot,
                            position: 0,
                            covered: false,
                        },
                    ..
                },
            ..
        } = &**scan
        else {
            return None;
        };
        let key = ordered::input_name(access, source, slot.0)?;
        let alias = sql_types::postgres::identifier::quote(self.driver.alias.clone());
        let (name, field) = lookup(access, &self.lookup, scan)?;
        Some(scope::join(
            "Nested Loop",
            None,
            vec![
                self.driver.path(access, project(source), false)?,
                format!("  Filter: {}", self.source_filter),
            ],
            vec![
                name,
                format!("  Index Cond: ({field} = {alias}.{key})"),
                format!("  Filter: {}", self.lookup_filter),
            ],
        ))
    }
}
