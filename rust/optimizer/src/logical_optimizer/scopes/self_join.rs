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
use crate::logical_plan::scope::{Operand, Scope, SetInput};
use super::Catalog;
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate, RelationIndex, RelationRef, Source, SourceId, Var};
use sql_types::postgres::routines::Volatility;

mod derived;
mod optional;
mod partial;
mod scalar;

fn base<'a, 's>(e: &'a Operand<'s>) -> Option<&'a RelationRef<'s>> {
    let Operand::Scan(t) = e else {
        return None;
    };
    (t.sampling.is_none()
        && t.snapshot.is_none()
        && t.partitions.is_none()
        && t.index_hints.is_none()
        && !t.returning_image)
        .then_some(t)
}

fn simple(q: &Scope<'_>) -> bool {
    q.limit.is_none() && simple_body(q)
}

fn simple_body(q: &Scope<'_>) -> bool {
    simple_shape(q) && q.output.columns.iter().all(|p| output(&p.expression))
}

fn simple_shape(q: &Scope<'_>) -> bool {
    // Only identical row marks can be represented by one surviving
    // scan. Keep partial lock lists and locks in nested scopes intact.
    let common_lock = q.input.lock.is_some()
        && q.input.operands.len() > 1
        && q.input.operands.iter().all(|e| base(e).is_some())
        && q.apply.is_empty()
        && (0..q.input.operands.len()).all(|i| q.input.lock_targets.contains(&RelationIndex(i)))
        && q.input.joins
            .nodes
            .iter()
            .all(|(_, s)| !matches!(s,Source::Join{kind,..} if *kind!=JoinKind::Inner));
    (!q.locks_rows() || common_lock)
        && q.group.as_ref().is_none_or(|g| {
            g.sets.is_empty()
                && !g.rollup
                && g.dependencies.is_empty()
                && g.keys.iter().all(|key| field(&key.expression).is_some())
        })
        && q.having.iter().all(|p| !p.any_child(|e| !output(e)))
        && q.input.set.is_none()
        && q.definitions.is_empty()
        && q.output.window_columns.is_empty()
        && q.order.is_empty()
        && !q.output.distinct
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
fn clauses(q: &Scope<'_>) -> Option<Vec<Predicate>> {
    if let [child] = q.apply.as_slice() {
        let [Predicate::Exists {
            query: Expr::Subquery { index: 0, .. },
            negated: false,
        }] = q.predicates.as_slice()
        else {
            return None;
        };
        if !(1..=2).contains(&q.input.operands.len())
            || child.input.operands.len() != 1
            || !child.apply.is_empty()
            // An aggregate EXISTS can emit a row on empty input.
            || child.group.is_some()
            || !child.having.is_empty()
            || child.output.columns.iter().any(|p|p.expression.contains_aggregate())
            || !simple(child)
        {
            return None;
        }
        let parent = if q.input.operands.len() == 2 {
            let Source::Join { kind: JoinKind::Inner, conditions, keys, using_alias: None, .. }
                = q.input.joins.single_root()? else { return None };
            if !keys.is_empty() || q.locks_rows() || child.locks_rows()
                || !child.output.columns.iter().all(|t| matches!(t.expression, Expr::SignedInteger { .. })
                    || field(&t.expression).is_some())
                || !matches!(child.predicates.as_slice(), [test] if equality(test).is_some())
            {
                return None;
            }
            Some(conditions)
        } else { None };
        let mut tests = child.predicates.clone();
        let mut valid = true;
        for test in &mut tests {
            test.substitute_columns(&mut |mut v, level| {
                match level {
                    0 if v.relation.0 == 0 => v.relation.0 = q.input.operands.len(),
                    1 if v.relation.0 < q.input.operands.len() => {}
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
    if !q.apply.is_empty() {
        return None;
    }
    // A strict restriction on the null-extended range eliminates every
    // unmatched row. Only the top-level binary join can use this proof.
    let null_rejected = q.input.operands.len() == 2
        && matches!(q.input.joins.single_root(),
        Some(Source::Join {kind:JoinKind::Left,right,..})
            if matches!(q.input.joins.get(*right),Some(Source::Table(RelationIndex(1)))))
        && q.predicates.iter().any(|p| {
            matches!(p,Predicate::NullTest{row_width: None,operand:Expr::Column(ColumnRef::Column(v)),negated:true}
            if v.relation.0==1)
                || equality(p).is_some_and(|(l, r)| {
                    [l, r]
                        .into_iter()
                        .any(|e| field(e).is_some_and(|v| v.relation.0 == 1))
                })
        });
    let mut tests = vec![];
    for (_, source) in &q.input.joins.nodes {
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
    tests.extend_from_slice(&q.predicates);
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
    (crate::access::key_comparison(*operator) == Some(Comparison::Eq)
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
    crate::logical_optimizer::order_scan_filters(&mut keep);
    keep
}

pub(super) fn merge<'s, C: Catalog>(
    r: C,
    evaluator: &dyn crate::ExpressionEvaluator,
    q: &mut Scope<'s>,
    discarded: &mut Vec<crate::ScanBinding<'s>>,
) -> Result<(), C::Error> {
    if let Some(SetInput::Compound(branches)) =
        q.input.set.as_deref_mut().map(|set| &mut set.input)
    {
        for branch in branches {
            merge(r, evaluator, branch, discarded)?;
        }
        return Ok(());
    }
    membership(r, evaluator, q, discarded)?;
    scalar::reduce(r, q, discarded)?;
    derived::reduce(r, q, discarded)?;
    optional::reduce(r, q, discarded)?;
    reduce_inner_branch(r, q, discarded)?;
    let count = q.input.operands.len() + q.apply.len();
    if !(2..=16).contains(&count) || !simple(q) {
        return Ok(());
    }
    if matches!(
        q.input.joins.single_root(),
        Some(Source::Join {
            kind: JoinKind::Left,
            ..
        })
    ) {
        if count > 2 {
            return preserved(r, q, discarded);
        }
    } else if matches!(q.input.operands.as_slice(), [_, _, Operand::Derived { lateral: true, .. }])
        && matches!(q.input.joins.single_root(), Some(Source::Join {kind:JoinKind::Inner,..}))
    {
        return preserved(r, q, discarded);
    }
    let derived = q
        .input.operands
        .iter()
        .rposition(|e| matches!(e, Operand::Derived { .. }));
    if derived.is_some()
        && (count != 2 || !q.apply.is_empty() || q.group.is_some() || !q.having.is_empty())
    {
        return Ok(());
    }
    let Some(first) = q.input.operands.first().and_then(underlying) else {
        return Ok(());
    };
    if !q
        .input.operands
        .iter()
        .chain(q.apply.iter().flat_map(|s| &s.input.operands))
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
        for (item, e) in q.output.columns.iter_mut().zip(targets) {
            item.expression = e
        }
        for entry in &mut q.input.operands {
            if let Operand::Derived { query, .. } = entry {
                *entry = query.input.operands.remove(0);
            }
        }
        // Pulled-up scans follow the parent range table.
        q.input.operands.swap(survivor, count - 1);
    }
    if let Some(child) = q.apply.pop() {
        q.input.operands.extend(child.input.operands);
    }
    for entry in q.input.operands.drain(..count - 1) {
        let Operand::Scan(t) = entry else {
            unreachable!()
        };
        discarded.push(t);
    }
    for t in &mut q.output.columns {
        collapse(&mut t.expression);
    }
    if let Some(group) = &mut q.group {
        for key in &mut group.keys {
            collapse(&mut key.expression)
        }
    }
    for p in &mut q.having {
        p.for_each_child_mut(collapse)
    }
    if q.input.lock.is_some() {
        q.input.lock_targets = vec![RelationIndex(0)];
    }
    q.predicates = filters;
    q.input.joins.nodes = vec![(SourceId(0), Source::Table(RelationIndex(0)))];
    q.input.joins.roots = vec![SourceId(0)];
    Ok(())
}

fn direct_parameters(q: &Scope<'_>) -> bool {
    if !simple_body(q)
        || q.limit.as_ref().is_some_and(|limit| {
            limit.with_ties
                || limit.count.is_some()
                || !limit.offset.as_ref().is_some_and(|offset| {
                    matches!(offset.expression, Expr::SignedInteger { value: 0, .. })
                })
        })
        || q.input.joins
            .nodes
            .iter()
            .any(|(_, s)| matches!(s, Source::Join { .. }))
        || !q.apply.is_empty()
        || !q.predicates.is_empty()
        || !q.having.is_empty()
        || q.group.is_some()
        || q.locks_rows()
        || !q
            .output.columns
            .iter()
            .all(|p| matches!(p.expression, Expr::Column(_) | Expr::OuterColumn { .. }))
    {
        return false;
    }
    match q.input.operands.as_slice() {
        [] => true,
        [Operand::Function { argument, .. }] => !argument.references_outer(),
        [Operand::Derived { query, .. }] => direct_parameters(query),
        [table, Operand::Derived { query, .. }] => {
            base(table).is_some() && direct_parameters(query)
        }
        [table] => base(table).is_some(),
        _ => false,
    }
}

// Each LATERAL input adds a sibling scope. A non-lateral derived
// table inherits its parent's outer scopes without adding a level.
fn remap_parameters(q: &mut Scope<'_>, depth: usize) {
    for item in &mut q.output.columns {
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
    for entry in &mut q.input.operands {
        if let Operand::Derived { query, lateral, .. } = entry {
            remap_parameters(query, depth + usize::from(*lateral));
        }
    }
}

// A parameter-only SELECT with no FROM or restrictions produces exactly
// one row. Inline its direct projection, or drop it when a sibling scan
// supplies every required field. direct_parameters ruled out other limits.
fn inline_parameter(q: &mut Scope<'_>) {
    let Some(Operand::Derived { query: child, lateral, .. }) = q.input.operands.last() else {
        return;
    };
    if !child.input.operands.is_empty()
        || child.output.has_warnings
        || !child
            .output.columns
            .iter()
            .all(|p| matches!(p.expression, Expr::OuterColumn { levels, .. } if levels == 1 + usize::from(*lateral)))
    {
        return;
    }
    match q.input.operands.len() {
        1 => {
            let Some(values) = q
                .output.columns
                .iter()
                .map(|p| {
                    let query::ColumnIdentity::Output(i) = field(&p.expression)?.identity else {
                        return None;
                    };
                    let Expr::OuterColumn { value, .. } = &child.output.columns.get(i.0)?.expression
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
            for (t, value) in q.output.columns.iter_mut().zip(values) {
                t.expression = value
            }
        }
        2 if q
            .output.columns
            .iter()
            .all(|p| field(&p.expression).is_some_and(|v| v.relation.0 == 0)) => {}
        _ => return,
    }
    q.input.operands.pop();
    q.input.joins
        .nodes
        .retain(|(_, s)| matches!(s,Source::Table(i) if i.0<q.input.operands.len()));
    q.input.joins
        .roots
        .retain(|root| q.input.joins.nodes.iter().any(|(id, _)| id == root));
}

// The preserved input of a left join or the driver of a lateral join
// can be reduced independently.
// Its residual conditions must still run before null extension.
fn preserved<'s, C: Catalog>(
    r: C,
    q: &mut Scope<'s>,
    discarded: &mut Vec<crate::ScanBinding<'s>>,
) -> Result<(), C::Error> {
    if !q.predicates.is_empty()
        || !q.apply.is_empty()
        || q.group.is_some()
        || !q.having.is_empty()
    {
        return Ok(());
    }
    let [a, b, c] = q.input.operands.as_slice() else {
        return Ok(());
    };
    let (Some(a), Some(b)) = (base(a), base(b)) else {
        return Ok(());
    };
    // A lateral projection can still refer to either alias after the
    // join has been reduced. Keep all other parameter sources intact.
    if base(c).is_none() && !matches!(c, Operand::Derived { query, lateral:true, .. }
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
    }) = q.input.joins.single_root()
    else {
        return Ok(());
    };
    if !keys.is_empty()
        || !matches!(q.input.joins.get(*right), Some(Source::Table(RelationIndex(2))))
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
    }) = q.input.joins.get(*left)
    else {
        return Ok(());
    };
    if !keys.is_empty()
        || !matches!(q.input.joins.get(*l), Some(Source::Table(RelationIndex(0))))
        || !matches!(q.input.joins.get(*h), Some(Source::Table(RelationIndex(1))))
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
    q.predicates = residuals(&r.required_attributes(a.id)?, conditions.clone());
    q.input.joins.nodes.retain(|(id, _)| *id != l && *id != h);
    for (id, source) in &mut q.input.joins.nodes {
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
    for t in &mut q.output.columns {
        remap(&mut t.expression)
    }
    if let Operand::Derived { query, .. } = &mut q.input.operands[2] {
        remap_parameters(query, 1);
        inline_parameter(query);
    }
    let Operand::Scan(t) = q.input.operands.remove(0) else {
        unreachable!()
    };
    discarded.push(t);
    Ok(())
}

// A projected table may pass a preceding column through a LATERAL
// boundary. Resolve that column in the parent, never as a new local key.
fn underlying<'a, 's>(entry: &'a Operand<'s>) -> Option<&'a RelationRef<'s>> {
    match entry {
        Operand::Derived {
            query: q,
            joined: false,
            snapshot: None,
            hybrid_search: false,
            ..
        } if q.input.operands.len() == 1
            && q.group.is_none()
            && q.having.is_empty()
            && q.input.set.is_none()
            && !q.locks_rows()
            && q.limit.is_none()
            && q.order.is_empty()
            && !q.output.distinct
            && q.apply.is_empty()
            && q.definitions.is_empty()
            && q.output.window_columns.is_empty()
            && q.predicates
                .iter()
                .all(|p| p.is_immutable() && !p.any_child(|e| !safe(e)))
            && q.output.columns.iter().all(|t| {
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
            base(&q.input.operands[0])
        }
        _ => base(entry),
    }
}

fn expand(q: &Scope<'_>, mut tests: Vec<Predicate>) -> Option<(Vec<Predicate>, Vec<Expr>)> {
    let mut restrictions = Vec::new();
    for (i, entry) in q.input.operands.iter().enumerate() {
        if let Operand::Derived { query: child, .. } = entry {
            for mut p in child.predicates.clone() {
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
        let Some(Operand::Derived {
            query: child,
            lateral,
            ..
        }) = q.input.operands.get(i)
        else {
            return None;
        };
        let query::ColumnIdentity::Output(slot) = v.identity else {
            valid = false;
            return None;
        };
        match child.output.columns.get(slot.0).map(|t| &t.expression) {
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
                && base(&q.input.operands[parent.relation.0]).is_some() =>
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
    for item in &q.output.columns {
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
        (crate::access::key_comparison(*operator) == Some(Comparison::Eq)
            && left.sql_type()?.builtin() == Some(sql_types::Oid::BOOL)
            && right.sql_type()?.builtin() == Some(sql_types::Oid::BOOL)
            && field(left)?.identity == field(right)?.identity)
            .then_some((left, right))
    })
}

/// Keep optional-side restrictions on their enclosing ON clause so
/// they cannot reject a null-extended row.
fn reduce_inner_branch<'s, C: Catalog>(
    r: C,
    q: &mut Scope<'s>,
    discarded: &mut Vec<crate::ScanBinding<'s>>,
) -> Result<(), C::Error> {
    let Some(mut parent) = q.input.joins.root_id() else {
        return Ok(());
    };
    if let Some(Source::Join {
        kind: JoinKind::Left,
        left,
        right,
        ..
    }) = q.input.joins.get(parent)
    {
        if matches!(q.input.joins.get(*right), Some(Source::Table(_)))
            && matches!(
                q.input.joins.get(*left),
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
    }) = q.input.joins.get(parent)
    else {
        return Ok(());
    };
    if q.input.operands.len()<3 || q.limit.is_some() || q.output.distinct || !q.input.operands.iter().all(|e|base(e).is_some())
        || q.locks_rows() || !q.apply.is_empty() || q.group.is_some() || !q.having.is_empty()
        || !q.output.window_columns.is_empty() || !q.order.is_empty() || !q.definitions.is_empty()
        || !q.output.columns.iter().all(|p|safe(&p.expression)) || q.predicates.iter().any(|p|p.any_child(|e|!safe(e)))
        || q.input.joins.nodes.iter().any(|(id,s)|matches!(s,Source::Join{keys,using_alias,conditions,..}
            if (id != right && !keys.is_empty()) || using_alias.is_some() || conditions.iter().any(|p|p.any_child(|e|!safe(e))))) {return Ok(())}
    let Some(Source::Join {
        kind: JoinKind::Inner,
        left: l,
        right: h,
        conditions,
        ..
    }) = q.input.joins.get(*right)
    else {
        return Ok(());
    };
    let (Some(Source::Table(i)), Some(Source::Table(j))) = (q.input.joins.get(*l), q.input.joins.get(*h))
    else {
        return Ok(());
    };
    if i.0 + 1 != j.0 {
        return Ok(());
    }
    let (Some(a), Some(b)) = (base(&q.input.operands[i.0]), base(&q.input.operands[j.0])) else {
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
        && (q.input.operands.len() != 3
            || i.0 != 1
            || !matches!(q.input.joins.get(*left), Some(Source::Table(RelationIndex(0)))))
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
    q.input.joins.nodes.retain(|(id, _)| *id != l && *id != h);
    for (id, source) in &mut q.input.joins.nodes {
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
    for item in &mut q.output.columns {
        map(&mut item.expression)
    }
    for p in &mut q.predicates {
        p.for_each_child_mut(map)
    }
    let Operand::Scan(t) = q.input.operands.remove(index) else {
        unreachable!()
    };
    discarded.push(t);
    if preserved {
        let root = q.input.joins.root_id().unwrap();
        let join = q
            .input.joins
            .nodes
            .iter()
            .position(|(id, _)| *id == root)
            .unwrap();
        super::prune::exchange_ranges(q, 0, join, JoinKind::Left);
    }
    q.predicates.extend(local);
    Ok(())
}

/// Move a constant membership restriction through a strict same-key
/// semi join. Other outer restrictions, including ORs, remain untouched.
fn membership<'s, C: Catalog>(
    r: C,
    evaluator: &dyn crate::ExpressionEvaluator,
    q: &mut Scope<'s>,
    discarded: &mut Vec<crate::ScanBinding<'s>>,
) -> Result<(), C::Error> {
    let ([entry], [child]) = (q.input.operands.as_slice(), q.apply.as_slice()) else {
        return Ok(());
    };
    let ([arm], [target], [restriction]) = (
        child.input.operands.as_slice(),
        child.output.columns.as_slice(),
        child.predicates.as_slice(),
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
        || !child.apply.is_empty()
        || child.group.is_some()
        || !child.having.is_empty()
        || !q.having.is_empty()
        || q.group.is_some()
        || q.output.columns.iter().any(|p| p.expression.any_child(|e| !safe(e)))
    {
        return Ok(());
    }
    let Some((pos, left, op)) = q.predicates.iter().enumerate().find_map(|(i, p)| match p {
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
    if q.predicates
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
    let Some(test) = super::super::values_array::points(restriction, op, left, evaluator) else {
        return Ok(());
    };
    q.predicates[pos] = test;
    let mut sub = q.apply.pop().unwrap();
    let Operand::Scan(table) = sub.input.operands.pop().unwrap() else {
        unreachable!()
    };
    discarded.push(table);
    Ok(())
}
