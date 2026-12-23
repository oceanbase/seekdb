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

//! Collapse inner self joins only after proving that every pair of
//! matching aliases denotes the same base row. Keep the last scan.
use query::{
    ColumnRef, Comparison, Expr, JoinKind, Predicate, Query, RangeTableEntry, RelationIndex,
    RelationRef, Source, SourceId, Var,
};
use sql_types::postgres::routines::Volatility;

mod derived;
mod optional;
mod partial;
mod scalar;

fn base<'a, 's>(e: &'a RangeTableEntry<'s>) -> Option<&'a RelationRef<'s>> {
    let RangeTableEntry::Table(t) = e else {
        return None;
    };
    (t.sampling.is_none()
        && t.snapshot.is_none()
        && t.partitions.is_none()
        && t.index_hints.is_none()
        && !t.returning_image)
        .then_some(t)
}

fn simple(q: &Query<'_>) -> bool {
    q.limit.is_none() && simple_body(q)
}

fn simple_body(q: &Query<'_>) -> bool {
    simple_shape(q) && q.projection.iter().all(|p| output(&p.expression))
}

fn simple_shape(q: &Query<'_>) -> bool {
    // Only identical row marks can be represented by one surviving
    // scan. Keep partial lock lists and locks in nested scopes intact.
    let common_lock = q.lock.is_some()
        && q.relations.len() > 1
        && q.relations.iter().all(|e| base(e).is_some())
        && q.subqueries.is_empty()
        && (0..q.relations.len()).all(|i| q.lock_targets.contains(&RelationIndex(i)))
        && q.sources
            .nodes
            .iter()
            .all(|(_, s)| !matches!(s,Source::Join{kind,..} if *kind!=JoinKind::Inner));
    (!q.locks_rows() || common_lock)
        && q.grouping.as_ref().is_none_or(|g| {
            g.sets.is_empty()
                && !g.rollup
                && g.dependencies.is_empty()
                && g.keys.iter().all(|key| field(&key.expression).is_some())
        })
        && q.having.iter().all(|p| !p.any_child(|e| !output(e)))
        && q.set.is_none()
        && q.common_tables.is_empty()
        && q.named_window_columns.is_empty()
        && q.order.is_empty()
        && !q.options.distinct
}

fn output(e: &Expr) -> bool {
    match e {
        Expr::Aggregate(a) => a.order.is_empty() && a.arguments.iter().all(safe),
        _ => matches!(
            e,
            Expr::Column(ColumnRef::Column(_)) | Expr::OuterColumn { value: ColumnRef::Column(_), .. }
                | Expr::SignedInteger { .. } | Expr::Literal(_)
        ),
    }
}

fn safe(e: &Expr) -> bool {
    match e {
        Expr::Column(ColumnRef::Column(_)) => true,
        Expr::Column(_)
        | Expr::OuterColumn { .. }
        | Expr::Subquery { .. }
        | Expr::Aggregate(_)
        | Expr::Window(_)
        | Expr::MatchAgainst { .. }
        | Expr::ElasticMatch { .. }
        | Expr::Call {
            function: query::Function::WholeRow(..),
            ..
        } => false,
        _ => !e.any_child(|c| !safe(c)),
    }
}

