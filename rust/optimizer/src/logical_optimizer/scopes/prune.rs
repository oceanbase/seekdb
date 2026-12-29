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

//! Drop unused, at-most-one LEFT JOIN inputs before join reassociation.
//! Work from the root down so the removed ON clause no longer makes a
//! column of its predecessor live. Renumber remaining variables after interior removal.
use crate::logical_plan::scope::{Operand, Scope, SetInput};
use super::Catalog;
use crate::logical_optimizer::{block::require, eliminate::{equality_keys, safe_join_term}};
use query::{ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate, Source, SourceId};

mod forward;

fn plain_table(e: &Operand<'_>) -> bool {
    matches!(e, Operand::Scan(t) if t.sampling.is_none() && t.index_hints.is_none())
}

// No correlated readers or hidden producers may disappear along with
// the right side. Keep this in sync with the handles drained by discard.
fn simple(q: &Scope<'_>) -> bool {
    if q.locks_rows()
        || !q.apply.is_empty()
        || !q.definitions.is_empty()
        || !q.output.window_columns.is_empty()
        || !q.having.is_empty()
        || q.limit.is_some()
        || !q.order.iter().all(|k| k.expression.is_immutable())
        || !q.predicates.iter().all(Predicate::is_immutable)
        || !q.output.columns.iter().all(|p| {
            p.expression.is_immutable()
                && !p.expression.contains_set_returning_call()
                && !p.expression.contains_window()
        })
        || q.group
            .as_ref()
            .is_some_and(|g| g.keys.iter().any(|k| !k.expression.is_immutable()))
    {
        return false;
    }
    match q.input.set.as_deref() {
        None => q.input.operands.len() <= 1 && q.input.operands.iter().all(plain_table),
        Some(set) => {
            q.input.operands.is_empty()
                && matches!(&set.input,
            SetInput::Compound(inputs) if inputs.iter().all(|i| simple(&i)))
        }
    }
}

fn discard<'s>(q: Scope<'s>, discarded: &mut Vec<crate::ScanBinding<'s>>) {
    for entry in q.input.operands {
        let Operand::Scan(t) = entry else {
            unreachable!()
        };
        discarded.push(t);
    }
    if let Some(set) = q.input.set {
        let SetInput::Compound(inputs) = set.input else {
            unreachable!()
        };
        for child in inputs {
            discard(child, discarded);
        }
    }
}

