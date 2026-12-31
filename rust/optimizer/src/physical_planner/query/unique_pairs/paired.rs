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

//! Intersect two independently qualified key sets. Drive the first
//! membership from distinct witnesses, then probe the second with a
//! semi join. Do not merge the two EXISTS scopes or their candidate rows.
use physical_plan::OperatorKind;
use super::super::lateral_join;
use super::*;
use query::{ColumnIdentity, Comparison, JoinKind, Predicate, RelationIndex};
use values::ScalarValue;

struct Arm {
    candidate: u64,
    candidate_slot: usize,
    keys: [u64; 2],
    value: i64,
    witness_slot: usize,
    key: ColumnDesc,
}
pub(in super::super) struct Request {
    arms: [Arm; 2],
    driver: usize,
    pub(in super::super) columns: Vec<ColumnDesc>,
}

fn scan<'a, 's>(node: &'a LogicalPlan<'s>) -> Option<&'a query::RelationRef<'s>> {
    let LogicalPlan::Scan {
        table, lock: None, ..
    } = node
    else {
        return None;
    };
    (table.sampling.is_none()
        && table.index_hints.is_none()
        && table.partitions.is_none()
        && table.snapshot.is_none())
    .then_some(table)
}

fn join<'a, 's>(
    node: &'a LogicalPlan<'s>,
) -> Option<(&'a LogicalPlan<'s>, &'a LogicalPlan<'s>, &'a [Predicate])> {
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return None;
    };
    if !on_probes.is_empty() {
        return None;
    }
    Some((left, right, conditions))
}

fn arm<C: PlanCatalog>(catalog: &C, node: &LogicalPlan<'_>) -> Option<Arm> {
    let LogicalPlan::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = node
    else {
        return None;
    };
    let LogicalPlan::Project { input, columns, .. } = &**input else {
        return None;
    };
    let [target] = columns.as_slice() else {
        return None;
    };
    let Expr::Column(ColumnRef::Column(key)) = &target.expression else {
        return None;
    };
    let LogicalPlan::ScalarApply { outer, probes } = &**input else {
        return None;
    };
    let LogicalPlan::Filter {
        input: outer,
        predicates,
    } = &**outer
    else {
        return None;
    };
    let [(id, crate::ScalarProbe::Rows(p))] = probes.as_slice() else {
        return None;
    };
    if !matches!(predicates.as_slice(),[Predicate::Exists{negated:false,query:Expr::Subquery{index,..}}] if index==id)
        || p.kind != query::SubqueryKind::Set
        || p.independent
        || !p.children.is_empty()
        || !p.order.is_empty()
        || p.limit.count.is_some()
        || p.limit.offset != 0
    {
        return None;
    }
    let candidate = scan(outer)?;
    let (first, other, []) = join(&p.input)? else {
        return None;
    };
    let witness = scan(first)?;
    scan(other)?;
    let [a, b] = p.predicates.as_slice() else {
        return None;
    };
    let ((parent, correlated), test) = super::existence::equality(a)
        .map(|e| (e, b))
        .or_else(|| super::existence::equality(b).map(|e| (e, a)))?;
    let Predicate::Compare {
        operator,
        left: Expr::Column(ColumnRef::Column(fixed)),
        right: Expr::SignedInteger { value, .. },
        ..
    } = test
    else {
        return None;
    };
    if parent.relation != key.relation
        || parent.identity != key.identity
        || fixed.relation.0 != 0
        || fixed.identity == correlated.identity
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || fixed.column_type.sql_type.builtin() != Some(sql_types::Oid::INT4)
        || i32::try_from(*value).is_err()
    {
        return None;
    }
    let keys = [fixed.catalog_id()?.0, correlated.catalog_id()?.0];
    let candidate_id = key.catalog_id()?.0;
    Some(Arm {
        candidate: candidate_id,
        candidate_slot: catalog.scan_slot(candidate, candidate_id)?,
        keys,
        value: *value,
        witness_slot: catalog.scan_slot(witness, keys[1])?,
        key: key.column_type.clone(),
    })
}

