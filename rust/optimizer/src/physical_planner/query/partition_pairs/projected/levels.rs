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

//! Descend through partition levels only as far as the equality keys
//! permit. Each input of a local hash join can itself be an append.
use physical_plan::OperatorKind;
use super::*;
use query::{ColumnIdentity, Var};
use sql_types::Oid;

fn field(expr: &Expr) -> Option<&Var> {
    let e = match expr {
        Expr::Call {
            function: query::Function::Cast,
            operands,
            ..
        } if expr.sql_type()?.oid() == Oid::TEXT => {
            let [arg] = operands.as_ref() else {
                return None;
            };
            if !matches!(arg.sql_type()?.oid(), Oid::VARCHAR | Oid::TEXT) {
                return None;
            }
            arg
        }
        _ => expr,
    };
    let Expr::Column(ColumnRef::Column(v)) = e else {
        return None;
    };
    Some(v)
}

pub(in super::super::super) fn equality(p: &Predicate) -> Option<[&Var; 2]> {
    let [a, b] = variables(p)?;
    match (a.relation.0, b.relation.0) {
        (0, 1) => Some([a, b]),
        (1, 0) => Some([b, a]),
        _ => None,
    }
}

pub(in super::super) fn variables(p: &Predicate) -> Option<[&Var; 2]> {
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
    let (a, b) = (left.sql_type()?, right.sql_type()?);
    if !((a.is_signed_integer() || matches!(a.oid(), Oid::FLOAT4 | Oid::FLOAT8)) && a == b)
        && ![a, b].iter().all(|t| {
            matches!(t.oid(), Oid::VARCHAR | Oid::TEXT)
                && t.text_collation() == Some(charset::TextCollation::C)
        })
    {
        return None;
    }
    Some([field(left)?, field(right)?])
}

pub(in super::super::super) struct Request {
    projected: Option<[Input; 2]>,
    routes: Vec<[u64; 2]>,
    keys: Vec<[u64; 2]>,
    local: [Vec<Predicate>; 2],
    post: Vec<Predicate>,
    tests: Vec<Predicate>,
    kind: JoinKind,
    pub(in super::super::super) columns: Vec<ColumnDesc>,
}

