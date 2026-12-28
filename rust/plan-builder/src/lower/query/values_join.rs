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

//! Use a small independent VALUES relation as the driving side of an
//! index join. Deduplicate complete membership keys, never base rows.
use super::{Input, PlanCatalog, Unsupported};
use physical_expr::{InputSlot, PhysicalExpr, PhysicalExprKind as Kind};
use physical_plan::{
    AggregateExpr, IndexNestedLoopJoin, IndexProbe, Inner, InnerReuse, JoinCondition, JoinOutput,
    Operator as Node, Projection, ProjectionItem, SortKey, SubqueryTest,
};
use query::{ColumnRef, Expr};
use std::sync::Arc;

// Keep the catalog comparisons, including the residual columns of a
// row IN. The VALUES fields now precede the heap fields in the join.
fn rebind(expr: &PhysicalExpr, width: usize, keys: usize) -> Option<Arc<PhysicalExpr>> {
    let Kind::Call {
        function,
        arguments,
        site,
        volatility,
    } = expr.kind()
    else {
        return None;
    };
    let [lhs, rhs] = arguments.as_ref() else {
        return None;
    };
    let l = lhs.input_slot()?.0;
    let r = rhs.input_slot()?.0.checked_sub(width)?;
    if l >= width || r >= keys {
        return None;
    }
    PhysicalExpr::try_new(
        Kind::Call {
            function: function.clone(),
            site: *site,
            volatility: *volatility,
            arguments: Box::new([
                PhysicalExpr::input(InputSlot(keys + l), lhs.result_type().clone()),
                PhysicalExpr::input(InputSlot(r), rhs.result_type().clone()),
            ]),
        },
        expr.result_type().clone(),
    )
    .ok()
}

pub(super) struct BoundProbe<I> {
    index: I,
    checks: Vec<Arc<PhysicalExpr>>,
    sorted: bool,
    already_sorted: bool,
    ordered: bool,
    width: usize,
}

pub(super) fn bind<C: PlanCatalog>(
    selected: optimizer::physical_planner::subquery::ValuesProbe,
    catalog: &C,
    outer: &Node<C::Table, C::Index>,
    inner: &Input<C::Table, C::Index>,
    test: &SubqueryTest,
    columns: &[u64],
) -> Result<BoundProbe<C::Index>, C::Error> {
    use optimizer::physical_planner::subquery::Deduplicate;
    let width = columns.len();
    let table = super::shape::full_scan(outer).ok_or(Unsupported)?;
    let Inner::Query(plan) = &inner.source else {
        return Err(Unsupported.into());
    };
    let SubqueryTest::Quantified {
        comparison,
        membership,
        pair,
        any: true,
        ..
    } = test
    else {
        return Err(Unsupported.into());
    };
    let keys = plan.output.len();
    let slot = match (keys, membership, pair) {
        (1, Some((l, InputSlot(0))), _) => *l,
        (2, _, Some([(l, InputSlot(0)), (_, InputSlot(1))])) => *l,
        _ => return Err(Unsupported.into()),
    };
    if columns.get(slot.0) != Some(&selected.column) {
        return Err(Unsupported.into());
    }
    let fields = match comparison.kind() {
        Kind::And(parts) => parts.as_slice(),
        _ => std::slice::from_ref(comparison),
    };
    let checks = fields
        .iter()
        .map(|p| rebind(p, width, keys))
        .collect::<Option<Vec<_>>>()
        .ok_or(Unsupported)?;
    Ok(BoundProbe {
        index: catalog.bind_index(table, selected.index)?,
        checks,
        width,
        sorted: !matches!(selected.unique, Deduplicate::Hash),
        already_sorted: matches!(selected.unique, Deduplicate::Presorted),
        ordered: selected.ordered,
    })
}

