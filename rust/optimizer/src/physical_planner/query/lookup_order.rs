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

//! Drive an indexed join from a smaller input on its right. An intervening
//! nullable lookup can move after that input if the new key depends only on
//! preserved rows. A RIGHT JOIN can supply an additional leading parameter
//! while retaining its own unmatched rows outside the reordered subtree.
use physical_plan::OperatorKind;
use super::{access, LogicalPlan, PhysicalExprBuilder, PlanCatalog, ProjectionSpec, Unsupported};
use physical_plan::{
    IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node,
    PhysicalPlan, Projection, ProjectionItem, ScanAccess,
};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use physical_expr::InputSlot;
use sql_types::{ColumnDesc, RowLayout};

pub(super) struct Request {
    pub(super) columns: Vec<ColumnDesc>,
    probe: (u64, u64),
    optional: (u64, u64),
    driver: (u64, u64),
    parent: Option<(u64, u64)>,
    residual: Predicate,
    covered: bool,
}

fn edge(p: &Predicate, from: usize, to: usize) -> Option<(u64, u64)> {
    let (v, id) = access::join_equality(p, RelationIndex(to))?;
    if v.relation.0 != from || !v.column_type.sql_type.is_signed_integer() {
        return None;
    }
    Some((v.catalog_id()?.0, id))
}
fn needs_heap(e: &Expr, key: u64) -> bool {
    match e {
        Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 2 => {
            v.catalog_id().is_none_or(|id| id.0 != key)
        }
        Expr::Subquery { .. } | Expr::Window(_) => true,
        _ => e.any_child(|e| needs_heap(e, key)),
    }
}

fn proof<'a, 's>(
    mut node: &'a LogicalPlan<'s>,
    spec: &ProjectionSpec<'_>,
) -> Option<(Request, Vec<&'a query::RelationRef<'s>>)> {
    if !spec.filter.is_empty()
        || !spec.having.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || spec.lock.is_some()
    {
        return None;
    }
    let mut joins = vec![];
    let mut scans = vec![];
    while let LogicalPlan::Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        lock: None,
    } = node
    {
        if !on_probes.is_empty() || joins.len() >= 4 {
            return None;
        }
        let LogicalPlan::Scan {
            table, lock: None, ..
        } = &**right
        else {
            return None;
        };
        scans.push(table);
        joins.push((*kind, conditions.as_slice()));
        node = left;
    }
    let LogicalPlan::Scan {
        table, lock: None, ..
    } = node
    else {
        return None;
    };
    scans.push(table);
    if scans
        .iter()
        .any(|t| t.sampling.is_some() || t.index_hints.is_some())
    {
        return None;
    }
    scans.reverse();
    joins.reverse();
    let [(JoinKind::Inner, [ab]), (JoinKind::Left, [x, y]), (JoinKind::Inner, [bd]), rest @ ..] =
        joins.as_slice()
    else {
        return None;
    };
    let parent = match rest {
        [] => None,
        [(JoinKind::Right, [be])] => Some(edge(be, 1, 4)?),
        _ => return None,
    };
    let (optional, residual) = if let Some(pair) = edge(x, 0, 2) {
        (pair, y)
    } else {
        (edge(y, 0, 2)?, x)
    };
    if !residual.is_immutable() {
        return None;
    }
    let mut valid = true;
    residual.clone().substitute_columns(&mut |v, level| {
        valid &= v.relation.0 < 2 && level == 0;
        None
    });
    if !valid {
        return None;
    }
    let covered = !spec
        .projection
        .iter()
        .any(|p| needs_heap(&p.expression, optional.1));
    Some((
        Request {
            columns: vec![],
            probe: edge(ab, 0, 1)?,
            optional,
            driver: edge(bd, 1, 3)?,
            parent,
            residual: residual.clone(),
            covered,
        },
        scans,
    ))
}

pub(super) fn request<C: PlanCatalog>(
    catalog: &C,
    node: &LogicalPlan<'_>,
    spec: &ProjectionSpec<'_>,
) -> Result<Option<Request>, C::Error> {
    if !catalog.index_scans_enabled() || !catalog.join_methods().nested_loop {
        return Ok(None);
    }
    let Some((path, scans)) = proof(node, spec) else {
        return Ok(None);
    };
    let (Some(rows), Some(driver)) = (
        catalog.estimated_rows(scans[1])?,
        catalog.estimated_rows(scans[3])?,
    ) else {
        return Ok(None);
    };
    let parents = if path.parent.is_some() {
        catalog.estimated_rows(scans[4])?.unwrap_or(rows)
    } else {
        1.0
    };
    Ok((driver * parents < rows).then_some(path))
}

fn condition<T, I>(width: Option<usize>, parent_width: usize) -> JoinCondition<T, I> {
    JoinCondition {
        reuse: InnerReuse::Scan,
        on_probes: vec![],
        lateral: true,
        parent_width,
        predicates: Default::default(),
        output: width.map_or(JoinOutput::Matches, |null_width| JoinOutput::PreserveLeft {
            null_width,
        }),
        left_nulls: None,
    }
}
fn join<T, I>(
    outer: Node<T, I>,
    root: Node<T, I>,
    columns: Vec<ColumnDesc>,
    condition: JoinCondition<T, I>,
) -> Node<T, I> {
    Node::draft(OperatorKind::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root,
            output: RowLayout::new(columns),
        })),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    })
}
fn scan<T, I>(table: T, index: I, key: IndexSearch) -> Node<T, I> {
    Node::draft(OperatorKind::Scan {
        table,
        access: ScanAccess::Secondary { index, key },
    })
}

