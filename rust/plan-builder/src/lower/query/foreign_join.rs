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

use super::lateral_join;
use optimizer::physical_planner::join::projection::ForeignJoin;
use physical_expr::InputSlot;
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan,
    PrimaryKeySelection, PrimaryScan, ScanAccess,
};
use sql_types::{ColumnDesc, RowLayout};

fn hash<T, I>(
    left: Node<T, I>,
    right: Inner<T, I>,
    keys: Vec<(InputSlot, InputSlot)>,
    widths: (usize, usize),
) -> Node<T, I> {
    Node::Join {
        outer: Box::new(left),
        inner: right,
        method: JoinMethod::HashPairs {
            keys,
            widths,
            build_left: true,
        },
        condition: JoinCondition {
            reuse: InnerReuse::Scan,
            lateral: false,
            parent_width: 0,
            on_probes: vec![],
            predicates: Default::default(),
            output: JoinOutput::Matches,
            left_nulls: None,
        },
    }
}

pub(super) fn apply<T, I>(
    path: ForeignJoin,
    mut columns: Vec<ColumnDesc>,
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
) -> Option<()> {
    let [a, b, c] = slots else { return None };
    let slot = |s: &[u64], x| s.iter().position(|&id| id == x).map(InputSlot);
    let Node::IndexNestedLoopJoin(last) = root else {
        return None;
    };
    let Node::IndexNestedLoopJoin(first) = &*last.outer else {
        return None;
    };
    if first.suffix.is_some()
        || last.suffix.is_some()
        || columns.len() != a.len() + b.len() + c.len()
    {
        return None;
    }
    let Node::Filter { predicates, .. } = &*first.outer else {
        return None;
    };
    let [test] = predicates.as_slice() else {
        return None;
    };
    let (x, y) = (slot(a, path.fixed.0)?, slot(b, path.fixed.1)?);
    let bound = lateral_join::remap(test, &|i| (i == x.0).then_some(y.0))?;
    let keys = path
        .keys
        .iter()
        .map(|&(x, y)| Some((slot(a, x)?, slot(b, y)?)))
        .collect::<Option<Vec<_>>>()?;
    let lookup = match path.lookup {
        Some((y, z)) => Some((slot(b, y)?, slot(c, z)?)),
        None => None,
    };
    let Node::IndexNestedLoopJoin(first) = std::mem::replace(&mut *last.outer, Node::OneRow) else {
        unreachable!()
    };
    let scan = |table| Node::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    };
    let child = Node::Filter {
        input: Box::new(scan(first.inner.table)),
        predicates: physical_expr::ExpressionGroup::predicates(vec![bound]),
    };
    let parent = *first.outer;
    let mut columns = columns.split_off(a.len());
    let plan = |root, columns| {
        Inner::Query(Box::new(PhysicalPlan {
            root,
            output: RowLayout::new(columns),
        }))
    };
    if let Some(key) = lookup {
        let Node::IndexNestedLoopJoin(last) = std::mem::replace(root, Node::OneRow) else {
            unreachable!()
        };
        let right = hash(
            child,
            Inner::Table(last.inner.table),
            vec![key],
            (b.len(), c.len()),
        );
        *root = hash(
            parent,
            plan(right, columns),
            keys,
            (a.len(), b.len() + c.len()),
        );
    } else {
        columns.truncate(b.len());
        *last.outer = hash(parent, plan(child, columns), keys, (a.len(), b.len()));
    }
    Some(())
}
