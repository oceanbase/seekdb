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

//! Pull row-independent comparisons above a Cartesian product. Only
//! transparent projections can lose their range boundary. Keep a narrow
//! projection on the buffered side so it does not retain unused columns.
use crate::logical_plan::scope::{Operand as Entry, Scope};
use query::{ColumnIdentity, ColumnRef, Expr, OutputOrdinal, Predicate, Source, TargetEntry};

fn plain(q: &Scope<'_>) -> bool {
    q.input.set.is_none()
        && q.input.lock.is_none()
        && q.limit.is_none()
        && q.group.is_none()
        && q.apply.is_empty()
        && q.definitions.is_empty()
        && q.having.is_empty()
        && q.order.is_empty()
        && !q.output.distinct
}

fn direct(expr: &Expr) -> Option<(usize, usize)> {
    let Expr::Column(ColumnRef::Column(v)) = expr else {
        return None;
    };
    let ColumnIdentity::Output(i) = v.identity else {
        return None;
    };
    Some((v.relation.0, i.0))
}

fn transparent(entry: &Entry<'_>) -> Option<Vec<Expr>> {
    let Entry::Derived {
        query: q,
        lateral: false,
        snapshot: None,
        hybrid_search: false,
        ..
    } = entry
    else {
        return None;
    };
    if !plain(q) || !q.predicates.is_empty() {
        return None;
    }
    let [input] = q.input.operands.as_slice() else {
        return None;
    };
    let child = match input {
        Entry::Scan(t) if t.sampling.is_none() && t.snapshot.is_none() => None,
        _ => Some(transparent(input)?),
    };
    q.output.columns
        .iter()
        .map(|target| {
            let e = &target.expression;
            match e {
                Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 0 => {
                    if let Some(fields) = &child {
                        fields.get(direct(e)?.1).cloned()
                    } else {
                        v.catalog_id().map(|_| e.clone())
                    }
                }
                Expr::StatementTimestamp { .. }
                | Expr::SignedInteger { .. }
                | Expr::Boolean(_)
                | Expr::Literal(_) => Some(e.clone()),
                _ => None,
            }
        })
        .collect()
}

fn take_leaf<'s>(mut entry: Entry<'s>) -> Entry<'s> {
    while let Entry::Derived { mut query, .. } = entry {
        entry = query.input.operands.pop().expect("validated single input");
    }
    entry
}

pub(super) fn lift(block: &mut Scope<'_>) -> Option<()> {
    if !plain(block) || block.predicates.len() != 1 {
        return None;
    }
    let [left, right] = block.input.operands.as_slice() else {
        return None;
    };
    if block.input.joins.nodes.iter().any(|(_, s)| {
        matches!(s, Source::Join{kind,conditions,..}
        if *kind!=query::JoinKind::Inner||!conditions.is_empty())
    }) {
        return None;
    }
    let fields = [transparent(left)?, transparent(right)?];
    let mut condition = block.predicates[0].clone();
    let Predicate::Compare {
        left: a,
        right: b,
        operator,
        ..
    } = &mut condition
    else {
        return None;
    };
    if !operator.is_immutable() {
        return None;
    }
    let resolve = |e: &Expr| {
        let (s, i) = direct(e)?;
        fields.get(s)?.get(i).cloned()
    };
    *a = resolve(a)?;
    *b = resolve(b)?;
    if a.depends_on_row() || b.depends_on_row() {
        return None;
    }

    let Entry::Derived { query: right, .. } = right else {
        return None;
    };
    let mut retained: Vec<TargetEntry<'_>> = Vec::new();
    let mut ordinals = Vec::new();
    let mut targets = Vec::new();
    for t in &block.output.columns {
        let (side, i) = direct(&t.expression)?;
        let mut value = resolve(&t.expression)?;
        if side == 1 && value.depends_on_row() {
            let new = if let Some(k) = ordinals.iter().position(|x| *x == i) {
                k
            } else {
                let mut target = right.output.columns.get(i)?.clone();
                target.expression = value;
                retained.push(target);
                ordinals.push(i);
                retained.len() - 1
            };
            value = t.expression.clone();
            let Expr::Column(ColumnRef::Column(v)) = &mut value else {
                return None;
            };
            v.identity = ColumnIdentity::Output(OutputOrdinal(new));
        }
        targets.push(value);
    }
    if retained.is_empty() {
        return None;
    }
    let [left, Entry::Derived {
        query: right,
        column_aliases,
        ..
    }] = &mut block.input.operands[..]
    else {
        return None;
    };
    let Entry::Derived { query: outer, .. } = left else {
        return None;
    };
    *left = take_leaf(outer.input.operands.pop().expect("validated outer input"));
    let mut inner = take_leaf(right.input.operands.pop().expect("validated inner input"));
    if let (Entry::Scan(left), Entry::Scan(right)) = (left, &mut inner) {
        let name = right.alias.as_deref().unwrap_or(&right.name);
        if left.alias.as_deref().unwrap_or(&left.name) == name {
            let mut alias = name.to_vec();
            alias.extend_from_slice(b"_1");
            right.alias = Some(alias.into());
        }
    }
    right.input.operands.push(inner);
    right.output.columns = retained;
    column_aliases.clear();
    block.predicates[0] = condition;
    for (target, value) in block.output.columns.iter_mut().zip(targets) {
        target.expression = value;
    }
    Some(())
}
