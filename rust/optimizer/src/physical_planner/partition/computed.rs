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

//! Keep computed routing keys in the logical expression space. Leaf indexes
//! and hash orientations are selected before any private input slots exist.
use super::*;
use sql_types::Oid;

#[derive(Clone, Default)]
pub struct Computed {
    pub pair: Option<Arc<Pair>>,
    pub chain: Option<Arc<Chain>>,
    pub grouped: Option<Arc<Grouped>>,
}

pub struct Appends {
    pub inputs: [Vec<usize>; 2],
    pub build_left: bool,
}

pub struct Triple {
    pub pair: usize,
    pub last: usize,
    pub build_left: bool,
    pub build_prefix: bool,
    pub index: Option<Oid>,
}

impl Computed {
    pub(crate) fn select<C: Statistics>(
        catalog: &mut C,
        node: &LogicalOperator<'_>,
        filters: &[Predicate],
        grouped: bool,
        startup: bool,
        aligned: bool,
    ) -> Result<Option<Arc<Self>>, C::Error> {
        let methods = catalog.join_methods();
        let mut result = Self::default();
        if methods.hash && grouped {
            if let Some(path) = Grouped::choose(node, filters) {
                result.grouped = path.plan(catalog, node)?.map(Arc::new);
            }
        }
        if !startup && !aligned {
            if methods.hash {
                if let Some(path) = Pair::choose(node, filters) {
                    result.pair = path.plan(catalog, node)?.map(Arc::new);
                }
            }
            if result.pair.is_none()
                && (methods.hash || methods.merge && !methods.nested_loop && catalog.sort_enabled())
            {
                if let Some(path) = Chain::choose(node, filters) {
                    result.chain = path.plan(catalog, node)?.map(Arc::new);
                }
            }
        }
        Ok(
            (result.pair.is_some() || result.chain.is_some() || result.grouped.is_some())
                .then(|| Arc::new(result)),
        )
    }
}

pub struct Pair {
    pub keys: [Expr; 2],
    pub filters: [Vec<Predicate>; 2],
    pub leaves: Vec<JoinLeaf>,
    pub appends: Option<Appends>,
}
impl Pair {
    fn choose(node: &LogicalOperator<'_>, where_tests: &[Predicate]) -> Option<Self> {
        let LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Inner,
            conditions,
            on_probes,
            lock: None,
            ..
        } = node
        else {
            return None;
        };
        if plain_scan(left) != Some(0) || plain_scan(right) != Some(1) || !on_probes.is_empty() {
            return None;
        }
        let mut filters = [vec![], vec![]];
        let mut keys = None;
        for p in conditions.iter().chain(where_tests) {
            if let Some(i) = local_filter(p) {
                filters.get_mut(i)?.push(p.clone());
                continue;
            }
            let Predicate::Compare {
                operator,
                left,
                right,
                ..
            } = p
            else {
                return None;
            };
            if keys.is_some()
                || access::key_comparison(*operator) != Some(query::Comparison::Eq)
                || left.sql_type() != right.sql_type()
            {
                return None;
            }
            keys = Some(
                [(left, right), (right, left)]
                    .into_iter()
                    .find_map(|(a, b)| Some([local(a, 0)?, local(b, 1)?]))?,
            );
        }
        Some(Self {
            keys: keys?,
            filters,
            leaves: vec![],
            appends: None,
        })
    }

    fn plan<C: Statistics>(
        mut self,
        catalog: &mut C,
        node: &LogicalOperator<'_>,
    ) -> Result<Option<Self>, C::Error> {
        let [left, right] = scans(catalog, node)?;
        let [a, b] = &self.keys;
        let pairs = catalog.aligned_leaves(
            [left, right],
            Keys::Expressions(&[[a, b]]),
            i64::MIN..=i64::MAX,
        )?;
        if pairs.is_empty() {
            if self.filters.iter().any(|v| !v.is_empty()) {
                return Ok(None);
            }
            let l = catalog.probe_leaves(left, right)?;
            let r = catalog.probe_leaves(right, left)?;
            if l.is_empty() || r.is_empty() {
                return Ok(None);
            }
            let rows = |leaves: &[(usize, f32)]| leaves.iter().map(|(_, n)| n).sum::<f32>();
            let build_left = match (a, b) {
                (Expr::Column(_), Expr::Call { .. }) => true,
                (Expr::Call { .. }, Expr::Column(_)) => false,
                _ => rows(&l) < rows(&r),
            };
            self.appends = Some(Appends {
                inputs: [l, r].map(|v| v.into_iter().map(|(i, _)| i).collect()),
                build_left,
            });
        }
        for Leaves { position, rows } in pairs {
            let n = filtered_rows(catalog, left, position, &self.filters[0], rows[0])?;
            let m = filtered_rows(catalog, right, position, &self.filters[1], rows[1])?;
            let probe = if n.round() == 1.
                && m > 1.
                && self.filters[1].is_empty()
                && matches!(a, Expr::Column(_))
                && catalog.join_methods().nested_loop
                && catalog.index_scans_enabled()
            {
                catalog.leaf_parameter(right, position, b)?
            } else {
                None
            };
            self.leaves.push(JoinLeaf {
                position,
                build_left: n < m,
                probe,
            });
        }
        Ok(Some(self))
    }
}

