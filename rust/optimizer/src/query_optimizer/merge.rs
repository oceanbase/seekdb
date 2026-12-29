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

//! Inline a filtered, column-only FROM item in its original range slot.
//! Named views keep their separate authorization and barrier processing.

use super::{simple, Catalog};
use query::{
    ColumnIdentity, ColumnRef, Comparison, Expr, JoinKind, Predicate, Query,
    RangeTableEntry as Entry, Source, Var,
};

fn equality(test: &Predicate) -> bool {
    matches!(test, Predicate::Compare { left, operator, right, .. }
        if simple::integer(left) && simple::integer(right)
            && crate::access::key_comparison(*operator) == Some(Comparison::Eq)
            && test.is_immutable())
}

pub(super) fn apply<C: Catalog>(catalog: C, q: &mut Query<'_>) -> Result<(), C::Error> {
    let slot = match q.relations.as_slice() {
        [Entry::Derived { .. }] | [Entry::Derived { .. }, Entry::Table(_)] => 0,
        [Entry::Table(_), Entry::Derived { .. }] => 1,
        _ => return Ok(()),
    };
    if q.filter.is_empty()
        || !simple::plain(q)
        || !q.subqueries.is_empty()
        || !q.filter.iter().all(simple::restriction)
        || !q.projection.iter().all(|p| simple::integer(&p.expression))
    {
        return Ok(());
    }
    let on = match q.sources.single_root() {
        Some(Source::Table(_)) if q.relations.len() == 1 => &[][..],
        Some(Source::Join {
            kind: JoinKind::Inner,
            keys,
            using_alias: None,
            conditions,
            ..
        }) if keys.is_empty() && conditions.iter().all(equality) => conditions.as_slice(),
        _ => return Ok(()),
    };
    let Entry::Derived {
        query: child,
        joined: false,
        lateral: false,
        snapshot: None,
        hybrid_search: false,
        ..
    } = &q.relations[slot]
    else {
        return Ok(());
    };
    if !simple::plain(child)
        || !simple::scan(child)
        || !child.subqueries.is_empty()
        || !child
            .projection
            .iter()
            .all(|p| simple::integer(&p.expression))
        || !child.filter.iter().all(simple::restriction)
    {
        return Ok(());
    }
    let Entry::Table(table) = &child.relations[0] else {
        return Ok(());
    };
    if !catalog.repeatable_scan(table.id, table.only)? {
        return Ok(());
    }

    // Translate every consumer before touching the parent. A reference to a
    // dropped field or a changed type must leave the original block intact.
    let resolve = |v: &Var| {
        let ColumnIdentity::Output(i) = v.identity else {
            return None;
        };
        let Expr::Column(ColumnRef::Column(field)) = &child.projection.get(i.0)?.expression else {
            return None;
        };
        if field.column_type.sql_type != v.column_type.sql_type || field.catalog_id().is_none() {
            return None;
        }
        let mut field = field.clone();
        field.relation = v.relation;
        Some(Expr::Column(ColumnRef::Column(field)))
    };
    let mut valid = true;
    let mut replace = |v: Var, _| {
        if v.relation.0 != slot {
            return None;
        }
        let value = resolve(&v);
        valid &= value.is_some();
        value
    };
    let mut output = Vec::with_capacity(q.projection.len());
    for p in &q.projection {
        let mut expr = p.expression.clone();
        expr.substitute_columns(&mut replace);
        output.push(expr);
    }
    let mut filters = q.filter.clone();
    let mut conditions = on.to_vec();
    for p in filters.iter_mut().chain(&mut conditions) {
        p.substitute_columns(&mut replace)
    }
    if !valid {
        return Ok(());
    }
    let Entry::Derived { query: child, .. } = &mut q.relations[slot] else {
        unreachable!()
    };
    for test in &mut child.filter {
        test.substitute_columns(&mut |mut v, _| {
            v.relation.0 = slot;
            Some(Expr::Column(ColumnRef::Column(v)))
        });
    }
    child.filter.append(&mut filters);
    q.filter = std::mem::take(&mut child.filter);
    q.relations[slot] = child.relations.pop().unwrap();
    for (p, e) in q.projection.iter_mut().zip(output) {
        p.expression = e
    }
    for (_, node) in &mut q.sources.nodes {
        if let Source::Join { conditions: on, .. } = node {
            *on = conditions;
            break;
        }
    }
    Ok(())
}