impl Request {
    pub(super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
    ) -> Result<(), C::Error> {
        let branch = if self.parent.is_some() {
            let Node { kind: OperatorKind::Join {
                outer,
                inner: Inner::Table(_),
                ..
            }, .. } = &*root
            else {
                return Ok(());
            };
            outer.as_ref()
        } else {
            &*root
        };
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Table(_),
            ..
        }, .. } = branch
        else {
            return Ok(());
        };
        let Node { kind: OperatorKind::IndexNestedLoopJoin(c), .. } = outer.as_ref() else {
            return Ok(());
        };
        let Node { kind: OperatorKind::IndexNestedLoopJoin(b), .. } = c.outer.as_ref() else {
            return Ok(());
        };
        let Node { kind: OperatorKind::Scan { table: a, .. }, .. } = b.outer.as_ref() else {
            return Ok(());
        };
        let Some(ai) = catalog
            .covering_index(a, &[self.probe.0], &[self.probe.0])?
            .filter(|p| p.positions == [0])
        else {
            return Ok(());
        };
        let Some(ci) = catalog
            .covering_index(&c.inner.table, &[self.optional.1], &[self.optional.1])?
            .filter(|p| !p.fetch_heap && p.positions == [0])
        else {
            return Ok(());
        };
        let slot = |i: usize, id| slots[i].iter().position(|&n| n == id).ok_or(Unsupported);
        let d = slot(3, self.driver.1)?;
        let (bi, bkey) = if let Some((col, parent)) = self.parent {
            let keys = [self.driver.0, col];
            let Some(index) = catalog
                .covering_index(&b.inner.table, &keys, &keys)?
                .filter(|p| p.positions.len() == 2)
            else {
                return Ok(());
            };
            let pair = [InputSlot(slots[4].len() + d), InputSlot(slot(4, parent)?)];
            (
                index.storage,
                IndexSearch::OuterTuple { slots: index.positions.iter().map(|&i| pair[i]).collect(), covered: false },
            )
        } else {
            let Some(index) = catalog.bitmap_key(&b.inner.table, self.driver.0, false)? else {
                return Ok(());
            };
            (index, IndexSearch::OuterBitmap(InputSlot(d)))
        };
        let akey = InputSlot(slots[3].len() + slot(1, self.probe.1)?);
        let ckey = InputSlot(slots[3].len() + slots[1].len() + slot(0, self.optional.0)?);
        let mut residual = self.residual;
        let order = [3, 1, 0, 2];
        residual.substitute_columns(&mut |mut v, _| {
            v.relation = RelationIndex(order.iter().position(|&i| i == v.relation.0)?);
            Some(Expr::Column(ColumnRef::Column(v)))
        });
        let mut guard = condition(Some(slots[2].len()), 0);
        guard.predicates.push_predicate(
            PhysicalExprBuilder::join(order.iter().map(|&i| slots[i].as_slice()).collect())
                .predicate(&residual)?,
        );
        let mut layouts = Vec::new();
        let mut rest = self.columns.as_slice();
        for s in slots {
            let Some((cols, next)) = rest.split_at_checked(s.len()) else {
                return Ok(());
            };
            layouts.push(cols);
            rest = next;
        }
        let tree = std::mem::replace(root, Node::draft(OperatorKind::OneRow));
        let (branch, parent) = if self.parent.is_some() {
            let Node { kind: OperatorKind::Join {
                outer,
                inner: Inner::Table(t),
                ..
            }, .. } = tree
            else {
                unreachable!()
            };
            (*outer, Some(t))
        } else {
            (tree, None)
        };
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Table(t),
            ..
        }, .. } = branch
        else {
            unreachable!()
        };
        let Node { kind: OperatorKind::IndexNestedLoopJoin(c), .. } = *outer else {
            unreachable!()
        };
        let Node { kind: OperatorKind::IndexNestedLoopJoin(b), .. } = *c.outer else {
            unreachable!()
        };
        let Node { kind: OperatorKind::Scan { table: a, .. }, .. } = *b.outer else {
            unreachable!()
        };
        let param = parent.as_ref().map_or(0, |_| slots[4].len());
        let mut tree = join(
            super::outer_node(Inner::Table(t)),
            scan(b.inner.table, bi, bkey),
            layouts[1].to_vec(),
            condition(None, param),
        );
        tree = join(
            tree,
            scan(
                a,
                ai.storage,
                IndexSearch::Outer {
                    slot: akey,
                    position: 0,
                    covered: false,
                },
            ),
            layouts[0].to_vec(),
            condition(None, 0),
        );
        tree = join(
            tree,
            scan(
                c.inner.table,
                ci.storage,
                IndexSearch::Outer {
                    slot: ckey,
                    position: 0,
                    covered: self.covered,
                },
            ),
            layouts[2].to_vec(),
            guard,
        );
        if let Some(t) = parent {
            let cols = order
                .iter()
                .flat_map(|&i| layouts[i].iter().cloned())
                .collect::<Vec<_>>();
            let width = cols.len();
            tree = join(
                super::outer_node(Inner::Table(t)),
                tree,
                cols,
                condition(Some(width), 0),
            );
        }
        let mut offsets = [0; 5];
        let mut at = param;
        for i in order {
            offsets[i] = at;
            at += slots[i].len()
        }
        let items = slots
            .iter()
            .enumerate()
            .flat_map(|(i, s)| offsets[i]..offsets[i] + s.len())
            .map(|i| ProjectionItem::Forward(InputSlot(i)))
            .collect();
        *root = Node::draft(OperatorKind::Projection {
            input: Box::new(tree),
            expressions: Projection::from_items(items, 0),
        });
        Ok(())
    }
}
