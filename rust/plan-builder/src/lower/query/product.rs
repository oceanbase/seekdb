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

use super::{input, LogicalOperator, PhysicalExprBuilder, PlanCatalog, ProjectionSpec, Unsupported};
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator, PhysicalPlan,
    Projection, ProjectionItem,
};
use query::Predicate;
use optimizer::physical_planner::join::projection::Product;
use sql_types::{RowLayout, SqlType};
use std::collections::BTreeMap;

pub(super) use optimizer::physical_planner::join::hash::local_filter;

pub(super) fn build<C: PlanCatalog>(
    path: Product,
    mut node: LogicalOperator<'_>,
    spec: &mut ProjectionSpec<'_>,
    catalog: &mut C,
    parameters: &mut BTreeMap<usize, SqlType>,
) -> Result<(Operator<C::Table, C::Index>, usize), C::Error> {
    let mut scans = Vec::new();
    while let LogicalOperator::Join { left, right, .. } = node {
        scans.push(*right);
        node = *left;
    }
    scans.push(node);
    let width = scans.len();
    let mut inputs = Vec::with_capacity(width);
    for (pos, scan) in scans.into_iter().rev().enumerate() {
        let mut slots = vec![&[][..]; width];
        slots[pos] = &[0];
        let mut bindings = PhysicalExprBuilder::join(slots);
        let mut predicates = Vec::new();
        for p in spec.filter.iter().filter(|p| local_filter(p) == Some(pos)) {
            predicates.push(bindings.predicate(p)?);
        }
        let Inner::Query(plan) = input(scan, &[], &[], &[], catalog, parameters)?.source else {
            return Err(Unsupported.into());
        };
        let PhysicalPlan { mut root, output } = *plan;
        let Operator::FunctionScan { .. } = &root else {
            return Err(Unsupported.into());
        };
        if !predicates.is_empty() {
            root = Operator::Filter {
                input: Box::new(root),
                predicates: physical_expr::ExpressionGroup::predicates(predicates),
            };
        }
        inputs.push(Some(PhysicalPlan { root,output }));
    }
    spec.hash_distinct=path.hash_distinct;
    let mut take=|relation:usize|inputs.get_mut(relation).and_then(Option::take).ok_or(Unsupported);
    let mut plan=take(path.first)?;
    let mut order=vec![path.first];
    for step in path.steps{
        let next=step.relation;
        let other=take(next)?;
        let materialize=step.replay_prefix;
        let (outer, inner) = if materialize {
            order.insert(0, next);
            (other, plan)
        } else {
            order.push(next);
            (plan, other)
        };
        let output = RowLayout::new(
            outer
                .output
                .columns()
                .iter()
                .chain(inner.output.columns())
                .cloned()
                .collect(),
        );
        let root = Operator::Join {
            outer: Box::new(outer.root),
            inner: Inner::Query(Box::new(inner)),
            method: JoinMethod::NestedLoop { probe: None },
            condition: JoinCondition {
                reuse: if materialize {
                    InnerReuse::Materialize
                } else {
                    InnerReuse::Scan
                },
                on_probes: Vec::new(),
                predicates: Default::default(),
                output: JoinOutput::Matches,
                left_nulls: None,
                lateral: false,
                parent_width: 0,
            },
        };
        plan = PhysicalPlan { root, output };
    }
    // Restore the original range slots for expressions above the join.
    let mut items = vec![physical_expr::InputSlot(0); width];
    for (slot, pos) in order.into_iter().enumerate() {
        items[pos] = physical_expr::InputSlot(slot);
    }
    let expressions = Projection::from_items(items.into_iter().map(ProjectionItem::Forward).collect(), 0);
    Ok((
        Operator::Projection {
            input: Box::new(plan.root),
            expressions,
        },
        width,
    ))
}

