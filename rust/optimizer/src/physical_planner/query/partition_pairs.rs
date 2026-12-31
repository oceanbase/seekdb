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
use physical_plan::OperatorKind;
use super::{
    access, outer_node, product, shape, LogicalPlan, PhysicalExprBuilder, PlanCatalog, ProjectionSpec,
};
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan,
};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use physical_expr::InputSlot;
use sql_types::{ColumnDesc, RowLayout};

pub(super) mod projected;
pub(super) mod fractional;
pub(super) mod global;
pub(super) mod membership;
pub(super) mod grouped;
pub(super) mod eager;
pub(super) mod full_chain;
pub(super) mod record;
pub(super) mod probe;
pub(super) mod nested;
pub(super) mod ordered_key;
pub(super) mod external;
pub(super) mod computed;

fn whole_row(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Call {
            function: query::Function::WholeRow(..),
            ..
        }
    ) || e.any_child(whole_row)
}

struct Link {
    source: usize,
    keys: [u64; 2],
}

fn plain_scan(scan: &LogicalPlan<'_>) -> Option<usize> {
    let LogicalPlan::Scan {
        table,
        relation,
        lock: None,
    } = scan
    else {
        return None;
    };
    (table.index_hints.is_none()
        && table.sampling.is_none()
        && table.snapshot.is_none()
        && table.partitions.is_none())
    .then_some(relation.0)
}

pub(super) struct Path {
    chain: Vec<Link>,
    pub(super) columns: Vec<ColumnDesc>,
    equalities: Vec<[u64; 2]>,
    local: [Vec<Predicate>; 2],
    kind: JoinKind,
}

