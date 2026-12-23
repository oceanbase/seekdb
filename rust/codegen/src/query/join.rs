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

//! Bind relation slots in the join order selected by the optimizer.

use super::{generate_block, Parameters, ResolveAggregate};
use crate::lower::{self, Lowering, LoweringError};
use executor::plan::{
    IndexNestedLoopJoin, IndexProbe, Inner, PhysicalNode, PrimaryKeySelection, PrimaryScan,
    ScanAccess,
};
use optimizer::plan::{ColumnOrigin, Input as PlannedInput, Join, JoinMethod, JoinPlan};
use query::JoinKind;
use scalar::InputSlot;
use LoweringError::Unsupported;

pub(super) struct Input<T, I> {
    pub(super) source: Inner<T, I>,
    pub(super) slots: Vec<u64>,
    pub(super) origin: ColumnOrigin,
}

pub(super) fn outer_node<T, I>(source: Inner<T, I>) -> PhysicalNode<T, I> {
    match source {
        Inner::Table(table) => PhysicalNode::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        },
        Inner::Query(plan) => plan.root,
    }
}

pub(super) fn input<T, I, E: From<LoweringError>>(
    resolve: ResolveAggregate<'_, E>,
    node: PlannedInput<'_, T, I>,
    previous: &[Vec<u64>],
    outer_slots: &[Vec<u64>],
    parameters: &mut Parameters,
) -> Result<Input<T, I>, E> {
    match node {
        PlannedInput::Table {
            table,
            slots,
            origin,
        } => Ok(Input {
            source: Inner::Table(table),
            slots,
            origin,
        }),
        PlannedInput::Function {
            argument,
            fields,
            ordinality,
        } => {
            let mut lower = Lowering::correlated(
                outer_slots.iter().chain(previous).map(Vec::as_slice),
                outer_slots.len(),
            );
            let function = lower.function_scan(&argument)?;
            parameters.extend(lower.parameter_types());
            let mut output = if fields.is_empty() {
                vec![lower::output_column(&argument)?]
            } else {
                fields
                    .into_iter()
                    .map(|sql_type| sql_types::ColumnDesc {
                        sql_type,
                        nullable: true,
                    })
                    .collect()
            };
            if ordinality {
                output.push(sql_types::ColumnDesc {
                    sql_type: sql_types::postgres::Oid::INT8.sql_type(),
                    nullable: false,
                });
            }
            Ok(Input {
                slots: (0..output.len() as u64).collect(),
                source: Inner::Query(Box::new(executor::plan::PhysicalPlan {
                    root: PhysicalNode::FunctionScan {
                        function,
                        ordinality,
                    },
                    output: sql_types::RowLayout::new(output),
                })),
                origin: ColumnOrigin::default(),
            })
        }
        PlannedInput::Query { plan, origin } => {
            let child = generate_block(resolve, *plan, previous)?.0;
            parameters.extend(child.parameter_types);
            Ok(Input {
                slots: (1..=child.plan.output.len() as u64).collect(),
                source: Inner::Query(Box::new(child.plan)),
                origin,
            })
        }
    }
}

type Joined<T, I> = (PhysicalNode<T, I>, Vec<Vec<u64>>, Vec<ColumnOrigin>);

