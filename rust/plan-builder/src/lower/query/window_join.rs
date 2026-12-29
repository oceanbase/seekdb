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

//! Bind the two selected index identities to the window input layouts.
use super::{Input, PhysicalExprBuilder, PlanCatalog, Unsupported};
use optimizer::physical_planner::join::window::{Method, WindowJoin};
use physical_expr::InputSlot;
use physical_plan::{
    IndexSearch, Inner, JoinMethod, Operator as Node, PhysicalPlan, ScanAccess, TupleSearch,
};
use query::Predicate;

fn full<I>(index: I) -> ScanAccess<I> {
    ScanAccess::Secondary {
        index,
        key: IndexSearch::Tuple(TupleSearch {
            heap: None,
            comparison: query::Comparison::Eq,
            bound: vec![],
            bitmap: false,
        }),
    }
}

pub(super) fn bind<C: PlanCatalog>(
    request: &WindowJoin,
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[u64],
    inner: &mut Input<C::Table, C::Index>,
    filters: &mut Vec<Predicate>,
) -> Result<(JoinMethod, bool), C::Error> {
    let Node::Scan {
        table: outer,
        access,
    } = root
    else {
        return Err(Unsupported.into());
    };
    let Inner::Table(table) = &inner.source else {
        return Err(Unsupported.into());
    };
    let outer_index = catalog.bind_index(outer, request.source)?;
    let left = InputSlot(
        slots
            .iter()
            .position(|&id| id == request.left)
            .ok_or(Unsupported)?,
    );
    let right = InputSlot(
        inner
            .slots
            .iter()
            .position(|&id| id == request.right)
            .ok_or(Unsupported)?,
    );
    let mut columns = vec![];
    inner.append_columns(&mut columns)?;
    let (scan, method, lateral) = match request.strategy {
        Method::Hash => (
            None,
            JoinMethod::Hash {
                outer: vec![left],
                inner: right,
            },
            false,
        ),
        Method::Merge { index } | Method::Probe { index, .. } => {
            let index = catalog.bind_index(table, index)?;
            if let Method::Probe { position, .. } = request.strategy {
                (
                    Some(ScanAccess::Secondary {
                        index,
                        key: IndexSearch::Outer {
                            slot: left,
                            position,
                            covered: true,
                        },
                    }),
                    JoinMethod::NestedLoop { probe: None },
                    true,
                )
            } else {
                (
                    Some(full(index)),
                    JoinMethod::Merge {
                        keys: vec![(left, right)],
                    },
                    false,
                )
            }
        }
    };
    let mut bindings = PhysicalExprBuilder::join(vec![&[], &inner.slots]);
    let predicates = filters
        .iter()
        .map(|p| bindings.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    filters.clear();
    *access = full(outer_index);
    let plan = PhysicalPlan {
        root: Node::OneRow,
        output: sql_types::RowLayout::new(columns),
    };
    let mut input = super::outer_node(std::mem::replace(
        &mut inner.source,
        Inner::Query(Box::new(plan)),
    ));
    if let (Some(scan), Node::Scan { access, .. }) = (scan, &mut input) {
        *access = scan;
    }
    if !predicates.is_empty() {
        input = Node::Filter {
            input: Box::new(input),
            predicates: physical_expr::ExpressionGroup::predicates(predicates),
        };
    }
    let Inner::Query(plan) = &mut inner.source else {
        unreachable!()
    };
    plan.root = input;
    Ok((method, lateral))
}