pub(in super::super) fn request<C: PlanCatalog>(
    catalog: &C,
    node: &LogicalPlan<'_>,
    spec: &ProjectionSpec<'_>,
) -> Option<Request> {
    if !catalog.index_scans_enabled()
        || !catalog.hash_aggregation_enabled()
        || !spec.filter.is_empty()
        || !spec.order.is_empty()
        || spec.distinct
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || !spec
            .projection
            .iter()
            .all(|p| matches!(p.expression, Expr::Column(ColumnRef::Column(_))))
    {
        return None;
    }
    let (head, second, [y]) = join(node)? else {
        return None;
    };
    let (driver, first, [x]) = join(head)? else {
        return None;
    };
    let table = scan(driver)?;
    let edge = |p: &Predicate, n| {
        let Predicate::Compare {
            operator,
            left: Expr::Column(ColumnRef::Column(a)),
            right: Expr::Column(ColumnRef::Column(b)),
            ..
        } = p
        else {
            return None;
        };
        let (a, b) = if a.relation.0 == 0 { (a, b) } else { (b, a) };
        if a.relation.0 != 0
            || b.relation != RelationIndex(n)
            || b.identity != ColumnIdentity::Output(query::OutputOrdinal(0))
            || a.column_type.sql_type != b.column_type.sql_type
            || !a.column_type.sql_type.is_signed_integer()
            || access::key_comparison(*operator) != Some(Comparison::Eq)
        {
            return None;
        }
        Some(a.catalog_id()?.0)
    };
    let id = edge(x, 1)?;
    if id != edge(y, 2)? {
        return None;
    }
    Some(Request {
        driver: catalog.scan_slot(table, id)?,
        arms: [arm(catalog, first)?, arm(catalog, second)?],
        columns: vec![],
    })
}

struct Inputs<'a, T, I> {
    key: &'a mut Node<T, I>,
    witness: &'a mut Node<T, I>,
    product: &'a mut Inner<T, I>,
}

fn inputs<T, I>(branch: &mut Inner<T, I>) -> Option<Inputs<'_, T, I>> {
    let Inner::Query(q) = branch else { return None };
    let Node { kind: OperatorKind::Projection { input, .. }, .. } = &mut q.root else {
        return None;
    };
    let Node { kind: OperatorKind::Filter { input, .. }, .. } = &mut **input else {
        return None;
    };
    let Node { kind: OperatorKind::ScalarApply { outer, probes }, .. } = &mut **input else {
        return None;
    };
    let [probe] = probes.as_mut_slice() else {
        return None;
    };
    let Node { kind: OperatorKind::Projection { input, .. }, .. } = &mut probe.input else {
        return None;
    };
    let Node { kind: OperatorKind::Filter { input, .. }, .. } = &mut **input else {
        return None;
    };
    let Node { kind: OperatorKind::BindOuter { input }, .. } = &mut **input else {
        return None;
    };
    let Node { kind: OperatorKind::Join {
        outer: witness,
        inner: product @ Inner::Table(_),
        method: JoinMethod::NestedLoop { probe: None },
        ..
    }, .. } = &mut **input
    else {
        return None;
    };
    if super::super::shape::full_scan(outer).is_none()
        || super::super::shape::full_scan(witness).is_none()
    {
        return None;
    }
    Some(Inputs {
        key: outer,
        witness,
        product,
    })
}

fn scan_index<T, I>(node: Node<T, I>, index: I, key: IndexSearch) -> Node<T, I> {
    let Node { kind: OperatorKind::Scan { table, .. }, .. } = node else {
        unreachable!()
    };
    Node::draft(OperatorKind::Scan {
        table,
        access: ScanAccess::Secondary { index, key },
    })
}
fn nested<T, I>(
    outer: Node<T, I>,
    inner: Inner<T, I>,
    condition: JoinCondition<T, I>,
) -> Node<T, I> {
    Node::draft(OperatorKind::Join {
        outer: Box::new(outer),
        inner,
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    })
}
fn take<T, I>(node: &mut Node<T, I>) -> Node<T, I> {
    std::mem::replace(node, Node::draft(OperatorKind::OneRow))
}
fn product<T, I>(source: &mut Inner<T, I>) -> Node<T, I> {
    super::super::outer_node(std::mem::replace(source, query(Node::draft(OperatorKind::OneRow), vec![])))
}
fn lookup<T, I>(source: &mut Node<T, I>, index: I, arm: &Arm, slot: usize) -> Inner<T, I> {
    let scan = scan_index(
        take(source),
        index,
        IndexSearch::Outer {
            slot: InputSlot(slot),
            position: 0,
            covered: true,
        },
    );
    query(project(scan, [arm.candidate_slot]), vec![arm.key.clone()])
}

