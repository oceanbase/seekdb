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
use physical_plan::OperatorKind;
use super::*;
use computed::chain::{filtered, hash, split};

pub(in super::super::super) struct Request {
    empty: Input,
    keys: Vec<(InputSlot, u64)>,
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
        let empty = columns(left)?;
        if !super::super::super::contradiction(&empty.filters) {
            return None;
        }
        let keys = conditions
            .iter()
            .map(|p| {
                let [a, b] = levels::equality(p)?;
                let query::ColumnIdentity::Output(field) = a.identity else {
                    return None;
                };
                empty.fields.get(field.0).copied().flatten()?;
                Some((InputSlot(field.0), b.catalog_id()?.0))
            })
            .collect::<Option<Vec<_>>>()?;
        let key = keys.first()?.1;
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
            keys,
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
        let Some(keys) = self
            .keys
            .iter()
            .map(|(a, key)| Some((*a, b.iter().position(|v| v == key)?)))
            .collect::<Option<Vec<_>>>()
        else {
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
        let Some(scan) = Scan::read(outer, keys[0].0 .0) else {
            return Ok(());
        };
        let span = i64::MIN..=i64::MAX;
        let (children, z) = if let Some((third, key, z, j)) = third {
            let pairs = catalog.aligned_partitions([third, table], [key, self.keys[0].1], span)?;
            let children = pairs
                .into_iter()
                .map(|[(l, n), (r, m)]| {
                    hash(
                        outer_node(Inner::Table(l)),
                        outer_node(Inner::Table(r)),
                        self.columns[x..x + y].to_vec(),
                        z,
                        (InputSlot(j), InputSlot(keys[0].1)),
                        n < m,
                        JoinKind::Inner,
                    )
                })
                .collect::<Vec<_>>();
            (children, z)
        } else {
            let probes = catalog.probe_partitions(table, scan.table)?;
            let mut bindings = PhysicalExprBuilder::join(vec![&[], b.as_slice()]);
            let tests = self
                .filters
                .iter()
                .map(|p| bindings.predicate(p))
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
        let empty = Node::draft(OperatorKind::Filter {
            input: Box::new(Node::draft(OperatorKind::OneRow)),
            predicates: physical_expr::ExpressionGroup::predicates(vec![PhysicalExpr::constant(
                values::ScalarValue::boolean(false),
                sql_types::Oid::BOOL.sql_type(),
            )]),
        });
        let joined = computed::chain::keyed_hash(
            Node::draft(OperatorKind::Append { children }),
            empty,
            self.empty.layout,
            z + y,
            keys.into_iter()
                .map(|(a, k)| (InputSlot(z + k), a))
                .collect(),
            false,
            JoinKind::Left,
        );
        // Restore the original A, B, C input slots for all consumers.
        let items = (z + y..z + y + x)
            .chain(z..z + y)
            .chain(0..z)
            .map(|i| ProjectionItem::Forward(InputSlot(i)))
            .collect();
        *root = Node::draft(OperatorKind::Projection {
            input: Box::new(joined),
            expressions: Projection::from_items(items, 0),
        });
        spec.filter.clear();
        Ok(())
    }
}
