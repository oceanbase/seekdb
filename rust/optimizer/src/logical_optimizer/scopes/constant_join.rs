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

//! A literal from the nullable side of a join is a constant only for
//! successful matches. Propagate it after proving every outer join on
//! its path must match. Keep each table producing the literals in the
//! product, since it may produce zero, one or many rows.
use crate::logical_plan::scope::{Operand as Entry, Scope};
use query::{ColumnIdentity, ColumnRef, Comparison, ComparisonOperator, Expr, JoinKind, Predicate, RelationIndex, Source, SourceId, Var};
use sql_types::postgres::routines::NullBehavior;

fn derived<'a, 's>(entry: &'a Entry<'s>) -> Option<&'a Scope<'s>> {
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
    (plain(q) && q.predicates.is_empty()).then_some(q)
}

fn plain(q: &Scope<'_>) -> bool {
    super::simple_subquery(q)
        && q.definitions.is_empty()
        && q.output.window_columns.is_empty()
        && !q.output.distinct
        && !q.input.straight
}
fn column(e: &Expr) -> Option<&Var> {
    match e {
        Expr::Column(ColumnRef::Column(v)) => Some(v),
        _ => None,
    }
}
fn output(v: &Var) -> Option<usize> {
    let ColumnIdentity::Output(i) = v.identity else {
        return None;
    };
    Some(i.0)
}
fn strict(p: &Predicate) -> Option<(&Expr, &Expr)> {
    let Predicate::Compare {
        operator,
        left,
        right,
        ..
    } = p
    else {
        return None;
    };
    if operator.operation()? == Comparison::NullSafeEq {
        return None;
    }
    if !operator.is_immutable()
        || matches!(operator,ComparisonOperator::Catalog(f) if !matches!(f.null_behavior,NullBehavior::Strict))
    {
        return None;
    }
    Some((left, right))
}

fn terms(q: &Scope<'_>) -> Option<Vec<Predicate>> {
    let mut tests = q.predicates.clone();
    let mut stack = vec![q.input.joins.root_id()?];
    while let Some(id) = stack.pop() {
        if let Source::Join {
            kind,
            left,
            right,
            conditions,
            keys,
            ..
        } = q.input.joins.get(id)?
        {
            if !keys.is_empty() {
                return None;
            }
            match kind {
                JoinKind::Inner => {}
                JoinKind::Left => {
                    let Source::Table(i) = q.input.joins.get(*right)? else {
                        return None;
                    };
                    // Only predicates from above this join can reject
                    // a NULL extension. ON itself is too early.
                    if !tests.iter().any(|p| {
                        strict(p).is_some_and(|(a, b)| {
                            [a, b]
                                .iter()
                                .any(|e| column(e).is_some_and(|v| v.relation == *i))
                        })
                    }) {
                        return None;
                    }
                }
                _ => return None,
            }
            tests.extend_from_slice(conditions);
            stack.extend([*left, *right]);
        }
    }
    Some(tests)
}

#[derive(Clone, Copy)]
enum Input {
    Table(usize),
    Driver(usize),
}
struct Proof {
    hub: usize,
    order: Vec<Input>,
    tests: Vec<Predicate>,
}

fn literal(e: &Expr) -> Option<i64> {
    if let Expr::SignedInteger { value, .. } = e {
        Some(*value)
    } else {
        None
    }
}
fn constant<'a>(pair: &'a Scope<'_>, e: &'a Expr) -> Option<&'a Expr> {
    if literal(e).is_some() {
        return Some(e);
    }
    let v = column(e)?;
    let side = derived(pair.input.operands.get(v.relation.0)?)?;
    let value = &side.output.columns.get(output(v)?)?.expression;
    literal(value)?;
    Some(value)
}

