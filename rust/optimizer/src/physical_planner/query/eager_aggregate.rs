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

//! Aggregate repeated build keys before an inner hash join. Carry transition
//! states, not averages: each match contributes its entire group to the final
//! transition, including repeated probe rows and groups of different sizes.

use physical_plan::OperatorKind;
use super::{access, LogicalPlan, PlanCatalog, ProjectionSpec};
use physical_expr::{ExpressionGroup, InputSlot};
use physical_plan::{
    AggregateExpr as Agg, Inner, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan,
    Projection, ProjectionItem as Item, SortKey,
};
use query::{ColumnRef, Expr, JoinKind, RelationIndex};
use sql_types::{postgres::builtins::procedure, ColumnDesc, Oid, RowLayout};
use std::sync::Arc;

pub(super) struct Request {
    key: ColumnDesc,
    build_column: u64,
    procedures: Vec<Oid>,
}

fn column(expr: &Expr, relation: usize) -> bool {
    matches!(expr, Expr::Column(ColumnRef::Column(var)) if var.relation.0 == relation)
}

fn procedures(spec: &ProjectionSpec<'_>) -> Option<Vec<Oid>> {
    if !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || !spec.filter.is_empty()
        || spec.distinct
        || !spec.group_parameters.is_empty()
        || !spec.group_keys.iter().chain(&spec.order).all(|key| {
            let expr = match &key.expression {
                Expr::OutputRef { index, .. } => &spec.projection[index.0].expression,
                expr => expr,
            };
            column(expr, 0)
        })
    {
        return None;
    }
    let mut calls = vec![];
    for target in &spec.projection {
        if column(&target.expression, 0) {
            continue;
        }
        let Expr::Aggregate(call) = &target.expression else {
            return None;
        };
        let oid = call.function?.oid;
        if call.distinct
            || !call.order.is_empty()
            || call.filter.is_some()
            || !call.arguments.iter().all(|expr| column(expr, 1))
            || !matches!(
                oid,
                procedure::AVG_FLOAT4
                    | procedure::AVG_FLOAT8
                    | procedure::AVG_INT2
                    | procedure::AVG_INT4
                    | procedure::AVG_INT8
                    | procedure::SUM_INT2
                    | procedure::SUM_INT4
                    | procedure::SUM_INT8
                    | procedure::COUNT_ANY
                    | procedure::COUNT_STAR
            )
        {
            return None;
        }
        calls.push(oid);
    }
    (!calls.is_empty()).then_some(calls)
}

