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

//! Pull an equality across an independent joined input to NOT EXISTS.
//! Project just its local key. The anti join must compare this output,
//! not a base-table slot which might have been null-extended.
use crate::logical_plan::scope::{Operand, Scope};
use super::{simple_exists_projection, simple_subquery};
use query::{ColumnIdentity, ColumnRef, Comparison, Expr, JoinKind, OutputOrdinal, Predicate, RelationIndex, Source};

fn equality(p: &Predicate) -> bool {
    matches!(p, Predicate::Compare { left, operator, right, .. }
        if operator.operation() == Some(Comparison::Eq) && operator.is_immutable()
        && [left, right].iter().all(|e| e.sql_type().is_some_and(|t| t.is_signed_integer())))
}

fn local_sources(q: &Scope<'_>) -> bool {
    simple_subquery(q) && simple_exists_projection(q) && !q.output.distinct
        && q.output.columns.len() == 1 && q.definitions.is_empty()
        && q.input.joins.nodes.iter().all(|(_,source)| match source {
            Source::Table(_) => true,
            Source::Join {conditions, kind: JoinKind::Left | JoinKind::Inner, keys, ..} =>
                keys.is_empty() && conditions.iter().all(|p| equality(p)
                    && matches!(p, Predicate::Compare { left: Expr::Column(_),right: Expr::Column(_),.. })),
            _ => false,
        })
        && q.input.operands.iter().all(|r| match r {
            Operand::Scan(t) => t.sampling.is_none() && t.snapshot.is_none(),
            Operand::Derived {query, lateral:false, snapshot:None,..} =>
                query.predicates.is_empty() && matches!(query.output.columns.as_slice(),[item] if matches!(item.expression, Expr::Column(_)))
                && local_sources(query),
            _ => false,
        })
}

// When the parent can match only a non-null projected key, an inner
// extension yielding NULL there need not be produced by the derived table.
fn reject_null_extensions(q: &mut Scope<'_>) {
    for (_, source) in &q.input.joins.nodes {
        let Source::Join {
            right,
            kind: JoinKind::Left | JoinKind::Inner,
            conditions,
            ..
        } = source
        else {
            continue;
        };
        let Some(Source::Table(i)) = q.input.joins.get(*right) else {
            continue;
        };
        let Some(Operand::Derived { query, .. }) = q.input.operands.get_mut(i.0) else {
            continue;
        };
        let referenced = |e: &Expr| {
            matches!(e,Expr::Column(ColumnRef::Column(v))
            if v.relation==*i && v.identity == ColumnIdentity::Output(OutputOrdinal(0)))
        };
        if !conditions.iter().any(|p| matches!(p,Predicate::Compare {left,right,..} if referenced(left)||referenced(right))) {
            continue;
        }
        let Expr::Column(ColumnRef::Column(key)) = &query.output.columns[0].expression else {
            continue;
        };
        let Some(root) = query.input.joins.root_id() else {
            continue;
        };
        let Some(Source::Join {
            right,
            kind: JoinKind::Left,
            ..
        }) = query.input.joins.get(root)
        else {
            continue;
        };
        if matches!(query.input.joins.get(*right),Some(Source::Table(r)) if *r==key.relation) {
            if let Some((_, Source::Join { kind, .. })) =
                query.input.joins.nodes.iter_mut().find(|(id, _)| *id == root)
            {
                *kind = JoinKind::Inner;
            }
        }
    }
}

pub(super) fn pull_up(q: &mut Scope<'_>) -> Option<Predicate> {
    let [Predicate::Exists {
        query: Expr::Subquery { index: 0, .. },
        negated: true,
    }] = q.predicates.as_slice()
    else {
        return None;
    };
    let [child] = q.apply.as_mut_slice() else {
        return None;
    };
    if q.input.operands.len() != 1 || child.input.operands.len() < 2 || !local_sources(child) {
        return None;
    }
    let [predicate] = child.predicates.as_slice() else {
        return None;
    };
    if !equality(predicate) {
        return None;
    }
    let mut predicate = predicate.clone();
    let Predicate::Compare { left, right, .. } = &mut predicate else {
        return None;
    };
    let field = match (left, right) {
        (
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(_),
            },
            field @ Expr::Column(_),
        )
        | (
            field @ Expr::Column(_),
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(_),
            },
        ) => field,
        _ => return None,
    };
    let Expr::Column(ColumnRef::Column(mut key)) = field.clone() else {
        return None;
    };
    key.identity = ColumnIdentity::Output(OutputOrdinal(0));
    key.relation = RelationIndex(0);
    key.generated = false;
    child.output.columns[0].sql_type = Some(key.column_type.sql_type.clone());
    child.output.columns[0].expression = std::mem::replace(field, Expr::Column(ColumnRef::Column(key)));
    child.predicates.clear();
    reject_null_extensions(child);
    Some(predicate)
}