fn prove(q: &Scope<'_>) -> Option<Proof> {
    if !plain(q) || q.input.operands.len() < 3 {
        return None;
    }
    let hub = q
        .input.operands
        .iter()
        .position(|e| matches!(e, Entry::Derived { .. }))?;
    if !q.input.operands.iter().enumerate().all(|(i,e)|i==hub || matches!(e,Entry::Scan(t) if t.sampling.is_none() && t.index_hints.is_none() && t.snapshot.is_none() && t.partitions.is_none())){return None}
    for t in &q.output.columns {
        let v = column(&t.expression)?;
        if v.relation.0 == hub || v.catalog_id().is_none() {
            return None;
        }
    }
    let pair = derived(&q.input.operands[hub])?;
    let Source::Join {
        kind: JoinKind::Left | JoinKind::Inner,
        conditions,
        left,
        right,
        keys,
        ..
    } = pair.input.joins.single_root()?
    else {
        return None;
    };
    if !keys.is_empty()
        || pair.input.operands.len() != 2
        || !matches!(
            pair.input.joins.get(*left),
            Some(Source::Table(RelationIndex(0)))
        )
        || !matches!(
            pair.input.joins.get(*right),
            Some(Source::Table(RelationIndex(1)))
        )
    {
        return None;
    }
    let mut order = Vec::new();
    for (i, e) in pair.input.operands.iter().enumerate().rev() {
        let leaf = derived(e)?;
        if !leaf
            .output.columns
            .iter()
            .all(|t| literal(&t.expression).is_some())
        {
            return None;
        }
        match leaf.input.operands.as_slice() {
            [] if leaf.input.joins.roots.is_empty() => {}
            [Entry::Scan(t)]
                if t.sampling.is_none()
                    && t.index_hints.is_none()
                    && t.snapshot.is_none()
                    && t.partitions.is_none() =>
            {
                order.push(Input::Driver(i))
            }
            _ => return None,
        }
    }
    for p in conditions {
        let (a, b) = strict(p)?;
        if !matches!(p,Predicate::Compare{operator,..} if operator.operation()==Some(Comparison::Eq))
            || literal(constant(pair, a)?)? != literal(constant(pair, b)?)?
        {
            return None;
        }
    }
    for t in &pair.output.columns {
        constant(pair, &t.expression)?;
    }
    let mut tests = terms(q)?;
    let mut right_required = false;
    let mut linked = Vec::new();
    let mut fixed = Vec::new();
    for test in &mut tests {
        strict(test)?;
        let Predicate::Compare {
            operator,
            left,
            right,
            ..
        } = test
        else {
            return None;
        };
        if column(left).is_some_and(|v| v.relation.0 == hub)
            && operator.operation() == Some(Comparison::Eq)
        {
            std::mem::swap(left, right);
        }
        let v = column(left)?;
        if v.relation.0 == hub || v.catalog_id().is_none() {
            return None;
        }
        if let Some(rhs) = column(right) {
            if rhs.relation.0 == hub {
                if operator.operation() != Some(Comparison::Eq)
                    || v.column_type.sql_type.builtin() != Some(sql_types::Oid::INT4)
                    || rhs.column_type.sql_type != v.column_type.sql_type
                {
                    return None;
                }
                let source = &pair.output.columns.get(output(rhs)?)?.expression;
                right_required |= column(source).is_some_and(|v| v.relation.0 == 1);
                *right = constant(pair, source)?.clone();
                fixed.push(v.relation.0);
            } else {
                rhs.catalog_id()?;
                if !linked.is_empty() || rhs.relation == v.relation {
                    return None;
                }
                linked.extend([v.relation.0, rhs.relation.0]);
            }
        } else {
            literal(right)?;
        }
    }
    if !right_required
        || linked.is_empty()
        || !(0..q.input.operands.len()).all(|i| i == hub || fixed.contains(&i))
    {
        return None;
    }
    let others = (0..q.input.operands.len())
        .filter(|i| *i != hub && !linked.contains(i))
        .map(Input::Table)
        .collect::<Vec<_>>();
    // A real driver can screen out the entire product before any point
    // probes. With singleton literals, start with the independent scans.
    if order.is_empty() {
        order.extend(others);
        order.extend(linked.into_iter().map(Input::Table));
    } else {
        order.extend(linked.into_iter().map(Input::Table));
        order.extend(others);
    }
    Some(Proof { hub, order, tests })
}

pub(super) fn pull_up(q: &mut Scope<'_>) {
    let Some(path) = prove(q) else { return };
    let mut inputs = std::mem::take(&mut q.input.operands)
        .into_iter()
        .map(Some)
        .collect::<Vec<_>>();
    let Some(Entry::Derived { query: pair, .. }) = inputs[path.hub].take() else {
        unreachable!()
    };
    let mut sides = pair.input.operands.into_iter().map(Some).collect::<Vec<_>>();
    let mut mapping = vec![0; inputs.len()];
    let mut root = None;
    q.input.joins.nodes.clear();
    for (pos, input) in path.order.into_iter().enumerate() {
        let entry = match input {
            Input::Table(i) => {
                mapping[i] = pos;
                inputs[i].take().unwrap()
            }
            Input::Driver(i) => {
                let Some(Entry::Derived { mut query, .. }) = sides[i].take() else {
                    unreachable!()
                };
                query.input.operands.pop().unwrap()
            }
        };
        q.input.operands.push(entry);
        let right = SourceId(q.input.joins.nodes.len());
        q.input.joins
            .nodes
            .push((right, Source::Table(RelationIndex(pos))));
        root = Some(if let Some(left) = root {
            let id = SourceId(q.input.joins.nodes.len());
            q.input.joins.nodes.push((
                id,
                Source::Join {
                    left,
                    right,
                    kind: JoinKind::Inner,
                    conditions: vec![],
                    keys: vec![],
                    using_alias: None,
                },
            ));
            id
        } else {
            right
        });
    }
    q.input.joins.roots = root.into_iter().collect();
    let mut remap = |mut v: Var, _| {
        v.relation = RelationIndex(mapping[v.relation.0]);
        Some(Expr::Column(ColumnRef::Column(v)))
    };
    q.predicates = path.tests;
    for p in &mut q.predicates {
        p.substitute_columns(&mut remap);
    }
    for t in &mut q.output.columns {
        t.expression.substitute_columns(&mut remap);
    }
}
