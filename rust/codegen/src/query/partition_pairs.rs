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

//! Use a separate join for each aligned pair of range partitions.
use super::{access, outer_node, product, LogicalPlan, Lowering, PlanCatalog, ProjectionSpec};
use executor::plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, PhysicalNode as Node, PhysicalPlan,
};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use scalar::InputSlot;
use sql_types::{ColumnDesc, RowLayout};

pub(super) struct Path {
    pub(super) columns: Vec<ColumnDesc>,
    equalities: Vec<[u64; 2]>,
    local: [Vec<Predicate>; 2],
    kind: JoinKind,
}

impl Path {
    pub(super) fn request(node: &LogicalPlan<'_>, spec: &ProjectionSpec<'_>) -> Option<Self> {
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
        {
            return None;
        }
        for (i, scan) in [left, right].iter().enumerate() {
            let LogicalPlan::Scan {
                table,
                relation,
                lock: None,
            } = scan.as_ref()
            else {
                return None;
            };
            if relation.0 != i
                || table.index_hints.is_some()
                || table.sampling.is_some()
                || table.snapshot.is_some()
                || table.partitions.is_some()
            {
                return None;
            }
        }
        let mut local = [vec![], vec![]];
        let mut equalities = Vec::new();
        for (where_clause, list) in [(false, conditions), (true, &spec.filter)] {
            for p in list {
                if let Some(i) = product::local_filter(p) {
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
        // Equalities sharing a left key imply a local equality on the
        // right. Only matched rows have this property for outer joins.
        if equalities.len() > 1 {
            if *kind != JoinKind::Inner || equalities.iter().any(|pair| pair[0] != key[0]) {
                return None;
            }
            let mut tests = conditions
                .iter()
                .chain(&spec.filter)
                .filter(|p| product::local_filter(p).is_none());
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
            columns: vec![],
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
            if let Some(executor::plan::IndexSearch::SignedRange { lower, upper }) =
                access::index_search_key(&keys, id, true)
            {
                lo = lo.max(lower);
                hi = hi.min(upper);
            }
        }
        lo..=hi
    }

    pub(super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<(), C::Error> {
        let [l, r] = slots else { return Ok(()) };
        if self.columns.len() != l.len() + r.len() {
            return Ok(());
        }
        let Node::Join {
            outer,
            inner: Inner::Table(right),
            condition,
            ..
        } = &*root
        else {
            return Ok(());
        };
        if condition.lateral
            || !condition.on_probes.is_empty()
            || matches!(condition.output, JoinOutput::Semi | JoinOutput::Anti)
        {
            return Ok(());
        }
        let mut scan = outer.as_ref();
        while let Node::Filter { input, .. } = scan {
            scan = input
        }
        let Node::Scan { table: left, .. } = scan else {
            return Ok(());
        };
        let mut leaves = Vec::new();
        for pair in &self.equalities {
            leaves = catalog.aligned_partitions([left, right], *pair, self.interval(*pair))?;
            if !leaves.is_empty() {
                break;
            }
        }
        if leaves.is_empty() {
            return Ok(());
        }
        let [a, b] = self.equalities[0];
        let (Some(x), Some(y)) = (
            l.iter().position(|id| *id == a),
            r.iter().position(|id| *id == b),
        ) else {
            return Ok(());
        };
        let mut predicates = [vec![], vec![]];
        for (i, tests) in self.local.iter().enumerate() {
            let mut spaces = vec![&[][..]; 2];
            spaces[i] = &slots[i];
            let mut lower = Lowering::join(spaces);
            for p in tests {
                predicates[i].push(lower.predicate(p)?)
            }
        }
        let scan = |i: usize, table| {
            let node = outer_node(Inner::Table(table));
            if predicates[i].is_empty() {
                node
            } else {
                Node::Filter {
                    input: Box::new(node),
                    predicates: predicates[i].clone(),
                }
            }
        };
        let mut children = Vec::new();
        for [(left, n), (right, m)] in leaves {
            let size = |rows: f32, i: usize| {
                self.local[i].iter().fold(rows, |n, p| {
                    let equality = matches!(p, Predicate::Compare { operator, .. }
                        if operator.operation() == Some(query::Comparison::Eq));
                    let divisor = if equality { 200. } else { 3. };
                    (n / divisor).max(1.)
                })
            };
            let build_left = size(n, 0) < size(m, 1);
            children.push(Node::Join {
                outer: Box::new(scan(0, left)),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root: scan(1, right),
                    output: RowLayout::new(self.columns[l.len()..].to_vec()),
                })),
                method: JoinMethod::HashPairs {
                    keys: vec![(InputSlot(x), InputSlot(y))],
                    build_left,
                    widths: (l.len(), r.len()),
                },
                condition: JoinCondition {
                    reuse: InnerReuse::Scan,
                    on_probes: vec![],
                    lateral: false,
                    parent_width: 0,
                    predicates: vec![],
                    output: condition.output,
                    left_nulls: condition.left_nulls,
                },
            });
        }
        *root = if children.len() == 1 {
            children.remove(0)
        } else {
            Node::Append { children }
        };
        spec.filter.clear();
        if self.kind == JoinKind::Inner && !spec.distinct && spec.group_keys.is_empty() {
            let mut seen = false;
            spec.order.retain(|term| {
                let expr = match &term.expression {
                    Expr::OutputRef { index, .. } => {
                        spec.projection.get(index.0).map(|t| &t.expression)
                    }
                    e => Some(e),
                };
                if let Some(Expr::Column(ColumnRef::Column(v))) = expr {
                    if v.catalog_id().is_some_and(|id| {
                        self.equalities
                            .iter()
                            .any(|pair| pair.get(v.relation.0) == Some(&id.0))
                    }) {
                        return !std::mem::replace(&mut seen, true);
                    }
                }
                true
            });
        }
        Ok(())
    }
}