// Follow exactly the sources accepted by simple() and drained by discard().
// Skipping a row policy could suppress an error even for a unique match.
fn can_discard<C: Catalog>(catalog: C, entry: &Operand<'_>) -> Result<bool, C::Error> {
    fn repeatable<C: Catalog>(catalog: C, query: &Scope<'_>) -> Result<bool, C::Error> {
        for operand in &query.input.operands {
            if !can_discard(catalog, operand)? {
                return Ok(false);
            }
        }
        if let Some(set) = &query.input.set {
            let SetInput::Compound(children) = &set.input else { return Ok(false) };
            for child in children {
                if !repeatable(catalog, child)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
    match entry {
        Operand::Scan(table) => catalog.repeatable_scan(table.id, table.only),
        Operand::Derived { query, .. } => repeatable(catalog, query),
        _ => Ok(false),
    }
}

fn projected_key<C: Catalog>(
    resolver: C,
    q: &Scope<'_>,
    keys: &[ColumnIdentity],
) -> Result<bool, C::Error> {
    let covered = |i| keys.contains(&ColumnIdentity::Output(query::OutputOrdinal(i)));
    let complete = || (0..q.output.columns.len()).all(covered);
    if let Some(set) = &q.input.set {
        return Ok(set.operator == sql_types::query::SetOperator::Union && complete());
    }
    if q.output.distinct {
        return Ok(q.output.distinct_on == 0 && complete());
    }
    if let Some(g) = &q.group {
        // An empty grouping set contributes one row even without input.
        // Multiple occurrences can therefore generate duplicate matches.
        if !g.sets.is_empty() {
            return Ok(matches!(g.sets.as_slice(), [only] if only.is_empty()));
        }
        return Ok(!g.rollup
            && g.keys.iter().all(|key| match &key.expression {
                Expr::OutputRef { index, .. } => covered(index.0),
                e => q
                    .output.columns
                    .iter()
                    .enumerate()
                    .any(|(i, p)| covered(i) && &p.expression == e),
            }));
    }
    let [Operand::Scan(t)] = q.input.operands.as_slice() else {
        return Ok(q.input.operands.is_empty());
    };
    let ids = q
        .output.columns
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            let Expr::Column(ColumnRef::Column(v)) = &p.expression else {
                return None;
            };
            covered(i).then_some(v.catalog_id()?.0)
        })
        .collect::<Vec<_>>();
    Ok(!ids.is_empty() && resolver.strict_join_key(t.id, t.only, &ids)?)
}

// A complete unique key must be bound by earlier relations. Additional
// immutable conditions can suppress a match but cannot add another one.
fn unique<C: Catalog>(
    resolver: C,
    q: &Scope<'_>,
    id: SourceId,
    on: &[Predicate],
    removed: &mut Vec<SourceId>,
    end: &mut usize,
) -> Result<bool, C::Error> {
    if !on.iter().all(safe_join_term) {
        return Ok(false);
    }
    removed.push(id);
    match q.input.joins.get(id) {
        Some(Source::Table(i)) if i.0 + 1 == *end => {
            let keys = equality_keys(on, i);
            *end = i.0;
            if keys.is_empty() || !can_discard(resolver, &q.input.operands[i.0])? {
                return Ok(false);
            }
            match &q.input.operands[i.0] {
                Operand::Scan(t) => {
                    let ids = keys
                        .iter()
                        .filter_map(|k| match k {
                            ColumnIdentity::Catalog(id) => Some(id.0),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    Ok(!ids.is_empty() && resolver.strict_join_key(t.id, t.only, &ids)?)
                }
                Operand::Derived { query, .. } => projected_key(resolver, query, &keys),
                _ => Ok(false),
            }
        }
        Some(Source::Join {
            left,
            right,
            kind: JoinKind::Left,
            conditions,
            ..
        }) => Ok(unique(resolver, q, *right, conditions, removed, end)?
            && unique(resolver, q, *left, on, removed, end)?),
        _ => Ok(false),
    }
}

pub(super) fn suffix<'s, C: Catalog>(
    resolver: C,
    evaluator: &dyn crate::ExpressionEvaluator,
    q: &mut Scope<'s>,
    discarded: &mut Vec<crate::ScanBinding<'s>>,
    has_write_target: bool,
    root: bool,
) -> Result<(), C::Error> {
    for sub in &mut q.apply {
        suffix(resolver, evaluator, sub, discarded, false, false)?;
    }
    for entry in &mut q.input.operands {
        if let Operand::Derived { query, lateral, .. } = entry {
            if !*lateral || query.input.operands.iter().all(plain_table) {
                suffix(resolver, evaluator, query, discarded, false, false)?;
            }
        }
    }
    // The write target supplies the locator of the tuple to modify;
    // a source row with the same key cannot replace it.
    if !has_write_target { super::self_join::merge(resolver, evaluator, q, discarded)?; }
    forward::fold(q);
    forward::orient(q);
    forward_alias(resolver, q, discarded)?;
    fold_constant_range(q);
    drive_filtered_join(resolver, q)?;
    restrict_extension(q);
    restrict_projected_product(q);
    let plain = |e: &Operand<'_>| {
        plain_table(e)
            || matches!(e,
        Operand::Derived {query, lateral:false, snapshot:None, joined:false, hybrid_search:false,..}
            if simple(query))
    };
    if !(2..=128).contains(&q.input.operands.len()) || q.input.joins.roots.is_empty() {
        return Ok(());
    }
    let set_semantics = !has_write_target && super::keys::ignores_duplicates(q)
        && q.apply.is_empty() && !q.input.hinted
        && q.predicates.iter().all(Predicate::is_immutable)
        && q.order.iter().all(|k| matches!(k.expression, Expr::Column(_) | Expr::OutputRef { .. }))
        && q.input.operands.iter().all(|r| matches!(r, Operand::Scan(t)
            if t.snapshot.is_none() && t.partitions.is_none() && !t.returning_image));
    if q.locks_rows()
        // Interior removal must also renumber group keys. Restrict grouped
        // pruning to a single trailing input, with no sibling references.
        || (q.group.is_some() && (!set_semantics || q.input.operands.len() != 2))
        || !q.having.is_empty()
        || !q.definitions.is_empty()
        || !q.output.window_columns.is_empty()
        || q.input.set.is_some()
        || !q.input.operands.iter().all(plain)
    {
        return Ok(());
    }
    let scalar = forward::scalar(q);
    if !q.apply.is_empty() && scalar.is_none() {
        if q.input.operands.len() > 2 && q.input.operands.iter().all(plain_table) && tracked_exists(q) {
            interior(resolver, q, discarded)?;
        }
        return Ok(());
    }
    orient_empty_join(q);
    if q.input.operands.len() > 2 && q.input.operands.iter().all(plain_table) {
        interior(resolver, q, discarded)?;
    }
    // A standalone base pair retains both scan identities until the
    // operator pass, including when its parent is a COUNT aggregate.
    if root && !set_semantics && q.input.operands.len() == 2 && q.apply.is_empty()
        && q.input.operands.iter().all(plain_table)
    {
        return Ok(());
    }
    let mut needed = scalar.unwrap_or(0);
    if scalar.is_none() {
        for p in &q.output.columns {
            require(&p.expression, &mut needed);
        }
    }
    for key in q.order.iter().chain(q.group.iter().flat_map(|g| &g.keys)) {
        require(&key.expression, &mut needed);
    }
    for p in &q.predicates {
        p.for_each_child(|e| require(e, &mut needed));
    }
    // Earlier comma-separated inputs cannot refer to a later range.
    // Remove a suffix from the final tree without renumbering them.
    let last = q.input.joins.roots.len() - 1;
    while let Some(Source::Join {
        kind: JoinKind::Left,
        left,
        right,
        conditions,
        ..
    }) = q.input.joins.get(q.input.joins.roots[last])
    {
        let mut end = q.input.operands.len();
        let mut removed = vec![q.input.joins.roots[last]];
        if needed >= end {
            break;
        }
        if set_semantics && matches!(q.input.joins.get(*right), Some(Source::Table(i)) if i.0 + 1 == end)
            && conditions.iter().all(crate::logical_optimizer::predicate::join_key)
        {
            if !can_discard(resolver, &q.input.operands[end - 1])? {
                break;
            }
            removed.push(*right);
            end -= 1;
        } else if !unique(resolver, q, *right, conditions, &mut removed, &mut end)? || needed > end {
            break;
        }
        q.input.joins.roots[last] = *left;
        q.input.joins.nodes.retain(|(id, _)| !removed.contains(id));
        for entry in q.input.operands.drain(end..) {
            match entry {
                Operand::Scan(t) => discarded.push(t),
                Operand::Derived { query, .. } => discard(*query, discarded),
                _ => unreachable!(),
            }
        }
    }
    Ok(())
}

// A parenthesized join alias projects all its attributes, even when
// only preserved columns are used. Resolve output positions through
// that projection, including a scalar SELECT of an outer attribute.
fn forward_alias<'s, C: Catalog>(
    resolver: C,
    q: &mut Scope<'s>,
    discarded: &mut Vec<crate::ScanBinding<'s>>,
) -> Result<(), C::Error> {
    let [Operand::Derived {
        query,
        joined: true,
        lateral: false,
        snapshot: None,
        ..
    }] = q.input.operands.as_slice()
    else {
        return Ok(());
    };
    fn transparent(q: &Scope<'_>) -> bool {
        q.input.set.is_none()
            && q.group.is_none()
            && !q.locks_rows()
            && !q.output.distinct
            && q.order.is_empty()
            && q.predicates.is_empty()
            && q.having.is_empty()
            && q.limit.is_none()
            && q.definitions.is_empty()
            && q.output.window_columns.is_empty()
    }
    if !transparent(q)
        || !transparent(query)
        || !query.apply.is_empty()
        || query.input.operands.len() != 2
        || !query.input.operands.iter().all(plain_table)
        || !matches!(q.input.joins.single_root(), Some(Source::Table(_)))
    {
        return Ok(());
    }
    let Some(Source::Join {
        kind: JoinKind::Left,
        left,
        right,
        conditions,
        ..
    }) = query.input.joins.single_root()
    else {
        return Ok(());
    };
    if !matches!(query.input.joins.get(*left),Some(Source::Table(i)) if i.0==0) {
        return Ok(());
    }
    let forward = |v: &ColumnRef| -> Option<ColumnRef> {
        let ColumnRef::Column(var) = v else {
            return None;
        };
        let ColumnIdentity::Output(i) = var.identity else {
            return None;
        };
        let Expr::Column(c @ ColumnRef::Column(base)) = &query.output.columns.get(i.0)?.expression
        else {
            return None;
        };
        (base.relation.0 == 0
            && var.relation.0 == 0
            && base.column_type.sql_type == var.column_type.sql_type)
            .then(|| c.clone())
    };
    let mut targets = Vec::new();
    for p in &q.output.columns {
        match &p.expression {
            Expr::Column(v) => {
                let Some(c) = forward(v) else { return Ok(()) };
                targets.push(Expr::Column(c));
            }
            e @ Expr::Subquery {
                kind: query::SubqueryKind::Scalar,
                ..
            } => targets.push(e.clone()),
            _ => return Ok(()),
        }
    }
    let mut probes = Vec::new();
    for sub in &q.apply {
        if !transparent(sub)
            || !sub.apply.is_empty()
            || !sub.input.operands.is_empty()
            || sub.output.columns.len() != 1
        {
            return Ok(());
        }
        let Expr::OuterColumn { levels: 1, value } = &sub.output.columns[0].expression else {
            return Ok(());
        };
        let Some(value) = forward(value) else {
            return Ok(());
        };
        probes.push(Expr::OuterColumn { levels: 1, value });
    }
    let mut end = query.input.operands.len();
    if !unique(
        resolver,
        query,
        *right,
        conditions,
        &mut Vec::new(),
        &mut end,
    )? || end != 1
    {
        return Ok(());
    }
    let Operand::Derived { mut query, .. } = q.input.operands.remove(0) else {
        unreachable!()
    };
    let Some(Operand::Scan(table)) = query.input.operands.pop() else {
        unreachable!()
    };
    discarded.push(table);
    q.input.operands = query.input.operands;
    for (target, expr) in q.output.columns.iter_mut().zip(targets) {
        target.expression = expr;
    }
    for (sub, expr) in q.apply.iter_mut().zip(probes) {
        sub.output.columns[0].expression = expr;
    }
    Ok(())
}

