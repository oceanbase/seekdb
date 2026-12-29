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

//! Compare leaf joins on the logical inputs. Position is relative to the
//! parent scan and can only be bound against that scan's authorized layout.
use super::join::hash::local_filter;
use crate::{LogicalOperator, ScanBinding, Statistics, access};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use std::sync::Arc;

pub fn local(expr: &Expr, side: usize) -> Option<Expr> {
    if !expr.is_immutable() || !expr.sql_type()?.is_signed_integer() {
        return None;
    }
    let mut key = expr.clone();
    let mut found = false;
    let mut valid = true;
    key.substitute_columns(&mut |mut v, levels| {
        found = true;
        valid &= levels == 0 && v.relation.0 == side && v.catalog_id().is_some();
        v.relation = RelationIndex(0);
        Some(Expr::Column(ColumnRef::Column(v)))
    });
    (found && valid).then_some(key)
}

pub mod computed;
pub mod global;
pub mod projected;
pub mod derived;
pub mod lateral;
pub mod join;
pub mod levels;
pub mod membership;

pub(crate) fn scans<'a, 's, const N: usize, C: Statistics>(
    catalog: &mut C,
    node: &'a LogicalOperator<'s>,
) -> Result<[&'a ScanBinding<'s>; N], C::Error> {
    let mut current = node;
    let mut inputs = Vec::with_capacity(N);
    while let LogicalOperator::Join { left, right, .. } = current {
        let LogicalOperator::Scan { table, .. } = right.as_ref() else {
            return Err(crate::Unsupported.into());
        };
        inputs.push(table);
        current = left;
    }
    let LogicalOperator::Scan { table, .. } = current else {
        return Err(crate::Unsupported.into());
    };
    inputs.push(table);
    inputs.reverse();
    for table in &inputs {
        catalog.prepare_access(table, &[])?;
    }
    Ok(inputs.try_into().map_err(|_| crate::Unsupported)?)
}

pub type LeafGroups = Vec<[Vec<(usize, f32)>; 2]>;

pub enum Keys<'a> {
    Columns([u64; 2]),
    Expressions(&'a [[&'a Expr; 2]]),
}

pub struct Leaves {
    pub position: usize,
    pub rows: [f32; 2],
}

pub struct JoinLeaf {
    pub position: usize,
    pub build_left: bool,
    pub probe: Option<sql_types::Oid>,
}

fn whole_row(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Call {
            function: query::Function::WholeRow(..),
            ..
        }
    ) || e.any_child(whole_row)
}

pub struct Link {
    pub source: usize,
    pub keys: [u64; 2],
    pub positions: Vec<usize>,
}

use crate::physical_planner::join::fractional::plain_scan;

pub struct Aligned {
    pub chain: Vec<Link>,
    pub leaves: Vec<JoinLeaf>,
    pub parent: Option<bool>,
    pub equalities: Vec<[u64; 2]>,
    pub local: [Vec<Predicate>; 2],
    pub kind: JoinKind,
}