impl Request {
    pub(in super::super::super) fn choose(
        node: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
    ) -> Option<Self> {
        let LogicalPlan::Join {
            left,
            right,
            kind,
            conditions,
            on_probes,
            lock: None,
        } = node
        else {
            return None;
        };
        if !on_probes.is_empty()
            || !matches!(
                kind,
                JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Full
            )
            || spec.projection.iter().any(|t| whole_row(&t.expression))
        {
            return None;
        }
        let projected = if plain_scan(left) == Some(0) && plain_scan(right) == Some(1) {
            None
        } else if *kind == JoinKind::Full {
            Some([columns(left)?, columns(right)?])
        } else {
            return None;
        };
        let mut local = [vec![], vec![]];
        let mut post = vec![];
        let mut equalities = vec![];
        let mut routes = vec![];
        let mut keys = vec![];
        let mut seen = Vec::<(u64, Var)>::new();
        for (above, tests) in [(false, conditions), (true, &spec.filter)] {
            for p in tests {
                // A predicate on a full join sees both NULL-extended sides,
                // even if it mentions columns from only one of them.
                if above && *kind == JoinKind::Full && p.is_immutable() {
                    post.push(p.clone());
                    continue;
                }
                let side = product::local_filter(p).or_else(|| match p {
                    Predicate::Membership {
                        subject,
                        values,
                        negated: false,
                        ..
                    } if values
                        .iter()
                        .all(|e| !e.depends_on_row() && e.is_immutable())
                        && p.is_immutable() =>
                    {
                        Some(field(subject)?.relation.0)
                    }
                    Predicate::Logical { .. } => {
                        Some(field(access::integer_intervals(p)?.0)?.relation.0)
                    }
                    Predicate::NullTest { row_width: None,
                        operand: Expr::Column(ColumnRef::Column(v)),
                        negated: false,
                    } => Some(v.relation.0),
                    _ => None,
                });
                if let Some(side) = side {
                    if *kind != JoinKind::Inner
                        && !matches!(
                            (kind, side, above),
                            (JoinKind::Left, 0, true)
                                | (JoinKind::Right, 1, true)
                                | (JoinKind::Left, 1, false)
                                | (JoinKind::Right, 0, false)
                        )
                    {
                        return None;
                    }
                    local.get_mut(side)?.push(p.clone());
                    continue;
                }
                if above && *kind != JoinKind::Inner {
                    return None;
                }
                let [l, r] = equality(p)?;
                let id = |i: usize, v: &Var| match (&projected, v.identity) {
                    (None, ColumnIdentity::Catalog(c)) => Some(c.0),
                    (Some(inputs), ColumnIdentity::Output(s)) => {
                        inputs[i].fields.get(s.0).copied().flatten()
                    }
                    _ => None,
                };
                let pair = [id(0, l)?, id(1, r)?];
                routes.push(pair);
                if *kind == JoinKind::Inner && l.column_type.sql_type.is_signed_integer() {
                    if let Some((_, prior)) = seen.iter().find(|(k, _)| *k == pair[0]) {
                        let mut restriction = p.clone();
                        restriction.substitute_columns(&mut |v, _| {
                            (v.relation.0 == 0)
                                .then(|| Expr::Column(ColumnRef::Column(prior.clone())))
                        });
                        local[1].push(restriction);
                        continue;
                    }
                    seen.push((pair[0], r.clone()));
                }
                keys.push(pair);
                equalities.push(p.clone());
            }
        }
        keys.first()?;
        for tests in &mut local {
            // Evaluate simple restrictions before searching a list.
            tests.sort_by_key(|p| match p {
                Predicate::Logical { .. } => 2,
                Predicate::Membership { .. } => 1,
                _ => 0,
            });
        }
        Some(Self {
            projected,
            routes,
            keys,
            local,
            post,
            tests: equalities,
            kind: *kind,
            columns: vec![],
        })
    }

