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

//! A filter referencing a relation outside an equality chain can be
//! applied before looking up the middle relation if only its key is used.
use physical_plan::OperatorKind;
use super::super::lateral_join::remap;
use super::*;
use physical_plan::{IndexSearch, Projection, ProjectionItem as Item, ScanAccess};

fn edge<'a, 'sql>(
    n: &'a LogicalPlan<'sql>,
    side: usize,
) -> Option<(&'a LogicalPlan<'sql>, &'a [Predicate])> {
    let LogicalPlan::Join {
        kind: JoinKind::Inner,
        left,
        right,
        conditions,
        lock: None,
        on_probes,
    } = n
    else {
        return None;
    };
    if plain_scan(right) != Some(side) || !on_probes.is_empty() {
        return None;
    }
    Some((left, conditions))
}

pub(in super::super) fn request(
    n: &LogicalPlan<'_>,
    spec: &ProjectionSpec<'_>,
) -> Option<([u64; 3], usize)> {
    let (abc, tests) = edge(n, 3)?;
    if !tests.is_empty() || !spec.filter.iter().all(Predicate::is_immutable) {
        return None;
    }
    let (ab, [bc]) = edge(abc, 2)? else {
        return None;
    };
    let (a, [ab]) = edge(ab, 1)? else { return None };
    let (left, mid) = access::join_equality(ab, RelationIndex(1))?;
    let (link, right) = access::join_equality(bc, RelationIndex(2))?;
    if plain_scan(a) != Some(0)
        || left.relation.0 != 0
        || link.relation.0 != 1
        || link.catalog_id()?.0 != mid
        || !left.column_type.sql_type.is_signed_integer()
    {
        return None;
    }
    Some(([left.catalog_id()?.0, mid, right], spec.filter.len()))
}

fn split<T, I>(node: &Node<T, I>) -> Option<(&Node<T, I>, &T)> {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(table),
        condition,
        ..
    }, .. } = node
    else {
        return None;
    };
    if condition.output != JoinOutput::Matches
        || condition.lateral
        || condition.parent_width != 0
        || condition.left_nulls.is_some()
        || !condition.on_probes.is_empty()
    {
        return None;
    }
    Some((outer, table))
}

fn condition<T, I>(lateral: bool) -> JoinCondition<T, I> {
    JoinCondition {
        output: JoinOutput::Matches,
        left_nulls: None,
        on_probes: vec![],
        reuse: InnerReuse::Scan,
        lateral,
        parent_width: 0,
        predicates: Default::default(),
    }
}

pub(in super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    columns: &[ColumnDesc],
    ([a, b, c], filter_count): ([u64; 3], usize),
) -> Result<(), C::Error> {
    let [l, m, r, d] = slots else { return Ok(()) };
    let (x, y, z) = (l.len(), m.len(), r.len());
    let end = x + y + z + d.len();
    if columns.len() != end {
        return Ok(());
    }
    let (Some(i), Some(j), Some(k)) = (
        l.iter().position(|s| *s == a),
        m.iter().position(|s| *s == b),
        r.iter().position(|s| *s == c),
    ) else {
        return Ok(());
    };
    let node = match root {
        Node { kind: OperatorKind::Sort { input, .. }, .. } => input.as_mut(),
        n => n,
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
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
    let Some((abc, _)) = split(join) else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Join {
        condition: cross, ..
    }, .. } = join.as_ref()
    else {
        return Ok(());
    };
    if !cross.predicates.is_empty() || post.is_empty() {
        return Ok(());
    }
    let Node { kind: OperatorKind::Filter {
        input: abc,
        predicates: local,
    }, .. } = abc
    else {
        return Ok(());
    };
    // Reject paths with additional restrictions folded into the
    // original hash join. All WHERE clauses must be accounted for.
    if local.len() + post.len() != filter_count {
        return Ok(());
    }
    let Some((ab, right)) = split(abc) else {
        return Ok(());
    };
    let Some((scan, middle)) = split(ab) else {
        return Ok(());
    };
    let Some(left) = shape::full_scan(scan) else {
        return Ok(());
    };
    let move_slot = |s: usize| {
        if s < x {
            Some(s)
        } else if s >= x + y && s < end {
            Some(s - y)
        } else {
            None
        }
    };
    let Some(external) = post
        .iter()
        .map(|p| remap(p, &move_slot))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(());
    };
    let Some(local) = local
        .iter()
        .map(|p| remap(p, &|s| s.checked_sub(x + y).filter(|v| *v < z)))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(());
    };
    let mut targets = Vec::new();
    for item in items.iter() {
        let Item::Forward(s) = item else {
            return Ok(());
        };
        let Some(slot) = move_slot(s.0).or_else(|| (s.0 == x + j).then_some(end - y + j)) else {
            return Ok(());
        };
        targets.push(Item::Forward(InputSlot(slot)));
    }
    let pairs = catalog.aligned_partitions([left, right], [a, c], i64::MIN..=i64::MAX)?;
    if pairs.is_empty() {
        return Ok(());
    }
    let second = catalog.aligned_partitions([left, middle], [a, b], i64::MIN..=i64::MAX)?;
    if pairs.len() != second.len() {
        return Ok(());
    }
    let mut prefix = vec![];
    let mut probes = vec![];
    let layout = RowLayout::new(columns[x + y..x + y + z].to_vec());
    for ([(left, _), (right, _)], [_, (middle, _)]) in pairs.into_iter().zip(second) {
        let Some(idx) = catalog.leaf_covering_index(&middle, &[b])? else {
            return Ok(());
        };
        if idx.fetch_heap || idx.positions != [0] {
            return Ok(());
        }
        let filtered = Node::draft(OperatorKind::Filter {
            input: Box::new(outer_node(Inner::Table(right))),
            predicates: physical_expr::ExpressionGroup::predicates(local.clone()),
        });
        prefix.push(Node::draft(OperatorKind::Join {
            outer: Box::new(outer_node(Inner::Table(left))),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: filtered,
                output: layout.clone(),
            })),
            method: JoinMethod::HashPairs {
                keys: vec![(InputSlot(i), InputSlot(k))],
                widths: (x, z),
                build_left: false,
            },
            condition: condition(false),
        }));
        probes.push(Node::draft(OperatorKind::Scan {
            table: middle,
            access: ScanAccess::Secondary {
                index: idx.storage,
                key: IndexSearch::Outer {
                    slot: InputSlot(i),
                    position: 0,
                    covered: true,
                },
            },
        }));
    }
    // Both original equalities hold by construction. Keep the external
    // predicate at the one join where all of its arguments are present.
    let Node { kind: OperatorKind::Filter { input: join, .. }, .. } = input.as_mut() else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        outer,
        condition: cross,
        ..
    }, .. } = join.as_mut()
    else {
        unreachable!()
    };
    **outer = Node::draft(OperatorKind::Append { children: prefix });
    cross.predicates = physical_expr::ExpressionGroup::predicates(external);
    cross.reuse = InnerReuse::Materialize;
    let joined = std::mem::replace(join, Box::new(Node::draft(OperatorKind::OneRow)));
    **input = Node::draft(OperatorKind::Join {
        outer: joined,
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: Node::draft(OperatorKind::Append { children: probes }),
            output: RowLayout::new(columns[x..x + y].to_vec()),
        })),
        method: JoinMethod::NestedLoop { probe: None },
        condition: condition(true),
    });
    *items = targets;
    Ok(())
}
