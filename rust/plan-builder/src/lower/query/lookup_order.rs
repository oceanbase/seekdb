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

use super::{PhysicalExprBuilder, PlanCatalog, Unsupported};
use optimizer::physical_planner::join::projection::LookupOrder;
use physical_expr::InputSlot;
use physical_plan::{
    IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node,
    PhysicalPlan, Projection, ProjectionItem, ScanAccess,
};
use query::{ColumnRef, Expr, RelationIndex};
use sql_types::{ColumnDesc, RowLayout};

fn condition<T, I>(width: Option<usize>, parent_width: usize) -> JoinCondition<T, I> {
    JoinCondition {
        reuse: InnerReuse::Scan,
        on_probes: vec![],
        lateral: true,
        parent_width,
        predicates: Default::default(),
        output: width.map_or(JoinOutput::Matches, |null_width| JoinOutput::PreserveLeft {
            null_width,
        }),
        left_nulls: None,
    }
}
fn join<T, I>(
    outer: Node<T, I>,
    root: Node<T, I>,
    columns: Vec<ColumnDesc>,
    condition: JoinCondition<T, I>,
) -> Node<T, I> {
    Node::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root,
            output: RowLayout::new(columns),
        })),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }
}
fn scan<T, I>(table: T, index: I, key: IndexSearch) -> Node<T, I> {
    Node::Scan {
        table,
        access: ScanAccess::Secondary { index, key },
    }
}

pub(super) fn apply<C: PlanCatalog>(
    order: LookupOrder,
    columns: Vec<ColumnDesc>,
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
) -> Result<(), C::Error> {
    let path = order.keys;
    let branch = if path.parent.is_some() {
        let Node::Join {
            outer,
            inner: Inner::Table(_),
            ..
        } = &*root
        else {
            return Ok(());
        };
        outer.as_ref()
    } else {
        &*root
    };
    let Node::Join {
        outer,
        inner: Inner::Table(_),
        ..
    } = branch
    else {
        return Ok(());
    };
    let Node::IndexNestedLoopJoin(c) = outer.as_ref() else {
        return Ok(());
    };
    let Node::IndexNestedLoopJoin(b) = c.outer.as_ref() else {
        return Ok(());
    };
    let Node::Scan { table: a, .. } = b.outer.as_ref() else {
        return Ok(());
    };
    let ai = catalog.bind_index(a, order.first)?;
    let ci = catalog.bind_index(&c.inner.table, order.optional)?;
    let bi = catalog.bind_index(&b.inner.table, order.driver)?;
    let slot = |i: usize, id| slots[i].iter().position(|&n| n == id).ok_or(Unsupported);
    let d = slot(3, path.driver.1)?;
    let bkey = if let Some((_, parent)) = path.parent {
        let pair = [InputSlot(slots[4].len() + d), InputSlot(slot(4, parent)?)];
        IndexSearch::OuterTuple {
            slots: order.positions.iter().map(|&i| pair[i]).collect(),
            covered: false,
        }
    } else {
        IndexSearch::OuterBitmap(InputSlot(d))
    };
    let akey = InputSlot(slots[3].len() + slot(1, path.probe.1)?);
    let ckey = InputSlot(slots[3].len() + slots[1].len() + slot(0, path.optional.0)?);
    let mut residual = path.residual;
    let order = [3, 1, 0, 2];
    residual.substitute_columns(&mut |mut v, _| {
        v.relation = RelationIndex(order.iter().position(|&i| i == v.relation.0)?);
        Some(Expr::Column(ColumnRef::Column(v)))
    });
    let mut guard = condition(Some(slots[2].len()), 0);
    guard.predicates.push_predicate(
        PhysicalExprBuilder::join(order.iter().map(|&i| slots[i].as_slice()).collect())
            .predicate(&residual)?,
    );
    let mut layouts = Vec::new();
    let mut rest = columns.as_slice();
    for s in slots {
        let Some((cols, next)) = rest.split_at_checked(s.len()) else {
            return Ok(());
        };
        layouts.push(cols);
        rest = next;
    }
    let tree = std::mem::replace(root, Node::OneRow);
    let (branch, parent) = if path.parent.is_some() {
        let Node::Join {
            outer,
            inner: Inner::Table(t),
            ..
        } = tree
        else {
            unreachable!()
        };
        (*outer, Some(t))
    } else {
        (tree, None)
    };
    let Node::Join {
        outer,
        inner: Inner::Table(t),
        ..
    } = branch
    else {
        unreachable!()
    };
    let Node::IndexNestedLoopJoin(c) = *outer else {
        unreachable!()
    };
    let Node::IndexNestedLoopJoin(b) = *c.outer else {
        unreachable!()
    };
    let Node::Scan { table: a, .. } = *b.outer else {
        unreachable!()
    };
    let param = parent.as_ref().map_or(0, |_| slots[4].len());
    let mut tree = join(
        super::outer_node(Inner::Table(t)),
        scan(b.inner.table, bi, bkey),
        layouts[1].to_vec(),
        condition(None, param),
    );
    tree = join(
        tree,
        scan(
            a,
            ai,
            IndexSearch::Outer {
                slot: akey,
                position: 0,
                covered: false,
            },
        ),
        layouts[0].to_vec(),
        condition(None, 0),
    );
    tree = join(
        tree,
        scan(
            c.inner.table,
            ci,
            IndexSearch::Outer {
                slot: ckey,
                position: 0,
                covered: path.covered,
            },
        ),
        layouts[2].to_vec(),
        guard,
    );
    if let Some(t) = parent {
        let cols = order
            .iter()
            .flat_map(|&i| layouts[i].iter().cloned())
            .collect::<Vec<_>>();
        let width = cols.len();
        tree = join(
            super::outer_node(Inner::Table(t)),
            tree,
            cols,
            condition(Some(width), 0),
        );
    }
    let mut offsets = [0; 5];
    let mut at = param;
    for i in order {
        offsets[i] = at;
        at += slots[i].len()
    }
    let items = slots
        .iter()
        .enumerate()
        .flat_map(|(i, s)| offsets[i]..offsets[i] + s.len())
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    *root = Node::Projection {
        input: Box::new(tree),
        expressions: Projection::from_items(items, 0),
    };
    Ok(())
}