pub struct Chain {
    pub kind: JoinKind,
    pub ids: [u64; 2],
    pub keys: [Expr; 2],
    pub link: Predicate,
    pub filters: Vec<Predicate>,
    pub leaves: Vec<Triple>,
    pub merge: bool,
}
impl Chain {
    fn choose(node: &LogicalOperator<'_>, where_tests: &[Predicate]) -> Option<Self> {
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
        let LogicalOperator::Join {
            left: a,
            right: b,
            kind: first,
            conditions: ab,
            on_probes: inner_probes,
            lock: None,
            ..
        } = left.as_ref()
        else {
            return None;
        };
        if !matches!(
            (first, kind),
            (JoinKind::Inner, JoinKind::Inner) | (JoinKind::Left, JoinKind::Left | JoinKind::Right)
        ) || !on_probes.is_empty()
            || !inner_probes.is_empty()
            || plain_scan(a) != Some(0)
            || plain_scan(b) != Some(1)
            || plain_scan(right) != Some(2)
        {
            return None;
        }
        // An equality from the second ON clause cannot move below a
        // null-extending join, even if it mentions only the first two inputs.
        if *kind != JoinKind::Inner
            && (ab.len() != 1
                || conditions.len() != 1
                || access::join_equality(&ab[0], RelationIndex(1)).is_none())
        {
            return None;
        }
        let mut ids = None;
        let mut keys = None;
        let mut filters = vec![];
        for (where_clause, tests) in [
            (false, ab.as_slice()),
            (false, conditions.as_slice()),
            (true, where_tests),
        ] {
            for p in tests {
                if let Some(i) = local_filter(p) {
                    if !where_clause || i != if *kind == JoinKind::Right { 2 } else { 0 } {
                        return None;
                    }
                    filters.push(p.clone());
                    continue;
                }
                if where_clause && *kind != JoinKind::Inner {
                    return None;
                }
                if let Some((v, b)) = access::join_equality(p, RelationIndex(1)) {
                    if ids.is_some()
                        || v.relation.0 != 0
                        || !v.column_type.sql_type.is_signed_integer()
                    {
                        return None;
                    }
                    ids = Some([v.catalog_id()?.0, b]);
                    continue;
                }
                let Predicate::Compare {
                    left,
                    right,
                    operator,
                    ..
                } = p
                else {
                    return None;
                };
                if keys.is_some()
                    || access::key_comparison(*operator) != Some(query::Comparison::Eq)
                    || left.sql_type() != right.sql_type()
                {
                    return None;
                }
                let (l, r) = [(left, right), (right, left)]
                    .into_iter()
                    .find_map(|(l, r)| Some((local(l, 0)?, local(r, 2)?)))?;
                keys = Some(([l, r], p.clone()));
            }
        }
        let ids = ids?;
        let (keys, link) = keys?;
        if !matches!(&keys[0],Expr::Column(ColumnRef::Column(v)) if v.catalog_id()?.0==ids[0])
            || !matches!(&keys[1], Expr::Call { .. })
        {
            return None;
        }
        Some(Self {
            ids,
            keys,
            kind: *kind,
            filters,
            link,
            leaves: vec![],
            merge: false,
        })
    }

    fn plan<C: Statistics>(
        mut self,
        catalog: &mut C,
        node: &LogicalOperator<'_>,
    ) -> Result<Option<Self>, C::Error> {
        let [left, middle, last] = scans(catalog, node)?;
        let [a, b] = &self.keys;
        let extra = catalog.aligned_leaves(
            [left, last],
            Keys::Expressions(&[[a, b]]),
            i64::MIN..=i64::MAX,
        )?;
        if extra.is_empty() {
            return Ok(None);
        }
        let pairs =
            catalog.aligned_leaves([left, middle], Keys::Columns(self.ids), i64::MIN..=i64::MAX)?;
        if extra.len() != pairs.len() {
            return Ok(None);
        }
        let probes = catalog.join_methods().nested_loop && catalog.index_scans_enabled();
        let right = self.kind == JoinKind::Right;
        self.merge = !catalog.join_methods().hash;
        if self.merge && !right || right && !self.merge && !probes {
            return Ok(None);
        }
        for (pair, third) in pairs.into_iter().zip(extra) {
            let [mut n, m] = pair.rows;
            let mut p = third.rows[1];
            let index = if self.merge {
                None
            } else if right {
                p = filtered_rows(catalog, last, third.position, &self.filters, p)?;
                let Some(index) = catalog
                    .leaf_statistics(middle, pair.position, self.ids[1])?
                    .1
                else {
                    return Ok(None);
                };
                Some(index)
            } else {
                n = filtered_rows(catalog, left, pair.position, &self.filters, n)?;
                if probes && self.kind == JoinKind::Inner && n < p {
                    catalog.leaf_parameter(last, third.position, b)?
                } else {
                    None
                }
            };
            self.leaves.push(Triple {
                pair: pair.position,
                last: third.position,
                build_left: n < m,
                build_prefix: n < p,
                index,
            });
        }
        Ok(Some(self))
    }
}

