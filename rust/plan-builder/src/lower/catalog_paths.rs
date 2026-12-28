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

//! Bind the selected name lookup and packed column probe. Both catalog
//! keys have been checked together against the statement snapshot.
use super::{InvalidPlan, PlanCatalog};
use expression_builder::PhysicalExprBuilder;
use optimizer::{Unsupported, physical_planner::join::catalog::CatalogJoin};
use physical_plan::{
    HeapFetch, IndexNestedLoopJoin, IndexProbe, IndexSearch, InnerReuse, JoinCondition, JoinOutput,
    Operator as Node, ScanAccess, TupleSearch,
};
use query::{ColumnRef, Expr, Predicate};

pub(super) fn bind<C: PlanCatalog>(
    catalog: &C,
    choice: CatalogJoin,
    mut outer: Node<C::Table, C::Index>,
    table: C::Table,
    slots: [&[u64]; 2],
    on: &[Predicate],
) -> Result<Node<C::Table, C::Index>, C::Error> {
    let mut scan = &mut outer;
    while let Node::Projection { input, .. } = scan {
        scan = input;
    }
    let Node::Scan {
        table: driver,
        access,
    } = scan
    else {
        return Err(Unsupported.into());
    };
    *access = ScanAccess::Secondary {
        index: catalog.bind_index(driver, choice.name_index)?,
        key: IndexSearch::Tuple(TupleSearch {
            bound: vec![choice.name],
            comparison: sql_types::postgres::Comparison::Eq,
            heap: Some(HeapFetch::NamePrefix(choice.name_predicate)),
            bitmap: false,
        }),
    };
    let mut bindings = PhysicalExprBuilder::join(slots.to_vec());
    let slot = bindings
        .expression(&Expr::Column(ColumnRef::Column(choice.driver)))?
        .input_slot()
        .ok_or(InvalidPlan::UnboundColumn)?;
    let [test] = on else {
        return Err(Unsupported.into());
    };
    let predicate = bindings.predicate(test)?;
    let index = catalog.bind_index(&table, choice.column_index)?;
    Ok(Node::IndexNestedLoopJoin(IndexNestedLoopJoin {
        outer: Box::new(outer),
        inner: IndexProbe { table, index },
        outer_slot: slot,
        suffix: Some(choice.suffix),
        condition: JoinCondition {
            lateral: false,
            parent_width: 0,
            on_probes: vec![],
            left_nulls: None,
            predicates: physical_expr::ExpressionGroup::predicates(vec![predicate]),
            output: JoinOutput::Matches,
            reuse: InnerReuse::Scan,
        },
    }))
}