// Only direct comparison operands may reference the parent here. This
// keeps the liveness check and renumbering in interior in the same scope.
fn tracked_exists(q: &Scope<'_>) -> bool {
    let [child] = q.apply.as_slice() else {
        return false;
    };
    let [Predicate::Exists {
        query: Expr::Subquery { index: 0, .. },
        ..
    }] = q.predicates.as_slice()
    else {
        return false;
    };
    child.input.operands.iter().all(plain_table)
        && child.input.set.is_none()
        && !child.locks_rows()
        && child.apply.is_empty()
        && child.definitions.is_empty()
        && child.output.window_columns.is_empty()
        && child.order.is_empty()
        && child.limit.is_none()
        && child.having.is_empty()
        && child.group.is_none()
        && child
            .output.columns
            .iter()
            .all(|t| matches!(t.expression, Expr::SignedInteger { .. }))
        && child.input.joins.nodes.iter().all(|(_, n)| match n {
            Source::Join {
                conditions, keys, ..
            } => {
                keys.is_empty()
                    && conditions
                        .iter()
                        .all(|p| !p.any_child(|e| !independent(e, usize::MAX)))
            }
            Source::Table(_) => true,
        })
        && child.predicates.iter().all(|p| {
            matches!(p, Predicate::Compare { .. })
                && !p.any_child(|e| {
                    !matches!(
                        e,
                        Expr::Column(ColumnRef::Column(_))
                            | Expr::OuterColumn {
                                levels: 1,
                                value: ColumnRef::Column(_)
                            }
                            | Expr::SignedInteger { .. }
                    )
                })
        })
}