impl<I> BoundProbe<I> {
    pub(super) fn apply<T>(
        self,
        outer: Node<T, I>,
        inner: Inner<T, I>,
        spec: &mut crate::lower::builder::ProjectionSpec<'_>,
    ) -> Result<Node<T, I>, Unsupported> {
        let Node::Scan { table, .. } = outer else {
            return Err(Unsupported);
        };
        let Inner::Query(plan) = inner else {
            return Err(Unsupported);
        };
        let width = plan.output.len();
        let layout = Arc::new(plan.output);
        let keys = (0..width)
            .map(|i| SortKey {
                slot: InputSlot(i),
                descending: false,
                nulls_first: false,
                comparison: Default::default(),
            })
            .collect::<Vec<_>>();
        let mut input = plan.root;
        if self.sorted {
            if !self.already_sorted {
                input = Node::Sort {
                    input: Box::new(input),
                    keys: keys.clone(),
                    input_layout: layout.clone(),
                    presorted: 0,
                    window_order: false,
                };
            }
            input = Node::Distinct {
                input: Box::new(input),
                keys,
                input_layout: layout,
            };
            if self.ordered {
                spec.input_order = vec![0];
            }
        } else {
            input = Node::Aggregate {
                hashed: true,
                input: Box::new(input),
                input_layout: layout,
                keys,
                sets: Vec::new(),
                expressions: (0..width)
                    .map(|i| AggregateExpr::GroupKey(InputSlot(i)))
                    .collect(),
            };
        }
        let join = Node::IndexNestedLoopJoin(IndexNestedLoopJoin {
            outer: Box::new(input),
            inner: IndexProbe {
                table,
                index: self.index,
            },
            outer_slot: InputSlot(0),
            suffix: None,
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                on_probes: Vec::new(),
                lateral: false,
                parent_width: 0,
                predicates: physical_expr::ExpressionGroup::predicates(self.checks),
                output: JoinOutput::Matches,
                left_nulls: None,
            },
        });
        Ok(Node::Projection {
            input: Box::new(join),
            expressions: Projection::from_items(
                (width..width + self.width)
                    .map(|i| ProjectionItem::Forward(InputSlot(i)))
                    .collect(),
                0,
            ),
        })
    }
}

/// A regular join must retain duplicate VALUES rows. Unlike a membership
/// probe, it also exposes the driving column to the parent projection.
pub(super) fn direct<C: PlanCatalog>(
    index: sql_types::Oid,
    catalog: &C,
    root: Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
) -> Result<Node<C::Table, C::Index>, C::Error> {
    let [base, values] = slots else {
        return Err(Unsupported.into());
    };
    if values.len() != 1 {
        return Err(Unsupported.into());
    }
    let Node::Join {
        outer,
        inner: Inner::Query(input),
        condition,
        ..
    } = root
    else {
        return Err(Unsupported.into());
    };
    let Node::Scan { table, .. } = *outer else {
        return Err(Unsupported.into());
    };
    let index = catalog.bind_index(&table, index)?;
    let join = Node::IndexNestedLoopJoin(IndexNestedLoopJoin {
        outer: Box::new(input.root),
        inner: IndexProbe { table, index },
        outer_slot: InputSlot(0),
        suffix: None,
        condition,
    });
    // Restore the original FROM order before the existing predicate
    // checks the indexed matches and the SELECT list reads either side.
    let items = (1..=base.len())
        .chain([0])
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    Ok(Node::Projection {
        input: Box::new(join),
        expressions: Projection::from_items(items, 0),
    })
}

/// Apply an immutable scan restriction before joining. When filtering
/// the right input, use it as the streaming probe side so the rejected
/// rows never enter a hash bucket. Restore FROM order for the caller.
pub(super) fn filter_probe<T, I>(
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    filters: &mut Vec<query::Predicate>,
) -> Result<(), crate::lower::PlanBuildError> {
    use physical_plan::JoinMethod;
    let [left, right] = slots else { return Ok(()) };
    let Node::Join {
        outer,
        inner: Inner::Table(_),
        method: JoinMethod::Hash {
            outer: build_keys, ..
        },
        condition,
    } = root
    else {
        return Ok(());
    };
    if super::shape::full_scan(outer).is_none()
        || condition.output != JoinOutput::Matches
        || condition.left_nulls.is_some()
        || condition.lateral
        || !condition.on_probes.is_empty()
        || build_keys.len() != 1
        || condition.predicates.len() != 1
    {
        return Ok(());
    }
    let [filter] = filters.as_slice() else {
        return Ok(());
    };
    if !filter.is_immutable() {
        return Ok(());
    }
    let mut local = filter.clone();
    let query::Predicate::Truth(Expr::Call {
        function: query::Function::ArrayComparison { .. },
        operands,
        ..
    }) = &mut local
    else {
        return Ok(());
    };
    let [Expr::Column(ColumnRef::Column(v)), Expr::Literal(_)] = operands.as_mut() else {
        return Ok(());
    };
    let side = v.relation.0;
    if side > 1 {
        return Ok(());
    }
    v.relation.0 = 0;
    let predicate =
        super::PhysicalExprBuilder::join(vec![slots[side].as_slice()]).predicate(&local)?;
    if side == 0 {
        let scan = std::mem::replace(outer.as_mut(), Node::OneRow);
        **outer = Node::Filter {
            input: Box::new(scan),
            predicates: physical_expr::ExpressionGroup::predicates(vec![predicate]),
        };
        filters.clear();
        return Ok(());
    }
    let Some(equality) = rebind(&condition.predicates[0], left.len(), right.len()) else {
        return Ok(());
    };
    let Node::Join {
        outer,
        inner: Inner::Table(table),
        method: JoinMethod::Hash { outer: keys, inner },
        mut condition,
    } = std::mem::replace(root, Node::OneRow)
    else {
        unreachable!()
    };
    let Node::Scan { table: build, .. } = *outer else {
        unreachable!()
    };
    condition.predicates = physical_expr::ExpressionGroup::predicates(vec![equality]);
    let probe = Node::Filter {
        input: Box::new(super::outer_node(Inner::Table(table))),
        predicates: physical_expr::ExpressionGroup::predicates(vec![predicate]),
    };
    let join = Node::Join {
        outer: Box::new(probe),
        inner: Inner::Table(build),
        method: JoinMethod::Hash {
            outer: vec![inner],
            inner: keys[0],
        },
        condition,
    };
    let items = (right.len()..right.len() + left.len())
        .chain(0..right.len())
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    *root = Node::Projection {
        input: Box::new(join),
        expressions: Projection::from_items(items, 0),
    };
    filters.clear();
    Ok(())
}

