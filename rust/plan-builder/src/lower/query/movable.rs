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

use super::{PhysicalExprBuilder, PlanCatalog};
use optimizer::physical_planner::join::sequence::Movable;
use physical_expr::InputSlot;
use physical_plan::{
    IndexSearch, Inner, InnerReuse, JoinMethod, JoinOutput, Operator as Node, ScanAccess,
};
pub(super) fn apply<C: PlanCatalog>(
    path: Movable,
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
) -> Result<(), C::Error> {
    let Node::Join {
        outer,
        inner: Inner::Query(plan),
        condition,
        method,
    } = root
    else {
        return Ok(());
    };
    if condition.lateral
        || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || !condition.on_probes.is_empty()
        || slots.len() != 3
    {
        return Ok(());
    }
    let Node::Filter { input, .. } = outer.as_ref() else {
        return Ok(());
    };
    if !matches!(
        **input,
        Node::Scan {
            access: ScanAccess::Secondary {
                key: IndexSearch::Point(_),
                ..
            },
            ..
        }
    ) {
        return Ok(());
    }
    let Node::IndexNestedLoopJoin(join) = &mut plan.root else {
        return Ok(());
    };
    let Node::Scan { table, access } = join.outer.as_mut() else {
        return Ok(());
    };
    if join.condition.output != JoinOutput::Matches
        || join.condition.lateral
        || !join.condition.on_probes.is_empty()
        || join.condition.left_nulls.is_some()
    {
        return Ok(());
    }
    let Some(slot) = slots[0].iter().position(|id| *id == path.parent) else {
        return Ok(());
    };
    let Some(index) = path.index else {
        return Ok(());
    };
    let index = catalog.bind_index(table, index)?;
    let key = PhysicalExprBuilder::join(slots.iter().map(Vec::as_slice).collect())
        .predicate(&path.inner_key)?;
    *access = ScanAccess::Secondary {
        index,
        key: IndexSearch::OuterBitmap(InputSlot(slot)),
    };
    // qualify() prefixes the pair with the parameter row. Rebind the
    // old inner equality in that larger layout before moving the ON
    // predicates, which already refer to all three ranges.
    join.condition.parent_width = slots[0].len();
    join.condition.predicates = physical_expr::ExpressionGroup::predicates(vec![key]);
    join.condition
        .predicates
        .append_predicates(&mut condition.predicates);
    *method = JoinMethod::NestedLoop { probe: None };
    condition.reuse = InnerReuse::Scan;
    condition.lateral = true;
    Ok(())
}