/// Buffer the smaller scan for an unparameterized product, including
/// the first pair of a longer join. Restore SQL slots before testing ON.
pub(super) fn buffer_left<T,I>(root:Operator<T,I>, lhs:usize, rhs:usize) -> Operator<T,I> {
    use physical_plan::{Operator as Node, ScanAccess, PrimaryScan, PrimaryKeySelection};
    let Node::Join {outer, inner:Inner::Table(right), method:JoinMethod::NestedLoop{probe:None}, mut condition} = root
        else {return root};
    let Node::Scan{table:left,access:ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full))} = *outer else {
        return Node::Join{outer,inner:Inner::Table(right),method:JoinMethod::NestedLoop{probe:None},condition};
    };
    let predicates = std::mem::take(&mut condition.predicates);
    condition.reuse=InnerReuse::Materialize;
    let join=Node::Join{
        outer:Box::new(super::outer_node(Inner::Table(right))),inner:Inner::Table(left),
        method:JoinMethod::NestedLoop{probe:None},condition,
    };
    let items = (rhs..rhs+lhs).chain(0..rhs)
        .map(|slot| ProjectionItem::Forward(physical_expr::InputSlot(slot))).collect();
    let projection=Node::Projection{input:Box::new(join),expressions:Projection::from_items(items, 0)};
    if predicates.is_empty() {projection} else {Node::Filter{input:Box::new(projection), predicates}}
}

pub(super) fn build_reversed<C: PlanCatalog>(
    node: LogicalOperator<'_>,
    spec: &mut ProjectionSpec<'_>,
    catalog: &mut C,
    parameters: &mut BTreeMap<usize, SqlType>,
    quals: Option<&super::LoopQuals>,
) -> Result<
    (
        Operator<C::Table, C::Index>,
        Vec<Vec<u64>>,
        Vec<super::ColumnOrigin>,
    ),
    C::Error,
> {
    let LogicalOperator::Join { left, right, .. } = node else {
        return Err(Unsupported.into());
    };
    let filter_outer = matches!(&*right, LogicalOperator::Scan { table, .. }
        if table.id == catalog_types::Oid::INVALID && !spec.filter.is_empty());
    let left = input(*left, &[], &[], &[], catalog, parameters)?;
    let right = input(*right, &[], &[], &[], catalog, parameters)?;
    let (left, right) = if let Some(loops) = quals {
        let mut restrict = |scan, i: usize| {
            let tests = &loops.local[i];
            if tests.is_empty() { Ok(scan) } else { filtered_scan::<C>(scan, i, tests, parameters) }
        };
        (restrict(left, 0)?, restrict(right, 1)?)
    } else { (left, right) };
    let mut outer = super::outer_node(right.source);
    if filter_outer {
        let mut bindings = PhysicalExprBuilder::join(vec![&[], &right.slots]);
        let predicates = spec.filter.drain(..).map(|p| bindings.predicate(&p)).collect::<Result<_, _>>()?;
        parameters.extend(bindings.parameter_types());
        outer = Operator::Filter { input: Box::new(outer), predicates: physical_expr::ExpressionGroup::predicates(predicates)};
    }
    let outer_width = right.slots.len();
    let width = outer_width + left.slots.len();
    // Compile the left predicates at their physical offset after the right columns.
    let prefix = [right.slots];
    let local = [left.slots];
    let mut bindings = if quals.is_none() {
        PhysicalExprBuilder::correlated(&[&prefix], &local)
    } else {
        PhysicalExprBuilder::join(vec![&local[0], &prefix[0]])
    };
    let mut predicates = Vec::new();
    for p in spec.filter.drain(..) {
        let expr = bindings.predicate(&p)?;
        predicates.push(if quals.is_none() {
            expr
        } else {
            super::lateral_join::remap(&expr, &|s| Some((s + outer_width) % width))
                .ok_or(Unsupported)?
        });
    }
    parameters.extend(bindings.parameter_types());
    let join = Operator::Join {
        outer: Box::new(outer),
        inner: left.source,
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            reuse: if quals.is_some_and(|q| !q.materialize) {
                InnerReuse::Scan
            } else if predicates.is_empty() || quals.is_some() {
                InnerReuse::Materialize
            } else {
                InnerReuse::Filtered { outer_width }
            },
            on_probes: Vec::new(),
            predicates: physical_expr::ExpressionGroup::predicates(predicates),
            output: JoinOutput::Matches,
            left_nulls: None,
            lateral: false,
            parent_width: 0,
        },
    };
    let items = (outer_width..width)
        .chain(0..outer_width)
        .map(|slot| ProjectionItem::Forward(physical_expr::InputSlot(slot)))
        .collect();
    let root = Operator::Projection {
        input: Box::new(join),
        expressions: Projection::from_items(items, 0),
    };
    Ok((
        root,
        local.into_iter().chain(prefix).collect(),
        vec![left.origin, right.origin],
    ))
}