/// A single constant on the preserved side of a RIGHT JOIN can drive
/// the scan. Apply the equality to the function output, then restore the
/// original left-to-right slots before exposing the row to the parent.
pub(super) fn preserve_constant<T, I>(
    root: Node<T, I>,
    columns: Vec<sql_types::ColumnDesc>,
) -> Node<T, I> {
    use physical_plan::{JoinMethod, PhysicalPlan};
    fn restriction<T, I>(node: &Node<T, I>, width: usize) -> Option<Arc<PhysicalExpr>> {
        let Node::Join {
            outer,
            inner: Inner::Query(rhs),
            condition,
            ..
        } = node
        else {
            return None;
        };
        if !matches!(outer.as_ref(), Node::FunctionScan { .. })
            || condition.left_nulls != Some(width)
            || !matches!(condition.output, JoinOutput::Matches)
            || !condition.on_probes.is_empty()
            || condition.lateral
            || condition.parent_width != 0
        {
            return None;
        }
        let Node::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        } = &rhs.root
        else {
            return None;
        };
        let [ProjectionItem::Constant(value)] = items.as_slice() else {
            return None;
        };
        if !matches!(**input, Node::OneRow) {
            return None;
        }
        let [test] = condition.predicates.as_slice() else {
            return None;
        };
        match test.kind() {
            Kind::NativeCompare(query::Comparison::Eq, ..) => (),
            Kind::Call { function, .. } if function.comparison() == Some(query::Comparison::Eq) => {
                ()
            }
            _ => return None,
        }
        let mut seen = [false; 2];
        let kind = test
            .try_map_children(|child| {
                let i = child.input_slot().ok_or(())?.0;
                if i > width || !child.result_type().is_signed_integer() {
                    return Err(());
                }
                seen[usize::from(i == width)] = true;
                Ok(if i == width {
                    PhysicalExpr::constant(value.clone(), child.result_type().clone())
                } else {
                    child
                })
            })
            .ok()?;
        if !seen.into_iter().all(|b| b) {
            return None;
        }
        PhysicalExpr::try_new(kind, test.result_type().clone()).ok()
    }
    let width = columns.len();
    let Some(test) = restriction(&root, width) else {
        return root;
    };
    let Node::Join {
        outer,
        inner: Inner::Query(rhs),
        mut condition,
        ..
    } = root
    else {
        unreachable!()
    };
    condition.left_nulls = None;
    condition.output = JoinOutput::PreserveLeft { null_width: width };
    condition.reuse = InnerReuse::Scan;
    condition.predicates = Default::default();
    let join = Node::Join {
        outer: Box::new(rhs.root),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: Node::Filter {
                input: outer,
                predicates: physical_expr::ExpressionGroup::predicates(vec![test]),
            },
            output: sql_types::RowLayout::new(columns),
        })),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    };
    let items = (1..=width)
        .chain([0])
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    Node::Projection {
        input: Box::new(join),
        expressions: Projection::from_items(items, 0),
    }
}
