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

//! Follow the actual parameter slots of a bitmap scan feeding an
//! index nested loop on the nullable side of a left join.
use super::super::quote;
use super::*;
use executor::plan::{IndexSearch, ScanAccess};

pub(in super::super) struct Labels {
    ranges: [Range; 3],
    residual: Vec<String>,
    reversed: bool,
}

pub(in super::super) fn index(
    access: &Access<'_>,
    table: &super::super::BindingId,
    oid: sql_types::Oid,
) -> Option<(String, String)> {
    let binding = access.binding(table).ok()?;
    let (_, leaf) = binding.leaves().next()?;
    let idx = leaf.indexes().iter().find(|i| i.oid == oid)?;
    let id = binding.table.index_target(oid).ok()?.column;
    let field = binding
        .table
        .codec()
        .columns()
        .iter()
        .find(|c| c.id == id)?;
    Some((
        quote(String::from_utf8(idx.name.clone()).ok()?),
        quote(String::from_utf8(field.name.clone()).ok()?),
    ))
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b, c] = q.relations.as_slice() else {
            return None;
        };
        if !q.order.is_empty() || q.grouping.is_some() || q.filter.len() != 1 {
            return None;
        }
        let Source::Join {
            right,
            kind: JoinKind::Left,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        if !matches!(
            q.sources.get(*right)?,
            Source::Join {
                kind: JoinKind::Inner,
                ..
            }
        ) {
            return None;
        }
        let mut residual = vec![];
        let mut reversed = None;
        for p in conditions {
            if let query::Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(l)),
                right: Expr::Column(ColumnRef::Column(h)),
                operator,
                ..
            } = p
            {
                if reversed.is_none()
                    && matches!((l.relation.0, h.relation.0), (0, 1) | (1, 0))
                    && codegen::key_comparison(*operator) == Some(query::Comparison::Eq)
                {
                    reversed = Some(l.relation.0 == 1);
                    continue;
                }
            }
            residual.push(
                r.plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), true)
                    .ok()?,
            );
        }
        Some(Self {
            ranges: [Range::new(a)?, Range::new(b)?, Range::new(c)?],
            residual,
            reversed: reversed?,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let (outer, Node::IndexNestedLoopJoin(join), cond) = singleton::nested(root)? else {
            return None;
        };
        if !cond.lateral
            || !matches!(cond.output, JoinOutput::PreserveLeft { .. })
            || !cond.predicates.is_empty()
            || join.condition.parent_width == 0
            || join.condition.predicates.len() != self.residual.len() + 2
        {
            return None;
        }
        let Node::Filter { input: driver, .. } = outer else {
            return None;
        };
        let Node::Scan {
            access:
                ScanAccess::Secondary {
                    key: IndexSearch::Point(point),
                    ..
                },
            ..
        } = driver.as_ref()
        else {
            return None;
        };
        let Node::Scan {
            table,
            access:
                ScanAccess::Secondary {
                    index: idx,
                    key: IndexSearch::OuterBitmap(slot),
                },
        } = join.outer.as_ref()
        else {
            return None;
        };
        let [a, b, c] = self.ranges;
        let (scan, key) = derived_probe::lookup(access, &a, driver)?;
        let mut lines = vec!["Nested Loop Left Join".into()];
        child(
            &mut lines,
            vec![
                scan,
                format!("  Index Cond: ({key} = {})", point.as_i64().ok()??),
            ],
        );
        let mut pair = vec!["Nested Loop".into()];
        if !self.residual.is_empty() {
            pair.push(format!("  Join Filter: {}", conjunction(&self.residual)))
        }
        let value = format!(
            "{}.{}",
            quote(a.alias),
            ordered::input_name(access, driver, slot.0)?
        );
        let heap = bitmap(access, &b, table, *idx, value, self.reversed)?;
        child(&mut pair, heap);
        let (idx, col) = index(access, &join.inner.table, join.inner.index)?;
        let param = ordered::input_name(access, &join.outer, join.outer_slot.0)?;
        child(
            &mut pair,
            vec![
                format!(
                    "Index Scan using {idx} on {}",
                    c.relation(access, &join.inner.table, false)?
                ),
                format!("  Index Cond: ({col} = {}.{param})", quote(b.alias)),
            ],
        );
        child(&mut lines, pair);
        Some(lines)
    }
}

pub(super) fn bitmap(
    access: &Access<'_>,
    b: &Range,
    table: &super::super::BindingId,
    idx: sql_types::Oid,
    value: String,
    reversed: bool,
) -> Option<Vec<String>> {
    let (name, field) = index(access, table, idx)?;
    let check = if reversed {
        format!("{field} = {value}")
    } else {
        format!("{value} = {field}")
    };
    let mut heap = vec![
        format!("Bitmap Heap Scan on {}", b.relation(access, table, false)?),
        format!("  Recheck Cond: ({check})"),
    ];
    child(
        &mut heap,
        vec![
            format!("Bitmap Index Scan on {name}"),
            format!("  Index Cond: ({field} = {value})"),
        ],
    );
    Some(heap)
}