impl Request {
    pub(super) fn choose<C: PlanCatalog>(
        catalog: &C,
        node: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
    ) -> Result<Option<Self>, C::Error> {
        let LogicalPlan::Join {
            left,
            right,
            kind: JoinKind::Inner,
            conditions,
            on_probes,
            lock: None,
        } = node
        else {
            return Ok(None);
        };
        let (
            LogicalPlan::Scan {
                table: outer,
                lock: None,
                ..
            },
            LogicalPlan::Scan {
                table: inner,
                lock: None,
                ..
            },
            [test],
        ) = (left.as_ref(), right.as_ref(), conditions.as_slice())
        else {
            return Ok(None);
        };
        if !on_probes.is_empty() || !test.is_immutable() {
            return Ok(None);
        }
        let Some((probe, build_column)) = access::join_equality(test, RelationIndex(1))
            .filter(|(var, _)| var.column_type.sql_type.is_signed_integer())
        else {
            return Ok(None);
        };
        let (Some(probe_column), Some(procedures)) = (probe.catalog_id(), procedures(spec)) else {
            return Ok(None);
        };
        let (Some(rows), Some(groups), Some(probes), Some(keys)) = (
            catalog.analyzed_rows(inner)?,
            catalog.estimated_groups(inner, build_column)?,
            catalog.analyzed_rows(outer)?,
            catalog.estimated_join_keys(outer, probe_column.0)?,
        ) else {
            return Ok(None);
        };

        // Estimate join fanout under uniform key frequencies. Compare the
        // transitions saved by compacting matches with the extra pass over
        // the build input, state materialization and optional local sort.
        if groups < 1. || groups >= rows || keys < 1. {
            return Ok(None);
        }
        let matches = probes * rows / keys.max(groups);
        let transitions = procedures.len() as f32;
        let regular = rows + matches * (1. + transitions);
        // The partial hash table cannot spill, and its output is materialized
        // before the join can switch away from a hash lookup. Budget a group
        // for every analyzed row, even if NDV predicts many duplicates.
        let replay = procedures.iter().filter(|&&oid| {
            matches!(oid, procedure::AVG_FLOAT4 | procedure::AVG_FLOAT8)
        }).count() as f32;
        let state = size_of::<sql_function::AggregateState>() + 2 * size_of::<values::ScalarValue>();
        let slots = 4 * (size_of::<usize>() + 3 * size_of::<Vec<u8>>());
        let per_row = slots as f32 + (1. + transitions) * state as f32
            + replay * 2. * size_of::<f64>() as f32;
        let bytes = rows * per_row + catalog.single_key_build_bytes(rows as usize) as f32;
        if bytes > catalog.work_mem_bytes().unwrap_or_default() as f32 {
            return Ok(None);
        }
        let sorting = if catalog.hash_aggregation_enabled() {
            0.
        } else {
            rows * rows.log2() * 0.125
        };
        let eager = rows * (transitions - 0.75 * replay)
            + matches * replay
            + sorting
            + groups * (1. + transitions)
            + matches * groups / rows * (1. + transitions);
        if eager >= regular {
            return Ok(None);
        }
        // The equality proves the same SQL type, but nullability is local.
        let key = ColumnDesc::new(probe.column_type.sql_type, true);
        Ok(Some(Self {
            key,
            build_column,
            procedures,
        }))
    }

