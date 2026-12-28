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

//! Route partition joins under derived-table projections. Keep output
//! positions separate from base column ids, especially for FULL joins.
use super::levels::{Input, columns, scan};
use super::*;
use query::{CatalogColumnId, ColumnIdentity};

pub enum Projected {
    Empty(Vec<usize>),
    Pair(Pair),
    Multi(Multi),
}

pub struct Pair {
    pub inputs: [Input; 2],
    pub keys: (usize, usize),
    pub continuation: Option<Continuation>,
    pub leaves: Vec<(usize, bool)>,
    pub separate: Option<Separate>,
    pub merge: bool,
    pub incremental: bool,
    pub group: bool,
}

pub struct Separate {
    pub left: Vec<usize>,
    pub right: Vec<usize>,
    pub build_left: bool,
}

pub struct Multi {
    pub inputs: [Input; 2],
    keys: Vec<[Expr; 2]>,
    pub leaves: Vec<(usize, bool)>,
}

pub struct Continuation {
    keys: [Expr; 2],
    pub leaves: Vec<usize>,
    pub field: usize,
    pub width: usize,
}

pub(super) fn local(expr: &Expr, input: &Input, side: usize) -> Option<(Expr, usize)> {
    let mut key = expr.clone();
    let mut field = None;
    let mut valid = true;
    key.substitute_columns(&mut |mut v, level| {
        let id = match v.identity {
            ColumnIdentity::Output(i) if level == 0 && v.relation.0 == side => {
                field = Some(i.0);
                input.fields.get(i.0).copied().flatten()
            }
            _ => None,
        };
        let Some(id) = id else {
            valid = false;
            return None;
        };
        v.relation = RelationIndex(0);
        v.identity = ColumnIdentity::Catalog(CatalogColumnId(id));
        Some(Expr::Column(ColumnRef::Column(v)))
    });
    (valid && key.is_immutable()).then_some((key, field?))
}

impl Continuation {
    pub(super) fn choose(
        pair: &Pair,
        right: &LogicalOperator<'_>,
        a: &Expr,
        b: &Expr,
    ) -> Option<Self> {
        let third = columns(right)?;
        let [x, y] = &pair.inputs;
        for (input, i) in [(x, pair.keys.0), (y, pair.keys.1)] {
            if input.bounds(input.fields.get(i).copied().flatten()?) != (i64::MIN..=i64::MAX) {
                return None;
            }
        }
        let (l, r) = [(a, b), (b, a)]
            .into_iter()
            .find(|(l, r)| matches!(l, Expr::Column(_)) && matches!(r, Expr::Call { .. }))?;
        let (l, slot) = local(l, x, 0)?;
        if slot != pair.keys.0 {
            return None;
        }
        let (r, field) = local(r, &third, 2)?;
        Some(Self {
            keys: [l, r],
            leaves: vec![],
            field,
            width: third.fields.len(),
        })
    }
}
fn empty_keys(node: &LogicalOperator<'_>) -> Option<Vec<usize>> {
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Left,
        lock: None,
        on_probes,
        ..
    } = node
    else {
        return None;
    };
    if !on_probes.is_empty() || plain_scan(right)? != 1 {
        return None;
    }
    let input = columns(left)?;
    if !crate::logical_optimizer::contradiction(&input.filters) {
        return None;
    }
    let mut fixed = vec![];
    for p in &input.filters {
        if let Some((Expr::Column(ColumnRef::Column(v)), ranges)) = access::integer_intervals(p) {
            if matches!(ranges.as_slice(),[(a,b)] if a==b) {
                if let Some(i) = input
                    .fields
                    .iter()
                    .position(|id| *id == v.catalog_id().map(|id| id.0))
                {
                    fixed.push(i)
                }
            }
        }
    }
    Some(fixed)
}

pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
    grouped: bool,
) -> Result<Option<Arc<Projected>>, C::Error> {
    let methods = catalog.join_methods();
    if grouped && methods.hash && catalog.partition_aggregation_enabled() {
        if let Some(keys) = empty_keys(node) {
            return Ok(Some(Arc::new(Projected::Empty(keys))));
        }
    }
    if methods.hash || methods.merge && !methods.nested_loop && catalog.sort_enabled() {
        if let Some(pair) = Pair::choose(node, filters) {
            return Ok(pair
                .plan(catalog, node)?
                .map(|p| Arc::new(Projected::Pair(p))));
        }
    }
    if methods.hash && filters.is_empty() {
        if let Some(multi) = Multi::choose(node) {
            return Ok(multi
                .plan(catalog, node)?
                .map(|p| Arc::new(Projected::Multi(p))));
        }
    }
    Ok(None)
}

impl Multi {
    fn choose(node: &LogicalOperator<'_>) -> Option<Self> {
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
        if conditions.len() < 2 || !on_probes.is_empty() {
            return None;
        }
        let inputs = [columns(left)?, columns(right)?];
        let mut keys = Vec::new();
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
            if access::key_comparison(*operator) != Some(query::Comparison::Eq)
                || !left.sql_type()?.is_signed_integer()
                || left.sql_type() != right.sql_type()
            {
                return None;
            }
            keys.push(
                [(left, right), (right, left)]
                    .into_iter()
                    .find_map(|(l, r)| {
                        Some([local(l, &inputs[0], 0)?.0, local(r, &inputs[1], 1)?.0])
                    })?,
            );
        }
        Some(Self {
            inputs,
            keys,
            leaves: vec![],
        })
    }

    fn plan<C: Statistics>(
        mut self,
        catalog: &mut C,
        node: &LogicalOperator<'_>,
    ) -> Result<Option<Self>, C::Error> {
        let LogicalOperator::Join { left, right, .. } = node else {
            return Ok(None);
        };
        let tables = [scan(left)?, scan(right)?];
        for table in tables {
            catalog.prepare_access(table, &[])?;
        }
        let keys = self.keys.iter().map(|p| p.each_ref()).collect::<Vec<_>>();
        self.leaves = catalog
            .aligned_leaves(tables, Keys::Expressions(&keys), i64::MIN..=i64::MAX)?
            .into_iter()
            .map(|p| (p.position, p.rows[0] < p.rows[1]))
            .collect();
        Ok((!self.leaves.is_empty()).then_some(self))
    }
    pub fn key_count(&self) -> usize {
        self.keys.len()
    }
}

