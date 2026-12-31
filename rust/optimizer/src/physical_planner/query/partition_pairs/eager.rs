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

//! Push exact transitions below the last join in a partitioned self join.
//! For A.k = B.k = C.k every matching (B,C) has a matching A in the
//! same snapshot. This matters even for immutable arguments: evaluating
//! arithmetic for a pair discarded by the last join could raise an error.
use physical_plan::OperatorKind;
use super::*;
use physical_expr::{ExpressionGroup, PhysicalExpr, PhysicalExprKind};
use physical_plan::{AggregateExpr as Agg, Projection, ProjectionItem as Item, SortKey};
use sql_types::{postgres::builtins::procedure, Oid};
use std::sync::Arc;

pub(in super::super) struct Request {
    key: query::Var,
    procedures: Vec<Oid>,
}

fn equality<'a, 'sql>(
    node: &'a LogicalPlan<'sql>,
    index: usize,
) -> Option<(
    &'a LogicalPlan<'sql>,
    &'a query::RelationRef<'sql>,
    query::Var,
)> {
    let LogicalPlan::Join {
        left,
        right,
        conditions,
        kind: JoinKind::Inner,
        on_probes,
        lock: None,
    } = node
    else {
        return None;
    };
    let LogicalPlan::Scan { table, .. } = right.as_ref() else {
        return None;
    };
    let [test] = conditions.as_slice() else {
        return None;
    };
    if !on_probes.is_empty() || plain_scan(right) != Some(index) || !test.is_immutable() {
        return None;
    }
    let (key, column) = access::join_equality(test, RelationIndex(index))?;
    (key.column_type.sql_type.is_signed_integer() && key.catalog_id()?.0 == column)
        .then_some((left, table, key))
}

impl Request {
    pub(in super::super) fn choose(
        node: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
    ) -> Option<Self> {
        let (pair, last, link) = equality(node, 2)?;
        let (first, middle, key) = equality(pair, 1)?;
        let LogicalPlan::Scan { table, .. } = first else {
            return None;
        };
        if plain_scan(first) != Some(0)
            || link.catalog_id() != key.catalog_id()
            || [table, middle, last].iter().any(|source| {
                source.only || source.id != table.id || source.version != table.version
            })
            || !spec.group_sets.is_empty()
            || !spec.filter.is_empty()
            || !spec.having.is_empty()
            || !spec.group_parameters.is_empty()
            || spec.distinct
        {
            return None;
        }
        let mut procedures = vec![];
        for target in &spec.projection {
            if matches!(target.expression, Expr::Column(ColumnRef::Column(_))) {
                continue;
            }
            let Expr::Aggregate(call) = &target.expression else {
                return None;
            };
            let oid = call.function?.oid;
            if call.distinct
                || !call.order.is_empty()
                || call.filter.is_some()
                || !call
                    .arguments
                    .iter()
                    .all(|arg| arg.is_immutable() && !arg.uses_parameter())
                || !matches!(
                    oid,
                    procedure::SUM_INT2
                        | procedure::SUM_INT4
                        | procedure::SUM_INT8
                        | procedure::AVG_INT2
                        | procedure::AVG_INT4
                        | procedure::AVG_INT8
                        | procedure::COUNT_STAR
                        | procedure::COUNT_ANY
                )
            {
                return None;
            }
            procedures.push(oid);
        }
        (!procedures.is_empty()).then_some(Self { key, procedures })
    }

