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

//! A sorted set of matching keys can drive parameterized leaf scans.
//! Deduplicate before looking up the outer rows, never afterwards.
use super::super::super::{lateral_join, ordered_union};
use super::*;
use physical_plan::{
    IndexNestedLoopJoin, IndexProbe, Projection, ProjectionItem as Item, SortKey,
};

fn projection<T, I>(node: &Node<T, I>) -> Option<(&Node<T, I>, &[Item])> {
    let Node::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    } = node
    else {
        return None;
    };
    Some((input, items))
}

fn scan<T, I>(node: &Node<T, I>) -> Option<&T> {
    let base = match node {
        Node::Filter { input, .. } => input.as_ref(),
        n => n,
    };
    shape::full_scan(base)
}

struct Driver<'a, T> {
    table: &'a T,
    column: InputSlot,
    equivalent: Option<InputSlot>,
}

// Verify that the projected membership value is the partition key of
// the driving relation. A join can additionally expose its equal RHS.
fn driver<T, I>(node: &Node<T, I>, slot: InputSlot) -> Option<Driver<'_, T>> {
    if let Node::Join {
        outer,
        method: JoinMethod::Merge { keys },
        condition,
        ..
    } = node
    {
        let Node::Sort { input, .. } = outer.as_ref() else {
            return None;
        };
        if condition.output != JoinOutput::Semi || !matches!(keys.as_slice(),[(l,_)] if *l==slot) {
            return None;
        }
        return Some(Driver {
            table: scan(input)?,
            column: slot,
            equivalent: None,
        });
    }
    if let Node::Join {
        outer,
        method: JoinMethod::Hash { outer: keys, .. },
        condition,
        ..
    } = node
    {
        if condition.output != JoinOutput::Semi || keys.as_slice() != [slot] {
            return None;
        }
        return Some(Driver {
            table: scan(outer)?,
            column: slot,
            equivalent: None,
        });
    }
    let (join, items) = projection(node)?;
    let (outer, x, equivalent, condition) = match join {
        Node::Join {
            outer,
            method: JoinMethod::HashPairs { keys, widths, .. },
            condition,
            ..
        } => {
            let [(x, y)] = keys.as_slice() else {
                return None;
            };
            (outer, *x, InputSlot(widths.0 + y.0), condition)
        }
        _ => {
            let (Node::IndexNestedLoopJoin(j), fields) = projection(join)? else {
                return None;
            };
            let (Item::Compute { .. }, keep) = fields.split_last()? else {
                return None;
            };
            if j.suffix.is_some()
                || !keep
                    .iter()
                    .enumerate()
                    .all(|(i, v)| matches!(v,Item::Forward(k) if k.0==i))
            {
                return None;
            }
            (&j.outer, j.outer_slot, InputSlot(keep.len()), &j.condition)
        }
    };
    if condition.output != JoinOutput::Matches
        || condition.left_nulls.is_some()
        || !condition.predicates.is_empty()
    {
        return None;
    }
    let Item::Forward(col) = items.get(slot.0)? else {
        return None;
    };
    let (base, targets) = projection(outer)?;
    let Item::Compute { expr, .. } = targets.get(x.0)? else {
        return None;
    };
    if expr.input_slot() != Some(*col)
        || !matches!(targets.get(col.0),Some(Item::Forward(i)) if i==col)
    {
        return None;
    }
    Some(Driver {
        table: scan(base)?,
        column: *col,
        equivalent: Some(equivalent),
    })
}

fn key(slot: InputSlot) -> SortKey {
    SortKey {
        slot,
        descending: false,
        nulls_first: false,
        comparison: Default::default(),
    }
}

fn project<T, I>(node: Node<T, I>, slots: impl IntoIterator<Item = InputSlot>) -> Node<T, I> {
    Node::Projection {
        input: Box::new(node),
        expressions: Projection::from_items(slots.into_iter().map(Item::Forward).collect(), 0),
    }
}

