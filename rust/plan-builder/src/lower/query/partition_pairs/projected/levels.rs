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

//! Descend through partition levels only as far as the equality keys
//! permit. Each input of a local hash join can itself be an append.
use super::*;

pub(in super::super::super) use optimizer::physical_planner::join::fractional::{
    equality, variables,
};

pub(in super::super::super) struct Request<'a> {
    path: &'a optimizer::physical_planner::partition::levels::Join,
    pub(in super::super::super) columns: Vec<ColumnDesc>,
}
impl<'a> Request<'a> {
    pub(in super::super::super) fn new(
        path: &'a optimizer::physical_planner::partition::levels::Join,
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
        layout: &[ColumnDesc],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<bool, C::Error> {
        let [l, r] = slots else { return Ok(false) };
        let (x, y) = (l.len(), r.len());
        let field = |i: usize, id: u64| match &self.path.projected {
            Some(inputs) => inputs[i].fields.iter().position(|f| *f == Some(id)),
            None => slots[i].iter().position(|v| *v == id),
        };
        let Some(keys) = self
            .path
            .keys
            .iter()
            .map(|[a, b]| Some((InputSlot(field(0, *a)?), InputSlot(field(1, *b)?))))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(false);
        };
        let mut scans = None;
        let mut filters = [vec![], vec![]];
        let (tables, columns) = if let Some(inputs) = &self.path.projected {
            let Node::Join {
                outer,
                inner: Inner::Query(inner),
                condition,
                ..
            } = root
            else {
                return Ok(false);
            };
            if condition.lateral
                || !condition.on_probes.is_empty()
                || x != inputs[0].layout.len()
                || y != inputs[1].layout.len()
            {
                return Ok(false);
            }
            let (Some(a), Some(b)) = (
                Scan::read(outer, keys[0].0.0),
                Scan::read(&inner.root, keys[0].1.0),
            ) else {
                return Ok(false);
            };
            let tables = [a.table, b.table];
            scans = Some([a, b]);
            (tables, inputs[1].layout.clone())
        } else {
            let Some((mut outer, right)) = computed::chain::split(root) else {
                return Ok(false);
            };
            while let Node::Filter { input, .. } = outer {
                outer = input;
            }
            let Some(left) = shape::full_scan(outer) else {
                return Ok(false);
            };
            if layout.len() != x + y {
                return Ok(false);
            }
            for i in 0..2 {
                let mut spaces = vec![&[][..]; 2];
                spaces[i] = slots[i].as_slice();
                let mut bindings = PhysicalExprBuilder::join(spaces);
                for test in &self.path.local[i] {
                    filters[i].push(bindings.predicate(test)?);
                }
            }
            ([left, right], layout[x..].to_vec())
        };
        let branch = |side: usize, leaves: &[usize]| -> Result<_, C::Error> {
            let mut children = Vec::with_capacity(leaves.len());
            for &position in leaves {
                let table = catalog.bind_leaf(tables[side], position)?;
                children.push(match &scans {
                    Some(inputs) => inputs[side].branch(table),
                    None => computed::chain::filtered(table, &filters[side]),
                });
            }
            let node = if children.len() == 1 {
                children.pop().unwrap()
            } else {
                Node::Append { children }
            };
            Ok(node)
        };
        let mut bindings = PhysicalExprBuilder::join(vec![l, r]);
        let post = self
            .path
            .post
            .iter()
            .map(|p| bindings.predicate(p))
            .collect::<Result<Vec<_>, _>>()?;
        let mut children = Vec::new();
        for group in &self.path.groups {
            let outer = branch(0, &group.leaves[0])?;
            let inner = branch(1, &group.leaves[1])?;
            let join = if group.nested {
                Node::Join {
                    outer: Box::new(outer),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: inner,
                        output: RowLayout::new(columns.clone()),
                    })),
                    method: JoinMethod::NestedLoop { probe: None },
                    condition: JoinCondition {
                        output: if self.path.kind == JoinKind::Inner {
                            JoinOutput::Matches
                        } else {
                            JoinOutput::PreserveLeft { null_width: y }
                        },
                        left_nulls: None,
                        predicates: physical_expr::ExpressionGroup::predicates(
                            self.path
                                .tests
                                .iter()
                                .map(|p| bindings.predicate(p))
                                .collect::<Result<Vec<_>, _>>()?,
                        ),
                        lateral: false,
                        parent_width: 0,
                        on_probes: vec![],
                        reuse: InnerReuse::Scan,
                    },
                }
            } else {
                computed::chain::keyed_hash(
                    outer,
                    inner,
                    columns.clone(),
                    x,
                    keys.clone(),
                    group.build_left,
                    self.path.kind,
                )
            };
            children.push(if post.is_empty() {
                join
            } else {
                Node::Filter {
                    input: Box::new(join),
                    predicates: physical_expr::ExpressionGroup::predicates(post.clone()),
                }
            });
        }
        *root = if children.len() == 1 {
            children.pop().unwrap()
        } else {
            Node::Append { children }
        };
        spec.filter.clear();
        if self.path.kind == JoinKind::Inner {
            dedup_keys(spec, &self.path.routes);
        }
        Ok(true)
    }
}