// Lift a simple semi join into a product for the identity proof only.
// If the proof fails, leave the original EXISTS untouched.
fn clauses(q: &Query<'_>) -> Option<Vec<Predicate>> {
    if let [child] = q.subqueries.as_slice() {
        let [Predicate::Exists {
            query: Expr::Subquery { index: 0, .. },
            negated: false,
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if !(1..=2).contains(&q.relations.len())
            || child.relations.len() != 1
            || !child.subqueries.is_empty()
            // An aggregate EXISTS can emit a row on empty input.
            || child.grouping.is_some()
            || !child.having.is_empty()
            || child.projection.iter().any(|p|p.expression.contains_aggregate())
            || !simple(child)
        {
            return None;
        }
        let parent = if q.relations.len() == 2 {
            let Source::Join { kind: JoinKind::Inner, conditions, keys, using_alias: None, .. }
                = q.sources.single_root()? else { return None };
            if !keys.is_empty() || q.locks_rows() || child.locks_rows()
                || !child.projection.iter().all(|t| matches!(t.expression, Expr::SignedInteger { .. })
                    || field(&t.expression).is_some())
                || !matches!(child.filter.as_slice(), [test] if equality(test).is_some())
            {
                return None;
            }
            Some(conditions)
        } else { None };
        let mut tests = child.filter.clone();
        let mut valid = true;
        for test in &mut tests {
            test.substitute_columns(&mut |mut v, level| {
                match level {
                    0 if v.relation.0 == 0 => v.relation.0 = q.relations.len(),
                    1 if v.relation.0 < q.relations.len() => {}
                    _ => {
                        valid = false;
                        return None;
                    }
                }
                Some(Expr::Column(ColumnRef::Column(v)))
            });
        }
        if let Some(conditions) = parent {
            tests.extend_from_slice(conditions);
        }
        return valid.then_some(tests);
    }
    if !q.subqueries.is_empty() {
        return None;
    }
    // A strict restriction on the null-extended range eliminates every
    // unmatched row. Only the top-level binary join can use this proof.
    let null_rejected = q.relations.len() == 2
        && matches!(q.sources.single_root(),
        Some(Source::Join {kind:JoinKind::Left,right,..})
            if matches!(q.sources.get(*right),Some(Source::Table(RelationIndex(1)))))
        && q.filter.iter().any(|p| {
            matches!(p,Predicate::NullTest{row_width: None,operand:Expr::Column(ColumnRef::Column(v)),negated:true}
            if v.relation.0==1)
                || equality(p).is_some_and(|(l, r)| {
                    [l, r]
                        .into_iter()
                        .any(|e| field(e).is_some_and(|v| v.relation.0 == 1))
                })
        });
    let mut tests = vec![];
    for (_, source) in &q.sources.nodes {
        if let Source::Join {
            kind,
            conditions,
            keys,
            using_alias,
            ..
        } = source
        {
            if (*kind != JoinKind::Inner && !null_rejected)
                || !keys.is_empty()
                || using_alias.is_some()
            {
                return None;
            }
            tests.extend_from_slice(conditions);
        }
    }
    tests.extend_from_slice(&q.filter);
    Some(tests)
}

fn field(e: &Expr) -> Option<&Var> {
    match e {
        Expr::Column(ColumnRef::Column(v)) => Some(v),
        _ => None,
    }
}

fn equality(p: &Predicate) -> Option<(&Expr, &Expr)> {
    let Predicate::Compare {
        left,
        operator,
        right,
        ..
    } = p
    else {
        return None;
    };
    (codegen::key_comparison(*operator) == Some(Comparison::Eq)
        && left.sql_type()?.is_signed_integer()
        && right.sql_type()?.is_signed_integer())
    .then_some((left, right))
}

// Compare expressions in their base table's namespace. A mixed-range
// expression cannot be an index key on either scan.
fn key_expr(e: &Expr) -> Option<(usize, Expr)> {
    let mut side = None;
    let mut valid = true;
    let mut key = e.clone();
    key.substitute_columns(&mut |mut v, level| {
        if level != 0
            || side
                .replace(v.relation.0)
                .is_some_and(|old| old != v.relation.0)
        {
            valid = false;
        }
        v.relation = RelationIndex(0);
        Some(Expr::Column(ColumnRef::Column(v)))
    });
    valid.then_some((side?, key))
}

fn keys_for_pair(tests: &[Predicate], a: usize, b: usize) -> (Vec<u64>, Vec<Expr>) {
    let mut shared = Vec::new();
    let mut fixed = Vec::new();
    for (x, y) in tests.iter().filter_map(equality) {
        match (key_expr(x), key_expr(y)) {
            (Some((l, k)), Some((r, h)))
                if k == h && ((l == a && r == b) || (l == b && r == a)) =>
            {
                shared.push(k)
            }
            (Some((i, k)), None) if !y.depends_on_row() => fixed.push((i, k, y)),
            (None, Some((i, k))) if !x.depends_on_row() => fixed.push((i, k, x)),
            _ => (),
        }
    }
    let direct = shared.len();
    let mut conflict = false;
    for (i, k, value) in &fixed {
        if *i != a {
            continue;
        }
        for (j, h, other) in &fixed {
            if *j != b || h != k {
                continue;
            }
            if value == other {
                shared.push(k.clone())
            } else if matches!((value,other),(Expr::SignedInteger{value:x,..},Expr::SignedInteger{value:y,..}) if x!=y)
            {
                conflict = true;
            }
        }
    }
    // Conflicting constants cannot witness identity, but they need not
    // invalidate a direct key equality. In that case the remaining scan
    // can discover the contradiction after substitution.
    if conflict {
        shared.truncate(direct)
    }
    let mut columns = vec![];
    let mut expressions = vec![];
    for k in shared {
        if let Some(v) = field(&k) {
            if let Some(id) = v.catalog_id() {
                columns.push(id.0)
            }
        } else if k.is_immutable() {
            expressions.push(k)
        }
    }
    (columns, expressions)
}

fn collapse(e: &mut Expr) {
    e.substitute_columns(&mut |mut v, level| {
        if level != 0 {return None}
        v.relation = RelationIndex(0);
        Some(Expr::Column(ColumnRef::Column(v)))
    });
}

fn residuals(required: &[u64], tests: Vec<Predicate>) -> Vec<Predicate> {
    let mut keep = vec![];
    for mut p in tests {
        if matches!(p, Predicate::Truth(Expr::Boolean(true))) {
            continue;
        }
        p.for_each_child_mut(collapse);
        if let Some((left, right)) = branch_equality(&p) {
            if left == right
                || matches!((field(left),field(right)),(Some(a),Some(b)) if a.identity==b.identity)
            {
                if field(left).is_some_and(|v| !v.column_type.nullable)
                    || field(right).is_some_and(|v| !v.column_type.nullable)
                {
                    continue;
                }
                p = Predicate::NullTest { row_width: None,
                    operand: left.clone(),
                    negated: true,
                };
            } else if right.depends_on_row() && !left.depends_on_row() {
                if let Predicate::Compare { left, right, .. } = &mut p {
                    if left.sql_type() == right.sql_type() {
                        std::mem::swap(left, right);
                    }
                }
            }
        }
        if let Predicate::NullTest { row_width: None,
            operand: Expr::Column(ColumnRef::Column(v)),
            negated: true,
        } = &p
        {
            if let Some(id) = v.catalog_id() {
                if !v.column_type.nullable || required.contains(&id.0) {
                    continue;
                }
            }
        }
        if !keep.contains(&p) {
            keep.push(p);
        }
    }
    codegen::order_scan_filters(&mut keep);
    keep
}

pub(super) fn merge<'s>(
    r: catalog::Resolver<'_, '_>,
    q: &mut Query<'s>,
    discarded: &mut Vec<RelationRef<'s>>,
) -> error::Result<()> {
    if let Some(query::SetInput::Compound(branches)) =
        q.set.as_deref_mut().map(|set| &mut set.input)
    {
        for branch in branches {
            if branch.execution == query::SetBranchExecution::Read {
                merge(r, &mut branch.query, discarded)?;
            }
        }
        return Ok(());
    }
    membership(r, q, discarded)?;
    scalar::reduce(r, q, discarded)?;
    derived::reduce(r, q, discarded)?;
    optional::reduce(r, q, discarded)?;
    reduce_inner_branch(r, q, discarded)?;
    let count = q.relations.len() + q.subqueries.len();
    if !(2..=16).contains(&count) || !simple(q) {
        return Ok(());
    }
    if matches!(
        q.sources.single_root(),
        Some(Source::Join {
            kind: JoinKind::Left,
            ..
        })
    ) {
        if count > 2 {
            return preserved(r, q, discarded);
        }
    } else if matches!(q.relations.as_slice(), [_, _, RangeTableEntry::Derived { lateral: true, .. }])
        && matches!(q.sources.single_root(), Some(Source::Join {kind:JoinKind::Inner,..}))
    {
        return preserved(r, q, discarded);
    }
    let derived = q
        .relations
        .iter()
        .rposition(|e| matches!(e, RangeTableEntry::Derived { .. }));
    if derived.is_some()
        && (count != 2 || !q.subqueries.is_empty() || q.grouping.is_some() || !q.having.is_empty())
    {
        return Ok(());
    }
    let Some(first) = q.relations.first().and_then(underlying) else {
        return Ok(());
    };
    if !q
        .relations
        .iter()
        .chain(q.subqueries.iter().flat_map(|s| &s.relations))
        .all(|e| {
            let table = if derived.is_some() {
                underlying(e)
            } else {
                base(e)
            };
            table.is_some_and(|t| {
                t.id == first.id && t.only == first.only && t.version == first.version
            })
        })
    {
        return Ok(());
    }
    let Some(tests) = clauses(q) else {
        return Ok(());
    };
    let (tests, targets) = if derived.is_some() {
        let Some((tests, targets)) = expand(q, tests) else {
            return Ok(());
        };
        (tests, Some(targets))
    } else {
        (tests, None)
    };
    if tests.iter().any(|p| {
        p.any_child(|e| !safe(e))
            || Expr::Predicate(Box::new(p.clone())).exceeds_volatility(Volatility::Stable)
    }) {
        return Ok(());
    }
    // Merging two ranges can turn a mixed expression into an index
    // expression on one scan. Revisit the remaining pairs after each
    // proof. Keep partial proofs separate from the single-scan path.
    let mut pair = None;
    let mut proof = tests.clone();
    let mut live: Vec<_> = (0..count).collect();
    'reduce: while live.len() > 1 {
        for i in 0..live.len() - 1 {
            let a = live[i];
            for &b in &live[i + 1..] {
                let (ids, expressions) = keys_for_pair(&proof, a, b);
                if (ids.is_empty() && expressions.is_empty())
                    || !r.self_join_key(first.id, first.only, &ids, &expressions)?
                {
                    continue;
                }
                for p in &mut proof {
                    p.substitute_columns(&mut |mut v, _| {
                        if v.relation.0 != a {
                            return None;
                        }
                        v.relation = RelationIndex(b);
                        Some(Expr::Column(ColumnRef::Column(v)))
                    });
                }
                pair = Some((a, b));
                live.remove(i);
                continue 'reduce;
            }
        }
        if live.len() + 1 == count {
            if let Some(pair) = pair {
                let required = r.required_attributes(first.id)?;
                partial::finish(q, discarded, pair, &required, proof);
            }
        }
        return Ok(());
    }
    let filters = residuals(&r.required_attributes(first.id)?, tests);
    if let (Some(survivor), Some(targets)) = (derived, targets) {
        for (item, e) in q.projection.iter_mut().zip(targets) {
            item.expression = e
        }
        for entry in &mut q.relations {
            if let RangeTableEntry::Derived { query, .. } = entry {
                *entry = query.relations.remove(0);
            }
        }
        // Pulled-up scans follow the parent range table.
        q.relations.swap(survivor, count - 1);
    }
    if let Some(child) = q.subqueries.pop() {
        q.relations.extend(child.relations);
    }
    for entry in q.relations.drain(..count - 1) {
        let RangeTableEntry::Table(t) = entry else {
            unreachable!()
        };
        discarded.push(t);
    }
    for t in &mut q.projection {
        collapse(&mut t.expression);
    }
    if let Some(group) = &mut q.grouping {
        for key in &mut group.keys {
            collapse(&mut key.expression)
        }
    }
    for p in &mut q.having {
        p.for_each_child_mut(collapse)
    }
    if q.lock.is_some() {
        q.lock_targets = vec![RelationIndex(0)];
    }
    q.filter = filters;
    q.sources.nodes = vec![(SourceId(0), Source::Table(RelationIndex(0)))];
    q.sources.roots = vec![SourceId(0)];
    Ok(())
}

