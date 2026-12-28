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

//! Bind worker-local DISTINCT and aggregate paths over a shared snapshot.
mod collections;
use super::PlanCatalog;
pub(super) use collections::{rewrite as collections,take as collection_plan};
use optimizer::physical_planner::scan::choose::parallel::Gather;
use physical_plan::{AggregateExpr, GroupingSet, Operator as Node};

pub(super) fn apply<T, I>(gather: Gather, root: &mut Node<T, I>) {
    let splits = gather.scan.splits;
    let node = match root {
        Node::Limit { input, .. } if matches!(**input, Node::Distinct { .. }) => &mut **input,
        node => node,
    };
    match node {
        Node::Limit {
            input,
            count: 1,
            offset: 0,
        } => {
            let local = Node::Limit {
                input: std::mem::replace(input, Box::new(Node::OneRow)),
                count: 1,
                offset: 0,
            };
            **input = Node::Gather {
                mode: physical_plan::GatherMode::Ranges,
                input: Box::new(local),
                leader_end: None,
                splits,
                keys: Vec::new(),
            };
        }
        Node::Distinct {
            input,
            input_layout,
            keys,
        } => {
            if keys.len() != input_layout.len()
                || keys.iter().any(|key| key.descending || key.nulls_first)
                || !input_layout
                    .columns()
                    .iter()
                    .all(|c| c.sql_type.is_signed_integer())
            {
                return;
            }
            let merge = if gather.index_order.is_empty() {
                let Node::Sort { keys: order, .. } = &**input else {
                    return;
                };
                order.clone()
            } else {
                if gather.index_order.len() != keys.len() {
                    return;
                }
                gather.index_order.iter().map(|&i| keys[i]).collect()
            };
            if gather.hash {
                let Node::Sort { input: source, .. } = &mut **input else {
                    return;
                };
                let expressions = (0..keys.len())
                    .map(|i| AggregateExpr::GroupKey(physical_expr::InputSlot(i)))
                    .collect();
                let group = Node::Aggregate {
                    hashed: false,
                    input: std::mem::replace(source, Box::new(Node::OneRow)),
                    input_layout: input_layout.clone(),
                    keys: keys.clone(),
                    sets: vec![GroupingSet {
                        key_count: keys.len(),
                        order: keys.clone(),
                    }],
                    expressions,
                };
                **source = group;
            }
            let mut local = std::mem::replace(input, Box::new(Node::OneRow));
            if !gather.hash {
                local = Box::new(Node::Distinct {
                    input: local,
                    input_layout: input_layout.clone(),
                    keys: keys.clone(),
                });
            }
            **input = Node::Gather {
                mode: physical_plan::GatherMode::Ranges,
                input: local,
                leader_end: None,
                splits,
                keys: merge,
            };
        }
        _ => (),
    }
}