// An unused LEFT join can also occur before a later join. Unlike
// suffix removal, deleting it closes a gap in every following range
// number. Check all surviving expressions before changing any of them.
fn interior<'s, C: Catalog>(
    resolver: C,
    q: &mut Scope<'s>,
    discarded: &mut Vec<crate::ScanBinding<'s>>,
) -> Result<(), C::Error> {
    fn shift(e: &mut Expr, index: usize) {
        if let Expr::Column(ColumnRef::Column(v)) = e {
            if v.relation.0 > index {
                v.relation.0 -= 1;
            }
        } else {
            e.for_each_child_mut(|child| shift(child, index));
        }
    }
    if q.input.joins.roots.len() != 1
        || q.input.joins.nodes.iter().any(|(_, node)| {
            matches!(node,
        Source::Join{keys,using_alias,..} if !keys.is_empty() || using_alias.is_some())
        })
    {
        return Ok(());
    }
    for pos in (0..q.input.joins.nodes.len()).rev() {
        let Some(&(
            id,
            Source::Join {
                kind: JoinKind::Left,
                left,
                right,
                ref conditions,
                ..
            },
        )) = q.input.joins.nodes.get(pos)
        else {
            continue;
        };
        let Some(Source::Table(i)) = q.input.joins.get(right) else {
            continue;
        };
        let index = i.0;
        if index + 1 >= q.input.operands.len() || id == q.input.joins.roots[0] {
            continue;
        }
        let safe = |p: &Predicate| !p.any_child(|e| !independent(e, index));
        if !q
            .output.columns
            .iter()
            .all(|p| independent(&p.expression, index))
            || !q.order.iter().all(|k| independent(&k.expression, index))
            || (q.apply.is_empty() && !q.predicates.iter().all(safe))
            || q.apply.iter().any(|sub| {
                sub.predicates.iter().any(|p| {
                    p.any_child(|e|
                matches!(e,Expr::OuterColumn{value:ColumnRef::Column(v),..} if v.relation.0==index))
                })
            })
            || !q.input.joins.nodes.iter().all(|(other, node)| {
                *other == id
                    || match node {
                        Source::Join { conditions, .. } => conditions.iter().all(safe),
                        _ => true,
                    }
            })
        {
            continue;
        }
        let mut end = index + 1;
        if !unique(resolver, q, right, conditions, &mut Vec::new(), &mut end)? {
            continue;
        }
        let Operand::Scan(t) = q.input.operands.remove(index) else {
            unreachable!()
        };
        discarded.push(t);
        q.input.joins.nodes.retain(|(n, _)| *n != id && *n != right);
        for (_, node) in &mut q.input.joins.nodes {
            match node {
                Source::Table(i) => {
                    if i.0 > index {
                        i.0 -= 1;
                    }
                }
                Source::Join {
                    left: a,
                    right: b,
                    conditions,
                    ..
                } => {
                    if *a == id {
                        *a = left;
                    }
                    if *b == id {
                        *b = left;
                    }
                    for p in conditions {
                        p.for_each_child_mut(|e| shift(e, index));
                    }
                }
            }
        }
        for p in &mut q.output.columns {
            shift(&mut p.expression, index);
        }
        for k in &mut q.order {
            shift(&mut k.expression, index);
        }
        for p in &mut q.predicates {
            p.for_each_child_mut(|e| shift(e, index));
        }
        for sub in &mut q.apply {
            for p in &mut sub.predicates {
                p.for_each_child_mut(|e| {
                    if let Expr::OuterColumn {
                        value: ColumnRef::Column(v),
                        ..
                    } = e
                    {
                        if v.relation.0 > index {
                            v.relation.0 -= 1;
                        }
                    }
                });
            }
        }
    }
    Ok(())
}

