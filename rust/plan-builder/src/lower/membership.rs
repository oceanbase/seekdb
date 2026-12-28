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

//! Implement a materialized membership path selected for the producer
//! and consumer together. Only the consumer's handles enter this plan.
use super::PlanCatalog;
use optimizer::{
    Unsupported,
    physical_planner::cte::{Membership, Method},
};
use physical_plan::{
    AggregateExpr, IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput,
    Operator as Node, PhysicalPlan, PrimaryKeySelection, PrimaryScan, ScanAccess, SortKey,
    SubqueryTest, TupleSearch,
};
use sql_types::{ColumnDesc, RowLayout};

pub(super) fn bind<C: PlanCatalog>(
    catalog: &C,
    choice: Membership,
    base: C::Table,
    table: C::Table,
    layout: RowLayout,
    column: ColumnDesc,
    test: SubqueryTest,
) -> Result<Node<C::Table, C::Index>, C::Error> {
    let SubqueryTest::Quantified {
        comparison,
        any: true,
        membership: Some((left, right)),
        ..
    } = test
    else {
        return Err(Unsupported.into());
    };
    if right.0 != 0 {
        return Err(Unsupported.into());
    }
    let index = catalog.bind_index(&base, choice.index)?;
    let mut condition = JoinCondition {
        reuse: InnerReuse::Scan,
        on_probes: Vec::new(),
        lateral: false,
        parent_width: 0,
        predicates: physical_expr::ExpressionGroup::predicates(vec![comparison]),
        output: JoinOutput::Semi,
        left_nulls: None,
    };
    Ok(match choice.method {
        Method::Probe => {
            // Reverse the join after eliminating repeated search keys.
            // Index hits preserve all duplicates from the original outer.
            condition.output = JoinOutput::Matches;
            condition.predicates = Default::default();
            let distinct = Node::Aggregate {
                hashed: true,
                input: Box::new(Node::Scan {
                    table,
                    access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
                }),
                input_layout: sql_types::RowLayout::new(vec![column.clone()]).into(),
                keys: vec![SortKey {
                    slot: right,
                    descending: false,
                    nulls_first: false,
                    comparison: Default::default(),
                }],
                sets: Vec::new(),
                expressions: vec![AggregateExpr::GroupKey(right)],
            };
            condition.lateral = true;
            let probe = Node::Scan {
                table: base,
                access: ScanAccess::Secondary {
                    index,
                    key: IndexSearch::Outer {
                        slot: right,
                        position: 0,
                        covered: true,
                    },
                },
            };
            Node::Join {
                condition,
                outer: Box::new(distinct),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root: probe,
                    output: layout,
                })),
                method: JoinMethod::NestedLoop { probe: None },
            }
        }
        _ => {
            let method = match choice.method {
                Method::Hash => JoinMethod::Hash {
                    outer: vec![left],
                    inner: right,
                },
                _ => JoinMethod::Merge {
                    keys: vec![(left, right)],
                },
            };
            Node::Join {
                outer: Box::new(Node::Scan {
                    table: base,
                    access: ScanAccess::Secondary {
                        index,
                        key: IndexSearch::Tuple(TupleSearch {
                            heap: None,
                            comparison: sql_types::postgres::Comparison::Eq,
                            bound: Vec::new(),
                            bitmap: false,
                        }),
                    },
                }),
                inner: Inner::Table(table),
                method,
                condition,
            }
        }
    })
}
