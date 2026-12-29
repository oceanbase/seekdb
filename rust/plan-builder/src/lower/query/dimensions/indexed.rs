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

//! Drive a selective fact-table index with two independent inputs.
//! The compound case binds the first input as an ancestor of the
//! second scan. A disjunction uses the union of the matching locators.
use super::*;
use physical_plan::{IndexSearch, ScanAccess};
use sql_types::ColumnDesc;

pub(super) struct Lookup<I> {
    index: I,
    key: IndexSearch,
    expression: Option<Arc<PhysicalExpr>>,
    order: Vec<usize>,
}

fn bind(e: &Expr, slots: &[Vec<u64>], order: [usize; 2]) -> Option<Arc<PhysicalExpr>> {
    if e.uses_parameter() || e.references_outer() || e.contains_set_returning_call() {
        return None;
    }
    let mut key = e.clone();
    let mut valid = true;
    key.substitute_columns(&mut |mut v, _| {
        let Some(i) = order.iter().position(|&i| v.relation.0 == i) else {
            valid = false;
            return None;
        };
        v.relation = RelationIndex(i);
        Some(Expr::Column(ColumnRef::Column(v)))
    });
    if !valid {
        return None;
    }
    PhysicalExprBuilder::join(order.iter().map(|&i| slots[i].as_slice()).collect())
        .expression(&key)
        .ok()
}

pub(super) fn lookup<C: PlanCatalog>(
    catalog: &C,
    table: &C::Table,
    path: optimizer::physical_planner::join::projection::DimensionLookup,
    build: usize,
    slots: &[Vec<u64>],
) -> Result<Lookup<C::Index>, C::Error> {
    use optimizer::physical_planner::join::projection::DimensionLookup;
    let direct = |keys: Vec<Expr>, order| {
        keys.iter()
            .map(|expr| {
                bind(expr, slots, order)
                    .and_then(|e| e.input_slot())
                    .ok_or(Unsupported)
            })
            .collect::<Result<Vec<_>, _>>()
    };
    let (index, key, expression, order) = match path {
        DimensionLookup::Bitmap(index, keys) => (
            index,
            IndexSearch::OuterBitmapKeys(direct(keys, [2, 3])?),
            None,
            vec![2, 3, 0, 1],
        ),
        DimensionLookup::Computed(index, key) => (
            index,
            IndexSearch::OuterBitmap(InputSlot(slots[2].len() + slots[3].len())),
            Some(bind(&key, slots, [2, 3]).ok_or(Unsupported)?),
            vec![2, 3, 0, 1],
        ),
        DimensionLookup::Tuple(index, keys) => {
            let other = 3 - build;
            (
                index,
                IndexSearch::OuterTuple {
                    slots: direct(keys, [build, other])?,
                    covered: false,
                },
                None,
                vec![build, other, 0],
            )
        }
    };
    Ok(Lookup {
        index: catalog.bind_index(table, index)?,
        key,
        expression,
        order,
    })
}

impl<I> Lookup<I> {
    pub(super) fn apply<T>(
        self,
        table: T,
        take: &mut impl FnMut(usize) -> Result<Inner<T, I>, Unsupported>,
        layouts: &[Vec<ColumnDesc>],
    ) -> Result<(Node<T, I>, Vec<usize>), Unsupported> {
        let Self {
            index,
            key,
            order,
            expression,
        } = self;
        let a = order[0];
        let b = order[1];
        let fact = plan(
            Node::Scan {
                table,
                access: ScanAccess::Secondary { index, key },
            },
            layouts[0].clone(),
        );
        let driver = outer_node(take(a)?);
        if order.len() == 3 {
            let lookup = Node::Join {
                outer: Box::new(outer_node(take(b)?)),
                inner: fact,
                method: JoinMethod::NestedLoop { probe: None },
                condition: JoinCondition {
                    lateral: true,
                    parent_width: layouts[a].len(),
                    ..condition(vec![])
                },
            };
            let fields = layouts[b].iter().chain(&layouts[0]).cloned().collect();
            return Ok((propagate::lateral(driver, plan(lookup, fields)), order));
        }
        let mut pair = product(driver, take(b)?, vec![]);
        let width = layouts[a].len() + layouts[b].len();
        let computed = expression.is_some();
        if let Some(expr) = expression {
            let mut items = forward(0..width).collect::<Vec<_>>();
            items.push(ProjectionItem::Compute {
                result_type: expr.result_type().clone(),
                expr,
            });
            pair = project(pair, items);
        }
        let mut joined = propagate::lateral(pair, fact);
        if computed {
            let items = forward(0..width)
                .chain(forward(width + 1..width + 1 + layouts[0].len()))
                .collect();
            joined = project(joined, items);
        }
        Ok((joined, order))
    }
}

fn forward(slots: std::ops::Range<usize>) -> impl Iterator<Item = ProjectionItem> {
    slots.map(|i| ProjectionItem::Forward(InputSlot(i)))
}
fn project<T, I>(child: Node<T, I>, items: Vec<ProjectionItem>) -> Node<T, I> {
    Node::Projection {
        input: Box::new(child),
        expressions: Projection::from_items(items, 0),
    }
}