    pub(in super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
    ) -> Result<(), C::Error> {
        let [a, b, c] = slots else { return Ok(()) };
        if a != b || b != c {
            return Ok(());
        }
        let Some(id) = self.key.catalog_id() else {
            return Ok(());
        };
        let Some(index) = a.iter().position(|v| *v == id.0) else {
            return Ok(());
        };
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
            hashed,
        }, .. } = aggregate
        else {
            return Ok(());
        };
        let [key] = keys.as_slice() else {
            return Ok(());
        };
        if !sets.is_empty()
            || key.slot.0 != 0
            || key.comparison != Default::default()
            || !*hashed && !catalog.sort_enabled()
        {
            return Ok(());
        }
        let projection = match input.as_ref() {
            Node { kind: OperatorKind::Sort {
                input,
                presorted: 0,
                ..
            }, .. } if !*hashed => input.as_ref(),
            node if *hashed => node,
            _ => return Ok(()),
        };
        let Node { kind: OperatorKind::Projection {
            input: source,
            expressions:
                Projection::Expressions {
                    items,
                    memo_slots: 0,
                    ..
                },
        }, .. } = projection
        else {
            return Ok(());
        };
        let Some((pair, last)) = split(source) else {
            return Ok(());
        };
        let Some((first, middle)) = split(pair) else {
            return Ok(());
        };
        let Some(first) = shape::full_scan(first) else {
            return Ok(());
        };
        let Some(split) = Split::new(&self, items, input_layout, expressions, a.len(), index)
        else {
            return Ok(());
        };

        // Each alias has its own scan handles. A non-singleton group means
        // that an equal key might span several subpartitions.
        let routing = [Expr::Column(ColumnRef::Column(self.key))];
        let leaves = |table| -> Result<Option<Vec<_>>, C::Error> {
            let Some(parts) = catalog.grouping_partitions(table, &routing)? else {
                return Ok(None);
            };
            if parts.len() < 2 || parts.iter().any(|group| group.len() != 1) {
                return Ok(None);
            }
            Ok(Some(parts.into_iter().flatten().collect()))
        };
        let Some(probes) = leaves(first)? else {
            return Ok(());
        };
        let (Some(left), Some(right)) = (leaves(middle)?, leaves(last)?) else {
            return Ok(());
        };
        if probes.len() != left.len() || probes.len() != right.len() {
            return Ok(());
        }
        // Price the final join under uniform key frequencies. Both plans
        // form one pair join. The eager plan also groups those pairs and
        // probes only the resulting states.
        let mut regular = 0.;
        let mut eager = 0.;
        for (table, rows) in &probes {
            let (Some(distinct), _) = catalog.leaf_key(table, id.0)? else {
                return Ok(());
            };
            if distinct < 1. {
                return Ok(());
            }
            // Both grouping columns come from one row of the same
            // relation. There can be at most one state per source row.
            let state =
                size_of::<sql_function::AggregateState>() + 2 * size_of::<values::ScalarValue>();
            let overhead = 4 * (size_of::<usize>() + 3 * size_of::<Vec<u8>>());
            let bytes = rows * (overhead + state * split.local.len()) as f32
                + 2. * catalog.single_key_build_bytes(*rows as usize) as f32;
            if bytes > catalog.work_mem_bytes().unwrap_or_default() as f32 {
                return Ok(());
            }
            let fanout = rows / distinct;
            let pairs = rows * fanout;
            let groups = if split.disjoint { distinct } else { *rows };
            regular += pairs * fanout;
            eager += pairs + groups * (1. + fanout);
            if !*hashed {
                eager += pairs * pairs.log2() * 0.125;
            }
        }
        if eager >= regular {
            return Ok(());
        }

        if let Some(observe) = catalog.target_observer() {
            for (i, oid) in self.procedures.into_iter().enumerate() {
                observe(
                    &split.layout,
                    InputSlot(split.keys.len() + i),
                    oid,
                    crate::physical_planner::TargetOrigin::Aggregate {
                        filter: None,
                        star: oid == procedure::COUNT_STAR,
                        order: Some(vec![]),
                    },
                );
            }
        }
        let mut children = vec![];
        for (((probe, _), (left, _)), (right, _)) in probes.into_iter().zip(left).zip(right) {
            let child = split.branch(probe, left, right, *hashed);
            if *hashed && split.disjoint {
                children.push(Node::draft(OperatorKind::Aggregate {
                    input: Box::new(child),
                    input_layout: split.final_layout.clone(),
                    expressions: split.combine.clone(),
                    keys: keys.clone(),
                    sets: vec![],
                    hashed: true,
                }));
            } else {
                children.push(child)
            }
        }
        let append = Node::draft(OperatorKind::Append { children });
        if *hashed && split.disjoint {
            *aggregate = append;
        } else {
            *input_layout = split.final_layout;
            *expressions = split.combine;
            if let Node { kind: OperatorKind::Sort {
                input,
                input_layout: layout,
                ..
            }, .. } = input.as_mut()
            {
                **input = append;
                *layout = input_layout.clone();
            } else {
                **input = append
            }
        }
        Ok(())
    }
}

fn split<T, I>(node: &Node<T, I>) -> Option<(&Node<T, I>, &T)> {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(table),
        condition,
        method: JoinMethod::Hash { .. },
    }, .. } = node
    else {
        return None;
    };
    (condition.output == JoinOutput::Matches
        && condition.left_nulls.is_none()
        && !condition.lateral
        && condition.parent_width == 0
        && condition.on_probes.is_empty()
        && condition.predicates.len() <= 1)
        .then_some((outer, table))
}

struct Split {
    key: InputSlot,
    pair_test: ExpressionGroup,
    probe_test: ExpressionGroup,
    disjoint: bool,
    projection: Projection,
    layout: Arc<RowLayout>,
    keys: Vec<SortKey>,
    local: Vec<Agg>,
    output: RowLayout,
    final_projection: Projection,
    final_layout: Arc<RowLayout>,
    combine: Vec<Agg>,
}

