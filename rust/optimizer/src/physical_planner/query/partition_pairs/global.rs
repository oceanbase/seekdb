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

//! When no complete partition key is available, both independent
//! appends must participate in one join. Never zip by leaf position.
use physical_plan::OperatorKind;
use super::*;

pub(super) fn append<C: PlanCatalog>(
    catalog: &C,
    table: &C::Table,
    peer: &C::Table,
) -> Result<Option<(Node<C::Table, C::Index>, f32)>, C::Error> {
    let leaves = catalog.probe_partitions(table, peer)?;
    if leaves.is_empty() {
        return Ok(None);
    }
    let rows = leaves.iter().map(|(_, _, n)| *n).sum();
    let children = leaves
        .into_iter()
        .map(|(t, _, _)| outer_node(Inner::Table(t)))
        .collect();
    Ok(Some((Node::draft(OperatorKind::Append { children }), rows)))
}

use physical_plan::{IndexSearch, Projection, ProjectionItem, ScanAccess};
use sql_types::postgres::Comparison;

mod star;

pub(in super::super) enum Request {
    Outer(star::Path),
    Range {
        ids: [u64; 2],
        op: Comparison,
        inner: Vec<ColumnDesc>,
    },
    Star {
        ids: [u64; 3],
        middle: Vec<ColumnDesc>,
        last: Vec<ColumnDesc>,
    },
}

fn columns<C: PlanCatalog>(catalog: &C, node: &LogicalPlan<'_>) -> Option<Vec<ColumnDesc>> {
    let LogicalPlan::Scan { table, .. } = node else {
        return None;
    };
    catalog.scan_layout(table)
}

impl Request {
    pub(in super::super) fn choose<C: PlanCatalog>(
        catalog: &C,
        node: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
    ) -> Option<Self> {
        let LogicalPlan::Join {
            left,
            right,
            kind,
            conditions,
            on_probes,
            lock: None,
        } = node
        else {
            return None;
        };
        if !on_probes.is_empty() || spec.projection.iter().any(|t| whole_row(&t.expression)) {
            return None;
        }
        if *kind == JoinKind::Left
            && catalog.join_methods().nested_loop
            && catalog.index_scans_enabled()
            && spec.filter.is_empty()
            && plain_scan(left) == Some(0)
            && plain_scan(right) == Some(1)
        {
            let [Predicate::Compare {
                operator,
                left: Expr::Column(ColumnRef::Column(a)),
                right: Expr::Column(ColumnRef::Column(b)),
                ..
            }] = conditions.as_slice()
            else {
                return None;
            };
            if !a.column_type.sql_type.is_signed_integer()
                || a.column_type.sql_type != b.column_type.sql_type
            {
                return None;
            }
            use Comparison::*;
            let op = access::key_comparison(*operator)?;
            let (a, b, op) = match (a.relation.0, b.relation.0) {
                (0, 1) => (
                    a,
                    b,
                    match op {
                        Lt => Gt,
                        Le => Ge,
                        Gt => Lt,
                        Ge => Le,
                        _ => return None,
                    },
                ),
                (1, 0) if matches!(op, Lt | Gt | Le | Ge) => (b, a, op),
                _ => return None,
            };
            return Some(Self::Range {
                ids: [a.catalog_id()?.0, b.catalog_id()?.0],
                op,
                inner: columns(catalog, right)?,
            });
        }
        if catalog.join_methods().hash && plain_scan(right)==Some(2) {
            if let Some(path)=star::Path::choose(catalog,left,right,*kind,conditions,spec) {
                return Some(Self::Outer(path));
            }
        }
        if !catalog.join_methods().hash || *kind != JoinKind::Inner || plain_scan(right) != Some(2)
        {
            return None;
        }
        let LogicalPlan::Join {
            left: a,
            right: b,
            kind: JoinKind::Inner,
            conditions: prefix,
            on_probes,
            lock: None,
        } = left.as_ref()
        else {
            return None;
        };
        if plain_scan(a) != Some(0) || plain_scan(b) != Some(1) || !on_probes.is_empty() {
            return None;
        }
        let mut ids = [None; 3];
        for p in prefix.iter().chain(conditions).chain(&spec.filter) {
            let [x, y] = projected::levels::variables(p)?;
            let (root, side) = if x.relation.0 == 0 { (x, y) } else { (y, x) };
            if root.relation.0 != 0 || !matches!(side.relation.0, 1 | 2) {
                return None;
            }
            let root_id = root.catalog_id()?.0;
            if ids[0].replace(root_id).is_some_and(|old| old != root_id)
                || ids[side.relation.0].replace(side.catalog_id()?.0).is_some()
            {
                return None;
            }
        }
        Some(Self::Star {
            ids: [ids[0]?, ids[1]?, ids[2]?],
            middle: columns(catalog, b)?,
            last: columns(catalog, right)?,
        })
    }