pub(in super::super::super) fn build<C: PlanCatalog>(
    catalog: &C,
    outer: &Node<C::Table, C::Index>,
    slots: &[u64],
    columns: &[catalog_types::Column],
    inner: &mut Input<C::Table, C::Index>,
    test: &crate::SubqueryTest,
    spec: &ProjectionSpec<'_>,
) -> Result<Option<Node<C::Table, C::Index>>, C::Error> {
    let Some(left) = shape::full_scan(outer) else {
        return Ok(None);
    };
    let Inner::Query(plan) = &mut inner.source else {
        return Ok(None);
    };
    let [order] = spec.order.as_slice() else {
        return Ok(None);
    };
    if order.descending
        || order.nulls_first
        || !matches!(order.comparison, sql_types::query::SortComparison::Default)
        || !spec.group_keys.is_empty()
        || spec.distinct
        || !spec
            .filter
            .iter()
            .all(|p| product::local_filter(p) == Some(0))
        || !spec
            .projection
            .iter()
            .all(|t| matches!(t.expression, Expr::Column(ColumnRef::Column(_))))
    {
        return Ok(None);
    }
    let term = match &order.expression {
        Expr::OutputRef { index, .. } => spec.projection.get(index.0).map(|t| &t.expression),
        expr => Some(expr),
    };
    let Some(Expr::Column(ColumnRef::Column(var))) = term else {
        return Ok(None);
    };
    let crate::SubqueryTest::Quantified {
        any: true,
        left: lhs,
        right: rhs,
        ..
    } = test
    else {
        return Ok(None);
    };
    if lhs.sql_type() != rhs.sql_type()
        || !matches!(lhs, Expr::Column(ColumnRef::Column(_)))
        || !matches!(
            rhs,
            Expr::Column(ColumnRef::Column(_)) | Expr::OutputRef { .. }
        )
    {
        return Ok(None);
    }
    let Node::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    } = &mut plan.root
    else {
        return Ok(None);
    };
    let [Item::Forward(slot)] = items.as_slice() else {
        return Ok(None);
    };
    let Node::Append { children } = input.as_mut() else {
        return Ok(None);
    };
    let mut bindings = PhysicalExprBuilder::join(vec![slots]);
    let (
        _,
        SubqueryTest::Quantified {
            membership: Some((a, InputSlot(0))),
            comparison,
            ..
        },
    ) = bindings.subquery(&inner.slots, &[], test)?
    else {
        return Ok(None);
    };
    if var.relation.0 != 0 || var.catalog_id().map(|c| c.0) != Some(slots[a.0]) {
        return Ok(None);
    }
    let Some(sources) = children
        .iter()
        .map(|n| driver(n, *slot))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let Some(first) = sources.first() else {
        return Ok(None);
    };
    if !sources
        .iter()
        .all(|d| d.column == first.column && d.equivalent == first.equivalent)
    {
        return Ok(None);
    }
    let Some(parent) =
        catalog.complete_parent(&sources.iter().map(|d| d.table).collect::<Vec<_>>())?
    else {
        return Ok(None);
    };
    let Some(id) = catalog.stored_column(&parent, first.column.0)? else {
        return Ok(None);
    };
    let pairs =
        catalog.aligned_partitions([left, &parent], [slots[a.0], id], i64::MIN..=i64::MAX)?;
    if pairs.len() != children.len() {
        return Ok(None);
    }
    let Some(output) = computed::merge::fields(slots, columns) else {
        return Ok(None);
    };
    let [field] = plan.output.columns() else {
        return Ok(None);
    };
    if !catalog.join_methods().hash {
        if !spec.filter.is_empty()
            || first.equivalent.is_some()
            || !children.iter().all(|n| {
                matches!(
                    n,
                    Node::Join {
                        method: JoinMethod::Merge { .. },
                        ..
                    }
                )
            })
        {
            return Ok(None);
        }
        let parts = children
            .drain(..)
            .zip(pairs)
            .map(|(branch, [(t, _), _])| {
                let left = computed::merge::sort(outer_node(Inner::Table(t)), &output, a);
                let right = project(branch, [*slot]);
                computed::merge::join(
                    left,
                    right,
                    std::slice::from_ref(field),
                    (a, InputSlot(0)),
                    JoinOutput::Semi,
                )
            })
            .collect();
        return Ok(Some(ordered_union::merge_keys(
            parts,
            &[key(a)],
            &Arc::new(RowLayout::new(output)),
        )));
    }
    let mut probes = Vec::new();
    for [(table, _), _] in pairs {
        let Some(index) = catalog.leaf_key(&table, slots[a.0])?.1 else {
            return Ok(None);
        };
        probes.push(IndexProbe { table, index });
    }
    let column = first.column;
    let other = first.equivalent;
    let count = 1 + usize::from(other.is_some());
    let mut predicates = vec![];
    if other.is_some() {
        let Some(eq) = lateral_join::remap(&comparison, &|i| {
            Some(if i == slots.len() { 0 } else { count + i })
        }) else {
            return Ok(None);
        };
        predicates.push(eq);
    }
    for filter in &spec.filter {
        let Some(p) = lateral_join::remap(&bindings.predicate(filter)?, &|i| Some(count + i)) else {
            return Ok(None);
        };
        predicates.push(p);
    }
    let layout = Arc::new(RowLayout::new(vec![field.clone(); count]));
    let mut branches = vec![];
    for (source, probe) in children.drain(..).zip(probes) {
        let source = match source {
            Node::Projection { input, .. } => *input,
            n => n,
        };
        let values = project(source, std::iter::once(column).chain(other));
        let sorted = Node::Sort {
            input: Box::new(values),
            input_layout: layout.clone(),
            keys: vec![key(InputSlot(0))],
            presorted: 0,
            window_order: false,
        };
        let unique = Node::Distinct {
            input: Box::new(sorted),
            input_layout: layout.clone(),
            keys: vec![key(InputSlot(0))],
        };
        let lookup = Node::IndexNestedLoopJoin(IndexNestedLoopJoin {
            outer: Box::new(unique),
            inner: probe,
            outer_slot: InputSlot(count - 1),
            suffix: None,
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                lateral: false,
                left_nulls: None,
                predicates: physical_expr::ExpressionGroup::predicates(predicates.clone()),
                on_probes: vec![],
                parent_width: 0,
                output: JoinOutput::Matches,
            },
        });
        branches.push(project(lookup, (count..count + slots.len()).map(InputSlot)));
    }
    Ok(Some(ordered_union::merge_keys(
        branches,
        &[key(a)],
        &Arc::new(RowLayout::new(output)),
    )))
}

