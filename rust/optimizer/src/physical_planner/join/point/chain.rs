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

//! Recognize chains of equalities with a single constant driving key.
use super::{Requirements, key};
use crate::physical_planner::scan::choose::covering;
use crate::{LogicalOperator, Statistics, Unsupported, access, logical_plan::logical_scan};
use query::{Comparison, Expr, JoinKind, Predicate};
use sql_types::Oid;
use std::collections::BTreeMap;

fn scan_at(node: &LogicalOperator<'_>, index: usize) -> bool {
    logical_scan(node).is_some_and(|(relation, _)| relation.0 == index)
}

#[derive(Clone)]
pub struct Chain {
    pub indexes: Vec<Option<Oid>>,
    pub kind: JoinKind,
    pub ids: Vec<u64>,
    pub seed: usize,
    pub value: i64,
}

#[derive(Default)]
struct Proof<'a, 'sql> {
    scans: Vec<&'a LogicalOperator<'sql>>,
    keys: BTreeMap<usize, u64>,
    seed: Option<(usize, i64)>,
}

impl<'a, 'sql> Proof<'a, 'sql> {
    fn bind(&mut self, expr: &Expr) -> Option<usize> {
        let (i, id) = key(expr)?;
        if *self.keys.entry(i).or_insert(id) != id {
            return None;
        }
        Some(i)
    }
    fn constant(&mut self, p: &Predicate, side: usize) -> Option<()> {
        let Predicate::Compare {
            left,
            right,
            operator,
            ..
        } = p
        else {
            return None;
        };
        if self.seed.is_some() || access::key_comparison(*operator) != Some(Comparison::Eq) {
            return None;
        }
        let (column, value) = match (left, right) {
            (e, Expr::SignedInteger { value, .. }) | (Expr::SignedInteger { value, .. }, e) => {
                (e, *value)
            }
            _ => return None,
        };
        if self.bind(column)? != side || i32::try_from(value).is_err() {
            return None;
        }
        self.seed = Some((side, value));
        Some(())
    }
    // In-order traversal is valid for strict, adjacent equalities. A
    // missing predecessor cannot match any later point, even if present.
    fn visit(&mut self, node: &'a LogicalOperator<'sql>) -> Option<()> {
        match node {
            LogicalOperator::Scan { .. } if scan_at(node, self.scans.len()) => {
                self.scans.push(node)
            }
            LogicalOperator::Join {
                left,
                right,
                kind: JoinKind::Left,
                conditions,
                on_probes,
                lock: None,
                ..
            } if on_probes.is_empty() => {
                self.visit(left)?;
                let next = self.scans.len();
                let mut linked = false;
                for p in conditions {
                    let Predicate::Compare {
                        left,
                        right,
                        operator,
                        ..
                    } = p
                    else {
                        return None;
                    };
                    if access::key_comparison(*operator) != Some(Comparison::Eq) {
                        return None;
                    }
                    if next == 1 && (key(left).is_none() || key(right).is_none()) {
                        self.constant(p, 1)?;
                        continue;
                    }
                    let a = self.bind(left)?;
                    let b = self.bind(right)?;
                    if linked || a.min(b) != next - 1 || a.max(b) != next {
                        return None;
                    }
                    linked = true;
                }
                if !linked {
                    return None;
                }
                self.visit(right)?;
            }
            _ => return None,
        }
        Some(())
    }
}

fn proof<'a, 'sql>(
    plan: &'a LogicalOperator<'sql>,
    spec: &Requirements<'_>,
) -> Option<Proof<'a, 'sql>> {
    if !spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.having.is_empty()
        || !spec.group_sets.is_empty()
        || spec.distinct
        || spec.filter.len() > 1
    {
        return None;
    }
    let mut proof = Proof::default();
    proof.visit(plan)?;
    if let [p] = spec.filter {
        proof.constant(p, 0)?;
    }
    if proof.scans.len() < 2 || proof.scans.len() != proof.keys.len() || proof.seed.is_none() {
        return None;
    }
    for item in spec.projection {
        proof.bind(&item.expression)?;
    }
    Some(proof)
}