/// Buffer a repeatedly scanned, independent side of a Cartesian product.
/// The executor can fall back to rescanning if the buffer would exceed its budget.
pub(super) fn reuse_cross_input<T,I>(mut node: &mut Operator<T,I>) {
    while let Operator::Projection {input,..} = node {
        node = input;
    }
    if let Operator::Join {
        inner: Inner::Table(_), method: JoinMethod::NestedLoop { probe: None }, condition, ..
    } = node {
        if !condition.lateral && condition.predicates.is_empty() && condition.on_probes.is_empty()
            && condition.output == JoinOutput::Matches && condition.left_nulls.is_none()
            && matches!(condition.reuse, InnerReuse::Scan) {
            condition.reuse = InnerReuse::Materialize;
        }
    }
}

pub(super) fn startup(filters: &[Predicate]) -> Option<std::sync::Arc<physical_expr::PhysicalExpr>> {
    let [p] = filters else { return None };
    if p.any_child(|e| e.depends_on_row() || e.references_outer() || e.uses_parameter()) {
        return None;
    }
    let expr = PhysicalExprBuilder::join(vec![]).predicate(p).ok()?;
    physical_expr::startup_test(&expr).then_some(expr)
}

// Evaluate the gate before opening either input. Drive the product from
// the preserved table, replay the optional side and restore SQL order.
pub(super) fn gate_right<T, I>(
    root: Operator<T, I>,
    columns: &mut Vec<sql_types::ColumnDesc>,
    right_width: usize,
    test: std::sync::Arc<physical_expr::PhysicalExpr>,
    filters: &mut Vec<Predicate>,
) -> Operator<T, I> {
    use physical_plan::Operator as Node;
    let Node::Join {
        outer,
        inner: Inner::Table(table),
        method: JoinMethod::NestedLoop { probe: None },
        mut condition,
    } = root
    else {
        return root;
    };
    let width = columns.len();
    condition.reuse = InnerReuse::Materialize;
    condition.left_nulls = None;
    condition.output = JoinOutput::PreserveLeft { null_width: width };
    condition.predicates = Default::default();
    let join = Node::Join {
        outer: Box::new(super::outer_node(Inner::Table(table))),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: *outer,
            output: sql_types::RowLayout::new(std::mem::take(columns)),
        })),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    };
    filters.clear();
    let input = Node::Filter {
        input: Box::new(join),
        predicates: physical_expr::ExpressionGroup::predicates(vec![test]),
    };
    let items = (right_width..right_width + width)
        .chain(0..right_width)
        .map(|i| ProjectionItem::Forward(physical_expr::InputSlot(i)))
        .collect();
    Node::Projection {
        input: Box::new(input),
        expressions: Projection::from_items(items, 0),
    }
}

/// A join predicate consisting of a comparison of parent slots and
/// constants is fixed for one invocation of the correlated subplan.
/// The join condition sees a prefixed row, the startup filter sees only
/// EvalContext::outer, so convert those offsets explicitly.
pub(super) fn gate_parameter<T, I>(mut node: Operator<T, I>) -> Operator<T, I> {
    use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};
    let Operator::Join {
        outer,
        inner,
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    } = &mut node
    else {
        return node;
    };
    if condition.lateral
        || condition.parent_width == 0
        || condition.left_nulls.is_some()
        || !condition.on_probes.is_empty()
        || !matches!(condition.reuse, InnerReuse::Scan)
    {
        return node;
    }
    if matches!(condition.output, JoinOutput::PreserveLeft { .. }) {
        if gated(inner)
            || matches!((&**outer, &*inner),
            (Operator::Join{inner:first,..},Inner::Table(_)) if gated(first))
        {
            condition.reuse = InnerReuse::Materialize;
        }
        return node;
    }
    if !matches!(condition.output, JoinOutput::Matches) || !matches!(inner, Inner::Table(_)) {
        return node;
    }
    let [test] = condition.predicates.as_slice() else {
        return node;
    };
    let mut parent = false;
    let mapped = test
        .try_map_children(|expr| match expr.kind() {
            Kind::Input(slot) if slot.0 < condition.parent_width => {
                parent = true;
                PhysicalExpr::try_new(Kind::OuterInput(*slot), expr.result_type().clone())
                    .map_err(|_| ())
            }
            Kind::Constant(_) => Ok(expr),
            _ => Err(()),
        });
    let Ok(kind) = mapped else { return node };
    let Ok(test) = PhysicalExpr::try_new(kind, test.result_type().clone()) else {
        return node;
    };
    if !parent || !physical_expr::startup_test(&test) {
        return node;
    }
    condition.predicates = Default::default();
    condition.reuse = InnerReuse::Materialize;
    Operator::Filter {
        input: Box::new(node),
        predicates: physical_expr::ExpressionGroup::predicates(vec![test]),
    }
}