// A non-materialized constant SELECT at the end of a join list
// contributes exactly one row. Substitute its attributes before
// proving keys so the resulting restrictions belong to the base scan.
fn fold_constant_range(q: &mut Scope<'_>) {
    let [definition] = q.definitions.as_slice() else {
        return;
    };
    let sub = &definition.plan;
    if definition.materialized
        || !simple(sub)
        || q.limit.is_some()
        || !sub.input.operands.is_empty()
        || sub.input.set.is_some()
        || !sub.predicates.is_empty()
        || sub.group.is_some()
        || !sub.order.is_empty()
        || sub.output.columns.is_empty()
        || !sub.output.columns.iter().all(|p| {
            matches!(
                p.expression,
                Expr::Literal(_)
                    | Expr::SignedInteger { .. }
                    | Expr::Boolean(_)
                    | Expr::Call {
                        function: query::Function::Cast,
                        ..
                    }
            ) && !p.expression.depends_on_row()
                && !p.expression.references_outer()
                && !p.expression.contains_aggregate()
        })
        || q.locks_rows()
        || q.input.set.is_some()
        || q.group.is_some()
        || !q.having.is_empty()
        || !q.order.is_empty()
        || !q.apply.is_empty()
        || !q.output.window_columns.is_empty()
    {
        return;
    }
    let Some((Operand::CommonTable { reference, .. }, others)) = q.input.operands.split_last()
    else {
        return;
    };
    let index = others.len();
    if !others.iter().all(plain_table) || reference.index != 0 || reference.levels != 0 {
        return;
    }
    let Some(Source::Join {
        kind: JoinKind::Left | JoinKind::Inner,
        left,
        right,
        conditions,
        keys,
        ..
    }) = q.input.joins.single_root()
    else {
        return;
    };
    if !keys.is_empty()
        || !matches!(q.input.joins.get(*right),Some(Source::Table(i)) if i.0==index)
        || !matches!(
            conditions.as_slice(),
            [] | [Predicate::Truth(Expr::Boolean(true))]
        )
    {
        return;
    }
    let mut needed = 0;
    for p in &q.output.columns {
        require(&p.expression, &mut needed);
    }
    if needed > index {
        return;
    }
    let mut filters = q.predicates.clone();
    for p in &mut filters {
        p.for_each_child_mut(|e| {
            e.substitute_columns(&mut |v, level| {
                if v.relation.0 != index || level != 0 {
                    return None;
                }
                let ColumnIdentity::Output(i) = v.identity else {
                    return None;
                };
                Some(sub.output.columns.get(i.0)?.expression.clone())
            })
        });
        p.for_each_child(|e| require(e, &mut needed));
    }
    if needed > index {
        return;
    }
    let (left, right, root) = (*left, *right, q.input.joins.roots[0]);
    q.predicates = filters;
    q.input.joins.roots[0] = left;
    q.input.joins
        .nodes
        .retain(|(id, _)| *id != root && *id != right);
    q.input.operands.pop();
    q.definitions.clear();
}

