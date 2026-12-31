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

//! If a strict filter equates an output expression to the join key,
//! ordered leaf joins also deliver the expression in order. A restricted
//! cross-product input can then be replayed without disturbing that order.
use physical_plan::OperatorKind;
use super::super::{lateral_join::remap, ordered_union};
use super::*;
use physical_plan::{
    HeapFetch, IndexNestedLoopJoin, IndexProbe, IndexSearch, Projection, ProjectionItem as Item,
    ScanAccess, TupleSearch,
};
use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};
use values::ScalarValue;

pub(in super::super) fn candidate(node: &LogicalPlan<'_>) -> bool {
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Left | JoinKind::Inner,
        lock: None,
        on_probes,
        ..
    } = node
    else {
        return false;
    };
    if !on_probes.is_empty() || plain_scan(left) != Some(0) {
        return false;
    }
    let LogicalPlan::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = right.as_ref()
    else {
        return false;
    };
    let LogicalPlan::Project {
        input,
        columns,
        final_outputs,
        ..
    } = input.as_ref()
    else {
        return false;
    };
    final_outputs.is_empty()
        && columns
            .iter()
            .all(|c| c.expression.is_immutable() && !c.expression.contains_set_returning_call())
        && matches!(
            input.as_ref(),
            LogicalPlan::Join {
                kind: JoinKind::Inner,
                ..
            }
        )
}

fn same(a: &PhysicalExpr, b: &PhysicalExpr) -> bool {
    if a.result_type() != b.result_type() || !a.result_type().is_signed_integer() {
        return false;
    }
    match (a.kind(), b.kind()) {
        (Kind::Input(x), Kind::Input(y)) => x == y,
        (Kind::Constant(x), Kind::Constant(y)) => {
            matches!((x.as_i64(),y.as_i64()),(Ok(Some(m)),Ok(Some(n))) if m==n)
        }
        (
            Kind::Call {
                function: f,
                arguments: x,
                ..
            },
            Kind::Call {
                function: g,
                arguments: y,
                ..
            },
        ) => f == g && x.len() == y.len() && x.iter().zip(y.iter()).all(|(a, b)| same(a, b)),
        _ => false,
    }
}

fn equals(e: &PhysicalExpr) -> Option<(&PhysicalExpr, &PhysicalExpr)> {
    let Kind::Call {
        function,
        arguments,
        ..
    } = e.kind()
    else {
        return None;
    };
    if !function.is_strict() || function.comparison() != Some(query::Comparison::Eq) {
        return None;
    }
    let [a, b] = arguments.as_ref() else {
        return None;
    };
    if !a.result_type().is_signed_integer() || a.result_type() != b.result_type() {
        return None;
    }
    Some((a, b))
}

fn path<T, I>(table: T, index: I, value: Option<ScalarValue>) -> Node<T, I> {
    let heap = if value.is_some() {
        HeapFetch::Member {
            position: 0,
            covered: true,
        }
    } else {
        HeapFetch::Ordered
    };
    Node::draft(OperatorKind::Scan {
        table,
        access: ScanAccess::Secondary {
            index,
            key: IndexSearch::Tuple(TupleSearch {
                heap: Some(heap),
                comparison: query::Comparison::Eq,
                bound: value.into_iter().collect(),
                bitmap: false,
            }),
        },
    })
}

fn condition<T, I>() -> JoinCondition<T, I> {
    JoinCondition {
        output: JoinOutput::Matches,
        predicates: Default::default(),
        on_probes: vec![],
        left_nulls: None,
        parent_width: 0,
        lateral: false,
        reuse: InnerReuse::Scan,
    }
}