fn gated<T, I>(source: &Inner<T, I>) -> bool {
    matches!(source,Inner::Query(q)
        if matches!(&q.root,Operator::Filter{input,predicates}
            if matches!(**input,Operator::Join{..}) && predicates.len()==1
                && physical_expr::startup_test(&predicates[0])))
}

// EXISTS can stop on the first preserved tuple. Avoid building the
// entire last hash table before seeing whether the parent gate opens.
pub(super) fn first_match<T, I>(root: &mut Operator<T, I>) {
    let Operator::Join {
        outer,
        inner: Inner::Table(_),
        condition,
        method,
    } = root
    else {
        return;
    };
    if matches!(method, JoinMethod::Hash { .. })
        && condition.predicates.len() == 1
        && condition.on_probes.is_empty()
        && condition.left_nulls.is_none()
        && !condition.lateral
        && matches!(condition.output, JoinOutput::PreserveLeft { .. })
        && matches!(&**outer,Operator::Join{inner,..} if gated(inner))
    {
        *method = JoinMethod::NestedLoop { probe: None };
        condition.reuse = InnerReuse::Materialize;
    }
}

/// Move an immutable conjunction below the buffer only if every input
/// slot belongs to that buffer. Keep the original predicates on failure.
pub(super) fn filter_buffer<T, I>(
    inner: &mut Inner<T, I>,
    prefix: usize,
    predicates: Vec<std::sync::Arc<physical_expr::PhysicalExpr>>,
) -> Vec<std::sync::Arc<physical_expr::PhysicalExpr>> {
    let Inner::Query(plan) = inner else {
        return predicates;
    };
    let Some(local) = predicates
        .iter()
        .map(|p| super::lateral_join::remap(p, &|s| s.checked_sub(prefix)))
        .collect::<Option<Vec<_>>>()
    else {
        return predicates;
    };
    let input = std::mem::replace(&mut plan.root, Operator::OneRow);
    plan.root = Operator::Filter {
        input: Box::new(input),
        predicates: physical_expr::ExpressionGroup::predicates(local),
    };
    vec![]
}

pub(super) fn filtered_scan<C: PlanCatalog>(
    input: super::Input<C::Table, C::Index>,
    pos: usize,
    tests: &[Predicate],
    params: &mut std::collections::BTreeMap<usize, SqlType>,
) -> Result<super::Input<C::Table, C::Index>, C::Error> {
    let mut columns = vec![];
    input.append_columns(&mut columns)?;
    let mut layout = vec![&[][..]; pos];
    layout.push(&input.slots);
    let mut bindings = PhysicalExprBuilder::join(layout);
    let predicates = tests
        .iter()
        .map(|p| bindings.predicate(p))
        .collect::<Result<_, _>>()?;
    params.extend(bindings.parameter_types());
    let root = Operator::Filter {
        input: Box::new(super::outer_node(input.source)),
        predicates: physical_expr::ExpressionGroup::predicates(predicates),
    };
    let source = Inner::Query(Box::new(PhysicalPlan {
        root,
        output: RowLayout::new(columns),
    }));
    Ok(super::Input { source, ..input })
}

// The bound parent tuple has the same slot layout as the prefix.
// A one-row projection needs neither a loop nor a null-extension buffer.
pub(super) fn lateral_row<T, I>(inner: &Inner<T, I>, width: usize) -> Option<Projection> {
    let Inner::Query(plan) = inner else {
        return None;
    };
    let Operator::Projection {
        input,
        expressions: Projection::Expressions { items, memo_slots, .. },
    } = &plan.root
    else {
        return None;
    };
    if !matches!(input.as_ref(),Operator::BindOuter{input} if matches!(input.as_ref(),Operator::OneRow))
    {
        return None;
    }
    let fields = (0..width)
        .map(|i| ProjectionItem::Forward(physical_expr::InputSlot(i)))
        .chain(items.iter().cloned())
        .collect();
    Some(Projection::from_items(fields, *memo_slots))
}
