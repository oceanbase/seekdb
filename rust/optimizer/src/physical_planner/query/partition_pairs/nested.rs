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

//! Probe a covering index with the output of an aligned two-table join.
//! Project after joining its inputs, so a computed key can use both rows.
use physical_plan::OperatorKind;
use super::super::lateral_join::{equality, remap};
use super::*;
use physical_plan::{
    IndexNestedLoopJoin, IndexProbe, IndexSearch, Projection, ProjectionItem as Item, ScanAccess,
};
use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};
use std::sync::Arc;
type Test = Arc<PhysicalExpr>;
mod associate;

fn matches_only<T, I>(predicates: Vec<Test>, lateral: bool) -> JoinCondition<T, I> {
    JoinCondition {
        reuse: InnerReuse::Scan,
        on_probes: vec![],
        lateral,
        parent_width: 0,
        predicates: physical_expr::ExpressionGroup::predicates(predicates),
        output: JoinOutput::Matches,
        left_nulls: None,
    }
}

fn dependent<T, I>(
    outer: Node<T, I>,
    root: Node<T, I>,
    output: RowLayout,
    tests: Vec<Test>,
) -> Node<T, I> {
    Node::draft(OperatorKind::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(PhysicalPlan { root, output })),
        method: JoinMethod::NestedLoop { probe: None },
        condition: matches_only(tests, true),
    })
}

fn reverse<T, I>(node: Node<T, I>, offset: usize, left: usize, right: usize) -> Node<T, I> {
    let items = (offset + right..offset + right + left)
        .chain(offset..offset + right)
        .map(|i| Item::Forward(InputSlot(i)))
        .collect();
    Node::draft(OperatorKind::Projection {
        input: Box::new(node),
        expressions: Projection::from_items(items, 0),
    })
}

fn text_keys(test: &Test, width: usize) -> Option<(usize, usize)> {
    let Kind::Call {
        function,
        arguments,
        ..
    } = test.kind()
    else {
        return None;
    };
    if function.comparison() != Some(query::Comparison::Eq) || !function.is_strict() {
        return None;
    }
    let [a, b] = arguments.as_ref() else {
        return None;
    };
    let field = |v: &PhysicalExpr| {
        let ty = v.result_type();
        if !matches!(
            ty.builtin(),
            Some(sql_types::Oid::VARCHAR | sql_types::Oid::TEXT)
        ) || ty.text_collation() != Some(charset::TextCollation::C)
        {
            return None;
        }
        Some(v.input_slot()?.0)
    };
    let (a, b) = (field(a)?, field(b)?);
    Some((a.min(b), a.max(b).checked_sub(width)?)).filter(|(i, _)| *i < width)
}

fn restriction(test: &Test, width: usize) -> Option<(usize, Test)> {
    let Kind::Call {
        function,
        arguments,
        ..
    } = test.kind()
    else {
        return None;
    };
    if function.comparison() != Some(query::Comparison::Eq) || !function.is_strict() {
        return None;
    }
    let [a, b] = arguments.as_ref() else {
        return None;
    };
    let (v, c) = if a.input_slot().is_some() {
        (a, b)
    } else {
        (b, a)
    };
    if !matches!(c.kind(), Kind::Constant(_)) || !v.result_type().is_signed_integer() {
        return None;
    }
    Some((
        v.input_slot()?.0.checked_sub(width)?,
        remap(test, &|s| s.checked_sub(width))?,
    ))
}

