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

//! Merge on a partition key and a text representation of a whole row.
//! Compute the record above the append, retaining the parent row type.
use super::*;
use executor::plan::{Projection, ProjectionItem as Item, SortKey};
use scalar::{PhysicalExpr, PhysicalExprKind as Kind};
use std::sync::Arc;

pub(in super::super) fn candidate(node: &LogicalPlan<'_>, spec: &ProjectionSpec<'_>) -> bool {
    matches!(node,LogicalPlan::Join{left,right,kind:JoinKind::Inner,conditions,on_probes,lock:None}
        if plain_scan(left)==Some(0)&&plain_scan(right)==Some(1)&&on_probes.is_empty()&&conditions.is_empty())
        && spec.filter.len() == 2
        && spec.filter.iter().any(|p| p.any_child(whole_row))
}

type Test = Arc<PhysicalExpr>;
fn text(e: &Test, width: usize, offset: usize) -> Option<Test> {
    let Kind::Convert { input } = e.kind() else {
        return None;
    };
    let Kind::Record { inputs, .. } = input.kind() else {
        return None;
    };
    if e.result_type().oid() != sql_types::Oid::TEXT
        || e.result_type().text_collation() != Some(charset::TextCollation::C)
        || inputs.is_empty()
        || !inputs.iter().all(|i| i.input_slot().is_some())
    {
        return None;
    }
    super::super::lateral_join::remap(e, &|i| i.checked_sub(offset).filter(|s| *s < width))
}

fn equality(p: &Test) -> Option<(&Test, &Test)> {
    let Kind::Call {
        function,
        arguments,
        ..
    } = p.kind()
    else {
        return None;
    };
    let [a, b] = arguments.as_ref() else {
        return None;
    };
    (function.is_strict()
        && function.comparison() == Some(query::Comparison::Eq)
        && a.result_type() == b.result_type())
    .then_some((a, b))
}

fn side<T, I>(
    children: Vec<Node<T, I>>,
    columns: &[ColumnDesc],
    key: InputSlot,
    expr: Test,
) -> (Node<T, I>, RowLayout) {
    let mut items = (0..columns.len())
        .map(|i| Item::Forward(InputSlot(i)))
        .collect::<Vec<_>>();
    let ty = expr.result_type().clone();
    items.push(Item::Compute {
        expr,
        result_type: ty.clone(),
    });
    let input = Node::Projection {
        input: Box::new(Node::Append { children }),
        expressions: Projection::Expressions {
            items,
            memo_slots: 0,
        },
    };
    let keys = [key, InputSlot(columns.len())]
        .map(|slot| SortKey {
            slot,
            comparison: Default::default(),
            descending: false,
            nulls_first: false,
        })
        .to_vec();
    let mut fields = columns.to_vec();
    fields.push(ColumnDesc::new(ty, true));
    let layout = RowLayout::new(fields);
    (
        Node::Sort {
            input: Box::new(input),
            input_layout: Arc::new(layout.clone()),
            keys,
            presorted: 0,
            window_order: false,
        },
        layout,
    )
}

pub(in super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    columns: &[ColumnDesc],
) -> Result<(), C::Error> {
    let [l, r] = slots else { return Ok(()) };
    let (x, y) = (l.len(), r.len());
    if columns.len() != x + y {
        return Ok(());
    }
    let Node::Sort {
        input,
        keys,
        presorted: 0,
        window_order: false,
        ..
    } = &*root
    else {
        return Ok(());
    };
    let [order] = keys.as_slice() else {
        return Ok(());
    };
    let Node::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
            },
    } = input.as_ref()
    else {
        return Ok(());
    };
    let Node::Filter { input, predicates } = input.as_ref() else {
        return Ok(());
    };
    let Node::Join {
        outer,
        inner: Inner::Table(right),
        method: JoinMethod::Merge { keys },
        condition: c,
    } = input.as_ref()
    else {
        return Ok(());
    };
    let [(i, j)] = keys.as_slice() else {
        return Ok(());
    };
    if c.output != JoinOutput::Matches
        || c.lateral
        || c.left_nulls.is_some()
        || !c.on_probes.is_empty()
        || c.parent_width != 0
        || !c.predicates.is_empty()
        || i.0 >= x
        || j.0 >= y
        || order.descending
        || order.nulls_first
        || !matches!(order.comparison, sql_types::query::SortComparison::Default)
        || !matches!(items.get(order.slot.0),Some(Item::Forward(k)) if k==i)
    {
        return Ok(());
    }
    let Some(left) = probe::scan(outer) else {
        return Ok(());
    };
    let mut values = None;
    for test in predicates {
        let Some((a, b)) = equality(test) else {
            return Ok(());
        };
        if a.result_type().is_signed_integer()
            && [(i.0, x + j.0), (x + j.0, i.0)].iter().any(|(l, r)| {
                a.input_slot() == Some(InputSlot(*l)) && b.input_slot() == Some(InputSlot(*r))
            })
        {
            continue;
        }
        if values.is_some() {
            return Ok(());
        }
        values = [(a, b), (b, a)]
            .into_iter()
            .find_map(|(a, b)| Some((text(a, x, 0)?, text(b, y, x)?)));
        if values.is_none() {
            return Ok(());
        }
    }
    let Some((ls, rs)) = values else {
        return Ok(());
    };
    let Some(items) = items
        .iter()
        .map(|v| {
            let Item::Forward(s) = v else { return None };
            Some(Item::Forward(InputSlot(s.0 + usize::from(s.0 >= x))))
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(());
    };
    let pairs = catalog.aligned_partitions([left, right], [l[i.0], r[j.0]], i64::MIN..=i64::MAX)?;
    if pairs.is_empty() {
        return Ok(());
    }
    let (a, b) = pairs
        .into_iter()
        .map(|[(a, _), (b, _)]| (outer_node(Inner::Table(a)), outer_node(Inner::Table(b))))
        .unzip();
    let (outer, _) = side(a, &columns[..x], *i, ls);
    let (inner, output) = side(b, &columns[x..], *j, rs);
    let join = Node::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: inner,
            output,
        })),
        method: JoinMethod::Merge {
            keys: vec![(*i, *j), (InputSlot(x), InputSlot(y))],
        },
        condition: JoinCondition {
            output: JoinOutput::Matches,
            reuse: InnerReuse::Scan,
            left_nulls: None,
            lateral: false,
            parent_width: 0,
            on_probes: vec![],
            predicates: vec![],
        },
    };
    *root = Node::Projection {
        input: Box::new(join),
        expressions: Projection::Expressions {
            items,
            memo_slots: 0,
        },
    };
    Ok(())
}