impl Split {
    fn new(
        request: &Request,
        items: &[Item],
        input: &RowLayout,
        expressions: &[Agg],
        width: usize,
        index: usize,
    ) -> Option<Self> {
        let Item::Forward(group) = items.first()? else {
            return None;
        };
        let group_column = input.column(0)?.clone();
        if !group_column.sql_type.is_signed_integer() {
            return None;
        }
        let disjoint = group.0 % width == index;
        let map = |slot: usize| slot.checked_sub(width);
        let mut projected = vec![Item::Forward(InputSlot(if disjoint {
            index
        } else {
            map(group.0)?
        }))];
        for item in &items[1..] {
            projected.push(match item {
                Item::Forward(source) => Item::Forward(InputSlot(map(source.0)?)),
                Item::Compute { expr, result_type } => Item::Compute {
                    expr: super::super::lateral_join::remap(expr, &map)?,
                    result_type: result_type.clone(),
                },
                Item::Constant(..) => item.clone(),
            });
        }
        let mut columns = input.columns().to_vec();
        let route = if disjoint {
            InputSlot(0)
        } else {
            projected.push(Item::Forward(InputSlot(index)));
            columns.push(request.key.column_type.clone());
            InputSlot(columns.len() - 1)
        };
        let mut keys = vec![SortKey {
            slot: route,
            comparison: Default::default(),
            descending: false,
            nulls_first: false,
        }];
        let mut local = vec![Agg::GroupKey(route)];
        let mut output = vec![request.key.column_type.clone()];
        if !disjoint {
            keys.push(SortKey {
                slot: InputSlot(0),
                ..keys[0]
            });
            local.push(Agg::GroupKey(InputSlot(0)));
            output.push(group_column.clone());
        }
        let mut final_columns = vec![group_column];
        let mut forwarded = vec![Item::Forward(InputSlot(if group.0 < width {
            index
        } else {
            width + keys.len() - 1
        }))];
        let mut combine = vec![];
        for expression in expressions {
            match expression {
                Agg::GroupKey(InputSlot(0)) => combine.push(Agg::GroupKey(InputSlot(0))),
                Agg::Call(call) => {
                    let (partial, final_call) = call.parallel_calls(InputSlot(forwarded.len()))?;
                    let state = ColumnDesc::new(Oid::BYTEA.sql_type(), true);
                    forwarded.push(Item::Forward(InputSlot(width + local.len())));
                    local.push(Agg::Call(partial));
                    combine.push(Agg::Call(final_call));
                    output.push(state.clone());
                    final_columns.push(state);
                }
                _ => return None,
            }
        }
        if local.len() != keys.len() + request.procedures.len() {
            return None;
        }
        // A hash lookup can revert to a scan on a budget miss. Keep the
        // equality at both joins, including the relocated state key.
        let key = InputSlot(index);
        let equality = |build| {
            let column = |slot| PhysicalExpr::input(slot, request.key.column_type.sql_type.clone());
            let test = PhysicalExpr::try_new(
                PhysicalExprKind::NativeCompare(
                    query::Comparison::Eq,
                    None,
                    column(key),
                    column(InputSlot(width + build)),
                ),
                Oid::BOOL.sql_type(),
            )
            .ok()?;
            Some(ExpressionGroup::predicates(vec![test]))
        };
        Some(Self {
            key,
            pair_test: equality(index)?,
            probe_test: equality(0)?,
            disjoint,
            projection: Projection::from_items(projected, 0),
            layout: RowLayout::new(columns).into(),
            keys,
            local,
            output: RowLayout::new(output),
            final_projection: Projection::from_items(forwarded, 0),
            final_layout: RowLayout::new(final_columns).into(),
            combine,
        })
    }

    fn branch<T, I>(&self, probe: T, left: T, right: T, hashed: bool) -> Node<T, I> {
        let join = |outer, inner, build, predicates| Node::draft(OperatorKind::Join {
            outer: Box::new(outer_node(Inner::Table(outer))),
            inner,
            method: JoinMethod::Hash {
                outer: vec![self.key],
                inner: build,
            },
            condition: JoinCondition {
                output: JoinOutput::Matches,
                left_nulls: None,
                lateral: false,
                parent_width: 0,
                on_probes: vec![],
                predicates,
                reuse: InnerReuse::Scan,
            },
        });
        let mut source = Node::draft(OperatorKind::Projection {
            input: Box::new(join(
                left,
                Inner::Table(right),
                self.key,
                self.pair_test.clone(),
            )),
            expressions: self.projection.clone(),
        });
        if !hashed {
            source = Node::draft(OperatorKind::Sort {
                input: Box::new(source),
                input_layout: self.layout.clone(),
                keys: self.keys.clone(),
                presorted: 0,
                window_order: false,
            });
        }
        let partial = Node::draft(OperatorKind::Aggregate {
            input: Box::new(source),
            input_layout: self.layout.clone(),
            keys: self.keys.clone(),
            expressions: self.local.clone(),
            sets: vec![],
            hashed,
        });
        let states = Inner::Query(Box::new(PhysicalPlan {
            root: partial,
            output: self.output.clone(),
        }));
        Node::draft(OperatorKind::Projection {
            input: Box::new(join(probe, states, InputSlot(0), self.probe_test.clone())),
            expressions: self.final_projection.clone(),
        })
    }
}