pub struct Grouped {
    pub keys: [Expr; 3],
    pub equalities: Vec<[u64; 2]>,
    pub leaves: Vec<(usize, usize, bool)>,
}

fn variable(e: &Expr) -> Option<(usize, u64)> {
    let Expr::Column(ColumnRef::Column(v)) = e else {
        return None;
    };
    Some((v.relation.0, v.catalog_id()?.0))
}

fn expression(e: &Expr) -> Option<Expr> {
    if !e.is_immutable() || !matches!(e, Expr::Call { .. }) {
        return None;
    }
    let mut key = e.clone();
    let mut valid = true;
    let mut used = false;
    key.substitute_columns(&mut |mut v, level| {
        valid &= level == 0 && v.relation.0 == 2 && v.catalog_id().is_some();
        used = true;
        v.relation = RelationIndex(0);
        Some(Expr::Column(ColumnRef::Column(v)))
    });
    (valid && used).then_some(key)
}

impl Grouped {
    fn choose(node: &LogicalOperator<'_>, where_tests: &[Predicate]) -> Option<Self> {
        let LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Inner,
            conditions,
            on_probes,
            lock: None,
            ..
        } = node
        else {
            return None;
        };
        let LogicalOperator::Join {
            left: a,
            right: b,
            kind: JoinKind::Inner,
            conditions: prefix,
            on_probes: probes,
            lock: None,
            ..
        } = left.as_ref()
        else {
            return None;
        };
        if !on_probes.is_empty()
            || !probes.is_empty()
            || plain_scan(a) != Some(0)
            || plain_scan(b) != Some(1)
            || plain_scan(right) != Some(2)
        {
            return None;
        }
        let mut equalities = vec![];
        let mut direct = vec![];
        let mut computed = None;
        for p in prefix.iter().chain(conditions).chain(where_tests) {
            let Predicate::Compare {
                left,
                right,
                operator,
                ..
            } = p
            else {
                return None;
            };
            if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
                return None;
            }
            // TEXT storage widths can differ between function results
            // and stored columns without changing binary equality.
            let ty = left.sql_type()?;
            let other = right.sql_type()?;
            let text = [&ty, &other].iter().all(|t| {
                t.oid() == sql_types::Oid::TEXT
                    && t.text_collation() == Some(charset::TextCollation::C)
            });
            if !text && !(ty.is_signed_integer() && ty == other) {
                return None;
            }
            let (v, w) = [(left, right), (right, left)]
                .into_iter()
                .find(|(l, _)| matches!(variable(l), Some((0, _))))?;
            let id = variable(v)?.1;
            if let Some((1, other)) = variable(w) {
                equalities.push([id, other]);
                if text {
                    let mut key = w.clone();
                    key.substitute_columns(&mut |mut var, _| {
                        var.relation = RelationIndex(0);
                        Some(Expr::Column(ColumnRef::Column(var)))
                    });
                    direct.push((id, key));
                }
            } else if text && computed.is_none() {
                computed = Some((id, v.clone(), expression(w)?));
            } else {
                return None;
            }
        }
        let (id, l, r) = computed?;
        let (_, m) = direct.into_iter().find(|(i, _)| *i == id)?;
        Some(Self {
            keys: [l, m, r],
            equalities,
            leaves: vec![],
        })
    }

    fn plan<C: Statistics>(
        mut self,
        catalog: &mut C,
        node: &LogicalOperator<'_>,
    ) -> Result<Option<Self>, C::Error> {
        let [left, middle, last] = scans(catalog, node)?;
        let [a, b, c] = &self.keys;
        let pairs = catalog.aligned_leaves(
            [left, middle],
            Keys::Expressions(&[[a, b]]),
            i64::MIN..=i64::MAX,
        )?;
        if pairs.is_empty() {
            return Ok(None);
        }
        let extra = catalog.aligned_leaves(
            [left, last],
            Keys::Expressions(&[[a, c]]),
            i64::MIN..=i64::MAX,
        )?;
        if extra.len() != pairs.len() {
            return Ok(None);
        }
        self.leaves = pairs
            .into_iter()
            .zip(extra)
            .map(|(pair, third)| (pair.position, third.position, pair.rows[0] < pair.rows[1]))
            .collect();
        Ok(Some(self))
    }
}