fn direct_parameters(q: &Query<'_>) -> bool {
    if !simple_body(q)
        || q.limit.as_ref().is_some_and(|limit| {
            limit.with_ties
                || limit.count.is_some()
                || !limit.offset.as_ref().is_some_and(|offset| {
                    matches!(offset.expression, Expr::SignedInteger { value: 0, .. })
                })
        })
        || q.sources
            .nodes
            .iter()
            .any(|(_, s)| matches!(s, Source::Join { .. }))
        || !q.subqueries.is_empty()
        || !q.filter.is_empty()
        || !q.having.is_empty()
        || q.grouping.is_some()
        || q.locks_rows()
        || !q
            .projection
            .iter()
            .all(|p| matches!(p.expression, Expr::Column(_) | Expr::OuterColumn { .. }))
    {
        return false;
    }
    match q.relations.as_slice() {
        [] => true,
        [RangeTableEntry::Generator { argument, .. }] => !argument.references_outer(),
        [RangeTableEntry::Derived { query, .. }] => direct_parameters(query),
        [table, RangeTableEntry::Derived { query, .. }] => {
            base(table).is_some() && direct_parameters(query)
        }
        [table] => base(table).is_some(),
        _ => false,
    }
}

// Each LATERAL input adds a sibling scope. A non-lateral derived
// table inherits its parent's outer scopes without adding a level.
fn remap_parameters(q: &mut Query<'_>, depth: usize) {
    for item in &mut q.projection {
        item.expression.substitute_columns(&mut |mut v, levels| {
            if levels != depth {
                return None;
            }
            v.relation.0 = v.relation.0.saturating_sub(1);
            Some(Expr::OuterColumn {
                value: ColumnRef::Column(v),
                levels,
            })
        });
    }
    for entry in &mut q.relations {
        if let RangeTableEntry::Derived { query, lateral, .. } = entry {
            remap_parameters(query, depth + usize::from(*lateral));
        }
    }
}

