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

//! Use a lossless composite index for equality when no heap values are needed.
use super::{Input, PlanCatalog, Unsupported};
use physical_expr::InputSlot;
use physical_plan::{
    HeapFetch, IndexSearch, Inner, JoinMethod, Operator as Node, PhysicalPlan, ScanAccess,
    TupleSearch,
};
use query::Comparison;

fn full() -> IndexSearch {
    IndexSearch::Tuple(TupleSearch {
        bound: vec![],
        comparison: Comparison::Eq,
        bitmap: false,
        heap: Some(HeapFetch::Member {
            position: 0,
            covered: true,
        }),
    })
}

pub(super) fn bind<C: PlanCatalog>(
    choice: optimizer::physical_planner::join::point::Record,
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[u64],
    inner: &mut Input<C::Table, C::Index>,
) -> Result<Option<(JoinMethod, bool)>, C::Error> {
    let Node::Scan {
        table: outer,
        access,
    } = root
    else {
        return Ok(None);
    };
    let Inner::Table(table) = &inner.source else {
        return Ok(None);
    };
    let left = InputSlot(
        slots
            .iter()
            .position(|n| *n == choice.0[0])
            .ok_or(Unsupported)?,
    );
    let right = InputSlot(
        inner
            .slots
            .iter()
            .position(|n| *n == choice.0[1])
            .ok_or(Unsupported)?,
    );
    let Some((index, fields)) = catalog.record_equality_index(table, right.0)? else {
        return Ok(None);
    };
    let methods = catalog.join_methods();
    let (method, key, lateral) = if methods.merge {
        let Some((lhs, _)) = catalog.record_equality_index(outer, left.0)? else {
            return Ok(None);
        };
        *access = ScanAccess::Secondary {
            index: lhs,
            key: full(),
        };
        (
            JoinMethod::RecordMerge {
                left,
                right,
                fields,
            },
            full(),
            false,
        )
    } else if methods.nested_loop {
        (
            JoinMethod::NestedLoop { probe: None },
            IndexSearch::Outer {
                slot: left,
                position: 0,
                covered: true,
            },
            true,
        )
    } else {
        return Ok(None);
    };
    let mut columns = vec![];
    inner.append_columns(&mut columns)?;
    let plan = Box::new(PhysicalPlan {
        root: Node::OneRow,
        output: sql_types::RowLayout::new(columns),
    });
    let Inner::Table(table) = std::mem::replace(&mut inner.source, Inner::Query(plan)) else {
        unreachable!()
    };
    let Inner::Query(plan) = &mut inner.source else {
        unreachable!()
    };
    plan.root = Node::Scan {
        table,
        access: ScanAccess::Secondary { index, key },
    };
    Ok(Some((method, lateral)))
}