impl Request {
    pub(in super::super) fn apply<C: PlanCatalog>(
        mut self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
    ) -> Result<(), C::Error> {
        let [driver, first, second] = slots else {
            return Ok(());
        };
        let width = driver.len();
        if first.len() != 1
            || second.len() != 1
            || self.columns.len() != width + 2
            || self.driver >= width
        {
            return Ok(());
        }
        let Node { kind: OperatorKind::Join {
            outer,
            inner: second,
            condition: last,
            method: JoinMethod::NestedLoop { probe: None },
        }, .. } = root
        else {
            return Ok(());
        };
        let Node { kind: OperatorKind::Join {
            outer: base,
            inner: first,
            condition: prior,
            method: JoinMethod::NestedLoop { probe: None },
        }, .. } = &mut **outer
        else {
            return Ok(());
        };
        let ([x], [y]) = (prior.predicates.as_slice(), last.predicates.as_slice()) else {
            return Ok(());
        };
        if super::super::shape::full_scan(base).is_none() {
            return Ok(());
        }
        let (Some(l), Some(r)) = (inputs(first), inputs(second)) else {
            return Ok(());
        };
        let [a, b] = self.arms;
        let (
            Node { kind: OperatorKind::Scan { table: ak, .. }, .. },
            Node { kind: OperatorKind::Scan { table: aw, .. }, .. },
            Node { kind: OperatorKind::Scan { table: bk, .. }, .. },
            Node { kind: OperatorKind::Scan { table: bw, .. }, .. },
        ) = (&*l.key, &*l.witness, &*r.key, &*r.witness)
        else {
            return Ok(());
        };
        let (Some(ka), Some(kb), Some(bitmap), Some(pair)) = (
            catalog.strict_point_index(ak, a.candidate)?,
            catalog.strict_point_index(bk, b.candidate)?,
            catalog.bitmap_key(aw, a.keys[0], false)?,
            catalog.distinct_index(bw, &b.keys, &b.keys)?,
        ) else {
            return Ok(());
        };
        if ka.fetch_heap
            || kb.fetch_heap
            || pair.fetch_heap
            || ka.positions != [0]
            || kb.positions != [0]
            || pair.positions != [0, 1]
        {
            return Ok(());
        }
        // The candidate from the second arm is checked first. Neither
        // candidate is uniqueified, so duplicate candidate rows survive.
        let Some(recheck) = lateral_join::remap(x, &|i| {
            if i == width {
                Some(3)
            } else {
                (i == self.driver).then_some(0)
            }
        }) else {
            return Ok(());
        };
        let Some(test) = lateral_join::remap(y, &|i| {
            if i == width + 1 {
                Some(0)
            } else {
                (i == self.driver).then_some(i + 4)
            }
        }) else {
            return Ok(());
        };
        let w = scan_index(
            take(l.witness),
            bitmap,
            IndexSearch::Tuple(TupleSearch {
                heap: None,
                comparison: Comparison::Eq,
                bound: vec![ScalarValue::bigint(a.value)],
                bitmap: true,
            }),
        );
        let w = query(project(w, [a.witness_slot]), vec![a.key.clone()]);
        let cross = nested(
            project(product(l.product), []),
            w,
            condition(InnerReuse::Materialize, false),
        );
        let groups = Node::draft(OperatorKind::Aggregate {
            input: Box::new(cross),
            input_layout: Arc::new(RowLayout::new(vec![a.key.clone()])),
            hashed: true,
            sets: vec![],
            keys: vec![key(InputSlot(0))],
            expressions: vec![AggregateExpr::GroupKey(InputSlot(0))],
        });
        let matched = nested(
            groups,
            lookup(r.key, kb.storage, &b, 0),
            condition(InnerReuse::Scan, true),
        );
        // The second witness can have a different fixed prefix.
        let matched = Node::draft(OperatorKind::Projection {
            input: Box::new(matched),
            expressions: Projection::from_items(
                vec![
                    ProjectionItem::Forward(InputSlot(0)),
                    ProjectionItem::Forward(InputSlot(1)),
                    ProjectionItem::Constant(
                        ScalarValue::bigint(b.value),
                        sql_types::ColumnDesc::new(sql_types::Oid::INT4.sql_type(), false),
                    ),
                ],
                0,
            ),
        });
        let pair = scan_index(
            take(r.witness),
            pair.storage,
            IndexSearch::OuterTuple {
                slots: vec![InputSlot(2), InputSlot(0)],
                covered: true,
            },
        );
        let guard = nested(
            pair,
            std::mem::replace(r.product, query(Node::draft(OperatorKind::OneRow), vec![])),
            condition(InnerReuse::Scan, false),
        );
        let mut semi = condition(InnerReuse::Scan, true);
        semi.output = JoinOutput::Semi;
        let checked = nested(matched, query(project(guard, []), vec![]), semi);
        let mut check = condition(InnerReuse::Scan, true);
        check.predicates.push_predicate(recheck);
        let both = nested(checked, lookup(l.key, ka.storage, &a, 1), check);
        let mut final_join = condition(InnerReuse::Scan, false);
        final_join.predicates.push_predicate(test);
        self.columns.truncate(width);
        let joined = nested(both, query(take(base), self.columns), final_join);
        *root = project(joined, (4..4 + width).chain([3, 1]));
        Ok(())
    }
}