impl Pair {
    fn choose(node: &LogicalOperator<'_>, filters: &[Predicate]) -> Option<Self> {
        let LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Full | JoinKind::Left,
            conditions,
            on_probes,
            lock: None,
            ..
        } = node
        else {
            return None;
        };
        if !on_probes.is_empty() || !filters.iter().all(Predicate::is_immutable) {
            return None;
        }
        let [
            Predicate::Compare {
                left: a,
                right: b,
                operator,
                ..
            },
        ] = conditions.as_slice()
        else {
            return None;
        };
        if access::key_comparison(*operator) != Some(query::Comparison::Eq)
            || !a.sql_type()?.is_signed_integer()
            || a.sql_type() != b.sql_type()
        {
            return None;
        }
        if matches!(
            left.as_ref(),
            LogicalOperator::Join {
                kind: JoinKind::Full,
                ..
            }
        ) && matches!(
            node,
            LogicalOperator::Join {
                kind: JoinKind::Full,
                ..
            }
        ) {
            let mut pair = Self::choose(left, filters)?;
            if pair.continuation.is_some() {
                return None;
            }
            pair.continuation = Some(Continuation::choose(&pair, right, a, b)?);
            return Some(pair);
        }
        let key = |e: &Expr, side: usize| {
            let Expr::Column(ColumnRef::Column(v)) = e else {
                return None;
            };
            let query::ColumnIdentity::Output(index) = v.identity else {
                return None;
            };
            (v.relation.0 == side).then_some(index.0)
        };
        let keys = [(a, b), (b, a)]
            .into_iter()
            .find_map(|(l, r)| Some((key(l, 0)?, key(r, 1)?)))?;
        Some(Self {
            inputs: [columns(left)?, columns(right)?],
            continuation: None,
            keys,
            merge: false,
            incremental: false,
            group: false,
            leaves: vec![],
            separate: None,
        })
    }

    fn plan<C: Statistics>(
        mut self,
        catalog: &mut C,
        node: &LogicalOperator<'_>,
    ) -> Result<Option<Self>, C::Error> {
        self.merge = !catalog.join_methods().hash;
        self.incremental = self.merge && catalog.incremental_sort_enabled();
        self.group = !self.merge
            && catalog.partition_aggregation_enabled()
            && catalog.hash_aggregation_enabled();
        let base = if self.continuation.is_some() {
            if self.merge {
                return Ok(None);
            }
            let LogicalOperator::Join { left, .. } = node else {
                return Ok(None);
            };
            left.as_ref()
        } else {
            node
        };
        let LogicalOperator::Join { left, right, .. } = base else {
            return Ok(None);
        };
        let [l, r] = &self.inputs;
        let (Some(Some(x)), Some(Some(y))) = (l.fields.get(self.keys.0), r.fields.get(self.keys.1))
        else {
            return Ok(None);
        };
        let tables = [scan(left)?, scan(right)?];
        for table in tables {
            catalog.prepare_access(table, &[])?;
        }
        let (lb, rb) = (l.bounds(*x), r.bounds(*y));
        let separate = lb != rb;
        let keys = [*x, *y];
        let pairs = catalog.aligned_leaves(tables, Keys::Columns(keys), lb)?;
        if pairs.is_empty() {
            return Ok(self.incremental.then_some(self));
        }
        if separate {
            let other = catalog.aligned_leaves(tables, Keys::Columns(keys), rb)?;
            if other.is_empty() {
                return Ok(self.incremental.then_some(self));
            }
            let n = pairs.iter().map(|p| p.rows[0]).sum::<f32>();
            let m = other.iter().map(|p| p.rows[1]).sum::<f32>();
            let build_left = match l.filters.len().cmp(&r.filters.len()) {
                std::cmp::Ordering::Equal => n < m,
                ord => ord.is_gt(),
            };
            self.separate = Some(Separate {
                left: pairs.into_iter().map(|p| p.position).collect(),
                right: other.into_iter().map(|p| p.position).collect(),
                build_left,
            });
        } else if !self.merge {
            self.leaves = pairs
                .into_iter()
                .map(|p| (p.position, p.rows[0] < p.rows[1]))
                .collect();
        }
        if let Some(last) = &mut self.continuation {
            let LogicalOperator::Join { right, .. } = node else {
                return Ok(None);
            };
            let third = scan(right)?;
            catalog.prepare_access(third, &[])?;
            let extra = catalog.aligned_leaves(
                [tables[0], third],
                Keys::Expressions(&[last.keys.each_ref()]),
                i64::MIN..=i64::MAX,
            )?;
            if extra.len() != self.leaves.len() {
                return Ok(None);
            }
            last.leaves = extra.into_iter().map(|p| p.position).collect();
        }
        Ok(Some(self))
    }
}
