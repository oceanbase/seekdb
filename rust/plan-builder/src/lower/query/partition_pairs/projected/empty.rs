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

pub(in super::super::super) struct Request<'a> {
    path: &'a optimizer::physical_planner::partition::levels::Empty,
    pub(in super::super::super) columns: Vec<ColumnDesc>,
}
impl<'a> Request<'a> {
    pub(in super::super::super) fn new(
        path: &'a optimizer::physical_planner::partition::levels::Empty,
    ) -> Self {
        Self {
            path,
            columns: vec![],
        }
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
        if x != self.path.empty.layout.len()
            || self.columns.len() != slots.iter().map(Vec::len).sum::<usize>()
        {
            return Ok(());
        }
        let Some(keys) = self
            .path
            .keys
            .iter()
            .map(|(a, key)| Some((InputSlot(*a), b.iter().position(|v| v == key)?)))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(());
        };
        let (pair, third) = match (self.path.tail, tail) {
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
        if Scan::read(outer, keys[0].0.0).is_none() {
            return Ok(());
        }
        let (children, z) = if let Some((third, _, z, j)) = third {
            let leaves = self
                .path
                .leaves
                .iter()
                .map(|&(pos, build_left)| {
                    Ok((
                        catalog.bind_leaf(third, pos)?,
                        catalog.bind_leaf(table, pos)?,
                        build_left,
                    ))
                })
                .collect::<Result<Vec<_>, C::Error>>()?;
            let children = leaves
                .into_iter()
                .map(|(l, r, build_left)| {
                    hash(
                        outer_node(Inner::Table(l)),
                        outer_node(Inner::Table(r)),
                        self.columns[x..x + y].to_vec(),
                        z,
                        (InputSlot(j), InputSlot(keys[0].1)),
                        build_left,
                        JoinKind::Inner,
                    )
                })
                .collect::<Vec<_>>();
            (children, z)
        } else {
            let mut bindings = PhysicalExprBuilder::join(vec![&[], b.as_slice()]);
            let tests = self
                .path
                .filters
                .iter()
                .map(|p| bindings.predicate(p))
                .collect::<Result<Vec<_>, _>>()?;
            (
                self.path
                    .leaves
                    .iter()
                    .map(|&(i, _)| Ok(filtered(catalog.bind_leaf(table, i)?, &tests)))
                    .collect::<Result<Vec<_>, C::Error>>()?,
                0,
            )
        };
        if children.is_empty() {
            return Ok(());
        }
        let empty = Node::Filter {
            input: Box::new(Node::OneRow),
            predicates: physical_expr::ExpressionGroup::predicates(vec![PhysicalExpr::constant(
                values::ScalarValue::boolean(false),
                sql_types::Oid::BOOL.sql_type(),
            )]),
        };
        let joined = computed::chain::keyed_hash(
            Node::Append { children },
            empty,
            self.path.empty.layout.clone(),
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
        *root = Node::Projection {
            input: Box::new(joined),
            expressions: Projection::from_items(items, 0),
        };
        spec.filter.clear();
        Ok(())
    }
}