// A parameter-only SELECT with no FROM or restrictions produces exactly
// one row. Inline its direct projection, or drop it when a sibling scan
// supplies every required field. direct_parameters ruled out other limits.
fn inline_parameter(q: &mut Query<'_>) {
    let Some(RangeTableEntry::Derived { query: child, lateral, .. }) = q.relations.last() else {
        return;
    };
    if !child.relations.is_empty()
        || child.output_target.is_some()
        || !child.warnings.is_empty()
        || !child
            .projection
            .iter()
            .all(|p| matches!(p.expression, Expr::OuterColumn { levels, .. } if levels == 1 + usize::from(*lateral)))
    {
        return;
    }
    match q.relations.len() {
        1 => {
            let Some(values) = q
                .projection
                .iter()
                .map(|p| {
                    let query::ColumnIdentity::Output(i) = field(&p.expression)?.identity else {
                        return None;
                    };
                    let Expr::OuterColumn { value, .. } = &child.projection.get(i.0)?.expression
                    else {
                        return None;
                    };
                    Some(Expr::OuterColumn {
                        value: value.clone(),
                        levels: 1,
                    })
                })
                .collect::<Option<Vec<_>>>()
            else {
                return;
            };
            for (t, value) in q.projection.iter_mut().zip(values) {
                t.expression = value
            }
        }
        2 if q
            .projection
            .iter()
            .all(|p| field(&p.expression).is_some_and(|v| v.relation.0 == 0)) => {}
        _ => return,
    }
    q.relations.pop();
    q.sources
        .nodes
        .retain(|(_, s)| matches!(s,Source::Table(i) if i.0<q.relations.len()));
    q.sources
        .roots
        .retain(|root| q.sources.nodes.iter().any(|(id, _)| id == root));
}

