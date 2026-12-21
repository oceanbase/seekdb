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

//! Keep a parameterized subquery's projection on its own join level.
use super::super::{base, quote};
use super::singleton::{items, nested};
use super::*;
use executor::plan::ProjectionItem as Item;
use scalar::PhysicalExprKind as Kind;

pub(in crate::session::explain) struct Labels {
    ranges: [Range; 3],
    output: Vec<String>,
    expression: String,
    forwarded: Vec<String>,
    types: Vec<String>,
}

pub(super) fn scan(range: &Range, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
    let id = base(node)?;
    let fields = scan_fields(range, access, id)?;
    Some(vec![
        range.scan(access, id, true)?,
        format!("  Output: {fields}"),
    ])
}

pub(super) fn scan_fields(
    range: &Range,
    access: &Access<'_>,
    id: &crate::rows::BindingId,
) -> Option<String> {
    let binding = access.binding(id).ok()?;
    let fields = binding
        .table
        .codec()
        .columns()
        .iter()
        .filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible)
        .map(|c| {
            Some(format!(
                "{}.{}",
                quote(range.alias.clone()),
                quote(String::from_utf8(c.name.clone()).ok()?)
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(fields.join(", "))
}

pub(super) fn always_true(expr: &scalar::PhysicalExpr) -> bool {
    let inner = match expr.kind() {
        Kind::Truth(inner) => inner.as_ref(),
        _ => expr,
    };
    matches!(inner.kind(), Kind::Constant(v) if v.as_i64().ok() == Some(Some(1)))
}

fn null_item(item: &Item) -> bool {
    match item {
        Item::Constant(v) => v.is_null(),
        Item::Compute { expr, .. } => matches!(expr.kind(), Kind::Convert{input}
            if matches!(input.kind(), Kind::Constant(v) if v.is_null())),
        _ => false,
    }
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [outer, RangeTableEntry::Derived {
            query: rhs,
            lateral: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let [second, RangeTableEntry::Derived {
            query: inner,
            lateral: true,
            ..
        }] = rhs.relations.as_slice()
        else {
            return None;
        };
        let [third, RangeTableEntry::Derived {
            query: tail,
            lateral: true,
            ..
        }] = inner.relations.as_slice()
        else {
            return None;
        };
        let [target] = rhs.projection.as_slice() else {
            return None;
        };
        if !tail.relations.is_empty() || !q.filter.is_empty() || !q.order.is_empty() {
            return None;
        }
        let expression = r.expanded_plan_term(rhs, &target.expression, true).ok()?;
        let output = q
            .projection
            .iter()
            .map(|p| {
                let Expr::Column(ColumnRef::Column(v)) = &p.expression else {
                    return None;
                };
                if v.relation.0 == 0 {
                    r.plan_term(None, q, &p.expression, true).ok()
                } else if matches!(v.identity, ColumnIdentity::Output(i) if i.0 == 0) {
                    Some(format!("({expression})"))
                } else {
                    None
                }
            })
            .collect::<Option<_>>()?;
        let types = tail
            .projection
            .iter()
            .map(|p| r.format_type(p.expression.sql_type()?.oid(), None).ok())
            .collect::<Option<_>>()?;
        let forwarded = inner
            .projection
            .iter()
            .map(|p| r.plan_term(None, inner, &p.expression, true).ok())
            .collect::<Option<_>>()?;
        Some(Self {
            ranges: [Range::new(outer)?, Range::new(second)?, Range::new(third)?],
            output,
            expression,
            forwarded,
            types,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let (a, rhs, top) = nested(project(root))?;
        let (b, inner, mid) = nested(project(rhs))?;
        let Node::BindOuter { input } = project(inner) else {
            return None;
        };
        let (c, tail, last) = nested(input)?;
        if !matches!(top.output, JoinOutput::PreserveLeft { .. })
            || top.reuse != InnerReuse::Materialize
            || top.lateral
            || !mid.lateral
            || !last.lateral
            || !matches!(mid.output, JoinOutput::Matches)
            || !matches!(last.output, JoinOutput::Matches)
            || [top, mid, last]
                .iter()
                .any(|j| j.predicates.iter().any(|p| !always_true(p)) || !j.on_probes.is_empty())
        {
            return None;
        }
        let (Node::BindOuter { input }, fields) = items(tail)? else {
            return None;
        };
        if !matches!(**input, Node::OneRow)
            || fields.len() != self.types.len()
            || !fields.iter().all(null_item)
        {
            return None;
        }
        let [ra, rb, rc] = &self.ranges;
        let mut inside = vec![
            "Nested Loop".into(),
            format!("  Output: {}", self.forwarded.join(", ")),
        ];
        child(&mut inside, scan(rc, access, c)?);
        let nulls = self
            .types
            .iter()
            .map(|ty| format!("NULL::{ty}"))
            .collect::<Vec<_>>()
            .join(", ");
        child(
            &mut inside,
            vec!["Result".into(), format!("  Output: {nulls}")],
        );
        let mut body = vec![
            "Nested Loop".into(),
            format!("  Output: {}", self.expression),
        ];
        child(&mut body, scan(rb, access, b)?);
        child(&mut body, inside);
        let mut material = vec![
            "Materialize".into(),
            format!("  Output: ({})", self.expression),
        ];
        child(&mut material, body);
        let mut lines = vec![
            "Nested Loop Left Join".into(),
            format!("  Output: {}", self.output.join(", ")),
        ];
        child(&mut lines, scan(ra, access, a)?);
        child(&mut lines, material);
        Some(lines)
    }
}
