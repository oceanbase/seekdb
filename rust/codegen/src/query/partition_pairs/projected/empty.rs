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

//! An empty nullable input can be joined once above the partitioned
//! stream. With a further inner equality on the preserved input, join
//! those two sources locally before null-extending their rows.
use super::*;
use computed::chain::{filtered, hash, split};

pub(in super::super::super) struct Request {
    empty: Input,
    field: InputSlot,
    key: u64,
    tail: Option<u64>,
    filters: Vec<Predicate>,
    pub(in super::super::super) columns: Vec<ColumnDesc>,
}

impl Request {
    pub(in super::super::super) fn choose(
        node: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
    ) -> Option<Self> {
        let (pair, tail) = match node {
            LogicalPlan::Join {
                left,
                right,
                kind: JoinKind::Inner,
                conditions,
                on_probes,
                lock: None,
            } if conditions.is_empty() && on_probes.is_empty() && plain_scan(right) == Some(2) => {
                (left.as_ref(), true)
            }
            _ => (node, false),
        };
        let LogicalPlan::Join {
            left,
            right,
            kind: JoinKind::Right | JoinKind::Full,
            conditions,
            on_probes,
            lock: None,
        } = pair
        else {
            return None;
        };
        if !on_probes.is_empty() || plain_scan(right) != Some(1) {
            return None;
        }
        let [test] = conditions.as_slice() else {
            return None;
        };
        let (a, key) = access::join_equality(test, RelationIndex(1))?;
        let query::ColumnIdentity::Output(field) = a.identity else {
            return None;
        };
        let empty = columns(left)?;
        if !a.column_type.sql_type.is_signed_integer()
            || !super::super::super::contradiction(&empty.filters)
        {
            return None;
        }
        empty.fields.get(field.0).copied().flatten()?;
        let (tail, filters) = if tail {
            let [link] = spec.filter.as_slice() else {
                return None;
            };
            let (b, c) = access::join_equality(link, RelationIndex(2))?;
            if b.relation.0 != 1 || b.catalog_id()?.0 != key {
                return None;
            }
            (Some(c), vec![])
        } else {
            if !spec
                .filter
                .iter()
                .all(|p| product::local_filter(p) == Some(1))
            {
                return None;
            }
            (None, spec.filter.clone())
        };
        Some(Self {
            empty,
            field: InputSlot(field.0),
            key,
            tail,
            filters,
            columns: vec![],
        })
    }

    pub(in super::super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<(), C::Error> {
        let [a, b, tail @ ..] = slots else {
            return Ok(());
        };
        let (x, y) = (a.len(), b.len());
        if x != self.empty.layout.len()
            || self.columns.len() != slots.iter().map(Vec::len).sum::<usize>()
        {
            return Ok(());
        }
        let Some(k) = b.iter().position(|v| *v == self.key) else {
            return Ok(());
        };
        let (pair, third) = match (self.tail, tail) {
            (Some(id), [c]) => {
                let Some((pair, table)) = split(root) else {
                    return Ok(());
                };
                let Some(slot) = c.iter().position(|v| *v == id) else {
                    return Ok(());
                };
                (pair, Some((table, id, c.len(), slot)))
            }
            (None, []) => (&*root, None),
            _ => return Ok(()),
        };
        let Some((outer, table)) = split(pair) else {
            return Ok(());
        };
        let Some(scan) = Scan::read(outer, self.field.0) else {
            return Ok(());
        };
        let span = i64::MIN..=i64::MAX;
        let (children, z) = if let Some((third, key, z, j)) = third {
            let pairs = catalog.aligned_partitions([third, table], [key, self.key], span)?;
            let children = pairs
                .into_iter()
                .map(|[(l, n), (r, m)]| {
                    hash(
                        outer_node(Inner::Table(l)),
                        outer_node(Inner::Table(r)),
                        self.columns[x..x + y].to_vec(),
                        z,
                        (InputSlot(j), InputSlot(k)),
                        n < m,
                        JoinKind::Inner,
                    )
                })
                .collect::<Vec<_>>();
            (children, z)
        } else {
            let probes = catalog.probe_partitions(table, scan.table)?;
            let mut lower = Lowering::join(vec![&[], b.as_slice()]);
            let tests = self
                .filters
                .iter()
                .map(|p| lower.predicate(p))
                .collect::<Result<Vec<_>, _>>()?;
            (
                probes
                    .into_iter()
                    .map(|(t, _, _)| filtered(t, &tests))
                    .collect(),
                0,
            )
        };
        if children.is_empty() {
            return Ok(());
        }
        let empty = Node::Filter {
            input: Box::new(Node::OneRow),
            predicates: vec![PhysicalExpr::constant(
                scalar::ScalarValue::boolean(false),
                sql_types::Oid::BOOL.sql_type(),
            )],
        };
        let joined = hash(
            Node::Append { children },
            empty,
            self.empty.layout,
            z + y,
            (InputSlot(z + k), self.field),
            false,
            JoinKind::Left,
        );
        // Restore the original A, B, C input slots for all consumers.
        let items = (z + y..z + y + x)
            .chain(z..z + y)
            .chain(0..z)
            .map(|i| ProjectionItem::Forward(InputSlot(i)))
            .collect();
        *root = Node::Projection {
            input: Box::new(joined),
            expressions: Projection::Expressions {
                items,
                memo_slots: 0,
            },
        };
        spec.filter.clear();
        Ok(())
    }
}