fn independent(e: &Expr, index: usize) -> bool {
    match e {
        Expr::Column(ColumnRef::Column(v)) => v.relation.0 != index,
        Expr::Call {
            function: query::Function::WholeRow(..),
            ..
        }
        | Expr::MatchAgainst { .. }
        | Expr::ElasticMatch { .. }
        | Expr::Column(_)
        | Expr::OuterColumn { .. }
        | Expr::Subquery { .. }
        | Expr::Window(_)
        | Expr::Aggregate(_) => false,
        _ => !e.any_child(|child| !independent(child, index)),
    }
}

// Keep the preserved scan on the outside so an impossible match only
// needs the projected child's layout. The leaf indices stay in source
// order. Exchange the ranges and all consumers of their columns together.
fn orient_empty_join(q: &mut Scope<'_>) {
    let [prefix @ .., Operand::Derived { query: sub, .. }, Operand::Scan(_)] =
        q.input.operands.as_slice()
    else {
        return;
    };
    let i = prefix.len();
    if !prefix.iter().all(plain_table) || !sub.input.operands.iter().all(plain_table) || !can_exchange(q)
    {
        return;
    }
    let Some(join)=q.input.joins.nodes.iter().position(|(_,n)| {
        let Source::Join{kind:JoinKind::Right,left,right,conditions,..}=n else{return false;};
        let [Predicate::Truth(e)]=conditions.as_slice() else{return false;};
        matches!(q.input.joins.get(*left),Some(Source::Table(j)) if j.0==i)
        && matches!(q.input.joins.get(*right),Some(Source::Table(j)) if j.0==i+1)
        && (e.is_null_literal() || matches!(e,Expr::Boolean(false))
            || matches!(e,Expr::Call{function:query::Function::Cast,operands,..} if matches!(operands.as_ref(),[Expr::Null])))
    }) else{return;};
    exchange_ranges(q, i, join, JoinKind::Left);
}

// Only ordinary column references are renumbered. Reject row expressions,
// merged columns and subqueries with independent scopes.
fn can_exchange(q: &Scope<'_>) -> bool {
    let safe = |e: &Expr| independent(e, usize::MAX);
    let valid = |p: &Predicate| !p.any_child(|e| !safe(e));
    q.input.joins.roots.len() == 1
        && q.limit.is_none()
        && q.output.columns.iter().all(|t| safe(&t.expression))
        && q.order.iter().all(|t| safe(&t.expression))
        && q.predicates.iter().all(valid)
        && q.input.joins.nodes.iter().all(|(_, n)| match n {
            Source::Join {
                conditions,
                keys,
                using_alias,
                ..
            } => keys.is_empty() && using_alias.is_none() && conditions.iter().all(valid),
            Source::Table(_) => true,
        })
}

pub(super) fn exchange_ranges(q: &mut Scope<'_>, i: usize, join: usize, new_kind: JoinKind) {
    fn exchange(e: &mut Expr, i: usize) {
        if let Expr::Column(ColumnRef::Column(v)) = e {
            if v.relation.0 == i {
                v.relation.0 += 1;
            } else if v.relation.0 == i + 1 {
                v.relation.0 -= 1;
            }
        } else {
            e.for_each_child_mut(|c| exchange(c, i));
        }
    }
    q.input.operands.swap(i, i + 1);
    for t in &mut q.output.columns {
        exchange(&mut t.expression, i);
    }
    for t in &mut q.order {
        exchange(&mut t.expression, i);
    }
    for p in &mut q.predicates {
        p.for_each_child_mut(|e| exchange(e, i));
    }
    for (pos, (_, node)) in q.input.joins.nodes.iter_mut().enumerate() {
        if let Source::Join {
            kind, conditions, ..
        } = node
        {
            if pos == join {
                *kind = new_kind;
            }
            for p in conditions {
                p.for_each_child_mut(|e| exchange(e, i));
            }
        }
    }
}