#[test]
fn membership_driver_requires_a_reusable_partition_key() {
    use physical_plan::{PrimaryKeyOperand, PrimaryKeySelection, PrimaryScan, ScanAccess};

    let plan = |base: Node<u32, ()>, memo_slots, output| {
        let ty = sql_types::Oid::INT4.sql_type();
        let targets = vec![
            Item::Forward(InputSlot(0)),
            Item::Compute {
                expr: PhysicalExpr::input(InputSlot(0), ty.clone()),
                result_type: ty,
            },
        ];
        let join = Node::Join {
            outer: Box::new(Node::Projection {
                input: Box::new(base),
                expressions: Projection::from_items(targets, memo_slots),
            }),
            inner: Inner::Table(8),
            method: JoinMethod::HashPairs {
                keys: vec![(InputSlot(1), InputSlot(0))],
                widths: (2, 1),
                build_left: false,
            },
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                lateral: false,
                parent_width: 0,
                on_probes: vec![],
                predicates: Default::default(),
                output,
                left_nulls: None,
            },
        };
        project(join, [InputSlot(0)])
    };

    let scan = || outer_node(Inner::Table(7));
    let filter = |input| Node::Filter {
        input: Box::new(input),
        predicates: Default::default(),
    };
    for base in [scan(), filter(scan())] {
        let root = plan(base, 0, JoinOutput::Matches);
        let source = driver(&root, InputSlot(0)).unwrap();
        assert_eq!(*source.table, 7);
        assert_eq!(source.column, InputSlot(0));
        assert_eq!(source.equivalent, Some(InputSlot(2)));
        assert!(driver(&root, InputSlot(1)).is_none());
    }

    let parallel = Node::Scan {
        table: 7,
        access: ScanAccess::Table(PrimaryScan::ParallelRanges(Box::new([1..=10]))),
    };
    let point = Node::Scan {
        table: 7,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Point(
            PrimaryKeyOperand::Signed(1),
        ))),
    };
    let sampled = Node::Sample {
        input: Box::new(scan()),
        block: true,
        percent: PhysicalExpr::input(InputSlot(0), sql_types::Oid::FLOAT8.sql_type()),
        seed: None,
    };
    for root in [
        plan(point, 0, JoinOutput::Matches),
        plan(sampled, 0, JoinOutput::Matches),
        plan(parallel, 0, JoinOutput::Matches),
        plan(filter(filter(scan())), 0, JoinOutput::Matches),
        plan(scan(), 1, JoinOutput::Matches),
        plan(scan(), 0, JoinOutput::Semi),
    ] {
        assert!(driver(&root, InputSlot(0)).is_none());
    }
}