impl Aligned {
    fn request(node: &LogicalOperator<'_>, filters: &[Predicate]) -> Option<Self> {
        let mut node = node;
        let mut chain = Vec::new();
        while let LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Left,
            conditions,
            on_probes,
            lock: None,
            ..
        } = node
        {
            if !matches!(left.as_ref(), LogicalOperator::Join { .. }) {
                break;
            }
            if !on_probes.is_empty() || !filters.is_empty() {
                return None;
            }
            let [p] = conditions.as_slice() else {
                return None;
            };
            let i = plain_scan(right)?;
            let (l, r) = access::join_equality(p, RelationIndex(i))?;
            if !l.column_type.sql_type.is_signed_integer() {
                return None;
            }
            chain.push((
                i,
                Link {
                    positions: vec![],
                    source: l.relation.0,
                    keys: [l.catalog_id()?.0, r],
                },
            ));
            node = left;
        }
        chain.reverse();
        if !chain
            .iter()
            .enumerate()
            .all(|(i, (side, _))| *side == i + 2)
        {
            return None;
        }
        let LogicalOperator::Join {
            left,
            right,
            kind,
            conditions,
            on_probes,
            lock: None,
            ..
        } = node
        else {
            return None;
        };
        if !on_probes.is_empty()
            || !matches!(
                kind,
                JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Full
            )
        {
            return None;
        }
        if plain_scan(left)? != 0 || plain_scan(right)? != 1 {
            return None;
        }
        let mut local = [vec![], vec![]];
        let mut equalities = Vec::new();
        for (where_clause, list) in [(false, conditions.as_slice()), (true, filters)] {
            for p in list {
                if let Some(i) = local_filter(p) {
                    if *kind != JoinKind::Inner
                        && !matches!(
                            (kind, i, where_clause),
                            (JoinKind::Left, 0, true)
                                | (JoinKind::Left, 1, false)
                                | (JoinKind::Right, 1, true)
                                | (JoinKind::Right, 0, false)
                        )
                    {
                        return None;
                    }
                    local.get_mut(i)?.push(p.clone());
                    continue;
                }
                if where_clause && *kind != JoinKind::Inner {
                    return None;
                }
                let (l, r) = access::join_equality(p, RelationIndex(1))?;
                if !l.column_type.sql_type.is_signed_integer() {
                    return None;
                }
                equalities.push([l.catalog_id()?.0, r]);
            }
        }
        let key = *equalities.first()?;
        if !chain.is_empty() && (*kind != JoinKind::Left || !local.iter().all(Vec::is_empty)) {
            return None;
        }
        // Equalities sharing a left key imply a local equality on the
        // right. Only matched rows have this property for outer joins.
        if equalities.len() > 1 {
            if *kind != JoinKind::Inner || equalities.iter().any(|pair| pair[0] != key[0]) {
                return None;
            }
            let mut tests = conditions
                .iter()
                .chain(filters)
                .filter(|p| local_filter(p).is_none());
            let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(x)),
                right: Expr::Column(ColumnRef::Column(y)),
                ..
            } = tests.next()?
            else {
                return None;
            };
            let rhs = if x.relation.0 == 1 { x } else { y };
            for p in tests {
                let mut test = p.clone();
                test.substitute_columns(&mut |v, _| {
                    (v.relation.0 == 0).then(|| Expr::Column(ColumnRef::Column(rhs.clone())))
                });
                local[1].push(test);
            }
        }
        Some(Self {
            leaves: vec![],
            parent: None,
            chain: chain.into_iter().map(|(_, link)| link).collect(),
            equalities,
            local,
            kind: *kind,
        })
    }

    // Only the preserved side may eliminate a whole pair of partitions
    // for an outer join. Conditions on the other side affect matches only.
    fn interval(&self, columns: [u64; 2]) -> std::ops::RangeInclusive<i64> {
        let (mut lo, mut hi) = (i64::MIN, i64::MAX);
        for (side, id) in columns.into_iter().enumerate() {
            if matches!(
                (self.kind, side),
                (JoinKind::Full, _) | (JoinKind::Left, 1) | (JoinKind::Right, 0)
            ) {
                continue;
            }
            let keys = access::search_keys(&self.local[side]);
            if let Some(super::scan::IndexKey::SignedRange { lower, upper }) =
                access::index_search_key(&keys, id, true)
            {
                lo = lo.max(lower);
                hi = hi.min(upper);
            }
        }
        lo..=hi
    }

    pub(crate) fn select<C: Statistics>(
        catalog: &mut C,
        node: &LogicalOperator<'_>,
        filters: &[Predicate],
        grouped: bool,
        targets: &[query::TargetEntry<'_>],
    ) -> Result<Option<Arc<Self>>, C::Error> {
        let Some(mut plan) = Self::request(node, filters) else {
            return Ok(None);
        };
        let mut tables = Vec::with_capacity(2 + plan.chain.len());
        let mut current = node;
        while let LogicalOperator::Join { left, right, .. } = current {
            let LogicalOperator::Scan { table, .. } = right.as_ref() else {
                return Ok(None);
            };
            tables.push(table);
            current = left;
        }
        let LogicalOperator::Scan { table, .. } = current else {
            return Ok(None);
        };
        tables.push(table);
        tables.reverse();
        let base = [tables[0], tables[1]];
        for table in &tables {
            catalog.prepare_access(table, &[])?;
        }
        let mut pairs = Vec::new();
        for keys in &plan.equalities {
            pairs = catalog.aligned_leaves(base, Keys::Columns(*keys), plan.interval(*keys))?;
            if !pairs.is_empty() {
                break;
            }
        }
        if pairs.is_empty() {
            return Ok(None);
        }
        // Preserve the actual nullable source of each additional LEFT JOIN.
        // Its key need not be interchangeable with the first preserved key.
        for (side, link) in plan.chain.iter_mut().enumerate() {
            let Some(&source) = tables.get(link.source).filter(|_| link.source < side + 2) else {
                return Ok(None);
            };
            let next = catalog.aligned_leaves(
                [source, tables[side + 2]],
                Keys::Columns(link.keys),
                i64::MIN..=i64::MAX,
            )?;
            if next.len() != pairs.len() {
                return Ok(None);
            }
            link.positions = next.into_iter().map(|p| p.position).collect();
        }
        let keys = plan.equalities[0];
        let parent = plan.chain.is_empty()
            && pairs.len() > 1
            && targets.iter().any(|t| whole_row(&t.expression));
        let direct = !parent && plan.chain.is_empty();
        let grouped =
            direct && grouped && plan.local.iter().all(Vec::is_empty) && plan.equalities.len() == 1;
        let lookup = direct
            && catalog.join_methods().nested_loop
            && catalog.index_scans_enabled()
            && matches!(plan.kind, JoinKind::Left | JoinKind::Right);
        let driver = usize::from(plan.kind == JoinKind::Right);
        let mut sizes = [0.; 2];
        for Leaves { position, mut rows } in pairs {
            for side in 0..2 {
                rows[side] =
                    filtered_rows(catalog, base[side], position, &plan.local[side], rows[side])?;
                sizes[side] += rows[side];
            }
            let build_left = if grouped {
                build_left(catalog, base, position, keys, rows)?
            } else {
                rows[0] < rows[1]
            };
            let probe = if lookup
                && rows[driver].round() == 1.
                && rows[1 - driver] > 1.
                && plan.local[1 - driver].is_empty()
            {
                catalog
                    .leaf_statistics(base[1 - driver], position, keys[1 - driver])?
                    .1
            } else {
                None
            };
            plan.leaves.push(JoinLeaf {
                position,
                build_left,
                probe,
            });
        }
        plan.parent = parent.then_some(sizes[0] < sizes[1]);
        Ok(Some(Arc::new(plan)))
    }
}