// Return the local expression only if the entire predicate is supplied
// by the projected input. Refuse mixed scopes.
fn expand_filter(p: &Predicate, sub: &Scope<'_>, range: usize) -> Option<Predicate> {
    let mut filter = p.clone();
    let mut local = true;
    filter.substitute_columns(&mut |v, level| {
        if let (0, ColumnIdentity::Output(i)) = (level, v.identity) {
            if v.relation.0 != range {
                local = false;
                return None;
            }
            if let Some(item) = sub.output.columns.get(i.0) {
                return Some(item.expression.clone());
            }
        }
        local = false;
        None
    });
    local.then_some(filter)
}

// A strict filter on a projected join discards its synthetic null row.
// Drive the join from the smaller base scan and evaluate the restriction
// once per matching tuple, before pairing it with the outer table.
fn drive_filtered_join<C: Catalog>(r: C, q: &mut Scope<'_>) -> Result<(), C::Error> {
    fn pair(q: &Scope<'_>, kind: JoinKind) -> Option<(usize, SourceId)> {
        if q.input.operands.len() != 2
            || !can_exchange(q)
            || q.output.distinct
            || q.locks_rows()
            || q.input.set.is_some()
            || q.group.is_some()
            || !q.order.is_empty()
            || !q.having.is_empty()
            || !q.apply.is_empty()
            || !q.definitions.is_empty()
            || !q.output.window_columns.is_empty()
            || q.output.columns
                .iter()
                .any(|p| !p.expression.is_immutable() || p.expression.contains_set_returning_call())
        {
            return None;
        }
        let id = q.input.joins.root_id()?;
        let Source::Join {
            kind: k,
            left,
            right,
            conditions,
            ..
        } = q.input.joins.get(id)?
        else {
            return None;
        };
        if *k != kind
            || !matches!(q.input.joins.get(*left),Some(Source::Table(i)) if i.0==0)
            || !matches!(q.input.joins.get(*right),Some(Source::Table(i)) if i.0==1)
            || !conditions.iter().all(Predicate::is_immutable)
        {
            return None;
        }
        Some((q.input.joins.nodes.iter().position(|(i, _)| *i == id)?, *right))
    }
    let [Operand::Scan(_), Operand::Derived {
        query: sub,
        lateral: false,
        snapshot: None,
        joined: false,
        hybrid_search: false,
        ..
    }] = q.input.operands.as_slice()
    else {
        return Ok(());
    };
    let [p] = q.predicates.as_slice() else {
        return Ok(());
    };
    let Some((top, right)) = pair(q, JoinKind::Left) else {
        return Ok(());
    };
    let Some((child, _)) = pair(sub, JoinKind::Inner) else {
        return Ok(());
    };
    if !plain_table(&q.input.operands[0])
        || !sub.input.operands.iter().all(plain_table)
        || !sub.predicates.is_empty()
        || !p.is_immutable()
        || !super::full::rejects_nulls(q, right, p)
    {
        return Ok(());
    }
    let [Operand::Scan(a), Operand::Scan(b)] = sub.input.operands.as_slice() else {
        return Ok(());
    };
    let (Some(large), Some(small)) = (r.estimated_rows(a.id)?, r.estimated_rows(b.id)?) else {
        return Ok(());
    };
    if large <= 16.0 || large <= small * 4.0 {
        return Ok(());
    }
    let Some(filter) = expand_filter(p, sub, 1) else {
        return Ok(());
    };
    let Operand::Derived { query: sub, .. } = &mut q.input.operands[1] else {
        unreachable!()
    };
    // This is an inner join. Attach the condition to the lookup so
    // rejected rows never enter its projection.
    let Source::Join { conditions, .. } = &mut sub.input.joins.nodes[child].1 else {
        unreachable!()
    };
    conditions.push(filter);
    exchange_ranges(sub, 0, child, JoinKind::Inner);
    q.predicates.clear();
    exchange_ranges(q, 0, top, JoinKind::Inner);
    Ok(())
}