pub(in super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    columns: &[ColumnDesc],
) -> Result<(), C::Error> {
    let [l, r] = slots else { return Ok(()) };
    let w = l.len();
    if columns.len() != w + r.len() {
        return Ok(());
    }
    let Node { kind: OperatorKind::Sort {
        input,
        keys,
        input_layout,
        presorted: 0,
        window_order: false,
    }, .. } = &*root
    else {
        return Ok(());
    };
    let [order] = keys.as_slice() else {
        return Ok(());
    };
    if order.slot.0 != 0
        || order.descending
        || order.nulls_first
        || !matches!(order.comparison, sql_types::query::SortComparison::Default)
    {
        return Ok(());
    }
    let Some((input, targets)) = shape::projection(input) else {
        return Ok(());
    };
    let [Item::Compute { expr, result_type }] = targets else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = input else {
        return Ok(());
    };
    let [test] = predicates.as_slice() else {
        return Ok(());
    };
    let Some((key, bound)) = equals(test) else {
        return Ok(());
    };
    if !same(bound, expr) {
        return Ok(());
    }
    let Some(key) = key.input_slot().and_then(|k| k.0.checked_sub(w)) else {
        return Ok(());
    };
    let shift = |s: usize| s.checked_sub(w);
    let (Some(test), Some(expr)) = (remap(test, &shift), remap(expr, &shift)) else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(q),
        method: JoinMethod::NestedLoop { probe: None },
        condition: on,
    }, .. } = input.as_ref()
    else {
        return Ok(());
    };
    let unconditional = on.predicates.iter().all(|p| {
        let test = match p.kind() {
            Kind::Truth(e) => e,
            _ => p,
        };
        matches!(test.kind(), Kind::Constant(v) if matches!(v.truth(),Ok(values::Truth::True)))
    });
    if !unconditional
        || !on.on_probes.is_empty()
        || on.lateral
        || on.parent_width != 0
        || on.left_nulls.is_some()
        || !matches!(
            on.output,
            JoinOutput::Matches | JoinOutput::PreserveLeft { .. }
        )
    {
        return Ok(());
    }
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = outer.as_ref() else {
        return Ok(());
    };
    let Some(driver) = shape::full_scan(input) else {
        return Ok(());
    };
    let [filter] = predicates.as_slice() else {
        return Ok(());
    };
    let Some((field, v)) = equals(filter) else {
        return Ok(());
    };
    let (Some(field), Kind::Constant(value)) = (field.input_slot(), v.kind()) else {
        return Ok(());
    };
    let Ok(Some(number)) = value.as_i64() else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Projection { input, expressions }, .. } = &q.root else {
        return Ok(());
    };
    let Some(items) = shape::unmemoized_items(expressions) else {
        return Ok(());
    };
    let Some(Item::Forward(join_key)) = items.get(key) else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Append { children }, .. } = input.as_ref() else {
        return Ok(());
    };
    let mut tables = [vec![], vec![]];
    let mut shape = None;
    for child in children {
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(inner),
            method: JoinMethod::HashPairs { keys, widths, .. },
            condition: c,
        }, .. } = child
        else {
            return Ok(());
        };
        let [(a, b)] = keys.as_slice() else {
            return Ok(());
        };
        if c.output != JoinOutput::Matches
            || !c.predicates.is_empty()
            || c.lateral
            || !c.on_probes.is_empty()
            || c.left_nulls.is_some()
            || a != join_key
            || shape.is_some_and(|(k, s, _)| k != *b || s != *widths)
        {
            return Ok(());
        }
        let (Some(left), Some(right)) = (shape::full_scan(outer), shape::full_scan(&inner.root))
        else {
            return Ok(());
        };
        tables[0].push(left);
        tables[1].push(right);
        shape = Some((*b, *widths, &inner.output));
    }
    let Some((other, (x, y), layout)) = shape else {
        return Ok(());
    };
    let (Some(left), Some(right)) = (
        catalog.complete_parent(&tables[0])?,
        catalog.complete_parent(&tables[1])?,
    ) else {
        return Ok(());
    };
    let (Some(a), Some(b)) = (
        catalog.stored_column(&left, join_key.0)?,
        catalog.stored_column(&right, other.0)?,
    ) else {
        return Ok(());
    };
    let Some(&id) = l.get(field.0) else {
        return Ok(());
    };
    let mut matches = catalog.aligned_partitions([driver, &left], [id, a], number..=number)?;
    if matches.len() != 1 {
        return Ok(());
    }
    let [(driver, _), _] = matches.pop().unwrap();
    let Some(index) = catalog.leaf_key(&driver, id)?.1 else {
        return Ok(());
    };
    let driver = path(driver, index, Some(value.clone()));
    let pairs = catalog.aligned_partitions([&left, &right], [a, b], i64::MIN..=i64::MAX)?;
    if pairs.len() < 2 {
        return Ok(());
    }
    let mut streams = vec![];
    for [(left, n), (right, m)] in pairs {
        let (Some(li), Some(ri)) = (
            catalog.leaf_covering_index(&left, &[a])?,
            catalog.leaf_covering_index(&right, &[b])?,
        ) else {
            return Ok(());
        };
        if li.positions != [0] || ri.positions != [0] {
            return Ok(());
        }
        let right = path(right, ri.storage, None);
        // Compare scanning the left index with a binary search for
        // each right row, in units of four key comparisons per tuple.
        let join = if m * n.max(2.).log2() < 4. * n {
            let joined = Node::draft(OperatorKind::IndexNestedLoopJoin(IndexNestedLoopJoin {
                outer: Box::new(right),
                inner: IndexProbe {
                    table: left,
                    index: li.storage,
                },
                outer_slot: other,
                suffix: None,
                condition: condition(),
            }));
            Node::draft(OperatorKind::Projection {
                input: Box::new(joined),
                expressions: Projection::from_items(
                    (y..y + x)
                        .chain(0..y)
                        .map(|i| Item::Forward(InputSlot(i)))
                        .collect(),
                    0,
                ),
            })
        } else {
            Node::draft(OperatorKind::Join {
                outer: Box::new(path(left, li.storage, None)),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root: right,
                    output: layout.clone(),
                })),
                method: JoinMethod::Merge {
                    keys: vec![(*join_key, other)],
                },
                condition: condition(),
            })
        };
        let local = Node::draft(OperatorKind::Projection {
            input: Box::new(join),
            expressions: expressions.clone(),
        });
        let filtered = Node::draft(OperatorKind::Filter {
            input: Box::new(local),
            predicates: physical_expr::ExpressionGroup::predicates(vec![test.clone()]),
        });
        streams.push(Node::draft(OperatorKind::Projection {
            input: Box::new(filtered),
            expressions: Projection::from_items(
                vec![Item::Compute {
                    expr: expr.clone(),
                    result_type: result_type.clone(),
                }],
                0,
            ),
        }));
    }
    let merged = ordered_union::merge(streams, *order, input_layout);
    let mut cross = condition();
    cross.reuse = InnerReuse::Materialize;
    let product = Node::draft(OperatorKind::Join {
        outer: Box::new(merged),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: driver,
            output: RowLayout::new(columns[..w].to_vec()),
        })),
        method: JoinMethod::NestedLoop { probe: None },
        condition: cross,
    });
    *root = Node::draft(OperatorKind::Projection {
        input: Box::new(product),
        expressions: Projection::Prefix(1),
    });
    Ok(())
}