pub(crate) fn filtered_rows<C: Statistics>(
    catalog: &C,
    table: &ScanBinding<'_>,
    position: usize,
    tests: &[Predicate],
    mut rows: f32,
) -> Result<f32, C::Error> {
    for p in tests {
        let divisor = match p {
            Predicate::Compare {
                operator,
                left,
                right,
                ..
            } if operator.operation() == Some(query::Comparison::Eq) => {
                let id = match (left, right) {
                    (Expr::Column(ColumnRef::Column(v)), Expr::SignedInteger { .. })
                    | (Expr::SignedInteger { .. }, Expr::Column(ColumnRef::Column(v))) => {
                        v.catalog_id()
                    }
                    _ => None,
                };
                match id {
                    Some(id) => catalog
                        .leaf_statistics(table, position, id.0)?
                        .0
                        .unwrap_or(200.),
                    None => 200.,
                }
            }
            _ => 3.,
        };
        rows = (rows / divisor.max(1.)).max(1.);
    }
    Ok(rows)
}

/// Compare the two hash orientations. For duplicate keys a smaller table
/// can still be a poor build side if probes visit many rows per bucket.
fn build_left<C: Statistics>(
    catalog: &C,
    tables: [&ScanBinding<'_>; 2],
    position: usize,
    keys: [u64; 2],
    [n, m]: [f32; 2],
) -> Result<bool, C::Error> {
    let left = catalog.leaf_frequencies(tables[0], position, keys[0])?;
    let right = catalog.leaf_frequencies(tables[1], position, keys[1])?;
    if left.is_empty() || right.is_empty() {
        return Ok(n < m);
    }
    let overlap: f32 = left
        .iter()
        .map(|(k, f)| {
            right
                .iter()
                .find(|(v, _)| v == k)
                .map_or(0., |(_, p)| p * f)
        })
        .sum();
    let work = 2. + (n + m) * 0.0125 + 0.01 * (n * m * overlap).max(1.);
    let cost = |build: f32, probe: f32, values: &[(i64, f32)]| {
        let bucket = values
            .iter()
            .map(|(_, p)| build * p)
            .fold(1., f32::max)
            .round();
        work + 0.01 * build + 0.0025 * probe * bucket * 0.5
    };
    let l = cost(n, m, &left);
    let r = cost(m, n, &right);
    Ok(if (l - r).abs() <= l.min(r) * 0.01 {
        n < m
    } else {
        l < r
    })
}