    pub(in super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<(), C::Error> {
        let slot = |i: usize, id: u64| slots.get(i)?.iter().position(|v| *v == id).map(InputSlot);
        let Some((prefix, right)) = computed::chain::split(root) else {
            return Ok(());
        };
        match self {
            Self::Outer(path) => {
                let Some((input, middle))=computed::chain::split(prefix) else {return Ok(())};
                let mut scan=input;
                while let Node { kind: OperatorKind::Filter{input,..}, .. }=scan {scan=input}
                let Some(left) = shape::full_scan(scan) else { return Ok(()) };
                if let Some(plan)=path.build(catalog,[left,middle,right],slots,spec)? {
                    *root=plan;
                }
            }
            Self::Range {
                ids: [a, b],
                op,
                inner,
            } => {
                let (Some(left), Some(slot)) = (shape::full_scan(prefix), slot(0, a)) else {
                    return Ok(());
                };
                let Some((outer, _)) = append(catalog, left, right)? else {
                    return Ok(());
                };
                let mut children = vec![];
                for (table, _, _) in catalog.probe_partitions(right, left)? {
                    let Some(index) = catalog.leaf_key(&table, b)?.1 else {
                        return Ok(());
                    };
                    children.push(Node::draft(OperatorKind::Scan {
                        table,
                        access: ScanAccess::Secondary {
                            index,
                            key: IndexSearch::OuterSigned {
                                slot,
                                comparison: op,
                            },
                        },
                    }));
                }
                if children.is_empty() {
                    return Ok(());
                }
                *root = Node::draft(OperatorKind::Join {
                    outer: Box::new(outer),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: Node::draft(OperatorKind::Append { children }),
                        output: RowLayout::new(inner.clone()),
                    })),
                    method: JoinMethod::NestedLoop { probe: None },
                    condition: JoinCondition {
                        output: JoinOutput::PreserveLeft {
                            null_width: inner.len(),
                        },
                        left_nulls: None,
                        reuse: InnerReuse::Scan,
                        on_probes: vec![],
                        predicates: Default::default(),
                        lateral: true,
                        parent_width: 0,
                    },
                });
            }
            Self::Star {
                ids: [a, b, c],
                middle,
                last,
            } => {
                let [l, m, r] = slots else { return Ok(()) };
                let (x, y, z) = (l.len(), m.len(), r.len());
                if y != middle.len() || z != last.len() {
                    return Ok(());
                }
                let (Some(i), Some(j), Some(k)) = (slot(0, a), slot(1, b), slot(2, c)) else {
                    return Ok(());
                };
                let Some((first, second)) = sources(prefix, x, y) else {
                    return Ok(());
                };
                // Join search can already have placed the aligned inputs first.
                // Keep each table's key and layout together when changing the order.
                let all = i64::MIN..=i64::MAX;
                let mut pairs = catalog.aligned_partitions([first, second], [a, b], all.clone())?;
                let swap = pairs.is_empty();
                let middle = (second, middle, j);
                let last = (right, last, k);
                let ((peer, peer_columns, peer_key), (remaining, columns, key)) = if swap {
                    pairs = catalog.aligned_partitions([first, right], [a, c], all)?;
                    (last, middle)
                } else {
                    (middle, last)
                };
                let Some((other, rows)) = append(catalog, remaining, first)? else {
                    return Ok(());
                };
                let width = x + peer_columns.len();
                let (local, estimate) = if pairs.is_empty() {
                    let (Some((l, n)), Some((r, m))) =
                        (append(catalog, first, peer)?, append(catalog, peer, first)?)
                    else {
                        return Ok(());
                    };
                    if rows < m {
                        return Ok(());
                    }
                    (
                        computed::chain::hash(
                            l,
                            r,
                            peer_columns,
                            x,
                            (i, peer_key),
                            n < m,
                            JoinKind::Inner,
                        ),
                        n.min(m),
                    )
                } else {
                    let mut total = 0.;
                    let children = pairs
                        .into_iter()
                        .map(|[(l, n), (r, m)]| {
                            total += n.min(m);
                            computed::chain::hash(
                                outer_node(Inner::Table(l)),
                                outer_node(Inner::Table(r)),
                                peer_columns.clone(),
                                x,
                                (i, peer_key),
                                n < m,
                                JoinKind::Inner,
                            )
                        })
                        .collect();
                    (Node::draft(OperatorKind::Append { children }), total)
                };
                let join = computed::chain::hash(
                    local,
                    other,
                    columns,
                    width,
                    (i, key),
                    estimate <= rows,
                    JoinKind::Inner,
                );
                *root = if swap {
                    let items = (0..x)
                        .chain(x + z..x + z + y)
                        .chain(x..x + z)
                        .map(|s| ProjectionItem::Forward(InputSlot(s)))
                        .collect();
                    Node::draft(OperatorKind::Projection {
                        input: Box::new(join),
                        expressions: Projection::from_items(items, 0),
                    })
                } else {
                    join
                };
                spec.filter.clear();
            }
        }
        Ok(())
    }
}

// An earlier join-order decision may have swapped the two scans. Accept
// only the exact permutation that puts all original columns back.
fn sources<T, I>(mut node: &Node<T, I>, x: usize, y: usize) -> Option<(&T, &T)> {
    while let Node { kind: OperatorKind::Filter { input, .. }, .. } = node {
        node = input
    }
    let (node, swap) = match shape::projection(node) {
        Some((input, items)) if items.len() == x + y
            && items
                .iter()
                .zip((y..y + x).chain(0..y))
                .all(|(v, i)| matches!(v,ProjectionItem::Forward(s) if s.0==i)) =>
        {
            (input, true)
        }
        _ => (node, false),
    };
    let (l, r) = computed::chain::split(node)?;
    let l = shape::full_scan(l)?;
    Some(if swap { (r, l) } else { (l, r) })
}