// A later LEFT join preserves the entire prefix. A strict restriction on
// an unconditional earlier extension can therefore be applied inside that
// extension, including when a projected value depends on the driver.
fn restrict_extension(q: &mut Scope<'_>) {
    let [first, Operand::Derived {
        query: sub,
        snapshot: None,
        joined: false,
        hybrid_search: false,
        ..
    }, last] = q.input.operands.as_slice()
    else {
        return;
    };
    let [p] = q.predicates.as_slice() else {
        return;
    };
    if !plain_table(first)
        || !plain_table(last)
        || !simple(sub)
        || sub.input.operands.len() != 1
        || sub.input.set.is_some()
        || sub.group.is_some()
        || sub.output.distinct
        || !sub.predicates.is_empty()
        || !sub.order.is_empty()
        || q.locks_rows()
        || !q.apply.is_empty()
        || !p.is_immutable()
        || !independent(&Expr::Predicate(Box::new(p.clone())), usize::MAX)
        || sub
            .output.columns
            .iter()
            .any(|t| t.expression.contains_aggregate())
    {
        return;
    }
    let Some(Source::Join {
        kind: JoinKind::Left,
        left: prefix,
        right: tail,
        conditions,
        ..
    }) = q.input.joins.single_root()
    else {
        return;
    };
    if !matches!(q.input.joins.get(*tail),Some(Source::Table(i)) if i.0==2)
        || !conditions.iter().all(Predicate::is_immutable)
    {
        return;
    }
    let Some(Source::Join {
        kind: JoinKind::Left,
        left,
        right,
        conditions,
        keys,
        ..
    }) = q.input.joins.get(*prefix)
    else {
        return;
    };
    if !keys.is_empty()
        || !matches!(q.input.joins.get(*left),Some(Source::Table(i)) if i.0==0)
        || !matches!(q.input.joins.get(*right),Some(Source::Table(i)) if i.0==1)
        || !matches!(
            conditions.as_slice(),
            [] | [Predicate::Truth(Expr::Boolean(true))]
        )
        || !super::full::rejects_nulls(q, *right, p)
    {
        return;
    }
    let Some(filter) = expand_filter(p, sub, 1) else {
        return;
    };
    let prefix = *prefix;
    let Operand::Derived { query: sub, .. } = &mut q.input.operands[1] else {
        unreachable!()
    };
    sub.predicates.push(filter);
    q.predicates.clear();
    for (id, n) in &mut q.input.joins.nodes {
        if *id == prefix {
            if let Source::Join {
                kind, conditions, ..
            } = n
            {
                *kind = JoinKind::Inner;
                conditions.clear();
            }
        }
    }
}

// A restriction on the nullable projection removes all unmatched rows
// of a RIGHT product. Evaluate it below the projection so the physical
// scan can prune partitions on its original key.
fn restrict_projected_product(q: &mut Scope<'_>) {
    let [Operand::Derived {
        query: sub,
        lateral: false,
        joined: false,
        snapshot: None,
        hybrid_search: false,
        ..
    }, table] = q.input.operands.as_slice()
    else {
        return;
    };
    let Some(Source::Join {
        kind: JoinKind::Right,
        left,
        right,
        conditions,
        keys,
        ..
    }) = q.input.joins.single_root()
    else {
        return;
    };
    if !simple(sub)
        || sub.input.operands.len() != 1
        || sub.output.distinct
        || sub.input.set.is_some()
        || sub.group.is_some()
        || !sub.predicates.is_empty()
        || !sub.order.is_empty()
        || !plain_table(table)
        || sub
            .output.columns
            .iter()
            .any(|t| t.expression.contains_aggregate())
        || !keys.is_empty()
        || !matches!(
            conditions.as_slice(),
            [Predicate::Truth(Expr::Boolean(true))]
        )
        || !matches!(q.input.joins.get(*left),Some(Source::Table(i)) if i.0==0)
        || !matches!(q.input.joins.get(*right),Some(Source::Table(i)) if i.0==1)
        || q.locks_rows()
        || !q.apply.is_empty()
        || !q.predicates.iter().all(Predicate::is_immutable)
    {
        return;
    }
    let Some((pos, filter)) = q.predicates.iter().enumerate().find_map(|(pos, p)| {
        if !super::full::rejects_nulls(q, *left, p) || p.any_child(|e| !independent(e, usize::MAX))
        {
            return None;
        }
        Some((pos, expand_filter(p, sub, 0)?))
    }) else {
        return;
    };
    let Some(root) = q.input.joins.root_id() else {
        return;
    };
    let Operand::Derived { query: sub, .. } = &mut q.input.operands[0] else {
        unreachable!()
    };
    sub.predicates.push(filter);
    q.predicates.remove(pos);
    for (id, node) in &mut q.input.joins.nodes {
        if *id == root {
            if let Source::Join {
                kind, conditions, ..
            } = node
            {
                *kind = JoinKind::Inner;
                conditions.clear();
            }
        }
    }
}