impl Path {
    pub(super) fn request(node: &LogicalPlan<'_>, spec: &ProjectionSpec<'_>) -> Option<Self> {
        let mut node = node;
        let mut chain = Vec::new();
        while let LogicalPlan::Join {
            left,
            right,
            kind: JoinKind::Left,
            conditions,
            on_probes,
            lock: None,
        } = node
        {
            if !matches!(left.as_ref(), LogicalPlan::Join { .. }) {
                break;
            }
            if !on_probes.is_empty() || !spec.filter.is_empty() {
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
        if plain_scan(left)? != 0 || plain_scan(right)? != 1 {
            return None;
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
            if let Some(physical_plan::IndexSearch::SignedRange { lower, upper }) =
                access::index_search_key(&keys, id, true)
            {
                lo = lo.max(lower);
                hi = hi.min(upper);
            }
        }
        lo..=hi
    }

    fn filtered_rows<C: PlanCatalog>(
        catalog: &C,
        table: &C::Table,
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
                        Some(id) => catalog.leaf_key(table, id.0)?.0.unwrap_or(200.),
                        None => 200.,
                    }
                }
                _ => 3.,
            };
            rows = (rows / divisor.max(1.)).max(1.);
        }
        Ok(rows)
    }

    pub(super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<(), C::Error> {
        let [l, r, tails @ ..] = slots else {
            return Ok(());
        };
        if tails.len() != self.chain.len()
            || self.columns.len() != slots.iter().map(Vec::len).sum::<usize>()
        {
            return Ok(());
        }
        // Walk the physical spine without changing it. If even one edge
        // cannot be paired, the original complete join remains executable.
        let mut prefix = &*root;
        let mut extensions = Vec::new();
        for _ in &self.chain {
            let Node { kind: OperatorKind::Join {
                outer,
                inner: Inner::Table(table),
                condition,
                ..
            }, .. } = prefix
            else {
                return Ok(());
            };
            if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
                || condition.lateral
                || condition.left_nulls.is_some()
                || !condition.on_probes.is_empty()
            {
                return Ok(());
            }
            extensions.push(table);
            prefix = outer;
        }
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Table(right),
            condition,
            ..
        }, .. } = prefix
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
        while let Node { kind: OperatorKind::Filter { input, .. }, .. } = scan {
            scan = input
        }
        let Node { kind: OperatorKind::Scan { table: left, .. }, .. } = scan else {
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
            let mut bindings = PhysicalExprBuilder::join(spaces);
            for p in tests {
                predicates[i].push(bindings.predicate(p)?)
            }
        }
        let scan = |i: usize, table| {
            let node = outer_node(Inner::Table(table));
            if predicates[i].is_empty() {
                node
            } else {
                Node::draft(OperatorKind::Filter {
                    input: Box::new(node),
                    predicates: physical_expr::ExpressionGroup::predicates(predicates[i].clone()),
                })
            }
        };
        let hash = |outer, inner, build_left| Node::draft(OperatorKind::Join {
            outer: Box::new(outer),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: inner,
                output: RowLayout::new(self.columns[l.len()..l.len() + r.len()].to_vec()),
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
                predicates: Default::default(),
                output: condition.output,
                left_nulls: condition.left_nulls,
            },
        });
        // A whole-row reference must retain the parent's record layout
        // and NULL extension. Join the two complete append inputs.
        let parent_join = self.chain.is_empty()
            && leaves.len() > 1
            && spec.projection.iter().any(|t| whole_row(&t.expression));
        let mut left_children = Vec::new();
        let mut right_children = Vec::new();
        let mut sizes = [0.; 2];
        let mut children = Vec::new();
        for [(left, n), (right, m)] in leaves {
            let n = Self::filtered_rows(catalog, &left, &self.local[0], n)?;
            let m = Self::filtered_rows(catalog, &right, &self.local[1], m)?;
            let build_left = if !parent_join && self.chain.is_empty() && !spec.group_keys.is_empty()
                && self.local.iter().all(Vec::is_empty) && self.equalities.len()==1 {
                grouped::local::build_left(catalog,[&left,&right],[a,b],[n,m])?
            } else { n < m };
            // A single expected preserved row can probe the other leaf
            // without first reading and hashing it in full.
            if !parent_join
                && self.chain.is_empty()
                && catalog.join_methods().nested_loop
                && catalog.index_scans_enabled()
            {
                let reverse = self.kind == JoinKind::Right;
                let driver = usize::from(reverse);
                if matches!(self.kind, JoinKind::Left | JoinKind::Right)
                    && [n, m][driver].round() == 1.
                    && [n, m][1 - driver] > 1.
                    && predicates[1 - driver].is_empty()
                {
                    let index = if reverse {
                        catalog.leaf_key(&left, a)?.1
                    } else {
                        catalog.leaf_key(&right, b)?.1
                    };
                    if let Some(index) = index {
                        let (outer, table, slot, width) = if reverse {
                            (scan(1, right), left, y, l.len())
                        } else {
                            (scan(0, left), right, x, r.len())
                        };
                        children.push(probe(
                            outer,
                            table,
                            index,
                            slot,
                            width,
                            reverse.then_some(r.len()),
                        ));
                        continue;
                    }
                }
            }
            if parent_join {
                left_children.push(scan(0, left));
                right_children.push(scan(1, right));
                sizes[0] += n;
                sizes[1] += m;
            } else {
                children.push(hash(scan(0, left), scan(1, right), build_left));
            }
        }
        if parent_join {
            children.push(hash(
                Node::draft(OperatorKind::Append {
                    children: left_children,
                }),
                Node::draft(OperatorKind::Append {
                    children: right_children,
                }),
                sizes[0] < sizes[1],
            ));
        }
        // Each added relation must partition on the strict equality
        // with a previous input. Keep the actual source slot: replacing
        // a nullable key by an earlier preserved key would invent matches.
        let mut tables = vec![left, right];
        let mut width = l.len() + r.len();
        for ((link, table), right_slots) in self
            .chain
            .iter()
            .zip(extensions.into_iter().rev())
            .zip(tails)
        {
            let pairs = catalog.aligned_partitions(
                [tables[link.source], table],
                link.keys,
                i64::MIN..=i64::MAX,
            )?;
            if pairs.len() != children.len() {
                return Ok(());
            }
            let (Some(a), Some(b)) = (
                slots[link.source].iter().position(|k| *k == link.keys[0]),
                right_slots.iter().position(|k| *k == link.keys[1]),
            ) else {
                return Ok(());
            };
            let probe = slots[..link.source].iter().map(Vec::len).sum::<usize>() + a;
            let n = right_slots.len();
            children = children
                .into_iter()
                .zip(pairs)
                .map(|(outer, [_, (inner, _)])| Node::draft(OperatorKind::Join {
                    outer: Box::new(outer),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: outer_node(Inner::Table(inner)),
                        output: RowLayout::new(self.columns[width..width + n].to_vec()),
                    })),
                    method: JoinMethod::HashPairs {
                        keys: vec![(InputSlot(probe), InputSlot(b))],
                        build_left: false,
                        widths: (width, n),
                    },
                    condition: JoinCondition {
                        reuse: InnerReuse::Scan,
                        on_probes: vec![],
                        lateral: false,
                        parent_width: 0,
                        predicates: Default::default(),
                        output: JoinOutput::PreserveLeft { null_width: n },
                        left_nulls: None,
                    },
                }))
                .collect();
            tables.push(table);
            width += n;
        }
        *root = if children.len() == 1 {
            children.remove(0)
        } else {
            Node::draft(OperatorKind::Append { children })
        };
        spec.filter.clear();
        if self.kind == JoinKind::Inner && !spec.distinct && spec.group_keys.is_empty() {
            dedup_keys(spec, &self.equalities);
        }
        Ok(())
    }
}

