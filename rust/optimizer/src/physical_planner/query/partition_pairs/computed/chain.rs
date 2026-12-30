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

//! Attach an expression-partitioned third table to a column-key join.
//! For (A LEFT B) RIGHT C the preserved input is C. Join it to A
//! first and only look up B with a surviving A key.
use physical_plan::OperatorKind;
use super::*;
use physical_plan::{IndexNestedLoopJoin, IndexProbe};

pub(in super::super::super) mod group;

pub(in super::super::super) struct Request {
    kind: JoinKind,
    ids: [u64; 2],
    keys: [Expr; 2],
    link: Predicate,
    filters: Vec<Predicate>,
    pub(in super::super::super) columns: Vec<ColumnDesc>,
}

fn table<T, I>(mut node: &Node<T, I>) -> Option<&T> {
    while let Node { kind: OperatorKind::Filter { input, .. }, .. } = node {
        node = input
    }
    shape::full_scan(node)
}

pub(in super::super) fn split<T, I>(mut node: &Node<T, I>) -> Option<(&Node<T, I>, &T)> {
    while let Node { kind: OperatorKind::Filter { input, .. }, .. } = node {
        node = input
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(t),
        condition,
        ..
    }, .. } = node
    else {
        return None;
    };
    if condition.lateral || condition.parent_width != 0 || !condition.on_probes.is_empty() {
        return None;
    }
    Some((outer, t))
}

pub(in super::super) fn filtered<T, I>(table: T, tests: &[Arc<PhysicalExpr>]) -> Node<T, I> {
    let n = outer_node(Inner::Table(table));
    if tests.is_empty() {
        n
    } else {
        Node::draft(OperatorKind::Filter {
            input: Box::new(n),
            predicates: physical_expr::ExpressionGroup::predicates(tests.to_vec()),
        })
    }
}

fn condition<T, I>(output: JoinOutput, left_nulls: Option<usize>) -> JoinCondition<T, I> {
    JoinCondition {
        output,
        left_nulls,
        lateral: false,
        parent_width: 0,
        on_probes: vec![],
        predicates: Default::default(),
        reuse: InnerReuse::Scan,
    }
}

pub(in super::super) fn hash<T, I>(
    left: Node<T, I>,
    right: Node<T, I>,
    columns: Vec<ColumnDesc>,
    width: usize,
    keys: (InputSlot, InputSlot),
    build_left: bool,
    kind: JoinKind,
) -> Node<T, I> {
    keyed_hash(left,right,columns,width,vec![keys],build_left,kind)
}

