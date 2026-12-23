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

//! Translate a fully chosen plan. No catalog, statistics or optimizer callbacks.

use super::lower::{self, LoweredQuery, Lowering, LoweringError};
use executor::plan::{
    IndexNestedLoopJoin, IndexProbe, Inner, PhysicalNode, PrimaryKeySelection, PrimaryScan,
    ScanAccess,
};
use optimizer::plan::{
    ColumnOrigin, ColumnOrigins, Input as PlannedInput, Join, JoinMethod, JoinPlan, OptimizedPlan,
    Probe, ProbeStrategy, Source,
};
use query::JoinKind;
use scalar::InputSlot;
use LoweringError::Unsupported;
type ResolveAggregate<'a, E> =
    &'a dyn Fn(&query::Aggregate) -> Result<sql_types::postgres::routines::AggregateDefinition, E>;
type Parameters = std::collections::BTreeMap<usize, sql_types::SqlType>;

type GeneratedQuery<'sql, T, I> = (LoweredQuery<'sql, T, I>, ColumnOrigins);
struct Input<T, I> {
    source: Inner<T, I>,
    slots: Vec<u64>,
    origin: ColumnOrigin,
}

fn outer_node<T, I>(source: Inner<T, I>) -> PhysicalNode<T, I> {
    match source {
        Inner::Table(table) => PhysicalNode::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        },
        Inner::Query(plan) => plan.root,
    }
}

