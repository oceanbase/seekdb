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

use super::{Catalog, simple};
use crate::logical_plan::scope::{Operand as Entry, Scope};
use query::{ColumnIdentity, ColumnRef, Comparison, Expr, JoinKind, Predicate, Source, Var};

fn equality(test: &Predicate) -> bool {
    matches!(test, Predicate::Compare { left, operator, right, .. }
        if simple::integer(left) && simple::integer(right)
            && crate::access::key_comparison(*operator) == Some(Comparison::Eq)
            && test.is_immutable())
}

pub(super) fn apply<C: Catalog>(catalog: C, q: &mut Scope<'_>) -> Result<(), C::Error> {
    let slot = match q.input.operands.as_slice() {
        [Entry::Derived { .. }] | [Entry::Derived { .. }, Entry::Scan(_)] => 0,
        [Entry::Scan(_), Entry::Derived { .. }] => 1,
        _ => return Ok(()),
    };
    if q.predicates.is_empty()
        || !simple::plain(q)
        || !q.apply.is_empty()
        || !q.predicates.iter().all(simple::restriction)
        || !q
            .output
            .columns
            .iter()
            .all(|p| simple::integer(&p.expression))
    {
        return Ok(());
    }
    let on = match q.input.joins.single_root() {
        Some(Source::Table(_)) if q.input.operands.len() == 1 => &[][..],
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
    } = &q.input.operands[slot]
    else {
        return Ok(());
    };
    if !simple::plain(child)
        || !simple::scan(child)
        || !child.apply.is_empty()
        || !child
            .output
            .columns
            .iter()
            .all(|p| simple::integer(&p.expression))
        || !child.predicates.iter().all(simple::restriction)
    {
        return Ok(());
    }
    let Entry::Scan(table) = &child.input.operands[0] else {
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
        let Expr::Column(ColumnRef::Column(field)) = &child.output.columns.get(i.0)?.expression
        else {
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
    let mut output = Vec::with_capacity(q.output.columns.len());
    for p in &q.output.columns {
        let mut expr = p.expression.clone();
        expr.substitute_columns(&mut replace);
        output.push(expr);
    }
    let mut filters = q.predicates.clone();
    let mut conditions = on.to_vec();
    for p in filters.iter_mut().chain(&mut conditions) {
        p.substitute_columns(&mut replace)
    }
    if !valid {
        return Ok(());
    }
    let Entry::Derived { query: child, .. } = &mut q.input.operands[slot] else {
        unreachable!()
    };
    for test in &mut child.predicates {
        test.substitute_columns(&mut |mut v, _| {
            v.relation.0 = slot;
            Some(Expr::Column(ColumnRef::Column(v)))
        });
    }
    child.predicates.append(&mut filters);
    q.predicates = std::mem::take(&mut child.predicates);
    q.input.operands[slot] = child.input.operands.pop().unwrap();
    for (p, e) in q.output.columns.iter_mut().zip(output) {
        p.expression = e
    }
    for (_, node) in &mut q.input.joins.nodes {
        if let Source::Join { conditions: on, .. } = node {
            *on = conditions;
            break;
        }
    }
    Ok(())
}