// The preserved input of a left join or the driver of a lateral join
// can be reduced independently.
// Its residual conditions must still run before null extension.
fn preserved<'s>(
    r: catalog::Resolver<'_, '_>,
    q: &mut Query<'s>,
    discarded: &mut Vec<RelationRef<'s>>,
) -> error::Result<()> {
    if !q.filter.is_empty()
        || !q.subqueries.is_empty()
        || q.grouping.is_some()
        || !q.having.is_empty()
    {
        return Ok(());
    }
    let [a, b, c] = q.relations.as_slice() else {
        return Ok(());
    };
    let (Some(a), Some(b)) = (base(a), base(b)) else {
        return Ok(());
    };
    // A lateral projection can still refer to either alias after the
    // join has been reduced. Keep all other parameter sources intact.
    if base(c).is_none() && !matches!(c, RangeTableEntry::Derived { query, lateral:true, .. }
        if direct_parameters(query)) {
        return Ok(());
    }
    if (a.id, a.version, a.only) != (b.id, b.version, b.only) {
        return Ok(());
    }
    let Some(Source::Join {
        kind: JoinKind::Left | JoinKind::Inner,
        left,
        right,
        keys,
        using_alias: None,
        conditions: on,
    }) = q.sources.single_root()
    else {
        return Ok(());
    };
    if !keys.is_empty()
        || !matches!(q.sources.get(*right), Some(Source::Table(RelationIndex(2))))
        || on.iter().any(|p| p.any_child(|e| !safe(e)))
    {
        return Ok(());
    }
    let Some(Source::Join {
        kind: JoinKind::Inner,
        left: l,
        right: h,
        keys,
        using_alias: None,
        conditions,
    }) = q.sources.get(*left)
    else {
        return Ok(());
    };
    if !keys.is_empty()
        || !matches!(q.sources.get(*l), Some(Source::Table(RelationIndex(0))))
        || !matches!(q.sources.get(*h), Some(Source::Table(RelationIndex(1))))
        || conditions
            .iter()
            .any(|p| !p.is_immutable() || p.any_child(|e| !safe(e)))
    {
        return Ok(());
    }
    let (ids, exprs) = keys_for_pair(conditions, 0, 1);
    if (ids.is_empty() && exprs.is_empty()) || !r.self_join_key(a.id, a.only, &ids, &exprs)? {
        return Ok(());
    }
    let (left, l, h) = (*left, *l, *h);
    let remap = |e: &mut Expr| {
        e.substitute_columns(&mut |mut v, level| {
            if level != 0 {return None}
            v.relation.0 = v.relation.0.saturating_sub(1);
            Some(Expr::Column(ColumnRef::Column(v)))
        })
    };
    q.filter = residuals(&r.required_attributes(a.id)?, conditions.clone());
    q.sources.nodes.retain(|(id, _)| *id != l && *id != h);
    for (id, source) in &mut q.sources.nodes {
        if *id == left {
            *source = Source::Table(RelationIndex(0))
        } else {
            match source {
                Source::Table(i) => i.0 -= 1,
                Source::Join { conditions, .. } => {
                    for p in conditions {
                        p.for_each_child_mut(remap)
                    }
                }
            }
        }
    }
    for t in &mut q.projection {
        remap(&mut t.expression)
    }
    if let RangeTableEntry::Derived { query, .. } = &mut q.relations[2] {
        remap_parameters(query, 1);
        inline_parameter(query);
    }
    let RangeTableEntry::Table(t) = q.relations.remove(0) else {
        unreachable!()
    };
    discarded.push(t);
    Ok(())
}

