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

//! A filter on grouped or expanded output can move below the projection
//! only when it depends on scalar grouping keys or ordinary scalar outputs.
use query::{ColumnIdentity, Expr, Predicate, Query, RangeTableEntry};

fn safe(expr: &Expr) -> bool {
    !expr.is_volatile()
        && !expr.contains_window()
        && !expr.contains_aggregate()
        && !expr.contains_set_returning_call()
        && !expr.references_outer()
}

fn substitute(child: &Query<'_>, filter: &Predicate) -> Option<Predicate> {
    match filter {
        Predicate::Truth(e) if safe(e) => {}
        Predicate::Compare {
            left,
            right,
            operator,
            ..
        } if operator.is_immutable() && safe(left) && safe(right) => {}
        _ => return None,
    }
    let mut valid = true;
    let mut replaced = false;
    let mut value = filter.clone();
    value.substitute_columns(&mut |v, level| {
        let replacement = (|| {
            let ColumnIdentity::Output(index) = v.identity else {
                return None;
            };
            if level != 0 || v.relation.0 != 0 {
                return None;
            }
            let expr = &child.projection.get(index.0)?.expression;
            if !safe(expr) {
                return None;
            }
            if let Some(group) = &child.grouping {
                if !group.keys.iter().any(|k| match &k.expression {
                    Expr::OutputRef { index: key, .. } => *key == index,
                    e => e == expr,
                }) {
                    return None;
                }
            }
            Some(expr.clone())
        })();
        valid &= replacement.is_some();
        replaced = true;
        replacement
    });
    (valid && replaced).then_some(value)
}

pub(super) fn push_filters(q: &mut Query<'_>) {
    if q.filter.is_empty() || !q.subqueries.is_empty() || q.lock.is_some() {
        return;
    }
    let [RangeTableEntry::Derived {
        query: child,
        lateral: false,
        snapshot: None,
        hybrid_search: false,
        ..
    }] = q.relations.as_mut_slice()
    else {
        return;
    };
    if child.limit.is_some()
        || child.set.is_some()
        || child.options.distinct
        || child.lock.is_some()
        || !child.subqueries.is_empty()
        || !child.having.is_empty()
        || child
            .grouping
            .as_ref()
            .is_some_and(|g| !g.sets.is_empty() || g.keys.is_empty())
        || child
            .projection
            .iter()
            .any(|item| item.expression.contains_window())
    {
        return;
    }
    if child.grouping.is_none()
        && (!child
            .projection
            .iter()
            .any(|t| t.expression.contains_set_returning_call())
            || child
                .projection
                .iter()
                .any(|t| t.expression.contains_aggregate()))
    {
        return;
    }
    q.filter.retain(|filter| {
        if let Some(value) = substitute(child, filter) {
            child.filter.push(value);
            false
        } else {
            true
        }
    })
}
