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

use super::super::{
    ColumnOrigin, LogicalOperator, PhysicalExprBuilder, PlanCatalog, input, outer_node,
};
use super::*;
use optimizer::physical_planner::join::projection::{Seek, SeekMethod};
use physical_plan::{IndexNestedLoopJoin, IndexProbe};
use sql_types::{ColumnDesc, SqlType};
use std::collections::BTreeMap;

fn condition<T, I>() -> JoinCondition<T, I> {
    JoinCondition {
        reuse: InnerReuse::Scan,
        predicates: Default::default(),
        output: JoinOutput::Matches,
        left_nulls: None,
        on_probes: vec![],
        lateral: false,
        parent_width: 0,
    }
}

pub(super) fn dependent<T, I>(
    outer: Node<T, I>,
    root: Node<T, I>,
    columns: Vec<ColumnDesc>,
) -> Node<T, I> {
    let mut bind = condition();
    bind.lateral = true;
    Node::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root,
            output: RowLayout::new(columns),
        })),
        condition: bind,
        method: JoinMethod::NestedLoop { probe: None },
    }
}

pub(in super::super) fn build<C: PlanCatalog>(
    path: Seek,
    node: LogicalOperator<'_>,
    catalog: &mut C,
    params: &mut BTreeMap<usize, SqlType>,
) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
    let LogicalOperator::Join {
        left: outer, right, ..
    } = node
    else {
        return Err(Unsupported.into());
    };
    let LogicalOperator::Inline {
        input: arm,
        schema,
        name,
        alias,
        ..
    } = *right
    else {
        return Err(Unsupported.into());
    };
    let LogicalOperator::Project {
        input: source,
        columns,
        ..
    } = *arm
    else {
        return Err(Unsupported.into());
    };
    let LogicalOperator::Filter { input: source, .. } = *source else {
        return Err(Unsupported.into());
    };
    let LogicalOperator::Join { left, right, .. } = *source else {
        return Err(Unsupported.into());
    };
    let (driver, probe) = match (*left, *right) {
        (LogicalOperator::Join { left, .. }, probe) => (left, Box::new(probe)),
        (driver, LogicalOperator::Join { right, .. }) => (Box::new(driver), right),
        _ => return Err(Unsupported.into()),
    };
    let caller = input(*outer, &[], &[], &[], catalog, params)?;
    let scan = input(*driver, &[], &[], &[], catalog, params)?;
    let target = input(*probe, &[], &[], &[], catalog, params)?;
    let mut probe_columns = vec![];
    target.append_columns(&mut probe_columns)?;
    let Inner::Table(table) = target.source else {
        return Err(Unsupported.into());
    };
    let column = target
        .slots
        .iter()
        .position(|id| *id == path.column)
        .ok_or(Unsupported)?;
    let mut bindings = PhysicalExprBuilder::join(vec![&scan.slots]);
    let forward = bindings.expression(&path.value)?;
    let computed = bindings.expression(&path.key)?;
    let ty = computed.result_type().clone();
    let mut layout = vec![
        ColumnDesc::new(forward.result_type().clone(), true),
        ColumnDesc::new(ty.clone(), true),
    ];
    let one = Node::Projection {
        input: Box::new(Node::BindOuter {
            input: Box::new(Node::OneRow),
        }),
        expressions: Projection::from_items(
            vec![
                Item::Forward(forward.input_slot().ok_or(Unsupported)?),
                Item::Compute {
                    expr: computed,
                    result_type: ty.clone(),
                },
            ],
            0,
        ),
    };
    let driver = outer_node(scan.source);
    let mut match_key = condition();
    let offset = if matches!(path.method, SeekMethod::Index(_)) {
        0
    } else {
        scan.slots.len()
    };
    let key = InputSlot(offset + 1);
    let equality = Kind::NativeCompare(
        query::Comparison::Eq,
        None,
        PhysicalExpr::input(key, ty),
        PhysicalExpr::input(
            InputSlot(offset + 2 + column),
            probe_columns[column].sql_type.clone(),
        ),
    );
    match_key.predicates.push_predicate(
        PhysicalExpr::try_new(equality, sql_types::Oid::BOOL.sql_type())
            .map_err(|_| Unsupported)?,
    );
    let branch = if let SeekMethod::Index(index) = path.method {
        let index = catalog.bind_index(&table, index)?;
        layout.extend(probe_columns);
        let lookup = Node::IndexNestedLoopJoin(IndexNestedLoopJoin {
            outer: Box::new(one),
            inner: IndexProbe { table, index },
            outer_slot: key,
            condition: match_key,
            suffix: None,
        });
        dependent(driver, lookup, layout)
    } else {
        Node::Join {
            outer: Box::new(dependent(driver, one, layout)),
            inner: Inner::Table(table),
            condition: match_key,
            method: if matches!(path.method, SeekMethod::Hash) {
                JoinMethod::Hash {
                    outer: vec![key],
                    inner: InputSlot(column),
                }
            } else {
                JoinMethod::NestedLoop { probe: None }
            },
        }
    };
    let mut bindings =
        PhysicalExprBuilder::join(vec![&scan.slots, &[1, 2], &target.slots, &caller.slots]);
    let mut on = condition();
    on.predicates
        .push_predicate(bindings.predicate(&path.check)?);
    on.reuse = InnerReuse::Materialize;
    let root = Node::Join {
        outer: Box::new(branch),
        inner: caller.source,
        condition: on,
        method: JoinMethod::NestedLoop { probe: None },
    };
    let start = scan.slots.len() + 2 + target.slots.len();
    let mut items = (start..start + caller.slots.len())
        .map(|i| Item::Forward(InputSlot(i)))
        .collect::<Vec<_>>();
    for field in &columns {
        items.push(Item::Forward(
            bindings
                .expression(&field.expression)?
                .input_slot()
                .ok_or(Unsupported)?,
        ));
    }
    let slots = vec![caller.slots, (1..=columns.len() as u64).collect()];
    let origin = ColumnOrigin {
        schema,
        alias,
        table: name,
        ..Default::default()
    };
    Ok((
        Node::Projection {
            input: Box::new(root),
            expressions: Projection::from_items(items, 0),
        },
        slots,
        vec![caller.origin, origin],
    ))
}