// A projected table may pass a preceding column through a LATERAL
// boundary. Resolve that column in the parent, never as a new local key.
fn underlying<'a, 's>(entry: &'a RangeTableEntry<'s>) -> Option<&'a RelationRef<'s>> {
    match entry {
        RangeTableEntry::Derived {
            query: q,
            joined: false,
            snapshot: None,
            hybrid_search: false,
            ..
        } if q.relations.len() == 1
            && q.grouping.is_none()
            && q.having.is_empty()
            && q.set.is_none()
            && !q.locks_rows()
            && q.limit.is_none()
            && q.order.is_empty()
            && !q.options.distinct
            && q.subqueries.is_empty()
            && q.common_tables.is_empty()
            && q.named_window_columns.is_empty()
            && q.filter
                .iter()
                .all(|p| p.is_immutable() && !p.any_child(|e| !safe(e)))
            && q.projection.iter().all(|t| {
                matches!(
                    t.expression,
                    Expr::Column(ColumnRef::Column(_))
                        | Expr::OuterColumn {
                            levels: 1,
                            value: ColumnRef::Column(_)
                        }
                )
            }) =>
        {
            base(&q.relations[0])
        }
        _ => base(entry),
    }
}

fn expand(q: &Query<'_>, mut tests: Vec<Predicate>) -> Option<(Vec<Predicate>, Vec<Expr>)> {
    let mut restrictions = Vec::new();
    for (i, entry) in q.relations.iter().enumerate() {
        if let RangeTableEntry::Derived { query: child, .. } = entry {
            for mut p in child.filter.clone() {
                p.substitute_columns(&mut |mut v, _| {
                    v.relation = RelationIndex(i);
                    Some(Expr::Column(ColumnRef::Column(v)))
                });
                restrictions.push(p)
            }
        }
    }
    let mut valid = true;
    let mut map = |v: Var, level: usize| {
        let i = v.relation.0;
        if level != 0 {
            valid = false;
            return None;
        }
        let Some(RangeTableEntry::Derived {
            query: child,
            lateral,
            ..
        }) = q.relations.get(i)
        else {
            return None;
        };
        let query::ColumnIdentity::Output(slot) = v.identity else {
            valid = false;
            return None;
        };
        match child.projection.get(slot.0).map(|t| &t.expression) {
            Some(Expr::Column(ColumnRef::Column(local))) => {
                let mut local = local.clone();
                local.relation = RelationIndex(i);
                Some(Expr::Column(ColumnRef::Column(local)))
            }
            Some(Expr::OuterColumn {
                value: ColumnRef::Column(parent),
                levels: 1,
            }) if *lateral
                && parent.relation.0 < i
                && base(&q.relations[parent.relation.0]).is_some() =>
            {
                Some(Expr::Column(ColumnRef::Column(parent.clone())))
            }
            _ => {
                valid = false;
                None
            }
        }
    };
    for p in &mut tests {
        p.substitute_columns(&mut map)
    }
    let mut targets = Vec::new();
    for item in &q.projection {
        let mut e = item.expression.clone();
        e.substitute_columns(&mut map);
        targets.push(e);
    }
    restrictions.extend(tests);
    valid.then_some((restrictions, targets))
}