    pub(in super::super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        layout: &[ColumnDesc],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<bool, C::Error> {
        let [l, r] = slots else { return Ok(false) };
        let (x, y) = (l.len(), r.len());
        let field = |i: usize, id: u64| match &self.projected {
            Some(inputs) => inputs[i].fields.iter().position(|f| *f == Some(id)),
            None => slots[i].iter().position(|v| *v == id),
        };
        let Some(keys) = self
            .keys
            .iter()
            .map(|[a, b]| Some((InputSlot(field(0, *a)?), InputSlot(field(1, *b)?))))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(false);
        };
        let mut scans = None;
        let mut filters = [vec![], vec![]];
        let (tables, tests, columns) = if let Some(inputs) = &self.projected {
            let Node { kind: OperatorKind::Join {
                outer,
                inner: Inner::Query(inner),
                condition,
                ..
            }, .. } = root
            else {
                return Ok(false);
            };
            if condition.lateral
                || !condition.on_probes.is_empty()
                || x != inputs[0].layout.len()
                || y != inputs[1].layout.len()
            {
                return Ok(false);
            }
            let (Some(a), Some(b)) = (
                Scan::read(outer, keys[0].0 .0),
                Scan::read(&inner.root, keys[0].1 .0),
            ) else {
                return Ok(false);
            };
            let tables = [a.table, b.table];
            scans = Some([a, b]);
            (
                tables,
                inputs.each_ref().map(|t| t.filters.as_slice()),
                inputs[1].layout.clone(),
            )
        } else {
            let Some((mut outer, right)) = computed::chain::split(root) else {
                return Ok(false);
            };
            while let Node { kind: OperatorKind::Filter { input, .. }, .. } = outer {
                outer = input;
            }
            let Some(left) = shape::full_scan(outer) else {
                return Ok(false);
            };
            if layout.len() != x + y {
                return Ok(false);
            }
            for i in 0..2 {
                let mut spaces = vec![&[][..]; 2];
                spaces[i] = slots[i].as_slice();
                let mut bindings = PhysicalExprBuilder::join(spaces);
                for test in &self.local[i] {
                    filters[i].push(bindings.predicate(test)?);
                }
            }
            (
                [left, right],
                self.local.each_ref().map(Vec::as_slice),
                layout[x..].to_vec(),
            )
        };
        let preserve = [
            matches!(self.kind, JoinKind::Left | JoinKind::Full),
            matches!(self.kind, JoinKind::Right | JoinKind::Full),
        ];
        let interval = match self.routes.as_slice() {
            [[id, _]] if self.kind == JoinKind::Inner => {
                match access::index_search_key(&access::search_keys(tests[0]), *id, true) {
                    Some(physical_plan::IndexSearch::SignedRange { lower, upper }) => {
                        Some((lower, upper))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let bounds = query::PartitionJoinBounds { preserve, interval };
        let mut groups = catalog.join_subtrees(tables, &self.routes, tests, Some(bounds))?;
        // Identical flat maps normally use the single-key path. With
        // independent join keys the routing equality still proves that
        // the leaves align, but each pair must compare *all* the keys.
        if groups.is_empty() && self.kind == JoinKind::Inner && keys.len() > 1 {
            for &pair in &self.routes {
                let aligned = catalog.aligned_partitions(tables, pair, i64::MIN..=i64::MAX)?;
                if !aligned.is_empty() {
                    groups.extend(aligned.into_iter().map(|[a, b]| [vec![a], vec![b]]));
                    break;
                }
            }
        }
        if groups.is_empty() {
            if scans.is_some()
                || !self.post.is_empty()
                || self.routes.len() != 1
                || tests.iter().any(|t| !t.is_empty())
                || !catalog
                    .aligned_partitions(tables, self.routes[0], i64::MIN..=i64::MAX)?
                    .is_empty()
            {
                return Ok(false);
            }
            let [a, b] = tables;
            let (Some((left, n)), Some((right, m))) = (
                global::append(catalog, a, b)?,
                global::append(catalog, b, a)?,
            ) else {
                return Ok(false);
            };
            *root = computed::chain::keyed_hash(left, right, columns, x, keys, n < m, self.kind);
            if self.kind == JoinKind::Inner {
                dedup_keys(spec, &self.routes)
            }
            spec.filter.clear();
            return Ok(true);
        }
        let branch = |side: usize, leaves: Vec<(C::Table, f32)>| -> Result<_, C::Error> {
            let mut count = 0.;
            let mut children = vec![];
            for (table, n) in leaves {
                count += estimate(catalog, &table, tests[side], n)?;
                children.push(match &scans {
                    Some(inputs) => inputs[side].branch(table),
                    None => computed::chain::filtered(table, &filters[side]),
                });
            }
            let node = if children.len() == 1 {
                children.pop().unwrap()
            } else {
                Node::draft(OperatorKind::Append { children })
            };
            Ok((node, count))
        };
        let mut bindings = PhysicalExprBuilder::join(vec![l, r]);
        let post = self
            .post
            .iter()
            .map(|p| bindings.predicate(p))
            .collect::<Result<Vec<_>, _>>()?;
        let mut children = Vec::new();
        for [a, b] in groups {
            let fewer_scans = a.len() < b.len();
            let scans = a.len() + b.len();
            let scan_cost = scan_cost(&a, tests[0]) + scan_cost(&b, tests[1]);
            let (outer, n) = branch(0, a)?;
            let (inner, m) = branch(1, b)?;
            let small = match self.kind {
                JoinKind::Left => n.round() <= 1. && m.round() <= 1.,
                // With one outer tuple both methods scan each input once.
                // A loop tests every pair, while a hash probe only rechecks
                // the matching bucket. Break near ties on startup cost.
                JoinKind::Inner if scans == 2 && n <= 1. => {
                    let compare = keys.len() as f32 * 0.0025;
                    let nested = scan_cost + n * m * (0.01 + compare);
                    let hash = scan_cost + (n + m) * compare + n * 0.01
                        + m * compare * 0.5 + 0.01;
                    nested <= hash * 1.01
                }
                _ => false,
            };
            let join = if small && catalog.join_methods().nested_loop && self.projected.is_none() {
                Node::draft(OperatorKind::Join {
                    outer: Box::new(outer),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: inner,
                        output: RowLayout::new(columns.clone()),
                    })),
                    method: JoinMethod::NestedLoop { probe: None },
                    condition: JoinCondition {
                        output: if self.kind == JoinKind::Inner {
                            JoinOutput::Matches
                        } else {
                            JoinOutput::PreserveLeft { null_width: y }
                        },
                        left_nulls: None,
                        predicates: physical_expr::ExpressionGroup::predicates(self
                            .tests
                            .iter()
                            .map(|p| bindings.predicate(p))
                            .collect::<Result<Vec<_>, _>>()?),
                        lateral: false,
                        parent_width: 0,
                        on_probes: vec![],
                        reuse: InnerReuse::Scan,
                    },
                })
            } else {
                computed::chain::keyed_hash(
                    outer,
                    inner,
                    columns.clone(),
                    x,
                    keys.clone(),
                    // Prefer the original orientation when the saved hash
                    // insertions cost less than one percent of the scans.
                    if self.kind == JoinKind::Inner {
                        let work = scan_cost + (n + m) * keys.len() as f32 * 0.0025;
                        (m - n) * 0.01 > work * 0.01
                    } else {
                        n < m || n == m && fewer_scans
                    },
                    self.kind,
                )
            };
            children.push(if post.is_empty() {
                join
            } else {
                Node::draft(OperatorKind::Filter {
                    input: Box::new(join),
                    predicates: physical_expr::ExpressionGroup::predicates(post.clone()),
                })
            });
        }
        *root = if children.len() == 1 {
            children.pop().unwrap()
        } else {
            Node::draft(OperatorKind::Append { children })
        };
        spec.filter.clear();
        if self.kind == JoinKind::Inner {
            dedup_keys(spec, &self.routes);
        }
        Ok(true)
    }
}

/// Estimate disjoint intervals from the selected leaf's own histogram.
/// Merge lower and upper bounds before applying the selectivity.
fn estimate<C: PlanCatalog>(
    catalog: &C,
    table: &C::Table,
    tests: &[Predicate],
    rows: f32,
) -> Result<f32, C::Error> {
    let mut ranges = std::collections::BTreeMap::<u64, Vec<(i64, i64)>>::new();
    let mut other = vec![];
    for test in tests {
        if !matches!(test,Predicate::Compare{operator,..} if operator.operation()==Some(query::Comparison::Eq))
        {
            if let Some((expr, set)) = access::integer_intervals(test) {
                if let Some(id) = field(expr).and_then(|v| v.catalog_id()) {
                    ranges
                        .entry(id.0)
                        .and_modify(|prior| {
                            let mut intersection = vec![];
                            for &(l, h) in prior.iter() {
                                for &(a, b) in &set {
                                    if l <= b && a <= h {
                                        intersection.push((a.max(l), b.min(h)));
                                    }
                                }
                            }
                            *prior = intersection;
                        })
                        .or_insert(set);
                    continue;
                }
            }
        }
        other.push(test.clone());
    }
    let mut count = Path::filtered_rows(catalog, table, &other, rows)?;
    for (id, set) in ranges {
        count *= catalog.leaf_fraction(table, id, &set)?.unwrap_or(1. / 3.);
    }
    Ok(count.round().max(1.))
}

fn scan_cost<T>(leaves: &[(T, f32)], tests: &[Predicate]) -> f32 {
    fn operations(p: &Predicate) -> usize {
        match p {
            Predicate::Logical { operands, .. } => operands
                .iter()
                .map(|arg| match arg {
                    Expr::Predicate(child) => operations(child),
                    _ => 1,
                })
                .sum(),
            Predicate::Membership { values, .. } => values.len().div_ceil(2),
            _ => 1,
        }
    }
    let cpu = 0.01 + tests.iter().map(operations).sum::<usize>() as f32 * 0.0025;
    leaves.iter().map(|(_, rows)| 1. + rows * cpu).sum()
}
