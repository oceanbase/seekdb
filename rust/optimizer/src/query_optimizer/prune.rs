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

//! Drop unused LEFT JOIN inputs whose multiplicity cannot affect the result.
//! Work from the root down so the removed ON clause no longer makes a
//! column of its predecessor live. Renumber remaining variables after interior removal.
use super::Catalog;
use query::{
    ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate, Query, RangeTableEntry, RelationRef,
    Source, SourceId,
};

mod forward;

fn require(e: &Expr, needed: &mut usize) {
    match e {
        Expr::Column(ColumnRef::Column(v)) => *needed = (*needed).max(v.relation.0 + 1),
        // Outer variables do not make any local suffix live.
        Expr::OuterColumn {
            levels: 1..,
            value: ColumnRef::Column(_),
        } => (),
        Expr::Call {
            function: query::Function::WholeRow(..),
            ..
        }
        | Expr::Column(_)
        | Expr::OuterColumn { .. }
        | Expr::Subquery { .. }
        | Expr::MatchAgainst { .. }
        | Expr::ElasticMatch { .. } => *needed = usize::MAX,
        _ => e.for_each_child(|c| require(c, needed)),
    }
}

fn plain_table(e: &RangeTableEntry<'_>) -> bool {
    matches!(e, RangeTableEntry::Table(t) if t.sampling.is_none() && t.index_hints.is_none())
}

// No correlated readers or hidden producers may disappear along with
// the right side. Keep this in sync with the handles drained by discard.
fn simple(q: &Query<'_>) -> bool {
    if q.locks_rows()
        || !q.subqueries.is_empty()
        || !q.common_tables.is_empty()
        || !q.named_window_columns.is_empty()
        || !q.having.is_empty()
        || q.limit.is_some()
        || !q.order.iter().all(|k| k.expression.is_immutable())
        || !q.filter.iter().all(Predicate::is_immutable)
        || !q.projection.iter().all(|p| {
            p.expression.is_immutable()
                && !p.expression.contains_set_returning_call()
                && !p.expression.contains_window()
        })
        || q.grouping
            .as_ref()
            .is_some_and(|g| g.keys.iter().any(|k| !k.expression.is_immutable()))
    {
        return false;
    }
    match q.set.as_deref() {
        None => q.relations.len() <= 1 && q.relations.iter().all(plain_table),
        Some(set) => {
            q.relations.is_empty()
                && matches!(&set.input,
            query::SetInput::Compound(inputs) if inputs.iter().all(|i| simple(&i.query)))
        }
    }
}

fn discard<'s>(q: Query<'s>, discarded: &mut Vec<RelationRef<'s>>) {
    for entry in q.relations {
        let RangeTableEntry::Table(t) = entry else {
            unreachable!()
        };
        discarded.push(t);
    }
    if let Some(set) = q.set {
        let query::SetInput::Compound(inputs) = set.input else {
            unreachable!()
        };
        for child in inputs {
            discard(child.query, discarded);
        }
    }
}

