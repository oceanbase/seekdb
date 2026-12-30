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
use physical_plan::OperatorKind;
use super::*;
use physical_plan::{IndexSearch, ScanAccess};
use sql_types::ColumnDesc;

pub(super) struct Lookup<I> {
    index: I,
    key: IndexSearch,
    expression: Option<Arc<PhysicalExpr>>,
    order: Vec<usize>,
}

fn equality(p: &Predicate) -> Option<(&Expr, &Expr)> {
    let Predicate::Compare {
        operator,
        left,
        right,
        ..
    } = p
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq)
        || ![left, right]
            .iter()
            .all(|e| e.sql_type().is_some_and(|t| t.is_signed_integer()))
    {
        return None;
    }
    let fact = |e: &Expr| matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0);
    match (fact(left), fact(right)) {
        (true, false) => Some((left, right)),
        (false, true) => Some((right, left)),
        _ => None,
    }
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

fn bitmap<'a>(
    p: &'a Predicate,
    slots: &[Vec<u64>],
) -> Option<(&'a Expr, IndexSearch, Option<Arc<PhysicalExpr>>)> {
    if let Predicate::Logical {
        operator: query::LogicalOperator::Or,
        operands,
    } = p
    {
        let mut key = None;
        let mut parameters = Vec::new();
        for term in operands.iter() {
            let Expr::Predicate(p) = term else {
                return None;
            };
            let (column, expr) = equality(p)?;
            if key.replace(column).is_some_and(|k| k != column) {
                return None;
            }
            parameters.push(bind(expr, slots, [2, 3])?.input_slot()?);
        }
        Some((key?, IndexSearch::OuterBitmapKeys(parameters), None))
    } else {
        let (column, expr) = equality(p)?;
        let value = bind(expr, slots, [2, 3])?;
        Some((
            column,
            IndexSearch::OuterBitmap(InputSlot(slots[2].len() + slots[3].len())),
            Some(value),
        ))
    }
}

pub(super) fn lookup<C: PlanCatalog>(
    catalog: &C,
    table: &C::Table,
    first: &Predicate,
    second: &Predicate,
    build: usize,
    slots: &[Vec<u64>],
) -> Result<Option<Lookup<C::Index>>, C::Error> {
    if slots.len() == 4 {
        let Some((fact, key, expression)) = bitmap(second, slots) else {
            return Ok(None);
        };
        return Ok(catalog
            .parameter_index(table, fact)?
            .and_then(|(index, pos)| {
                (pos == 0).then_some(Lookup {
                    index,
                    key,
                    expression,
                    order: vec![2, 3, 0, 1],
                })
            }));
    }
    let (Some((a, _)), Some((b, _))) = (join_key(first, build), join_key(second, 3 - build)) else {
        return Ok(None);
    };
    let ids = [a, b];
    let Some(path) = catalog.distinct_index(table, &ids, &ids)? else {
        return Ok(None);
    };
    if path.fetch_heap || path.positions.len() != 2 || a == b {
        return Ok(None);
    }
    let order = [build, 3 - build];
    let mut keys = Vec::new();
    for p in [first, second] {
        let Some((_, expr)) = equality(p) else {
            return Ok(None);
        };
        let Some(slot) = bind(expr, slots, order).and_then(|e| e.input_slot()) else {
            return Ok(None);
        };
        keys.push(slot);
    }
    Ok(Some(Lookup {
        index: path.storage,
        key: IndexSearch::OuterTuple {
            slots: path.positions.iter().map(|&i| keys[i]).collect(),
            covered: false,
        },
        expression: None,
        order: vec![build, 3 - build, 0],
    }))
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
            Node::draft(OperatorKind::Scan {
                table,
                access: ScanAccess::Secondary { index, key },
            }),
            layouts[0].clone(),
        );
        let driver = outer_node(take(a)?);
        if order.len() == 3 {
            let lookup = Node::draft(OperatorKind::Join {
                outer: Box::new(outer_node(take(b)?)),
                inner: fact,
                method: JoinMethod::NestedLoop { probe: None },
                condition: JoinCondition {
                    lateral: true,
                    parent_width: layouts[a].len(),
                    ..condition(vec![])
                },
            });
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
    Node::draft(OperatorKind::Projection {
        input: Box::new(child),
        expressions: Projection::from_items(items, 0),
    })
}
