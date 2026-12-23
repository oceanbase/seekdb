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

mod join;
mod probe;

use self::join::{input, join_inputs, outer_node};
use self::probe::lower_probes;
use super::lower::{self, LoweredQuery, Lowering, LoweringError};
use executor::plan::PhysicalNode;
use optimizer::plan::{ColumnOrigins, OptimizedPlan, OrderKey, PlanNode, Projection, Source};
use query::TargetEntry;
use scalar::InputSlot;
use sql_types::{ColumnDesc, RowLayout};
use std::sync::Arc;
use LoweringError::Unsupported;
type ResolveAggregate<'a, E> =
    &'a dyn Fn(&query::Aggregate) -> Result<sql_types::postgres::routines::AggregateDefinition, E>;
type Parameters = std::collections::BTreeMap<usize, sql_types::SqlType>;

type GeneratedQuery<'sql, T, I> = (LoweredQuery<'sql, T, I>, ColumnOrigins);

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
        bindings: Lowering::correlated(parent.iter().map(Vec::as_slice), parent.len()),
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
                let (root, slots, mut origins) =
                    join_inputs(resolve, plan, self.parent, parameters)?;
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