    pub(super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
    ) -> Option<()> {
        let [left, right] = slots else { return None };
        let aggregate = match root {
            Node { kind: OperatorKind::Sort { input, .. }, .. } => input.as_mut(),
            node => node,
        };
        let Node { kind: OperatorKind::Aggregate {
            input,
            input_layout,
            expressions,
            keys,
            sets,
            ..
        }, .. } = aggregate
        else {
            return None;
        };
        if !sets.is_empty() || keys.is_empty() {
            return None;
        }
        let (projection, sort_layout) = match input.as_mut() {
            Node { kind: OperatorKind::Sort {
                input,
                input_layout,
                ..
            }, .. } => (input.as_mut(), Some(input_layout)),
            node => (node, None),
        };
        let Node { kind: OperatorKind::Projection {
            input,
            expressions:
                Projection::Expressions {
                    items,
                    memo_slots: 0,
                    ..
                },
        }, .. } = projection
        else {
            return None;
        };
        let Node { kind: OperatorKind::Join {
            inner,
            method:
                JoinMethod::Hash {
                    inner: build,
                    outer,
                },
            condition,
            ..
        }, .. } = input.as_mut()
        else {
            return None;
        };
        if !matches!(inner, Inner::Table(_)) || outer.len() != 1
            || right.get(build.0) != Some(&self.build_column)
            || condition.output != JoinOutput::Matches || condition.lateral
            || condition.parent_width != 0 || !condition.on_probes.is_empty()
            || condition.left_nulls.is_some() || condition.predicates.len() > 1
            || !keys.iter().all(|key| matches!(items.get(key.slot.0), Some(Item::Forward(slot)) if slot.0 < left.len()))
        {
            return None;
        }
        let predicates = condition
            .predicates
            .iter()
            .map(|expr| {
                super::lateral_join::remap(expr, &|slot| {
                    if slot < left.len() {
                        Some(slot)
                    } else {
                        (slot == left.len() + build.0).then_some(left.len())
                    }
                })
            })
            .collect::<Option<Vec<_>>>()?;

        // The build input projects (join key, arguments...). The new build
        // output is (join key, states...). Leave every probe slot unchanged.
        let mut arguments = vec![Item::Forward(*build)];
        let mut columns = vec![self.key.clone()];
        let mut local = vec![Agg::GroupKey(InputSlot(0))];
        let mut output = vec![self.key];
        let mut projected = items.clone();
        let mut final_columns = input_layout.columns().to_vec();
        let mut final_calls = vec![];
        let mut procedures = self.procedures.iter();
        for expr in expressions.iter() {
            match expr {
                Agg::GroupKey(slot) => final_calls.push(Agg::GroupKey(*slot)),
                Agg::Call(call) => {
                    let oid = *procedures.next()?;
                    let argument = InputSlot(arguments.len());
                    let state = if let Some(slot) = call.unary_input() {
                        let Item::Forward(source) = items.get(slot.0)? else {
                            return None;
                        };
                        arguments.push(Item::Forward(InputSlot(source.0.checked_sub(left.len())?)));
                        columns.push(input_layout.column(slot.0)?.clone());
                        slot
                    } else if call.is_row_count() && oid == procedure::COUNT_STAR {
                        InputSlot(projected.len())
                    } else {
                        return None;
                    };
                    let (partial, combine, storage) = call.eager_calls(argument, state)?;
                    let item = Item::Forward(InputSlot(left.len() + local.len()));
                    let column = ColumnDesc::new(storage.sql_type(), true);
                    if state.0 == projected.len() {
                        projected.push(item);
                        final_columns.push(column.clone());
                    } else {
                        projected[state.0] = item;
                        final_columns[state.0] = column.clone();
                    }
                    output.push(column);
                    local.push(Agg::Call(partial));
                    final_calls.push(Agg::Call(combine));
                }
                _ => return None,
            }
        }
        if procedures.next().is_some() {
            return None;
        }

        let layout: Arc<RowLayout> = RowLayout::new(columns).into();
        if let Some(observe) = catalog.target_observer() {
            for (index, oid) in self.procedures.into_iter().enumerate() {
                observe(
                    &layout,
                    InputSlot(index + 1),
                    oid,
                    crate::physical_planner::TargetOrigin::Aggregate {
                        filter: None,
                        star: oid == procedure::COUNT_STAR,
                        order: Some(vec![]),
                    },
                );
            }
        }
        let old = std::mem::replace(
            inner,
            Inner::Query(Box::new(PhysicalPlan {
                root: Node::draft(OperatorKind::OneRow),
                output: RowLayout::new(output),
            })),
        );
        let mut source = Node::draft(OperatorKind::Projection {
            input: Box::new(super::outer_node(old)),
            expressions: Projection::from_items(arguments, 0),
        });
        let key = SortKey {
            slot: InputSlot(0),
            comparison: Default::default(),
            descending: false,
            nulls_first: false,
        };
        let hashed = catalog.hash_aggregation_enabled();
        if !hashed {
            source = Node::draft(OperatorKind::Sort {
                input: Box::new(source),
                input_layout: layout.clone(),
                keys: vec![key],
                presorted: 0,
                window_order: false,
            });
        }
        let Inner::Query(plan) = inner else {
            unreachable!()
        };
        plan.root = Node::draft(OperatorKind::Aggregate {
            input: Box::new(source),
            input_layout: layout,
            expressions: local,
            keys: vec![key],
            sets: vec![],
            hashed,
        });
        *build = InputSlot(0);
        condition.reuse = physical_plan::InnerReuse::EagerAggregate;
        condition.predicates = ExpressionGroup::predicates(predicates);
        *items = projected;
        *expressions = final_calls;
        *input_layout = RowLayout::new(final_columns).into();
        if let Some(sort_layout) = sort_layout {
            *sort_layout = input_layout.clone();
        }
        Some(())
    }
}