/// Fold strict Boolean identity just like an integer equality, without
/// admitting Boolean expressions into the integer index-key proof.
fn branch_equality(p: &Predicate) -> Option<(&Expr, &Expr)> {
    equality(p).or_else(|| {
        let Predicate::Compare {
            left,
            right,
            operator,
            ..
        } = p
        else {
            return None;
        };
        (codegen::key_comparison(*operator) == Some(Comparison::Eq)
            && left.sql_type()?.builtin() == Some(sql_types::Oid::BOOL)
            && right.sql_type()?.builtin() == Some(sql_types::Oid::BOOL)
            && field(left)?.identity == field(right)?.identity)
            .then_some((left, right))
    })
}

/// Keep optional-side restrictions on their enclosing ON clause so
/// they cannot reject a null-extended row.
fn reduce_inner_branch<'s>(
    r: catalog::Resolver<'_, '_>,
    q: &mut Query<'s>,
    discarded: &mut Vec<RelationRef<'s>>,
) -> error::Result<()> {
    let Some(mut parent) = q.sources.root_id() else {
        return Ok(());
    };
    if let Some(Source::Join {
        kind: JoinKind::Left,
        left,
        right,
        ..
    }) = q.sources.get(parent)
    {
        if matches!(q.sources.get(*right), Some(Source::Table(_)))
            && matches!(
                q.sources.get(*left),
                Some(Source::Join {
                    kind: JoinKind::Left,
                    ..
                })
            )
        {
            parent = *left;
        }
    }
    let Some(Source::Join {
        kind: kind @ (JoinKind::Left | JoinKind::Inner | JoinKind::Right),
        left,
        right,
        ..
    }) = q.sources.get(parent)
    else {
        return Ok(());
    };
    if q.relations.len()<3 || q.limit.is_some() || q.options.distinct || !q.relations.iter().all(|e|base(e).is_some())
        || q.locks_rows() || !q.subqueries.is_empty() || q.grouping.is_some() || !q.having.is_empty()
        || !q.named_window_columns.is_empty() || !q.order.is_empty() || !q.common_tables.is_empty()
        || !q.projection.iter().all(|p|safe(&p.expression)) || q.filter.iter().any(|p|p.any_child(|e|!safe(e)))
        || q.sources.nodes.iter().any(|(id,s)|matches!(s,Source::Join{keys,using_alias,conditions,..}
            if (id != right && !keys.is_empty()) || using_alias.is_some() || conditions.iter().any(|p|p.any_child(|e|!safe(e))))) {return Ok(())}
    let Some(Source::Join {
        kind: JoinKind::Inner,
        left: l,
        right: h,
        conditions,
        ..
    }) = q.sources.get(*right)
    else {
        return Ok(());
    };
    let (Some(Source::Table(i)), Some(Source::Table(j))) = (q.sources.get(*l), q.sources.get(*h))
    else {
        return Ok(());
    };
    if i.0 + 1 != j.0 {
        return Ok(());
    }
    let (Some(a), Some(b)) = (base(&q.relations[i.0]), base(&q.relations[j.0])) else {
        return Ok(());
    };
    if (a.id, a.version, a.only) != (b.id, b.version, b.only) {
        return Ok(());
    }
    if !conditions.iter().all(|p| {
        branch_equality(p).is_some_and(|(x, y)| {
            [x, y]
                .iter()
                .all(|e| field(e).is_some_and(|v| v.relation == *i || v.relation == *j))
        })
    }) {
        return Ok(());
    }
    let preserved = *kind == JoinKind::Right;
    if preserved
        && (q.relations.len() != 3
            || i.0 != 1
            || !matches!(q.sources.get(*left), Some(Source::Table(RelationIndex(0)))))
    {
        return Ok(());
    }
    let (ids, expressions) = keys_for_pair(conditions, i.0, j.0);
    if ids.is_empty() || !expressions.is_empty() || !r.self_join_key(a.id, a.only, &ids, &[])? {
        return Ok(());
    }
    let mut local = residuals(&r.required_attributes(a.id)?, conditions.clone());
    // A surviving nullable key still rejects NULL at an inner join.
    // It must not be lifted across a null-extending left join.
    let optional = *kind == JoinKind::Left;
    if !preserved {
        for test in &mut local {
            test.substitute_columns(&mut |mut v, _| {
                v.relation = *i;
                Some(Expr::Column(ColumnRef::Column(v)))
            });
        }
    }
    let (pair, l, h, index) = (*right, *l, *h, i.0);
    let shift = |id: usize| if id > index { id - 1 } else { id };
    let map = |expr: &mut Expr| {
        expr.substitute_columns(&mut |mut v, level| {
            if level != 0 {
                return None;
            }
            v.relation.0 = shift(v.relation.0);
            Some(Expr::Column(ColumnRef::Column(v)))
        })
    };
    q.sources.nodes.retain(|(id, _)| *id != l && *id != h);
    for (id, source) in &mut q.sources.nodes {
        if *id == pair {
            *source = Source::Table(RelationIndex(index));
            continue;
        }
        match source {
            Source::Table(t) => t.0 = shift(t.0),
            Source::Join { conditions, .. } => {
                for p in &mut *conditions {
                    p.for_each_child_mut(map)
                }
                if optional && *id == parent {
                    local.append(conditions);
                    std::mem::swap(&mut local, conditions);
                }
            }
        }
    }
    for item in &mut q.projection {
        map(&mut item.expression)
    }
    for p in &mut q.filter {
        p.for_each_child_mut(map)
    }
    let RangeTableEntry::Table(t) = q.relations.remove(index) else {
        unreachable!()
    };
    discarded.push(t);
    if preserved {
        let root = q.sources.root_id().unwrap();
        let join = q
            .sources
            .nodes
            .iter()
            .position(|(id, _)| *id == root)
            .unwrap();
        super::prune::exchange_ranges(q, 0, join, JoinKind::Left);
    }
    q.filter.extend(local);
    Ok(())
}

