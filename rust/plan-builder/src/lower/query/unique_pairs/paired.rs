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

//! Intersect two independently qualified key sets. Drive the first
//! membership from distinct witnesses, then probe the second with a
//! semi join. Do not merge the two EXISTS scopes or their candidate rows.
use super::super::lateral_join;
use super::*;
use optimizer::physical_planner::join::projection::branches;
use query::Comparison;
use values::ScalarValue;

struct Arm {
    candidate_slot: usize,
    value: i64,
    witness_slot: usize,
    key: ColumnDesc,
}
pub(in super::super) struct Request {
    arms: [Arm; 2],
    driver: u64,
    candidates: [sql_types::Oid; 2],
    bitmap: sql_types::Oid,
    pair: sql_types::Oid,
    pub(in super::super) columns: Vec<ColumnDesc>,
}

pub(in super::super) fn bind<C: PlanCatalog>(
    catalog: &C,
    node: &LogicalOperator<'_>,
    path: branches::Qualified,
) -> Result<Request, C::Error> {
    let [first, second] = branches::sources(node).ok_or(Unsupported)?;
    let bind = |[candidate, witness]: [&optimizer::ScanBinding<'_>; 2], arm: branches::Arm| {
        Some(Arm {
            candidate_slot: catalog.scan_slot(candidate, arm.candidate)?,
            witness_slot: catalog.scan_slot(witness, arm.witness)?,
            key: arm.key,
            value: arm.value,
        })
    };
    let [a, b] = path.arms;
    Ok(Request {
        arms: [
            bind(first, a).ok_or(Unsupported)?,
            bind(second, b).ok_or(Unsupported)?,
        ],
        driver: path.driver,
        candidates: path.candidates,
        bitmap: path.bitmap,
        pair: path.pair,
        columns: vec![],
    })
}

struct Inputs<'a, T, I> {
    key: &'a mut Node<T, I>,
    witness: &'a mut Node<T, I>,
    product: &'a mut Inner<T, I>,
}

fn inputs<T, I>(branch: &mut Inner<T, I>) -> Option<Inputs<'_, T, I>> {
    let Inner::Query(q) = branch else { return None };
    let Node::Projection { input, .. } = &mut q.root else {
        return None;
    };
    let Node::Filter { input, .. } = &mut **input else {
        return None;
    };
    let Node::ScalarApply { outer, probes } = &mut **input else {
        return None;
    };
    let [probe] = probes.as_mut_slice() else {
        return None;
    };
    let Node::Projection { input, .. } = &mut probe.input else {
        return None;
    };
    let Node::Filter { input, .. } = &mut **input else {
        return None;
    };
    let Node::BindOuter { input } = &mut **input else {
        return None;
    };
    let Node::Join {
        outer: witness,
        inner: product @ Inner::Table(_),
        method: JoinMethod::NestedLoop { probe: None },
        ..
    } = &mut **input
    else {
        return None;
    };
    if super::super::shape::full_scan(outer).is_none()
        || super::super::shape::full_scan(witness).is_none()
    {
        return None;
    }
    Some(Inputs {
        key: outer,
        witness,
        product,
    })
}

fn scan_index<T, I>(node: Node<T, I>, index: I, key: IndexSearch) -> Node<T, I> {
    let Node::Scan { table, .. } = node else {
        unreachable!()
    };
    Node::Scan {
        table,
        access: ScanAccess::Secondary { index, key },
    }
}
fn nested<T, I>(
    outer: Node<T, I>,
    inner: Inner<T, I>,
    condition: JoinCondition<T, I>,
) -> Node<T, I> {
    Node::Join {
        outer: Box::new(outer),
        inner,
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }
}
fn take<T, I>(node: &mut Node<T, I>) -> Node<T, I> {
    std::mem::replace(node, Node::OneRow)
}
fn product<T, I>(source: &mut Inner<T, I>) -> Node<T, I> {
    super::super::outer_node(std::mem::replace(source, query(Node::OneRow, vec![])))
}
fn lookup<T, I>(source: &mut Node<T, I>, index: I, arm: &Arm, slot: usize) -> Inner<T, I> {
    let scan = scan_index(
        take(source),
        index,
        IndexSearch::Outer {
            slot: InputSlot(slot),
            position: 0,
            covered: true,
        },
    );
    query(project(scan, [arm.candidate_slot]), vec![arm.key.clone()])
}

