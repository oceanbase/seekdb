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

//! Split a global aggregate over selected partitions into leaf-local states
//! and a single aggregate over the concatenated transition tuples.
use physical_plan::OperatorKind;
use super::PlanCatalog;
pub(super) mod grouping;
use physical_plan::{
    AggregateExpr as Agg, Operator as Node, PrimaryKeySelection, PrimaryScan, ScanAccess,
};
use physical_expr::InputSlot;
use sql_types::{ColumnDesc, Oid, RowLayout};

fn split(calls: &[Agg]) -> Option<(Vec<Agg>, Vec<Agg>)> {
    calls
        .iter()
        .enumerate()
        .map(|(i, expr)| {
            let Agg::Call(call) = expr else { return None };
            let (partial, combine) = call.partition_calls(InputSlot(i))?;
            Some((Agg::Call(partial), Agg::Call(combine)))
        })
        .collect()
}

pub(super) fn rewrite<C: PlanCatalog>(
    node: &mut Node<C::Table, C::Index>,
    catalog: &C,
) -> Result<(), C::Error> {
    let Node { kind: OperatorKind::Aggregate {
        input,
        input_layout,
        expressions,
        keys,
        sets,
        ..
    }, .. } = node
    else {
        return Ok(());
    };
    if !keys.is_empty() || !sets.is_empty() || expressions.is_empty() {
        return Ok(());
    }
    let Node { kind: OperatorKind::Projection {
        input: scan,
        expressions: project,
    }, .. } = &mut **input
    else {
        return Ok(());
    };
    let Some(table) = super::shape::full_scan(scan) else {
        return Ok(());
    };
    let Some((_, combine)) = split(expressions) else {
        return Ok(());
    };
    let leaves = catalog.aggregation_partitions(table)?;
    if leaves.len() < 2 {
        return Ok(());
    }
    // Both paths pay for scans, raw transitions and final functions.
    // Compare the Append cost saved per row (half a tuple) against
    // emitting each state row and combining each aggregate once per leaf.
    let rows = leaves.iter().map(|(_, rows)| f64::from(*rows)).sum::<f64>();
    let tuple_cost = 0.01;
    let append_cost = 0.5 * tuple_cost;
    let combine_cost = 0.0025 * expressions.len() as f64;
    let full_scan = |table| Node::draft(OperatorKind::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    });
    if rows * append_cost <= leaves.len() as f64 * (tuple_cost + append_cost + combine_cost) {
        let children = leaves
            .into_iter()
            .map(|(table, _)| full_scan(table))
            .collect();
        **scan = Node::draft(OperatorKind::Append { children });
        return Ok(());
    }
    let mut children = Vec::with_capacity(leaves.len());
    for (leaf, _) in leaves {
        let Some((partial, _)) = split(expressions) else {
            return Ok(());
        };
        let scan = full_scan(leaf);
        let local = Node::draft(OperatorKind::Projection {
            input: Box::new(scan),
            expressions: project.clone(),
        });
        children.push(Node::draft(OperatorKind::Aggregate {
            input: Box::new(local),
            input_layout: input_layout.clone(),
            keys: vec![],
            hashed: false,
            sets: vec![],
            expressions: partial,
        }));
    }
    let columns = vec![ColumnDesc::new(Oid::FLOAT8_ARRAY.sql_type(), false); combine.len()];
    *input_layout = RowLayout::new(columns).into();
    **input = Node::draft(OperatorKind::Append { children });
    *expressions = combine;
    Ok(())
}