pub(in super::super) fn keyed_hash<T, I>(
    left: Node<T, I>,
    right: Node<T, I>,
    columns: Vec<ColumnDesc>,
    width: usize,
    keys: Vec<(InputSlot, InputSlot)>,
    build_left: bool,
    kind: JoinKind,
) -> Node<T, I> {
    let n = columns.len();
    let output = if matches!(kind, JoinKind::Left | JoinKind::Full) {
        JoinOutput::PreserveLeft { null_width: n }
    } else {
        JoinOutput::Matches
    };
    Node::draft(OperatorKind::Join {
        outer: Box::new(left),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: right,
            output: RowLayout::new(columns),
        })),
        condition: condition(output, matches!(kind, JoinKind::Right | JoinKind::Full).then_some(width)),
        method: JoinMethod::HashPairs {
            keys,
            widths: (width, n),
            build_left,
        },
    })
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
        let LogicalPlan::Join {
            left: a,
            right: b,
            kind: first,
            conditions: ab,
            on_probes: inner_probes,
            lock: None,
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
        for (where_clause, tests) in [(false, ab), (false, conditions), (true, &spec.filter)] {
            for p in tests {
                if let Some(i) = product::local_filter(p) {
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
            columns: vec![],
        })
    }

    pub(in super::super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<(), C::Error> {
        let [l, r, t] = slots else { return Ok(()) };
        let (x, y, z) = (l.len(), r.len(), t.len());
        if self.columns.len() != x + y + z {
            return Ok(());
        }
        let Some((pair, third)) = split(root) else {
            return Ok(());
        };
        let Some((first, second)) = split(pair) else {
            return Ok(());
        };
        let Some(first) = table(first) else {
            return Ok(());
        };
        let [a, b] = self.ids;
        let (Some(i), Some(j)) = (
            l.iter().position(|c| *c == a),
            r.iter().position(|c| *c == b),
        ) else {
            return Ok(());
        };
        let (i, j) = (InputSlot(i), InputSlot(j));
        let [left_key, right_key] = &self.keys;
        let extra = catalog.expression_partitions([first, third], &[[left_key, right_key]])?;
        if extra.is_empty() {
            return Ok(());
        }
        let pairs = catalog.aligned_partitions([first, second], self.ids, i64::MIN..=i64::MAX)?;
        if pairs.len() != extra.len() {
            return Ok(());
        }
        let right = self.kind == JoinKind::Right;
        let merging = !catalog.join_methods().hash;
        if merging && !right {
            return Ok(());
        }
        let mut spaces = vec![&[][..]; 3];
        let selected = if right { 2 } else { 0 };
        spaces[selected] = &slots[selected];
        let mut bindings = PhysicalExprBuilder::join(spaces);
        let tests = self
            .filters
            .iter()
            .map(|p| bindings.predicate(p))
            .collect::<Result<Vec<_>, _>>()?;
        let check = PhysicalExprBuilder::join(vec![l, r, t]).predicate(&self.link)?;
        let computed = PhysicalExprBuilder::join(vec![t]).expression(right_key)?;
        let mut computed_layout = self.columns[x + y..].to_vec();
        computed_layout.push(ColumnDesc::new(computed.result_type().clone(), true));
        let probes = catalog.join_methods().nested_loop && catalog.index_scans_enabled();
        let mut children = Vec::new();
        for ([(left, n), (middle, m)], [_, (last, p)]) in pairs.into_iter().zip(extra) {
            if merging {
                children.push(merge::preserved(
                    [left, middle, last],
                    [
                        &self.columns[..x],
                        &self.columns[x..x + y],
                        &computed_layout,
                    ],
                    [i, j, InputSlot(z)],
                    &computed,
                    &tests,
                ));
                continue;
            }
            if right {
                if !probes {
                    return Ok(());
                }
                let Some(index) = catalog.leaf_key(&middle, b)?.1 else {
                    return Ok(());
                };
                let p = Path::filtered_rows(catalog, &last, &self.filters, p)?;
                let local = hash(
                    filtered(left, &[]),
                    keyed(last, z, &computed, &tests),
                    computed_layout.clone(),
                    x,
                    (i, InputSlot(z)),
                    n < p,
                    JoinKind::Right,
                );
                let join = Node::draft(OperatorKind::IndexNestedLoopJoin(IndexNestedLoopJoin {
                    outer: Box::new(local),
                    inner: IndexProbe {
                        table: middle,
                        index,
                    },
                    outer_slot: i,
                    suffix: None,
                    condition: condition(JoinOutput::PreserveLeft { null_width: y }, None),
                }));
                let start = x + z + 1;
                let items = (0..x)
                    .chain(start..start + y)
                    .chain(x..x + z)
                    .map(|k| Item::Forward(InputSlot(k)))
                    .collect();
                children.push(Node::draft(OperatorKind::Projection {
                    input: Box::new(join),
                    expressions: Projection::from_items(items, 0),
                }));
                continue;
            }
            let n = Path::filtered_rows(catalog, &left, &self.filters, n)?;
            let prefix = hash(
                filtered(left, &tests),
                filtered(middle, &[]),
                self.columns[x..x + y].to_vec(),
                x,
                (i, j),
                n < m,
                self.kind,
            );
            if probes && self.kind == JoinKind::Inner && n < p {
                if let Some((index, 0)) = catalog.parameter_index(&last, right_key)? {
                    let mut on = condition(JoinOutput::Matches, None);
                    on.predicates.push_predicate(check.clone());
                    children.push(Node::draft(OperatorKind::IndexNestedLoopJoin(IndexNestedLoopJoin {
                        outer: Box::new(prefix),
                        inner: IndexProbe { table: last, index },
                        outer_slot: InputSlot(x + j.0),
                        suffix: None,
                        condition: on,
                    })));
                    continue;
                }
            }
            let hash = hash(
                prefix,
                keyed(last, z, &computed, &[]),
                computed_layout.clone(),
                x + y,
                (i, InputSlot(z)),
                n < p,
                self.kind,
            );
            children.push(Node::draft(OperatorKind::Projection {
                input: Box::new(hash),
                expressions: Projection::Prefix(x + y + z),
            }));
        }
        *root = Node::draft(OperatorKind::Append { children });
        spec.filter.clear();
        if self.kind == JoinKind::Inner && !spec.distinct && spec.group_keys.is_empty() {
            super::super::dedup_keys(spec, &[self.ids]);
        }
        Ok(())
    }
}