pub(in super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    columns: &[ColumnDesc],
    (x, y): (usize, usize),
) -> Result<(), C::Error> {
    let [l, r] = slots else { return Ok(()) };
    let w = l.len();
    if columns.len() != w + r.len() {
        return Ok(());
    }
    let node = match root {
        Node { kind: OperatorKind::Sort { input, .. }, .. } => input.as_mut(),
        n => n,
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items: targets, .. },
    }, .. } = node
    else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Filter {
        input: join,
        predicates: post,
    }, .. } = input.as_ref()
    else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(inner),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    }, .. } = join.as_ref()
    else {
        return Ok(());
    };
    if condition.lateral
        || !matches!(condition.output,JoinOutput::PreserveLeft{null_width}if null_width==r.len())
    {
        return Ok(());
    }
    let Some((key, projected)) = equality(condition, w) else {
        return Ok(());
    };
    let Some(target) = shape::full_scan(outer) else {
        return Ok(());
    };
    let [eq, check] = post.as_slice() else {
        return Ok(());
    };
    let Some((text, value)) = text_keys(eq, w) else {
        return Ok(());
    };
    let Kind::IsNotNull(v) = check.kind() else {
        return Ok(());
    };
    if v.input_slot() != Some(InputSlot(w + projected.0)) || value >= r.len() {
        return Ok(());
    }
    // No heap columns outside of the two covered fields may escape.
    if !targets
        .iter()
        .all(|item| matches!(item,Item::Forward(s) if s.0>=w||s.0==text||*s==key))
    {
        return Ok(());
    }
    let Node { kind: OperatorKind::Projection {
        input: local,
        expressions,
    }, .. } = &inner.root
    else {
        return Ok(());
    };
    let Some(items) = shape::unmemoized_items(expressions) else {
        return Ok(());
    };
    if let Node { kind: OperatorKind::Append { children }, .. } = local.as_ref() {
        if catalog.join_methods().hash && items.len() == r.len() {
            let path = associate::Path {
                target,
                key,
                projected,
                items,
                widths: (x, y),
                left: l,
                condition,
                check,
                eq,
            };
            if let Some(result) = path.build(catalog, children)? {
                **input = result;
            }
        }
        return Ok(());
    }
    if catalog.join_methods().hash {
        return Ok(());
    }
    let Node { kind: OperatorKind::Filter {
        input: pair,
        predicates,
    }, .. } = local.as_ref()
    else {
        return Ok(());
    };
    let [filter] = predicates.as_slice() else {
        return Ok(());
    };
    let Some((field, filter)) = restriction(filter, x) else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(driver),
        method: JoinMethod::NestedLoop { probe: None },
        condition: link,
    }, .. } = pair.as_ref()
    else {
        return Ok(());
    };
    if link.lateral || link.output != JoinOutput::Matches {
        return Ok(());
    }
    let Some(base) = shape::full_scan(outer) else {
        return Ok(());
    };
    let Some((a, b)) = equality(link, x) else {
        return Ok(());
    };
    if !matches!(items.get(projected.0),Some(Item::Forward(i)) if *i==a) || items.len() != r.len() {
        return Ok(());
    }
    let (Some(base_id), Some(driver_id), Some(field_id)) = (
        catalog.stored_column(base, a.0)?,
        catalog.stored_column(driver, b.0)?,
        catalog.stored_column(driver, field)?,
    ) else {
        return Ok(());
    };
    let pairs =
        catalog.aligned_partitions([target, base], [l[key.0], base_id], i64::MIN..=i64::MAX)?;
    if pairs.is_empty() {
        return Ok(());
    }
    let others =
        catalog.aligned_partitions([base, driver], [base_id, driver_id], i64::MIN..=i64::MAX)?;
    if others.len() != pairs.len() {
        return Ok(());
    }
    let swap = |i: usize| {
        if i < w {
            Some(r.len() + i)
        } else {
            Some(i - w)
        }
    };
    let Some(guard) = remap(check, &|i| (i == w + projected.0).then_some(a.0)) else {
        return Ok(());
    };
    let mut local_tests = link.predicates.clone();
    local_tests.push_predicate(guard);
    let Some(tests) = condition
        .predicates
        .iter()
        .chain([eq])
        .map(|p| remap(p, &swap))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(());
    };
    let target_layout = RowLayout::new(columns[..w].to_vec());
    let pair_layout = RowLayout::new(columns[w..].iter().chain(&columns[..w]).cloned().collect());
    let ids = [l[key.0], l[text]];
    let mut children = vec![];
    for ([(target, _), (base, _)], [_, (driver, rows)]) in pairs.into_iter().zip(others) {
        let Some(index) = catalog.leaf_covering_index(&target, &ids)? else {
            return Ok(());
        };
        if index.fetch_heap || index.positions.len() != 2 {
            return Ok(());
        }
        // Parent-created indexes can use tuple encoding even for a
        // single integer field. The point cursor accepts both encodings.
        let Some(point) = catalog.leaf_covering_index(&base, &[base_id])? else {
            return Ok(());
        };
        if point.positions != [0] {
            return Ok(());
        }
        let point = point.storage;
        let distinct = catalog.leaf_key(&driver, field_id)?.0.unwrap_or(1.).max(1.);
        // A parameterized pair is inexpensive for one or two driver
        // rows. Otherwise keep the first lookup open across the scan.
        let nested = rows / distinct <= 2.;
        let mut source = Some(Node::draft(OperatorKind::Filter {
            input: Box::new(outer_node(Inner::Table(driver))),
            predicates: physical_expr::ExpressionGroup::predicates(vec![filter.clone()]),
        }));
        let joined = if nested {
            Node::draft(OperatorKind::BindOuter {
                input: Box::new(Node::draft(OperatorKind::Scan {
                    table: base,
                    access: ScanAccess::Secondary {
                        index: point,
                        key: IndexSearch::Outer {
                            slot: b,
                            position: 0,
                            covered: false,
                        },
                    },
                })),
            })
        } else {
            Node::draft(OperatorKind::IndexNestedLoopJoin(IndexNestedLoopJoin {
                outer: Box::new(source.take().unwrap()),
                inner: IndexProbe {
                    table: base,
                    index: point,
                },
                outer_slot: b,
                suffix: None,
                condition: matches_only(vec![], false),
            }))
        };
        let local = Node::draft(OperatorKind::Filter {
            input: Box::new(reverse(joined, 0, x, y)),
            predicates: local_tests.clone(),
        });
        let computed = Node::draft(OperatorKind::Projection {
            input: Box::new(local),
            expressions: expressions.clone(),
        });
        let slots = index
            .positions
            .iter()
            .map(|&i| [projected, InputSlot(value)][i])
            .collect();
        let lookup = Node::draft(OperatorKind::Scan {
            table: target,
            access: ScanAccess::Secondary {
                index: index.storage,
                key: IndexSearch::OuterTuple {
                    slots,
                    covered: true,
                },
            },
        });
        let pair = dependent(computed, lookup, target_layout.clone(), tests.clone());
        let (result, offset) = match source {
            Some(driver) => (dependent(driver, pair, pair_layout.clone(), vec![]), y),
            None => (pair, 0),
        };
        children.push(reverse(result, offset, w, r.len()));
    }
    **input = Node::draft(OperatorKind::Append { children });
    Ok(())
}
