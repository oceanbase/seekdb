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

//! Pull a simple lateral projection into its parent. A LEFT join may
//! null-extend the projected tuple, so evaluating the expression after
//! the join is valid only if a missing right row forces a null result.
use query::{
    ColumnIdentity, ColumnRef, Expr, Function, JoinKind, Query, RangeTableEntry, RelationIndex,
    Source,
};

fn null_on_missing(expr: &Expr) -> bool {
    match expr {
        Expr::Column(ColumnRef::Column(v)) => v.relation.0 == 0,
        Expr::Call {
            function: Function::Procedure(f),
            operands,
            ..
        } => f.null_behavior.is_strict() && operands.iter().any(null_on_missing),
        _ => false,
    }
}

pub(super) fn pull_up(q: &mut Query<'_>) {
    let [RangeTableEntry::Table(_), RangeTableEntry::Derived {
        query: child,
        lateral: true,
        snapshot: None,
        hybrid_search: false,
        ..
    }] = q.relations.as_slice()
    else {
        return;
    };
    // A direct equality between two base columns can move to ON.
    // In particular it must stay below null extension on a left join.
    let link = match child.filter.as_slice() {
        [] => None,
        [p @ query::Predicate::Compare {
            left,
            right,
            operator,
            ..
        }] if operator.operation() == Some(query::Comparison::Eq) && p.is_immutable() => {
            let (local, outer) = match (left, right) {
                (
                    Expr::Column(ColumnRef::Column(a)),
                    Expr::OuterColumn {
                        levels: 1,
                        value: ColumnRef::Column(b),
                    },
                )
                | (
                    Expr::OuterColumn {
                        levels: 1,
                        value: ColumnRef::Column(b),
                    },
                    Expr::Column(ColumnRef::Column(a)),
                ) => (a, b),
                _ => return,
            };
            if local.relation.0 != 0
                || outer.relation.0 != 0
                || !local.column_type.sql_type.is_signed_integer()
                || outer.column_type.sql_type.oid() != local.column_type.sql_type.oid()
            {
                return;
            }
            let mut p = p.clone();
            p.substitute_columns(&mut |mut v, level| {
                if level == 0 {
                    v.relation = RelationIndex(1);
                }
                Some(Expr::Column(ColumnRef::Column(v)))
            });
            Some(p)
        }
        _ => return,
    };
    match q.sources.single_root() {
        Some(Source::Join {
            kind: JoinKind::Left | JoinKind::Inner,
            keys,
            conditions,
            ..
        }) if keys.is_empty()
            && (link.is_none()
                || matches!(
                    conditions.as_slice(),
                    [] | [query::Predicate::Truth(Expr::Boolean(true))]
                )) => {}
        None if link.is_some() && q.sources.roots.len() == 2 => {}
        _ => return,
    }
    if !q.named_window_columns.is_empty()
        || q.lock.is_some()
        || !q.subqueries.is_empty()
        || !q.common_tables.is_empty()
        // The sampling expressions bind against the preceding row. An
        // ordinary range scan has no such outer input after pull-up.
        || !matches!(child.relations.as_slice(), [RangeTableEntry::Table(t)] if t.sampling.is_none())
        || child.options.distinct
        || !child.named_window_columns.is_empty()
        || child.lock.is_some()
        || child.limit.is_some()
        || child.set.is_some()
        || child.grouping.is_some()
        || !child.order.is_empty()
        || !child.having.is_empty()
        || !child.subqueries.is_empty()
        || !child.common_tables.is_empty()
    {
        return;
    }
    let mut fields = Vec::new();
    for item in &child.projection {
        let mut expr = item.expression.clone();
        if !expr.is_immutable()
            || !null_on_missing(&expr)
            || expr.contains_set_returning_call()
            || expr.contains_window()
            || expr.contains_aggregate()
            || expr.references_beyond(1)
        {
            return;
        }
        expr.substitute_columns(&mut |mut v, level| {
            if level == 0 {
                v.relation = RelationIndex(1);
                v.column_type.nullable = true;
            }
            Some(Expr::Column(ColumnRef::Column(v)))
        });
        fields.push(expr);
    }
    // Whole-row references and other non-output identities must keep
    // their original tuple descriptor. Validate before mutating any field.
    for apply in [false, true] {
        let mut valid = true;
        let mut replace = |v: query::Var, level| {
            if level != 0 || v.relation.0 != 1 {
                return None;
            }
            if let ColumnIdentity::Output(index) = v.identity {
                if let Some(expr) = fields.get(index.0) {
                    return apply.then(|| expr.clone());
                }
            }
            valid = false;
            None
        };
        for item in &mut q.projection {
            item.expression.substitute_columns(&mut replace);
        }
        for predicate in q.filter.iter_mut().chain(&mut q.having) {
            predicate.substitute_columns(&mut replace);
        }
        for (_, node) in &mut q.sources.nodes {
            if let Source::Join { conditions, .. } = node {
                for predicate in conditions {
                    predicate.substitute_columns(&mut replace);
                }
            }
        }
        for key in q
            .order
            .iter_mut()
            .chain(q.grouping.iter_mut().flat_map(|group| &mut group.keys))
        {
            key.expression.substitute_columns(&mut replace);
        }
        if !valid {
            return;
        }
    }
    let RangeTableEntry::Derived { query: child, .. } = &mut q.relations[1] else {
        return;
    };
    q.relations[1] = child.relations.remove(0);
    if let Some(predicate) = link {
        if let Some(root) = q.sources.root_id() {
            for (id, node) in &mut q.sources.nodes {
                if *id == root {
                    if let Source::Join { conditions, .. } = node {
                        *conditions = vec![predicate];
                    }
                    break;
                }
            }
        } else {
            let id = query::SourceId(
                q.sources
                    .nodes
                    .iter()
                    .map(|(id, _)| id.0)
                    .max()
                    .unwrap_or(0)
                    + 1,
            );
            q.sources.nodes.push((
                id,
                Source::Join {
                    kind: JoinKind::Inner,
                    left: q.sources.roots[0],
                    right: q.sources.roots[1],
                    conditions: vec![predicate],
                    keys: Vec::new(),
                    using_alias: None,
                },
            ));
            q.sources.roots = vec![id];
        }
    }
}