// Uniqueness and duplicate insensitivity say nothing about whether
// skipping the scan would suppress row policy evaluation.
fn can_discard<C: Catalog>(resolver: C, entry: &RangeTableEntry<'_>) -> Result<bool, C::Error> {
    match entry {
        RangeTableEntry::Table(t) => resolver.repeatable_scan(t.id, t.only),
        RangeTableEntry::Derived { query, .. } => {
            let mut sources = Vec::new();
            query.relation_sources(&mut sources);
            for (id, only) in sources {
                if !resolver.repeatable_scan(id, only)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn projected_key<C: Catalog>(
    resolver: C,
    q: &Query<'_>,
    keys: &[ColumnIdentity],
) -> Result<bool, C::Error> {
    let covered = |i| keys.contains(&ColumnIdentity::Output(query::OutputOrdinal(i)));
    let complete = || (0..q.projection.len()).all(covered);
    if let Some(set) = &q.set {
        return Ok(set.operator == sql_types::query::SetOperator::Union && complete());
    }
    if q.options.distinct {
        return Ok(q.options.distinct_on == 0 && complete());
    }
    if let Some(g) = &q.grouping {
        // An empty grouping set contributes one row even without input.
        // Multiple occurrences can therefore generate duplicate matches.
        if !g.sets.is_empty() {
            return Ok(matches!(g.sets.as_slice(), [only] if only.is_empty()));
        }
        return Ok(!g.rollup
            && g.keys.iter().all(|key| match &key.expression {
                Expr::OutputRef { index, .. } => covered(index.0),
                e => q
                    .projection
                    .iter()
                    .enumerate()
                    .any(|(i, p)| covered(i) && &p.expression == e),
            }));
    }
    let [RangeTableEntry::Table(t)] = q.relations.as_slice() else {
        return Ok(q.relations.is_empty());
    };
    let ids = q
        .projection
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

// Uniqueness bounds the match count, but every discarded condition
// must also be safe to skip. Immutable calls can still throw.
fn safe_join_term(p: &Predicate) -> bool {
    let direct = |e: &Expr| matches!(e, Expr::Column(ColumnRef::Column(_))
        | Expr::SignedInteger { .. } | Expr::Literal(_) | Expr::Boolean(_) | Expr::Null);
    match p {
        Predicate::Compare { left, right, operator, .. } => direct(left) && direct(right)
            && crate::access::key_comparison(*operator).is_some() && p.is_immutable(),
        Predicate::NullTest { operand, row_width: None, .. } => direct(operand),
        _ => false,
    }
}

// A complete unique key must be bound by earlier relations.
fn unique<C: Catalog>(
    resolver: C,
    q: &Query<'_>,
    id: SourceId,
    on: &[Predicate],
    removed: &mut Vec<SourceId>,
    end: &mut usize,
) -> Result<bool, C::Error> {
    if !on.iter().all(safe_join_term) {
        return Ok(false);
    }
    removed.push(id);
    match q.sources.get(id) {
        Some(Source::Table(i)) if i.0 + 1 == *end => {
            let keys = on
                .iter()
                .filter_map(|p| {
                    let Predicate::Compare {
                        operator,
                        left,
                        right,
                        comparison_type,
                    } = p
                    else {
                        return None;
                    };
                    if crate::access::key_comparison(*operator) != Some(query::Comparison::Eq) {
                        return None;
                    }
                    let (v, other) = match (left, right) {
                        (Expr::Column(ColumnRef::Column(v)), e) if v.relation == *i => (v, e),
                        (e, Expr::Column(ColumnRef::Column(v))) if v.relation == *i => (v, e),
                        _ => return None,
                    };
                    match other {
                        Expr::Column(ColumnRef::Column(o)) if o.relation.0 < i.0 => (),
                        e if !e.depends_on_row() && !e.references_outer() && e.is_immutable() => (),
                        _ => return None,
                    }
                    let a = &v.column_type.sql_type;
                    let b = other.sql_type()?;
                    let same_text = a.oid() == sql_types::Oid::TEXT
                        && matches!(b.oid(), sql_types::Oid::TEXT | sql_types::Oid::NAME)
                        && a.collation() == b.collation()
                        && comparison_type
                            .collation()
                            .is_none_or(|c| Some(c) == a.collation());
                    if !same_text && !(a.is_signed_integer() && b.is_signed_integer()) {
                        return None;
                    }
                    Some(v.identity)
                })
                .collect::<Vec<_>>();
            *end = i.0;
            if keys.is_empty() || !can_discard(resolver, &q.relations[i.0])? {
                return Ok(false);
            }
            match &q.relations[i.0] {
                RangeTableEntry::Table(t) => {
                    let ids = keys
                        .iter()
                        .filter_map(|k| match k {
                            ColumnIdentity::Catalog(id) => Some(id.0),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    Ok(!ids.is_empty() && resolver.strict_join_key(t.id, t.only, &ids)?)
                }
                RangeTableEntry::Derived { query, .. } => projected_key(resolver, query, &keys),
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
    q: &mut Query<'s>,
    discarded: &mut Vec<RelationRef<'s>>,
    has_write_target: bool,
) -> Result<(), C::Error> {
    for sub in &mut q.subqueries {
        suffix(resolver, sub, discarded, false)?;
    }
    for entry in &mut q.relations {
        if let RangeTableEntry::Derived { query, lateral, .. } = entry {
            if !*lateral || query.relations.iter().all(plain_table) {
                suffix(resolver, query, discarded, false)?;
            }
        }
    }
    // The write target supplies the locator of the tuple to modify;
    // a source row with the same key cannot replace it.
    if !has_write_target { super::self_join::merge(resolver, q, discarded)?; }
    forward::fold(q);
    forward::orient(q);
    forward_alias(resolver, q, discarded)?;
    fold_constant_range(q);
    drive_filtered_join(resolver, q)?;
    restrict_extension(q);
    restrict_projected_product(q);
    let plain = |e: &RangeTableEntry<'_>| {
        plain_table(e)
            || matches!(e,
        RangeTableEntry::Derived {query, lateral:false, snapshot:None, joined:false, hybrid_search:false,..}
            if simple(query))
    };
    if !(2..=128).contains(&q.relations.len()) || q.sources.roots.is_empty() {
        return Ok(());
    }
    let set_semantics = !has_write_target && super::keys::ignores_duplicates(q)
        && q.subqueries.is_empty() && q.hints.items.is_empty()
        && q.filter.iter().all(Predicate::is_immutable)
        && q.order.iter().all(|k| matches!(k.expression, Expr::Column(_) | Expr::OutputRef { .. }))
        && q.relations.iter().all(|r| matches!(r, RangeTableEntry::Table(t)
            if t.snapshot.is_none() && t.partitions.is_none() && !t.returning_image));
    if q.locks_rows()
        // Interior removal must also renumber group keys. Restrict grouped
        // pruning to a single trailing input, with no sibling references.
        || (q.grouping.is_some() && (!set_semantics || q.relations.len() != 2))
        || !q.having.is_empty()
        || !q.common_tables.is_empty()
        || !q.named_window_columns.is_empty()
        || q.set.is_some()
        || !q.relations.iter().all(plain)
    {
        return Ok(());
    }
    let scalar = forward::scalar(q);
    if !q.subqueries.is_empty() && scalar.is_none() {
        if q.relations.len() > 2 && q.relations.iter().all(plain_table) && tracked_exists(q) {
            interior(resolver, q, discarded)?;
        }
        return Ok(());
    }
    orient_empty_join(q);
    if q.relations.len() > 2 && q.relations.iter().all(plain_table) {
        interior(resolver, q, discarded)?;
    }
    let mut needed = scalar.unwrap_or(0);
    if scalar.is_none() {
        for p in &q.projection {
            require(&p.expression, &mut needed);
        }
    }
    for key in q.order.iter().chain(q.grouping.iter().flat_map(|g| &g.keys)) {
        require(&key.expression, &mut needed);
    }
    for p in &q.filter {
        p.for_each_child(|e| require(e, &mut needed));
    }
    // Earlier comma-separated inputs cannot refer to a later range.
    // Remove a suffix from the final tree without renumbering them.
    let last = q.sources.roots.len() - 1;
    while let Some(Source::Join {
        kind: JoinKind::Left,
        left,
        right,
        conditions,
        ..
    }) = q.sources.get(q.sources.roots[last])
    {
        let mut end = q.relations.len();
        let mut removed = vec![q.sources.roots[last]];
        if needed >= end {
            break;
        }
        if set_semantics && matches!(q.sources.get(*right), Some(Source::Table(i)) if i.0 + 1 == end)
            && conditions.iter().all(crate::logical_optimizer::join_key)
        {
            if !can_discard(resolver, &q.relations[end - 1])? {
                break;
            }
            removed.push(*right);
            end -= 1;
        } else if !unique(resolver, q, *right, conditions, &mut removed, &mut end)? || needed > end {
            break;
        }
        q.sources.roots[last] = *left;
        q.sources.nodes.retain(|(id, _)| !removed.contains(id));
        for entry in q.relations.drain(end..) {
            match entry {
                RangeTableEntry::Table(t) => discarded.push(t),
                RangeTableEntry::Derived { query, .. } => discard(*query, discarded),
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
    q: &mut Query<'s>,
    discarded: &mut Vec<RelationRef<'s>>,
) -> Result<(), C::Error> {
    let [RangeTableEntry::Derived {
        query,
        joined: true,
        lateral: false,
        snapshot: None,
        ..
    }] = q.relations.as_slice()
    else {
        return Ok(());
    };
    fn transparent(q: &Query<'_>) -> bool {
        q.set.is_none()
            && q.grouping.is_none()
            && !q.locks_rows()
            && !q.options.distinct
            && q.order.is_empty()
            && q.filter.is_empty()
            && q.having.is_empty()
            && q.limit.is_none()
            && q.common_tables.is_empty()
            && q.named_window_columns.is_empty()
    }
    if !transparent(q)
        || !transparent(query)
        || !query.subqueries.is_empty()
        || query.relations.len() != 2
        || !query.relations.iter().all(plain_table)
        || !matches!(q.sources.single_root(), Some(Source::Table(_)))
    {
        return Ok(());
    }
    let Some(Source::Join {
        kind: JoinKind::Left,
        left,
        right,
        conditions,
        ..
    }) = query.sources.single_root()
    else {
        return Ok(());
    };
    if !matches!(query.sources.get(*left),Some(Source::Table(i)) if i.0==0) {
        return Ok(());
    }
    let forward = |v: &ColumnRef| -> Option<ColumnRef> {
        let ColumnRef::Column(var) = v else {
            return None;
        };
        let ColumnIdentity::Output(i) = var.identity else {
            return None;
        };
        let Expr::Column(c @ ColumnRef::Column(base)) = &query.projection.get(i.0)?.expression
        else {
            return None;
        };
        (base.relation.0 == 0
            && var.relation.0 == 0
            && base.column_type.sql_type == var.column_type.sql_type)
            .then(|| c.clone())
    };
    let mut targets = Vec::new();
    for p in &q.projection {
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
    for sub in &q.subqueries {
        if !transparent(sub)
            || !sub.subqueries.is_empty()
            || !sub.relations.is_empty()
            || sub.projection.len() != 1
        {
            return Ok(());
        }
        let Expr::OuterColumn { levels: 1, value } = &sub.projection[0].expression else {
            return Ok(());
        };
        let Some(value) = forward(value) else {
            return Ok(());
        };
        probes.push(Expr::OuterColumn { levels: 1, value });
    }
    let mut end = query.relations.len();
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
    let RangeTableEntry::Derived { mut query, .. } = q.relations.remove(0) else {
        unreachable!()
    };
    let Some(RangeTableEntry::Table(table)) = query.relations.pop() else {
        unreachable!()
    };
    discarded.push(table);
    q.relations = query.relations;
    for (target, expr) in q.projection.iter_mut().zip(targets) {
        target.expression = expr;
    }
    for (sub, expr) in q.subqueries.iter_mut().zip(probes) {
        sub.projection[0].expression = expr;
    }
    Ok(())
}

// Without grouping keys or aggregate inputs, HAVING tests one candidate
// even on empty input. Only reject that row at the statement root. Keep
// computed grouping inputs and any other predicates on their normal path.
pub(super) fn empty_having(q: &Query<'_>) -> bool {
    matches!(q.having.as_slice(), [Predicate::Truth(Expr::Boolean(false))])
        && q.grouping.is_none()
        && q.filter.is_empty()
        && q.relations.len() <= 1
        && q.relations.iter().all(plain_table)
        && q.set.is_none()
        && q.limit.is_none()
        && q.order.is_empty()
        && !q.options.distinct
        && !q.options.row_presence
        && !q.locks_rows()
        && q.named_window_columns.is_empty()
        && q.subqueries.is_empty()
        && q.common_tables.is_empty()
        && q.projection.iter().all(|target| {
            let expr = &target.expression;
            independent(expr, 0) && expr.is_immutable() && !expr.contains_set_returning_call()
        })
}

// Only conditions on live inner-join inputs are global requirements.
// Reuse the statement gate so authorization and output binding still run.
fn impossible_bounds(q: &Query<'_>) -> bool {
    if (q.filter.len() < 2 && q.relations.len() <= 1)
        || q.filter.len() > 64 || q.sources.nodes.len() > 64
        || q.relations.is_empty() || !q.hints.items.is_empty()
        || !q.relations.iter().all(|e| plain_table(e) && matches!(e, RangeTableEntry::Table(t)
            if t.snapshot.is_none() && t.partitions.is_none() && !t.returning_image))
    {
        return false;
    }
    let mut pending = q.sources.roots.clone();
    let mut tests = Vec::new();
    while let Some(id) = pending.pop() {
        match q.sources.get(id) {
            Some(Source::Table(_)) => (),
            Some(Source::Join { kind: JoinKind::Inner, left, right, conditions, .. }) => {
                if tests.len() + conditions.len() > 64 {
                    return false;
                }
                tests.extend(conditions);
                pending.extend([*left, *right]);
            }
            _ => return false,
        }
    }
    q.filter.len() + tests.len() >= 2
        && crate::logical_optimizer::incompatible(q.filter.iter().chain(tests))
}

pub(super) fn empty_filter<C: Catalog>(catalog: C, q: &Query<'_>) -> Result<bool, C::Error> {
    let reject_group = empty_having(q);
    if !reject_group && !rejects_source(q, true) {
        return Ok(false);
    }
    // The gate replaces the entire source, including siblings of an
    // empty derived input. Never lose a row policy on any of them.
    let mut sources = Vec::new();
    q.relation_sources(&mut sources);
    let mut infer_bounds = true;
    for (table, only) in sources {
        if !catalog.repeatable_scan(table, only)? {
            if catalog.has_row_security(table)? {
                return Ok(false);
            }
            // Inheritance and partitioning also prevent repeatable_scan.
            // Keep the existing proofs for those scans and catalog views.
            infer_bounds = false;
        }
    }
    Ok(reject_group || infer_bounds || rejects_source(q, false))
}

fn rejects_source(q: &Query<'_>, infer_bounds: bool) -> bool {
    let bounded = matches!(q.relations.as_slice(),[RangeTableEntry::Derived {
        query:child, lateral:false, snapshot:None, hybrid_search:false, ..
    }] if child.limit.is_some() && child.common_tables.is_empty());
    // A restriction on the preserved input can empty the join. A
    // contradiction on the nullable side only produces null extensions.
    fn rejects(q: &Query<'_>, id: SourceId, infer_bounds: bool) -> bool {
        if let Some(Source::Table(i)) = q.sources.get(id) {
            return matches!(q.relations.get(i.0), Some(RangeTableEntry::Derived {
                query: child, lateral: false, snapshot: None, hybrid_search: false, ..
            }) if child.relations.iter().all(plain_table) && rejects_source(child, infer_bounds));
        }
        let Some(Source::Join { kind, left, right, conditions, .. }) = q.sources.get(id) else {
            return false;
        };
        match kind {
            JoinKind::Inner => crate::physical_planner::contradiction(conditions)
                || rejects(q, *left, infer_bounds) || rejects(q, *right, infer_bounds),
            JoinKind::Left => rejects(q, *left, infer_bounds),
            JoinKind::Right => rejects(q, *right, infer_bounds),
            JoinKind::Full => rejects(q, *left, infer_bounds) && rejects(q, *right, infer_bounds),
            _ => false,
        }
    }
    let join = q.relations.len() >= 2;
    let filter = bounded || join && q.filter.iter().any(|p| matches!(p, Predicate::Truth(_)))
        || q.filter.len() >= 2 && !q.relations.is_empty() && q.relations.iter().all(plain_table);
    (filter && crate::physical_planner::contradiction(&q.filter)
        || join && q.sources.roots.iter().any(|id| rejects(q, *id, infer_bounds))
        || infer_bounds && impossible_bounds(q))
        && q.grouping.is_none()
        && q.having.is_empty()
        && !q.locks_rows()
        && q.set.is_none()
        && q.limit.is_none()
        && q.order.is_empty()
        && !q.options.distinct
        && q.subqueries.is_empty()
        && q.common_tables.is_empty()
        && q.projection
            .iter()
            .all(|p| !p.expression.contains_aggregate() && !p.expression.contains_window())
}

// Only direct comparison operands may reference the parent here. This
// keeps the liveness check and renumbering in interior in the same scope.
fn tracked_exists(q: &Query<'_>) -> bool {
    let [child] = q.subqueries.as_slice() else {
        return false;
    };
    let [Predicate::Exists {
        query: Expr::Subquery { index: 0, .. },
        ..
    }] = q.filter.as_slice()
    else {
        return false;
    };
    child.relations.iter().all(plain_table)
        && child.set.is_none()
        && !child.locks_rows()
        && child.subqueries.is_empty()
        && child.common_tables.is_empty()
        && child.named_window_columns.is_empty()
        && child.order.is_empty()
        && child.limit.is_none()
        && child.having.is_empty()
        && child.grouping.is_none()
        && child
            .projection
            .iter()
            .all(|t| matches!(t.expression, Expr::SignedInteger { .. }))
        && child.sources.nodes.iter().all(|(_, n)| match n {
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
        && child.filter.iter().all(|p| {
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
    q: &mut Query<'s>,
    discarded: &mut Vec<RelationRef<'s>>,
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
    if q.sources.roots.len() != 1
        || q.sources.nodes.iter().any(|(_, node)| {
            matches!(node,
        Source::Join{keys,using_alias,..} if !keys.is_empty() || using_alias.is_some())
        })
    {
        return Ok(());
    }
    for pos in (0..q.sources.nodes.len()).rev() {
        let Some(&(
            id,
            Source::Join {
                kind: JoinKind::Left,
                left,
                right,
                ref conditions,
                ..
            },
        )) = q.sources.nodes.get(pos)
        else {
            continue;
        };
        let Some(Source::Table(i)) = q.sources.get(right) else {
            continue;
        };
        let index = i.0;
        if index + 1 >= q.relations.len() || id == q.sources.roots[0] {
            continue;
        }
        let safe = |p: &Predicate| !p.any_child(|e| !independent(e, index));
        if !q
            .projection
            .iter()
            .all(|p| independent(&p.expression, index))
            || !q.order.iter().all(|k| independent(&k.expression, index))
            || (q.subqueries.is_empty() && !q.filter.iter().all(safe))
            || q.subqueries.iter().any(|sub| {
                sub.filter.iter().any(|p| {
                    p.any_child(|e|
                matches!(e,Expr::OuterColumn{value:ColumnRef::Column(v),..} if v.relation.0==index))
                })
            })
            || !q.sources.nodes.iter().all(|(other, node)| {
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
        let RangeTableEntry::Table(t) = q.relations.remove(index) else {
            unreachable!()
        };
        discarded.push(t);
        q.sources.nodes.retain(|(n, _)| *n != id && *n != right);
        for (_, node) in &mut q.sources.nodes {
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
        for p in &mut q.projection {
            shift(&mut p.expression, index);
        }
        for k in &mut q.order {
            shift(&mut k.expression, index);
        }
        for p in &mut q.filter {
            p.for_each_child_mut(|e| shift(e, index));
        }
        for sub in &mut q.subqueries {
            for p in &mut sub.filter {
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
fn fold_constant_range(q: &mut Query<'_>) {
    let [definition] = q.common_tables.as_slice() else {
        return;
    };
    let sub = &definition.query;
    if definition.materialized
        || !simple(sub)
        || q.limit.is_some()
        || !sub.relations.is_empty()
        || sub.set.is_some()
        || !sub.filter.is_empty()
        || sub.grouping.is_some()
        || !sub.order.is_empty()
        || sub.projection.is_empty()
        || !sub.projection.iter().all(|p| {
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
        || q.set.is_some()
        || q.grouping.is_some()
        || !q.having.is_empty()
        || !q.order.is_empty()
        || !q.subqueries.is_empty()
        || !q.named_window_columns.is_empty()
    {
        return;
    }
    let Some((RangeTableEntry::CommonTable { reference, .. }, others)) = q.relations.split_last()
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
    }) = q.sources.single_root()
    else {
        return;
    };
    if !keys.is_empty()
        || !matches!(q.sources.get(*right),Some(Source::Table(i)) if i.0==index)
        || !matches!(
            conditions.as_slice(),
            [] | [Predicate::Truth(Expr::Boolean(true))]
        )
    {
        return;
    }
    let mut needed = 0;
    for p in &q.projection {
        require(&p.expression, &mut needed);
    }
    if needed > index {
        return;
    }
    let mut filters = q.filter.clone();
    for p in &mut filters {
        p.for_each_child_mut(|e| {
            e.substitute_columns(&mut |v, level| {
                if v.relation.0 != index || level != 0 {
                    return None;
                }
                let ColumnIdentity::Output(i) = v.identity else {
                    return None;
                };
                Some(sub.projection.get(i.0)?.expression.clone())
            })
        });
        p.for_each_child(|e| require(e, &mut needed));
    }
    if needed > index {
        return;
    }
    let (left, right, root) = (*left, *right, q.sources.roots[0]);
    q.filter = filters;
    q.sources.roots[0] = left;
    q.sources
        .nodes
        .retain(|(id, _)| *id != root && *id != right);
    q.relations.pop();
    q.common_tables.clear();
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
fn orient_empty_join(q: &mut Query<'_>) {
    let [prefix @ .., RangeTableEntry::Derived { query: sub, .. }, RangeTableEntry::Table(_)] =
        q.relations.as_slice()
    else {
        return;
    };
    let i = prefix.len();
    if !prefix.iter().all(plain_table) || !sub.relations.iter().all(plain_table) || !can_exchange(q)
    {
        return;
    }
    let Some(join)=q.sources.nodes.iter().position(|(_,n)| {
        let Source::Join{kind:JoinKind::Right,left,right,conditions,..}=n else{return false;};
        let [Predicate::Truth(e)]=conditions.as_slice() else{return false;};
        matches!(q.sources.get(*left),Some(Source::Table(j)) if j.0==i)
        && matches!(q.sources.get(*right),Some(Source::Table(j)) if j.0==i+1)
        && (e.is_null_literal() || matches!(e,Expr::Boolean(false))
            || matches!(e,Expr::Call{function:query::Function::Cast,operands,..} if matches!(operands.as_ref(),[Expr::Null])))
    }) else{return;};
    exchange_ranges(q, i, join, JoinKind::Left);
}

// Only ordinary column references are renumbered. Reject row expressions,
// merged columns and subqueries with independent scopes.
fn can_exchange(q: &Query<'_>) -> bool {
    let safe = |e: &Expr| independent(e, usize::MAX);
    let valid = |p: &Predicate| !p.any_child(|e| !safe(e));
    q.sources.roots.len() == 1
        && q.limit.is_none()
        && q.projection.iter().all(|t| safe(&t.expression))
        && q.order.iter().all(|t| safe(&t.expression))
        && q.filter.iter().all(valid)
        && q.sources.nodes.iter().all(|(_, n)| match n {
            Source::Join {
                conditions,
                keys,
                using_alias,
                ..
            } => keys.is_empty() && using_alias.is_none() && conditions.iter().all(valid),
            Source::Table(_) => true,
        })
}

pub(super) fn exchange_ranges(q: &mut Query<'_>, i: usize, join: usize, new_kind: JoinKind) {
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
    q.relations.swap(i, i + 1);
    for t in &mut q.projection {
        exchange(&mut t.expression, i);
    }
    for t in &mut q.order {
        exchange(&mut t.expression, i);
    }
    for p in &mut q.filter {
        p.for_each_child_mut(|e| exchange(e, i));
    }
    for (pos, (_, node)) in q.sources.nodes.iter_mut().enumerate() {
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
fn expand_filter(p: &Predicate, sub: &Query<'_>, range: usize) -> Option<Predicate> {
    let mut filter = p.clone();
    let mut local = true;
    filter.substitute_columns(&mut |v, level| {
        if let (0, ColumnIdentity::Output(i)) = (level, v.identity) {
            if v.relation.0 != range {
                local = false;
                return None;
            }
            if let Some(item) = sub.projection.get(i.0) {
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
fn drive_filtered_join<C: Catalog>(r: C, q: &mut Query<'_>) -> Result<(), C::Error> {
    fn pair(q: &Query<'_>, kind: JoinKind) -> Option<(usize, SourceId)> {
        if q.relations.len() != 2
            || !can_exchange(q)
            || q.options.distinct
            || q.locks_rows()
            || q.set.is_some()
            || q.grouping.is_some()
            || !q.order.is_empty()
            || !q.having.is_empty()
            || !q.subqueries.is_empty()
            || !q.common_tables.is_empty()
            || !q.named_window_columns.is_empty()
            || q.projection
                .iter()
                .any(|p| !p.expression.is_immutable() || p.expression.contains_set_returning_call())
        {
            return None;
        }
        let id = q.sources.root_id()?;
        let Source::Join {
            kind: k,
            left,
            right,
            conditions,
            ..
        } = q.sources.get(id)?
        else {
            return None;
        };
        if *k != kind
            || !matches!(q.sources.get(*left),Some(Source::Table(i)) if i.0==0)
            || !matches!(q.sources.get(*right),Some(Source::Table(i)) if i.0==1)
            || !conditions.iter().all(Predicate::is_immutable)
        {
            return None;
        }
        Some((q.sources.nodes.iter().position(|(i, _)| *i == id)?, *right))
    }
    let [RangeTableEntry::Table(_), RangeTableEntry::Derived {
        query: sub,
        lateral: false,
        snapshot: None,
        joined: false,
        hybrid_search: false,
        ..
    }] = q.relations.as_slice()
    else {
        return Ok(());
    };
    let [p] = q.filter.as_slice() else {
        return Ok(());
    };
    let Some((top, right)) = pair(q, JoinKind::Left) else {
        return Ok(());
    };
    let Some((child, _)) = pair(sub, JoinKind::Inner) else {
        return Ok(());
    };
    if !plain_table(&q.relations[0])
        || !sub.relations.iter().all(plain_table)
        || !sub.filter.is_empty()
        || !p.is_immutable()
        || !super::full::rejects_nulls(q, right, p)
    {
        return Ok(());
    }
    let [RangeTableEntry::Table(a), RangeTableEntry::Table(b)] = sub.relations.as_slice() else {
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
    let RangeTableEntry::Derived { query: sub, .. } = &mut q.relations[1] else {
        unreachable!()
    };
    // This is an inner join. Attach the condition to the lookup so
    // rejected rows never enter its projection.
    let Source::Join { conditions, .. } = &mut sub.sources.nodes[child].1 else {
        unreachable!()
    };
    conditions.push(filter);
    exchange_ranges(sub, 0, child, JoinKind::Inner);
    q.filter.clear();
    exchange_ranges(q, 0, top, JoinKind::Inner);
    Ok(())
}

// A later LEFT join preserves the entire prefix. A strict restriction on
// an unconditional earlier extension can therefore be applied inside that
// extension, including when a projected value depends on the driver.
fn restrict_extension(q: &mut Query<'_>) {
    let [first, RangeTableEntry::Derived {
        query: sub,
        snapshot: None,
        joined: false,
        hybrid_search: false,
        ..
    }, last] = q.relations.as_slice()
    else {
        return;
    };
    let [p] = q.filter.as_slice() else {
        return;
    };
    if !plain_table(first)
        || !plain_table(last)
        || !simple(sub)
        || sub.relations.len() != 1
        || sub.set.is_some()
        || sub.grouping.is_some()
        || sub.options.distinct
        || !sub.filter.is_empty()
        || !sub.order.is_empty()
        || q.locks_rows()
        || !q.subqueries.is_empty()
        || !p.is_immutable()
        || !independent(&Expr::Predicate(Box::new(p.clone())), usize::MAX)
        || sub
            .projection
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
    }) = q.sources.single_root()
    else {
        return;
    };
    if !matches!(q.sources.get(*tail),Some(Source::Table(i)) if i.0==2)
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
    }) = q.sources.get(*prefix)
    else {
        return;
    };
    if !keys.is_empty()
        || !matches!(q.sources.get(*left),Some(Source::Table(i)) if i.0==0)
        || !matches!(q.sources.get(*right),Some(Source::Table(i)) if i.0==1)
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
    let RangeTableEntry::Derived { query: sub, .. } = &mut q.relations[1] else {
        unreachable!()
    };
    sub.filter.push(filter);
    q.filter.clear();
    for (id, n) in &mut q.sources.nodes {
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
fn restrict_projected_product(q: &mut Query<'_>) {
    let [RangeTableEntry::Derived {
        query: sub,
        lateral: false,
        joined: false,
        snapshot: None,
        hybrid_search: false,
        ..
    }, table] = q.relations.as_slice()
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
    }) = q.sources.single_root()
    else {
        return;
    };
    if !simple(sub)
        || sub.relations.len() != 1
        || sub.options.distinct
        || sub.set.is_some()
        || sub.grouping.is_some()
        || !sub.filter.is_empty()
        || !sub.order.is_empty()
        || !plain_table(table)
        || sub
            .projection
            .iter()
            .any(|t| t.expression.contains_aggregate())
        || !keys.is_empty()
        || !matches!(
            conditions.as_slice(),
            [Predicate::Truth(Expr::Boolean(true))]
        )
        || !matches!(q.sources.get(*left),Some(Source::Table(i)) if i.0==0)
        || !matches!(q.sources.get(*right),Some(Source::Table(i)) if i.0==1)
        || q.locks_rows()
        || !q.subqueries.is_empty()
        || !q.filter.iter().all(Predicate::is_immutable)
    {
        return;
    }
    let Some((pos, filter)) = q.filter.iter().enumerate().find_map(|(pos, p)| {
        if !super::full::rejects_nulls(q, *left, p) || p.any_child(|e| !independent(e, usize::MAX))
        {
            return None;
        }
        Some((pos, expand_filter(p, sub, 0)?))
    }) else {
        return;
    };
    let Some(root) = q.sources.root_id() else {
        return;
    };
    let RangeTableEntry::Derived { query: sub, .. } = &mut q.relations[0] else {
        unreachable!()
    };
    sub.filter.push(filter);
    q.filter.remove(pos);
    for (id, node) in &mut q.sources.nodes {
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