pub(super) fn join_inputs<T, I, E: From<LoweringError>>(
    resolve: ResolveAggregate<'_, E>,
    plan: JoinPlan<'_, T, I>,
    outer_slots: &[Vec<u64>],
    parameters: &mut Parameters,
) -> Result<Joined<T, I>, E> {
    match plan {
        JoinPlan::OneRow => Ok((PhysicalNode::OneRow, vec![], vec![])),
        JoinPlan::BindOuter(input) => {
            let (root, slots, origins) = join_inputs(resolve, *input, outer_slots, parameters)?;
            Ok((
                PhysicalNode::BindOuter {
                    input: Box::new(root),
                },
                slots,
                origins,
            ))
        }
        JoinPlan::Driver {
            input: driver,
            selection,
        } => {
            if let PlannedInput::Function {
                argument,
                fields,
                ordinality,
            } = driver
            {
                let mut lower =
                    Lowering::correlated(outer_slots.iter().map(Vec::as_slice), outer_slots.len());
                let function = lower.function_scan(&argument)?;
                parameters.extend(lower.parameter_types());
                let width = fields.len().max(1) + usize::from(ordinality);
                return Ok((
                    PhysicalNode::FunctionScan {
                        function,
                        ordinality,
                    },
                    vec![(0..width as u64).collect()],
                    vec![ColumnOrigin::default()],
                ));
            }
            let outer = input(resolve, driver, &[], &[], parameters)?;
            let root = match outer.source {
                Inner::Table(table) => PhysicalNode::Scan {
                    table,
                    access: ScanAccess::Table(PrimaryScan::Serial(lower::primary_selection(
                        selection,
                    ))),
                },
                Inner::Query(child) => child.root,
            };
            Ok((root, vec![outer.slots], vec![outer.origin]))
        }
        JoinPlan::Filter { input, predicates } => {
            let (root, slots, origins) = join_inputs(resolve, *input, outer_slots, parameters)?;
            let mut lowering = Lowering::join(slots.iter().map(Vec::as_slice));
            let predicates = predicates
                .iter()
                .map(|p| lowering.predicate(p))
                .collect::<Result<_, _>>()?;
            parameters.extend(lowering.parameter_types());
            let root = PhysicalNode::Filter {
                input: Box::new(root),
                predicates,
            };
            Ok((root, slots, origins))
        }
        JoinPlan::Join(join) => lower_join(resolve, *join, outer_slots, parameters),
    }
}

fn lower_join<T, I, E: From<LoweringError>>(
    resolve: ResolveAggregate<'_, E>,
    Join {
        outer,
        inner,
        kind,
        lateral,
        conditions,
        method,
    }: Join<'_, T, I>,
    outer_slots: &[Vec<u64>],
    parameters: &mut Parameters,
) -> Result<Joined<T, I>, E> {
    let (root, mut slots, mut origins) = join_inputs(resolve, outer, outer_slots, parameters)?;
    let anti = kind == JoinKind::Anti;
    let preserve_left = matches!(kind, JoinKind::Left | JoinKind::Full);
    let left_nulls =
        matches!(kind, JoinKind::Right | JoinKind::Full).then(|| slots.iter().map(Vec::len).sum());
    // A plain derived table has its own column numbering even on the
    // right of a join. Functions can reference preceding inputs implicitly.
    let previous = if lateral || matches!(inner, PlannedInput::Function { .. }) {
        slots.as_slice()
    } else {
        &[]
    };
    let inner = input(resolve, inner, previous, outer_slots, parameters)?;
    let mut probe = None;
    let mut index_probe = None;
    let mut lookup = None;
    let binding = Lowering::join(slots.iter().map(Vec::as_slice));
    let slot = |var| binding.column_slot(&var, false);
    match method {
        JoinMethod::NestedLoop => {}
        JoinMethod::Primary(key) => probe = Some(slot(key)?),
        JoinMethod::Index { index, key } => index_probe = Some((index, slot(key)?)),
        JoinMethod::Lookup { outer, inner } => {
            lookup = Some((
                outer.into_iter().map(slot).collect::<Result<_, _>>()?,
                InputSlot(inner),
            ))
        }
    }
    let output = if anti {
        executor::plan::JoinOutput::Anti
    } else if preserve_left {
        executor::plan::JoinOutput::PreserveLeft {
            null_width: inner.slots.len(),
        }
    } else {
        executor::plan::JoinOutput::Matches
    };
    slots.push(inner.slots);
    let mut lowering = Lowering::correlated(
        outer_slots.iter().chain(&slots).map(Vec::as_slice),
        outer_slots.len(),
    );
    let predicates = conditions
        .iter()
        .map(|p| lowering.predicate(p))
        .collect::<Result<_, _>>()?;
    parameters.extend(lowering.parameter_types());
    let condition = executor::plan::JoinCondition {
        predicates,
        output,
        left_nulls,
        lookup,
        lateral,
        parent_width: outer_slots.iter().map(Vec::len).sum(),
    };
    let root = match (inner.source, index_probe) {
        (Inner::Table(table), Some((index, outer_slot))) => {
            PhysicalNode::IndexNestedLoopJoin(IndexNestedLoopJoin {
                outer: Box::new(root),
                inner: IndexProbe { table, index },
                outer_slot,
                condition,
            })
        }
        (_, Some(_)) => return Err(Unsupported.into()),
        (inner, None) => PhysicalNode::NestedLoop {
            outer: Box::new(root),
            inner,
            probe,
            condition,
        },
    };
    if anti {
        slots.pop();
    } else {
        origins.push(inner.origin);
    }
    Ok((root, slots, origins))
}