impl Request {
    pub(in super::super) fn apply<C: PlanCatalog>(
        mut self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
    ) -> Result<(), C::Error> {
        let [driver, first, second] = slots else {
            return Ok(());
        };
        let width = driver.len();
        let driver = driver
            .iter()
            .position(|id| *id == self.driver)
            .ok_or(Unsupported)?;
        if first.len() != 1 || second.len() != 1 || self.columns.len() != width + 2 {
            return Ok(());
        }
        let Node::Join {
            outer,
            inner: second,
            condition: last,
            method: JoinMethod::NestedLoop { probe: None },
        } = root
        else {
            return Ok(());
        };
        let Node::Join {
            outer: base,
            inner: first,
            condition: prior,
            method: JoinMethod::NestedLoop { probe: None },
        } = &mut **outer
        else {
            return Ok(());
        };
        let ([x], [y]) = (prior.predicates.as_slice(), last.predicates.as_slice()) else {
            return Ok(());
        };
        if super::super::shape::full_scan(base).is_none() {
            return Ok(());
        }
        let (Some(l), Some(r)) = (inputs(first), inputs(second)) else {
            return Ok(());
        };
        let [a, b] = self.arms;
        let (
            Node::Scan { table: ak, .. },
            Node::Scan { table: aw, .. },
            Node::Scan { table: bk, .. },
            Node::Scan { table: bw, .. },
        ) = (&*l.key, &*l.witness, &*r.key, &*r.witness)
        else {
            return Ok(());
        };
        let ka = catalog.bind_index(ak, self.candidates[0])?;
        let kb = catalog.bind_index(bk, self.candidates[1])?;
        let bitmap = catalog.bind_index(aw, self.bitmap)?;
        let pair = catalog.bind_index(bw, self.pair)?;
        // The candidate from the second arm is checked first. Neither
        // candidate is uniqueified, so duplicate candidate rows survive.
        let Some(recheck) = lateral_join::remap(x, &|i| {
            if i == width {
                Some(3)
            } else {
                (i == driver).then_some(0)
            }
        }) else {
            return Ok(());
        };
        let Some(test) = lateral_join::remap(y, &|i| {
            if i == width + 1 {
                Some(0)
            } else {
                (i == driver).then_some(i + 4)
            }
        }) else {
            return Ok(());
        };
        let w = scan_index(
            take(l.witness),
            bitmap,
            IndexSearch::Tuple(TupleSearch {
                heap: None,
                comparison: Comparison::Eq,
                bound: vec![ScalarValue::bigint(a.value)],
                bitmap: true,
            }),
        );
        let w = query(project(w, [a.witness_slot]), vec![a.key.clone()]);
        let cross = nested(
            project(product(l.product), []),
            w,
            condition(InnerReuse::Materialize, false),
        );
        let groups = Node::Aggregate {
            input: Box::new(cross),
            input_layout: Arc::new(RowLayout::new(vec![a.key.clone()])),
            hashed: true,
            sets: vec![],
            keys: vec![key(InputSlot(0))],
            expressions: vec![AggregateExpr::GroupKey(InputSlot(0))],
        };
        let matched = nested(
            groups,
            lookup(r.key, kb, &b, 0),
            condition(InnerReuse::Scan, true),
        );
        // The second witness can have a different fixed prefix.
        let matched = Node::Projection {
            input: Box::new(matched),
            expressions: Projection::from_items(
                vec![
                    ProjectionItem::Forward(InputSlot(0)),
                    ProjectionItem::Forward(InputSlot(1)),
                    ProjectionItem::Constant(ScalarValue::bigint(b.value)),
                ],
                0,
            ),
        };
        let pair = scan_index(
            take(r.witness),
            pair,
            IndexSearch::OuterTuple {
                slots: vec![InputSlot(2), InputSlot(0)],
                covered: true,
            },
        );
        let guard = nested(
            pair,
            std::mem::replace(r.product, query(Node::OneRow, vec![])),
            condition(InnerReuse::Scan, false),
        );
        let mut semi = condition(InnerReuse::Scan, true);
        semi.output = JoinOutput::Semi;
        let checked = nested(matched, query(project(guard, []), vec![]), semi);
        let mut check = condition(InnerReuse::Scan, true);
        check.predicates.push_predicate(recheck);
        let both = nested(checked, lookup(l.key, ka, &a, 1), check);
        let mut final_join = condition(InnerReuse::Scan, false);
        final_join.predicates.push_predicate(test);
        self.columns.truncate(width);
        let joined = nested(both, query(take(base), self.columns), final_join);
        *root = project(joined, (4..4 + width).chain([3, 1]));
        Ok(())
    }
}