/// Move a constant membership restriction through a strict same-key
/// semi join. Other outer restrictions, including ORs, remain untouched.
fn membership<'s>(
    r: catalog::Resolver<'_, '_>,
    q: &mut Query<'s>,
    discarded: &mut Vec<RelationRef<'s>>,
) -> error::Result<()> {
    let ([entry], [child]) = (q.relations.as_slice(), q.subqueries.as_slice()) else {
        return Ok(());
    };
    let ([arm], [target], [restriction]) = (
        child.relations.as_slice(),
        child.projection.as_slice(),
        child.filter.as_slice(),
    ) else {
        return Ok(());
    };
    let (Some(a), Some(b)) = (base(entry), base(arm)) else {
        return Ok(());
    };
    if (a.id, a.version, a.only) != (b.id, b.version, b.only)
        || !simple(q)
        || !simple(child)
        || q.locks_rows()
        || child.locks_rows()
        || !child.subqueries.is_empty()
        || child.grouping.is_some()
        || !child.having.is_empty()
        || !q.having.is_empty()
        || q.grouping.is_some()
        || q.projection.iter().any(|p| p.expression.any_child(|e| !safe(e)))
    {
        return Ok(());
    }
    let Some((pos, left, op)) = q.filter.iter().enumerate().find_map(|(i, p)| match p {
        Predicate::Compare {
            left,
            operator,
            right: Expr::Quantified { any: true, query },
            ..
        } if matches!(
            query.as_ref(),
            Expr::Subquery {
                index: 0,
                width: 1,
                ..
            }
        ) =>
        {
            Some((i, left, *operator))
        }
        _ => None,
    }) else {
        return Ok(());
    };
    if q.filter
        .iter()
        .enumerate()
        .any(|(i, p)| i != pos && p.any_child(|e| !safe(e)))
    {
        return Ok(());
    }
    let (Some(x), Some(y)) = (field(left), field(&target.expression)) else {
        return Ok(());
    };
    let Some(id) = x.catalog_id() else {
        return Ok(());
    };
    if x.identity != y.identity
        || !x.column_type.sql_type.is_signed_integer()
        || !r.self_join_key(a.id, a.only, &[id.0], &[])?
    {
        return Ok(());
    }
    let Some(test) = super::values_array::points(restriction, op, left) else {
        return Ok(());
    };
    q.filter[pos] = test;
    let mut sub = q.subqueries.pop().unwrap();
    let RangeTableEntry::Table(table) = sub.relations.pop().unwrap() else {
        unreachable!()
    };
    discarded.push(table);
    Ok(())
}