fn input<T, I, E: From<LoweringError>>(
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
                outer_slots
                    .iter()
                    .chain(previous)
                    .map(Vec::as_slice)
                    .collect(),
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

fn join_inputs<T, I, E: From<LoweringError>>(
    resolve: ResolveAggregate<'_, E>,
    plan: JoinPlan<'_, T, I>,
    outer_slots: &[Vec<u64>],
    parameters: &mut Parameters,
) -> Result<Joined<T, I>, E> {
    match plan {
        JoinPlan::OneRow => Ok((PhysicalNode::OneRow, vec![], vec![])),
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
                let mut lower = Lowering::correlated(
                    outer_slots.iter().map(Vec::as_slice).collect(),
                    outer_slots.len(),
                );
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
            let mut lowering = Lowering::join(slots.iter().map(Vec::as_slice).collect());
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
    let inner = input(resolve, inner, &slots, outer_slots, parameters)?;
    let mut probe = None;
    let mut index_probe = None;
    let mut lookup = None;
    let binding = Lowering::join(slots.iter().map(Vec::as_slice).collect());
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
        outer_slots
            .iter()
            .chain(&slots)
            .map(Vec::as_slice)
            .collect(),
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

fn lower_probes<T, I, E: From<LoweringError>>(
    resolve: ResolveAggregate<'_, E>,
    probes: Vec<Probe<'_, T, I>>,
    outer_slots: &[Vec<u64>],
    outer_skip: usize,
    parameters: &mut Parameters,
) -> Result<Vec<executor::plan::ScalarProbe<T, I>>, E> {
    use executor::plan::{ProbeKind, ScalarProbe};
    let mut plans = Vec::with_capacity(probes.len());
    let width = outer_slots.iter().map(Vec::len).sum();
    for probe in probes {
        let (input, slots, _) = join_inputs(resolve, probe.input, outer_slots, parameters)?;
        let mut child = Lowering::correlated(
            outer_slots
                .iter()
                .chain(&slots)
                .map(Vec::as_slice)
                .collect(),
            outer_slots.len(),
        );
        let local = |slot: Option<InputSlot>| {
            slot.and_then(|slot| slot.0.checked_sub(width))
                .map(InputSlot)
                .ok_or(Unsupported)
        };
        let (input, kind, independent) = match probe.strategy {
            ProbeStrategy::FirstInteger { key, inner, output } => {
                let inner = local(child.expression(&inner)?.input_slot())?;
                let output = local(child.expression(&output)?.input_slot())?;
                let key = child.expression(&key)?;
                parameters.extend(child.parameter_types());
                (input, ProbeKind::FirstInteger { key, inner, output }, false)
            }
            ProbeStrategy::IntegerExists { outer, inner } => {
                let outer = child.expression(&outer)?.input_slot().ok_or(Unsupported)?;
                let inner = local(child.expression(&inner)?.input_slot())?;
                (input, ProbeKind::IntegerExists { outer, inner }, false)
            }
            ProbeStrategy::General {
                kind,
                independent,
                limit,
                spec,
                children,
            } => {
                let mut root = PhysicalNode::BindOuter {
                    input: Box::new(input),
                };
                let child = child.with_scalars(children.len());
                if !children.is_empty() {
                    let nested = lower_probes(resolve, children, &slots, width, parameters)?;
                    root = PhysicalNode::ScalarApply {
                        outer: Box::new(root),
                        probes: nested,
                    };
                }
                let plan = lower::project_query(resolve, spec, child, root, limit)?;
                parameters.extend(plan.parameter_types);
                let kind = match kind {
                    query::SubqueryKind::Scalar => ProbeKind::Scalar,
                    query::SubqueryKind::Array => ProbeKind::Array,
                    query::SubqueryKind::Set => ProbeKind::Exists,
                };
                (plan.plan.root, kind, independent)
            }
        };
        plans.push(ScalarProbe {
            input,
            kind,
            outer_skip,
            independent,
        });
    }
    Ok(plans)
}

pub fn generate<'sql, T, I, E: From<LoweringError>>(
    plan: OptimizedPlan<'sql, T, I>,
    resolve: ResolveAggregate<'_, E>,
) -> Result<GeneratedQuery<'sql, T, I>, E> {
    generate_block(resolve, plan, &[])
}

fn generate_block<'sql, T, I, E: From<LoweringError>>(
    resolve: ResolveAggregate<'_, E>,
    OptimizedPlan {
        input: node,
        spec,
        limit,
    }: OptimizedPlan<'sql, T, I>,
    parent: &[Vec<u64>],
) -> Result<GeneratedQuery<'sql, T, I>, E> {
    match node {
        Source::Correlated(plan) => {
            // The child receives the completed FROM prefix, just like a scalar
            // subquery. Bind it before evaluating local filters and aggregates.
            let mut parameters = Default::default();
            let (source, slots, origins) = join_inputs(resolve, plan, parent, &mut parameters)?;
            let lowering = Lowering::correlated(
                parent.iter().chain(&slots).map(Vec::as_slice).collect(),
                parent.len(),
            );
            let root = PhysicalNode::BindOuter {
                input: Box::new(source),
            };
            let mut plan = lower::project_query(resolve, spec, lowering, root, limit)?;
            plan.parameter_types.extend(parameters);
            Ok((plan, ColumnOrigins::Relations(origins)))
        }

        Source::Scan {
            table,
            origin,
            slots,
            access,
        } => {
            let root = PhysicalNode::Scan {
                table,
                access: lower::scan_access(access),
            };
            Ok((
                lower::project_query(resolve, spec, Lowering::new(&slots), root, limit)?,
                ColumnOrigins::SingleTable(origin),
            ))
        }
        Source::Apply {
            outer,
            probes,
            filters,
        } => {
            let mut parameters = Default::default();
            let (mut root, outer_slots, origins) =
                join_inputs(resolve, outer, &[], &mut parameters)?;
            let mut lower = Lowering::join(outer_slots.iter().map(Vec::as_slice).collect())
                .with_scalars(probes.len());
            let plans = lower_probes(resolve, probes, &outer_slots, 0, &mut parameters)?;
            root = PhysicalNode::ScalarApply {
                outer: Box::new(root),
                probes: plans,
            };
            if !filters.is_empty() {
                let predicates = filters
                    .iter()
                    .map(|p| lower.predicate(p))
                    .collect::<Result<_, _>>()?;
                root = PhysicalNode::Filter {
                    input: Box::new(root),
                    predicates,
                };
            }
            let mut plan = lower::project_query(resolve, spec, lower, root, limit)?;
            plan.parameter_types.extend(parameters);
            Ok((plan, ColumnOrigins::Relations(origins)))
        }
        Source::SubqueryFilter {
            outer,
            inner,
            predicates,
            test,
            use_membership,
        } => {
            let mut parameters = Default::default();
            let outer = input(resolve, outer, &[], &[], &mut parameters)?;
            let inner = input(resolve, inner, &[], &[], &mut parameters)?;
            let mut lowering = Lowering::new(&outer.slots);
            let (predicates, test) =
                lowering.subquery(&inner.slots, &predicates, &test, use_membership)?;
            let root = PhysicalNode::SubqueryFilter {
                outer: Box::new(outer_node(outer.source)),
                inner: inner.source,
                predicates,
                test,
            };
            let mut plan = lower::project_query(resolve, spec, lowering, root, limit)?;
            plan.parameter_types.extend(parameters);
            Ok((plan, ColumnOrigins::SingleTable(outer.origin)))
        }

        Source::Join { plan, positions } => {
            let mut parameters = Default::default();
            let (root, slots, mut origins) = join_inputs(resolve, plan, &[], &mut parameters)?;
            let mut lowering = Lowering::join(slots.iter().map(Vec::as_slice).collect());
            if let Some(positions) = positions {
                origins = positions.iter().map(|&pos| origins[pos].clone()).collect();
                lowering = lowering.with_relation_positions(positions);
            }
            let mut plan = lower::project_query(resolve, spec, lowering, root, limit)?;
            plan.parameter_types.extend(parameters);
            Ok((plan, ColumnOrigins::Relations(origins)))
        }
        Source::Append(branches) => {
            let mut parameters = std::collections::BTreeMap::new();
            let mut children = Vec::new();
            let output = spec
                .projection
                .iter()
                .map(|t| lower::output_column(&t.expression))
                .collect::<Result<Vec<_>, _>>()?;
            for branch in branches {
                let (child, _) = generate(branch, resolve)?;
                if child.output_columns.len() != spec.projection.len()
                    || child
                        .output_columns
                        .iter()
                        .zip(&spec.projection)
                        .any(|(a, b)| {
                            !matches!(a.expression, query::Expr::Null) && a.sql_type != b.sql_type
                        })
                {
                    return Err(Unsupported.into());
                }
                parameters.extend(child.parameter_types);
                children.push(child.plan.root);
            }
            Ok((
                lower::finish_set(
                    spec,
                    PhysicalNode::Append { children },
                    output,
                    limit,
                    parameters,
                )?,
                ColumnOrigins::Relations(Vec::new()),
            ))
        }
        Source::Function => {
            let mut lowering = Lowering::new(&[]);
            let expr = &spec.projection[0].expression;
            let output = vec![lower::output_column(expr)?];
            let root = PhysicalNode::FunctionScan {
                function: lowering.expression(expr)?,
                ordinality: false,
            };
            Ok((
                lower::finish_set(spec, root, output, limit, lowering.parameter_types())?,
                ColumnOrigins::Relations(Vec::new()),
            ))
        }
        Source::OneRow => Ok((
            lower::project_query(
                resolve,
                spec,
                Lowering::new(&[]),
                PhysicalNode::OneRow,
                limit,
            )?,
            ColumnOrigins::Relations(vec![]),
        )),
        Source::Values(cells) => Ok((
            lower::generate_set_values(spec, cells, limit)?,
            ColumnOrigins::Relations(vec![]),
        )),
        Source::Inline(node) => {
            let mut parameters = Default::default();
            let child = input(resolve, node, &[], &[], &mut parameters)?;
            let mut plan = lower::project_query(
                resolve,
                spec,
                Lowering::new(&child.slots),
                outer_node(child.source),
                limit,
            )?;
            plan.parameter_types.extend(parameters);
            Ok((plan, ColumnOrigins::Relations(vec![child.origin])))
        }
        Source::ScalarSubquery(input) => {
            let (child, _) = generate(*input, resolve)?;
            Ok((
                lower::generate_scalar_subquery(resolve, spec, limit, child)?,
                ColumnOrigins::Relations(vec![]),
            ))
        }
    }
}