impl Chain {
    // A strict equality above a FULL join rejects the NULL extension on
    // its own side. Two restrictions permit an inner product only after
    // both keys have been proven equal to the same non-null integer.
    fn fixed_full(node: &LogicalOperator<'_>, spec: &Requirements<'_>) -> Option<Self> {
        let LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Full,
            conditions,
            on_probes,
            lock: None,
            ..
        } = node
        else {
            return None;
        };
        if !on_probes.is_empty()
            || !spec.order.is_empty()
            || !spec.group_keys.is_empty()
            || !spec.group_sets.is_empty()
            || !spec.having.is_empty()
            || spec.distinct
        {
            return None;
        }
        let [test] = conditions.as_slice() else {
            return None;
        };
        let (a, b) = access::join_equality(test, query::RelationIndex(1))?;
        if a.relation.0 != 0 || a.column_type.sql_type.builtin() != Some(Oid::INT4) {
            return None;
        }
        let ids = vec![a.catalog_id()?.0, b];
        for (i, n) in [left, right].into_iter().enumerate() {
            if !scan_at(n, i) {
                return None;
            }
        }
        let side = |e: &Expr| {
            let (i, id) = key(e)?;
            (*ids.get(i)? == id).then_some(i)
        };
        for p in spec.projection {
            side(&p.expression)?;
        }
        let mut fixed = [None, None];
        for p in spec.filter {
            let Predicate::Compare {
                operator,
                left,
                right,
                ..
            } = p
            else {
                return None;
            };
            if access::key_comparison(*operator) != Some(Comparison::Eq) {
                return None;
            }
            let (col, value) = match (left, right) {
                (col, Expr::SignedInteger { value, .. })
                | (Expr::SignedInteger { value, .. }, col) => (col, *value),
                _ => return None,
            };
            i32::try_from(value).ok()?;
            if fixed[side(col)?].replace(value).is_some() {
                return None;
            }
        }
        let (kind, value) = match fixed {
            [Some(x), Some(y)] if x == y => (JoinKind::Inner, x),
            [Some(x), None] => (JoinKind::Left, x),
            [None, Some(y)] => (JoinKind::Right, y),
            _ => return None,
        };
        Some(Self {
            indexes: Vec::new(),
            ids,
            seed: 0,
            value,
            kind,
        })
    }

    pub(super) fn choose<C: Statistics>(
        catalog: &mut C,
        plan: &LogicalOperator<'_>,
        spec: &Requirements<'_>,
    ) -> Result<Option<Self>, C::Error> {
        if !catalog.index_scans_enabled() || !catalog.join_methods().nested_loop {
            return Ok(None);
        }
        if let Some(mut path) = Self::fixed_full(plan, spec) {
            let LogicalOperator::Join { left, right, .. } = plan else {
                return Err(Unsupported.into());
            };
            for (node, key) in [left, right].into_iter().zip(&path.ids) {
                path.indexes.push(covering::key(catalog, node, *key)?);
            }
            return Ok(Some(path));
        }
        let Some(proof) = proof(plan, spec) else {
            return Ok(None);
        };
        let (seed, value) = proof.seed.ok_or(Unsupported)?;
        if seed == 1 && !catalog.join_methods().hash {
            return Ok(None);
        }
        let ids: Vec<_> = proof.keys.into_values().collect();
        for (node, id) in proof.scans.iter().zip(&ids).skip(seed) {
            let LogicalOperator::Scan { table, .. } = node else {
                return Err(Unsupported.into());
            };
            if catalog.grouping_key(table, &[*id])?.is_none() {
                return Ok(None);
            }
        }
        let mut indexes = vec![None; seed];
        for (node, id) in proof.scans.into_iter().zip(&ids).skip(seed) {
            indexes.push(covering::key(catalog, node, *id)?);
        }
        Ok(Some(Self {
            ids,
            indexes,
            seed,
            value,
            kind: JoinKind::Left,
        }))
    }
}
