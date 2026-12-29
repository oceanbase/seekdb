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

//! Properties belong to one concrete path. An order identity names the
//! complete list of typed keys of a single Order node. It cannot be reused
//! by a different query block, even for an identically named column.

use super::scan::AccessMethod;
use super::search::Step;
use crate::path::{Inputs, OrderId, OuterColumn, Paths, Properties};
use crate::{LogicalOperator, SubqueryTest};
use query::{ColumnRef, Expr};

fn expression(outer: &mut Vec<OuterColumn>, value: &Expr) {
    if let Expr::OuterColumn {
        levels,
        value: ColumnRef::Column(var),
    } = value
    {
        add(
            outer,
            OuterColumn {
                levels: *levels,
                relation: Some(var.relation),
                column: var.identity,
            },
        );
    }
    if let Expr::OuterOutput { levels, index, .. } = value {
        add(
            outer,
            OuterColumn {
                levels: *levels,
                relation: None,
                column: query::ColumnIdentity::Output(*index),
            },
        );
    }
    value.any_child(|child| {
        expression(outer, child);
        false
    });
}

fn add(outer: &mut Vec<OuterColumn>, column: OuterColumn) {
    if !outer.contains(&column) {
        outer.push(column);
    }
}

fn inherit(outer: &mut Vec<OuterColumn>, columns: &[OuterColumn], depth: usize) {
    for mut column in columns.iter().copied() {
        if column.levels > depth {
            column.levels -= depth;
            add(outer, column);
        }
    }
}

fn probes(outer: &mut Vec<OuterColumn>, nested: &[(usize, crate::ScalarProbe<'_>)], depth: usize) {
    for (_, probe) in nested {
        if let crate::ScalarProbe::Rows(row) = probe {
            let mut local = Vec::new();
            expression(&mut local, &row.target.expression);
            for key in &row.order {
                expression(&mut local, &key.expression);
            }
            for term in &row.predicates {
                term.for_each_child(|value| expression(&mut local, value));
            }
            inherit(outer, &local, depth);
            probes(outer, &row.children, depth + 1);
        }
    }
}

pub(super) fn required(
    node: &mut LogicalOperator<'_>,
    paths: &Paths<Step>,
    inputs: &Inputs,
) -> Result<Vec<OuterColumn>, crate::Unsupported> {
    use LogicalOperator::*;
    let mut outer = Vec::new();
    let mut index = 0;
    node.visit_scoped_inputs(&mut |_, binding| {
        use crate::logical_optimizer::InputBinding::*;
        let path = inputs.get(index).ok_or(crate::Unsupported)?;
        let columns = &paths.get(path).properties.outer;
        match binding {
            Inherit => inherit(&mut outer, columns, 0),
            Parents(depth) => inherit(&mut outer, columns, depth),
            Independent if !columns.is_empty() => return Err(crate::Unsupported),
            Independent => {}
        }
        index += 1;
        Ok::<_, crate::Unsupported>(())
    })?;
    match node {
        Join {
            on_probes: nested, ..
        }
        | ScalarApply { probes: nested, .. }
        | FunctionScan { probes: nested, .. } => probes(&mut outer, nested, 1),
        _ => {}
    }
    let mut visit = |expr: &Expr| expression(&mut outer, expr);
    match node {
        FunctionScan { argument, .. } => visit(argument),
        Sample { percent, seed, .. } => {
            visit(percent);
            if let Some(expr) = seed {
                visit(expr);
            }
        }
        Values { cells } => cells.iter().for_each(&mut visit),
        Filter { predicates, .. }
        | Join {
            conditions: predicates,
            ..
        } => {
            for predicate in predicates {
                predicate.for_each_child(&mut visit);
            }
        }
        SubqueryFilter {
            predicates, test, ..
        } => {
            // These predicates were bound inside the child block. Only
            // the left operand of a quantified comparison belongs here.
            let mut inner = Vec::new();
            for predicate in predicates {
                predicate.for_each_child(|expr| expression(&mut inner, expr));
            }
            if let SubqueryTest::Quantified { left, right, .. } = test.as_ref() {
                visit(left);
                expression(&mut inner, right);
            }
            inherit(&mut outer, &inner, 1);
        }
        Aggregate {
            columns,
            keys,
            having,
            ..
        } => {
            for target in columns {
                visit(&target.expression);
            }
            for key in keys {
                visit(&key.expression);
            }
            for predicate in having {
                predicate.for_each_child(&mut visit);
            }
        }
        Project { columns, .. }
        | Window { columns, .. }
        | Recursive {
            projection: columns,
            ..
        } => {
            for target in columns {
                visit(&target.expression);
            }
        }
        Order { keys, .. } => {
            for key in keys {
                visit(&key.expression);
            }
        }
        _ => {}
    }
    Ok(outer)
}

pub(super) fn delivered(
    node: &LogicalOperator<'_>,
    step: &Step,
    input: Option<&Properties>,
    required: Vec<OuterColumn>,
    order: Option<(OrderId, usize)>,
) -> Properties {
    use LogicalOperator::*;
    let mut properties = Properties {
        outer: required,
        ..Default::default()
    };
    match (step, node) {
        (Step::Scan(scan), _) => {
            if let Some((order, width)) = order {
                if scan.input_order.iter().copied().eq(0..width) {
                    properties.order = Some(order);
                }
            }
            properties.parallel = matches!(scan.access, AccessMethod::ParallelScan);
        }
        (Step::Join(join), _)
            if matches!(&join.method, super::join::JoinStrategy::Partitioned(plan) if plan.order.is_some()) =>
        {
            properties.order = order.map(|(id, _)| id);
        }
        (Step::Order(super::OrderStrategy::Input), _) => {
            properties.order = input.and_then(|input| input.order);
            properties.parallel = input.is_some_and(|input| input.parallel);
        }
        (Step::Order(super::OrderStrategy::Sort|super::OrderStrategy::Merge(_)), _) => {
            properties.order = order.map(|(id, _)| id);
        }
        (Step::Distinct(method), _) if !method.hash => {
            properties.order = input.and_then(|input| input.order);
        }
        (_, Filter { .. } | Project { .. } | Limit { .. } | Page { .. }) => {
            if let Some(input) = input {
                properties.order = input.order;
                properties.parallel = input.parallel;
            }
        }
        (_, OneRow) => properties.rewindable = true,
        _ => {}
    }
    properties
}
