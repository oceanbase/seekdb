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
    OrderKey, PlanNode, Probe, ProbeStrategy, Projection, Source,
};
use query::{JoinKind, TargetEntry};
use scalar::InputSlot;
use sql_types::{ColumnDesc, RowLayout};
use std::sync::Arc;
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
        JoinPlan::BindOuter(input) => {
            let (root, slots, origins) = join_inputs(resolve, *input, outer_slots, parameters)?;
            Ok((PhysicalNode::BindOuter { input: Box::new(root) }, slots, origins))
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
        let (input, kind, independent) = match probe {
            Probe::Integer { input, strategy } => {
                let (input, slots, _) = join_inputs(resolve, input, outer_slots, parameters)?;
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
                match *strategy {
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
                }
            }
            Probe::General {
                kind,
                independent,
                plan,
            } => {
                let (plan, _) = generate_block(resolve, *plan, outer_slots)?;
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
    OptimizedPlan { root, output }: OptimizedPlan<'sql, T, I>,
    parent: &[Vec<u64>],
) -> Result<GeneratedQuery<'sql, T, I>, E> {
    let mut block = Block {
        resolve,
        targets: &output,
        parent,
        bindings: Lowering::correlated(parent.iter().map(Vec::as_slice).collect(), parent.len()),
        parameters: Parameters::new(),
        origins: ColumnOrigins::Relations(Vec::new()),
        layout: None,
        programs: lower::Programs::default(),
        having: Vec::new(),
    };
    let root = block.node(root)?;
    block.parameters.extend(block.bindings.parameter_types());
    let output_layout = Arc::unwrap_or_clone(block.layout.ok_or(Unsupported)?);
    let origins = block.origins;
    let parameter_types = block.parameters;
    Ok((
        LoweredQuery {
            plan: executor::plan::PhysicalPlan {
                root,
                output: output_layout,
            },
            output_columns: output,
            parameter_types,
        },
        origins,
    ))
}

/// One binding scope per query block. Children publish their row layout before
/// their parent translates column ordinals. No operators are scheduled here.
struct Block<'a, 'sql, E> {
    resolve: ResolveAggregate<'a, E>,
    targets: &'a [TargetEntry<'sql>],
    parent: &'a [Vec<u64>],
    bindings: Lowering<'a>,
    parameters: Parameters,
    origins: ColumnOrigins,
    layout: Option<Arc<RowLayout>>,
    programs: lower::Programs,
    having: Vec<query::Predicate>,
}

fn sort_keys(keys: Vec<OrderKey>) -> Vec<executor::plan::SortKey> {
    keys.into_iter()
        .map(|key| executor::plan::SortKey {
            slot: InputSlot(key.column),
            descending: key.descending,
            nulls_first: key.nulls_first,
        })
        .collect()
}