fn dedup_keys(spec: &mut ProjectionSpec<'_>, equalities: &[[u64; 2]]) {
    dedup_join_order(spec, equalities, 1);
}

fn dedup_join_order(spec: &mut ProjectionSpec<'_>, equalities: &[[u64; 2]], right: usize) {
    // Equalities hold for matched input rows. A grouping set can
    // replace just one of the equal keys with NULL before ORDER BY.
    if spec.distinct || !spec.group_sets.is_empty() {
        return;
    }
    for &[lhs, rhs] in equalities {
        let mut seen = false;
        spec.order.retain(|term| {
            let expr = match &term.expression {
                Expr::OutputRef { index, .. } => spec.projection.get(index.0).map(|t| &t.expression),
                e => Some(e),
            };
            if let Some(Expr::Column(ColumnRef::Column(v))) = expr {
                if v.catalog_id().is_some_and(|id| {
                    (v.relation.0 == 0 && id.0 == lhs) || (v.relation.0 == right && id.0 == rhs)
                }) {
                    return !std::mem::replace(&mut seen, true);
                }
            }
            true
        });
    }
}

fn probe<T, I>(
    outer: Node<T, I>,
    table: T,
    index: I,
    key: usize,
    width: usize,
    reverse: Option<usize>,
) -> Node<T, I> {
    use physical_plan::{IndexNestedLoopJoin, IndexProbe, Projection, ProjectionItem};
    let join = Node::draft(OperatorKind::IndexNestedLoopJoin(IndexNestedLoopJoin {
        inner: IndexProbe { table, index },
        outer: Box::new(outer),
        outer_slot: InputSlot(key),
        suffix: None,
        condition: JoinCondition {
            reuse: InnerReuse::Scan,
            on_probes: vec![],
            lateral: false,
            parent_width: 0,
            predicates: Default::default(),
            output: JoinOutput::PreserveLeft { null_width: width },
            left_nulls: None,
        },
    }));
    let Some(offset) = reverse else { return join };
    let items = (offset..offset + width)
        .chain(0..offset)
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    Node::draft(OperatorKind::Projection {
        input: Box::new(join),
        expressions: Projection::from_items(items, 0),
    })
}

/// Balance presorted partition streams so execution stack usage grows logarithmically.
pub(super) fn merge<T, I>(mut children: Vec<Node<T, I>>, sort: physical_plan::SortKey, layout: &std::sync::Arc<RowLayout>) -> Node<T, I> {
    while children.len() > 1 {
        let mut iter = children.into_iter();
        children = vec![];
        while let Some(a) = iter.next() {
            children.push(match iter.next() {
                None => a,
                Some(b) => Node::draft(OperatorKind::MergeAppend {
                    children: Box::new([a, b]),
                    keys: vec![sort],
                    input_layout: layout.clone(),
                }),
            })
        }
    }
    children.pop().unwrap()
}