impl<'sql, E: From<LoweringError>> Block<'_, 'sql, E> {
    fn set_layout(&mut self, columns: Vec<ColumnDesc>) {
        self.layout = Some(Arc::new(RowLayout::new(columns)));
    }

    fn node<T, I>(&mut self, node: PlanNode<'sql, T, I>) -> Result<PhysicalNode<T, I>, E> {
        Ok(match node {
            PlanNode::Source(source) => self.source(*source)?,
            PlanNode::Having { input, predicates } => {
                // HAVING can reference aggregates absent from the SELECT list.
                // Bind those together with projected aggregates in this block.
                self.having = predicates;
                let input = Box::new(self.node(*input)?);
                let predicates = std::mem::take(&mut self.programs.having);
                PhysicalNode::Filter { input, predicates }
            }
            PlanNode::Filter { input, predicates } => {
                let input = Box::new(self.node(*input)?);
                let predicates = predicates
                    .iter()
                    .map(|p| self.bindings.predicate(p))
                    .collect::<Result<_, _>>()?;
                PhysicalNode::Filter { input, predicates }
            }
            PlanNode::Project { input, projection } => {
                let input = Box::new(self.node(*input)?);
                let expressions = self.project(projection)?;
                PhysicalNode::Projection { input, expressions }
            }
            PlanNode::Sort { input, keys } => PhysicalNode::Sort {
                input: Box::new(self.node(*input)?),
                input_layout: self.layout.clone().ok_or(Unsupported)?,
                keys: sort_keys(keys),
            },
            PlanNode::Distinct { input, keys } => PhysicalNode::Distinct {
                input: Box::new(self.node(*input)?),
                input_layout: self.layout.clone().ok_or(Unsupported)?,
                keys: sort_keys(keys),
            },
            PlanNode::Aggregate { input, keys } => {
                let input = Box::new(self.node(*input)?);
                let input_layout = self.layout.clone().ok_or(Unsupported)?;
                let expressions = std::mem::take(&mut self.programs.aggregates);
                let output = std::mem::take(&mut self.programs.output);
                self.set_layout(output);
                PhysicalNode::Aggregate {
                    input,
                    input_layout,
                    expressions,
                    keys: sort_keys(keys),
                }
            }
            PlanNode::Window {
                input,
                column,
                partition,
            } => PhysicalNode::RowNumber {
                input: Box::new(self.node(*input)?),
                input_layout: self.layout.clone().ok_or(Unsupported)?,
                partition: sort_keys(partition),
                output: InputSlot(column),
                function: self.programs.window.take().ok_or(Unsupported)?,
            },
            PlanNode::Limit { input, limit } => PhysicalNode::Limit {
                input: Box::new(self.node(*input)?),
                count: limit.count.unwrap_or(u64::MAX),
                offset: limit.offset,
            },
        })
    }

    fn project(&mut self, projection: Projection) -> Result<executor::plan::Projection, E> {
        Ok(match projection {
            Projection::Inputs {
                group_keys,
                hidden,
                deferred,
                compute_after_group,
            } => {
                let (expressions, columns, programs) = lower::project_inputs(
                    self.resolve,
                    self.targets,
                    &mut self.bindings,
                    &group_keys,
                    &hidden,
                    deferred,
                    compute_after_group.then_some(self.having.as_slice()),
                )?;
                self.set_layout(columns);
                self.programs = programs;
                expressions
            }
            Projection::AfterGroup => self.programs.after_group.take().ok_or(Unsupported)?,
            Projection::Final => {
                // Deferred slots use nullable placeholders. Publish the original
                // target declarations, never the placeholder types.
                let output = if self.programs.output.is_empty() {
                    self.layout
                        .as_ref()
                        .ok_or(Unsupported)?
                        .columns()
                        .get(..self.targets.len())
                        .ok_or(Unsupported)?
                        .to_vec()
                } else {
                    std::mem::take(&mut self.programs.output)
                };
                self.set_layout(output);
                self.programs.finish.take().ok_or(Unsupported)?
            }
        })
    }

    fn source<T, I>(&mut self, node: Source<'sql, T, I>) -> Result<PhysicalNode<T, I>, E> {
        let resolve = self.resolve;
        let parameters = &mut self.parameters;
        Ok(match node {
            Source::Scan {
                table,
                origin,
                slots,
                access,
            } => {
                self.origins = ColumnOrigins::SingleTable(origin);
                self.bindings.bind(slots);
                PhysicalNode::Scan {
                    table,
                    access: lower::scan_access(access),
                }
            }
            Source::Apply { outer, probes } => {
                let (root, slots, origins) = join_inputs(resolve, outer, self.parent, parameters)?;
                self.origins = ColumnOrigins::Relations(origins);
                self.bindings.set_scalars(probes.len());
                let skip = self.parent.iter().map(Vec::len).sum();
                let plans = lower_probes(resolve, probes, &slots, skip, parameters)?;
                for slot in slots {
                    self.bindings.bind(slot);
                }
                PhysicalNode::ScalarApply {
                    outer: Box::new(root),
                    probes: plans,
                }
            }
            Source::SubqueryFilter {
                outer,
                inner,
                predicates,
                test,
                use_membership,
            } => {
                let outer = input(resolve, outer, &[], &[], parameters)?;
                let inner = input(resolve, inner, &[], &[], parameters)?;
                self.bindings.bind(outer.slots);
                let (predicates, test) =
                    self.bindings
                        .subquery(inner.slots, &predicates, &test, use_membership)?;
                self.origins = ColumnOrigins::SingleTable(outer.origin);
                PhysicalNode::SubqueryFilter {
                    outer: Box::new(outer_node(outer.source)),
                    inner: inner.source,
                    predicates,
                    test,
                }
            }
            Source::Join { plan, positions } => {
                let (root, slots, mut origins) = join_inputs(resolve, plan, self.parent, parameters)?;
                for slot in slots {
                    self.bindings.bind(slot);
                }
                if let Some(positions) = positions {
                    origins = positions.iter().map(|&pos| origins[pos].clone()).collect();
                    self.bindings.set_relation_positions(positions);
                }
                self.origins = ColumnOrigins::Relations(origins);
                root
            }
            Source::Append(branches) => {
                let mut children = Vec::new();
                let output = self
                    .targets
                    .iter()
                    .map(|t| lower::output_column(&t.expression))
                    .collect::<Result<Vec<_>, _>>()?;
                for branch in branches {
                    let (child, _) = generate(branch, resolve)?;
                    if child.output_columns.len() != self.targets.len()
                        || child.output_columns.iter().zip(self.targets).any(|(a, b)| {
                            !matches!(a.expression, query::Expr::Null) && a.sql_type != b.sql_type
                        })
                    {
                        return Err(Unsupported.into());
                    }
                    parameters.extend(child.parameter_types);
                    children.push(child.plan.root);
                }
                self.set_layout(output);
                PhysicalNode::Append { children }
            }
            Source::Function => {
                let expr = &self.targets.first().ok_or(Unsupported)?.expression;
                self.set_layout(vec![lower::output_column(expr)?]);
                PhysicalNode::FunctionScan {
                    function: self.bindings.expression(expr)?,
                    ordinality: false,
                }
            }
            Source::OneRow => PhysicalNode::OneRow,
            Source::Values(cells) => {
                let (root, output) =
                    lower::generate_set_values(&mut self.bindings, self.targets, cells)?;
                self.set_layout(output);
                root
            }
            Source::Inline(node) => {
                let child = input(resolve, node, &[], &[], parameters)?;
                self.bindings.bind(child.slots);
                self.origins = ColumnOrigins::Relations(vec![child.origin]);
                outer_node(child.source)
            }
            Source::ScalarSubquery(input) => {
                let (child, _) = generate(*input, resolve)?;
                parameters.extend(child.parameter_types);
                let value = child
                    .plan
                    .output
                    .column(0)
                    .filter(|_| child.plan.output.len() == 1)
                    .ok_or(Unsupported)?;
                let mut source = &child.plan.root;
                while let PhysicalNode::Projection { input, .. } = source {
                    source = input;
                }
                let nullable = value.nullable || !matches!(source, PhysicalNode::OneRow);
                self.set_layout(vec![ColumnDesc {
                    nullable,
                    ..value.clone()
                }]);
                self.bindings.set_scalars(1);
                PhysicalNode::ScalarSubquery {
                    input: Box::new(child.plan.root),
                    result_type: value.sql_type.clone(),
                }
            }
        })
    }
}
