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

//! Match each equality operand to its own partition expression. Temporary
//! key columns are internal to the hash join, including for SELECT *.
use physical_plan::OperatorKind;
use super::*;
use physical_plan::{Projection, ProjectionItem as Item};
use physical_expr::PhysicalExpr;
use std::sync::Arc;

pub(in super::super) mod chain;
pub(super) mod merge;
pub(super) mod semi;

pub(in super::super) struct Request {
    keys: [Expr; 2],
    filters: [Vec<Predicate>; 2],
    pub(in super::super) columns: Vec<ColumnDesc>,
}

fn local(expr: &Expr, side: usize) -> Option<Expr> {
    if !expr.is_immutable() || !expr.sql_type()?.is_signed_integer() {
        return None;
    }
    let mut key = expr.clone();
    let mut found = false;
    let mut valid = true;
    key.substitute_columns(&mut |mut v, levels| {
        found = true;
        valid &= levels == 0 && v.relation.0 == side && v.catalog_id().is_some();
        v.relation = RelationIndex(0);
        Some(Expr::Column(ColumnRef::Column(v)))
    });
    (found && valid).then_some(key)
}

fn keyed<T, I>(
    table: T,
    width: usize,
    expr: &Arc<PhysicalExpr>,
    filters: &[Arc<PhysicalExpr>],
) -> Node<T, I> {
    let mut node = outer_node(Inner::Table(table));
    if !filters.is_empty() {
        node = Node::draft(OperatorKind::Filter {
            input: Box::new(node),
            predicates: physical_expr::ExpressionGroup::predicates(filters.to_vec()),
        });
    }
    with_key(node, width, expr)
}

fn with_key<T, I>(node: Node<T, I>, width: usize, expr: &Arc<PhysicalExpr>) -> Node<T, I> {
    let mut items = (0..width)
        .map(|i| Item::Forward(InputSlot(i)))
        .collect::<Vec<_>>();
    items.push(Item::Compute {
        expr: expr.clone(),
        result_type: expr.result_type().clone(),
    });
    Node::draft(OperatorKind::Projection {
        input: Box::new(node),
        expressions: Projection::from_items(items, 0),
    })
}

impl Request {
    pub(in super::super) fn choose(
        node: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
    ) -> Option<Self> {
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
        if plain_scan(left) != Some(0) || plain_scan(right) != Some(1) || !on_probes.is_empty() {
            return None;
        }
        let mut filters = [vec![], vec![]];
        let mut keys = None;
        for p in conditions.iter().chain(&spec.filter) {
            if let Some(i) = product::local_filter(p) {
                filters.get_mut(i)?.push(p.clone());
                continue;
            }
            let Predicate::Compare {
                operator,
                left,
                right,
                ..
            } = p
            else {
                return None;
            };
            if keys.is_some()
                || access::key_comparison(*operator) != Some(query::Comparison::Eq)
                || left.sql_type() != right.sql_type()
            {
                return None;
            }
            keys = Some(
                [(left, right), (right, left)]
                    .into_iter()
                    .find_map(|(a, b)| Some([local(a, 0)?, local(b, 1)?]))?,
            );
        }
        Some(Self {
            keys: keys?,
            filters,
            columns: vec![],
        })
    }

    pub(in super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        spec: &mut ProjectionSpec<'_>,
    ) -> Result<(), C::Error> {
        let [l, r] = slots else { return Ok(()) };
        let (x, y) = (l.len(), r.len());
        if self.columns.len() != x + y {
            return Ok(());
        }
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Table(right),
            condition,
            ..
        }, .. } = &*root
        else {
            return Ok(());
        };
        if condition.lateral
            || condition.output != JoinOutput::Matches
            || condition.left_nulls.is_some()
            || !condition.on_probes.is_empty()
        {
            return Ok(());
        }
        let mut scan = outer.as_ref();
        while let Node { kind: OperatorKind::Filter { input, .. }, .. } = scan {
            scan = input
        }
        let Some(left) = shape::full_scan(scan) else {
            return Ok(());
        };
        let [a, b] = &self.keys;
        let pairs = catalog.expression_partitions([left, right], &[[a, b]])?;
        if pairs.is_empty() && self.filters.iter().any(|v| !v.is_empty()) {
            return Ok(());
        }
        let left_key = PhysicalExprBuilder::join(vec![l]).expression(a)?;
        let right_key = PhysicalExprBuilder::join(vec![r]).expression(b)?;
        let mut columns = self.columns[x..].to_vec();
        columns.push(ColumnDesc::new(right_key.result_type().clone(), true));
        let layout = RowLayout::new(columns);
        let mut filters = [vec![], vec![]];
        for (i, tests) in self.filters.iter().enumerate() {
            let mut spaces = vec![&[][..]; 2];
            spaces[i] = &slots[i];
            let mut bindings = PhysicalExprBuilder::join(spaces);
            for test in tests {
                filters[i].push(bindings.predicate(test)?)
            }
        }
        let visible = (0..x)
            .chain(x + 1..x + 1 + y)
            .map(|i| Item::Forward(InputSlot(i)))
            .collect::<Vec<_>>();
        if pairs.is_empty() {
            let (Some((l, n)), Some((r, m))) = (
                global::append(catalog, left, right)?,
                global::append(catalog, right, left)?,
            ) else {
                return Ok(());
            };
            // Prefer building on a direct key. It needs no expression
            // evaluation before the probe side can start producing rows.
            let build_left = match (left_key.input_slot(), right_key.input_slot()) {
                (Some(_), None) => true,
                (None, Some(_)) => false,
                _ => n < m,
            };
            let join = chain::keyed_hash(
                with_key(l, x, &left_key),
                with_key(r, y, &right_key),
                layout.columns().to_vec(),
                x + 1,
                vec![(InputSlot(x), InputSlot(y))],
                build_left,
                JoinKind::Inner,
            );
            *root = Node::draft(OperatorKind::Projection {
                input: Box::new(join),
                expressions: Projection::from_items(visible, 0),
            });
            spec.filter.clear();
            return Ok(());
        }
        let mut children = vec![];
        for [(left, n), (right, m)] in pairs {
            let n = Path::filtered_rows(catalog, &left, &self.filters[0], n)?;
            let m = Path::filtered_rows(catalog, &right, &self.filters[1], m)?;
            // A single estimated probe can avoid hashing an entire leaf.
            // Keep the private keys in the same positions as the hash path.
            let probe = if n.round() == 1.
                && m > 1.
                && filters[1].is_empty()
                && left_key.input_slot().is_some()
                && catalog.join_methods().nested_loop
                && catalog.index_scans_enabled()
            {
                catalog
                    .parameter_index(&right, b)?
                    .filter(|(_, pos)| *pos == 0)
            } else {
                None
            };
            let outer = Box::new(keyed(left, x, &left_key, &filters[0]));
            let join = if let Some((index, _)) = probe {
                let Some(expr) =
                    super::super::lateral_join::remap(&right_key, &|i| Some(x + 1 + i))
                else {
                    return Ok(());
                };
                let mut items = (0..x + 1 + y)
                    .map(|i| Item::Forward(InputSlot(i)))
                    .collect::<Vec<_>>();
                items.push(Item::Compute {
                    result_type: expr.result_type().clone(),
                    expr,
                });
                let lookup = Node::draft(OperatorKind::IndexNestedLoopJoin(physical_plan::IndexNestedLoopJoin {
                    outer,
                    inner: physical_plan::IndexProbe {
                        table: right,
                        index,
                    },
                    outer_slot: InputSlot(x),
                    suffix: None,
                    condition: JoinCondition {
                        reuse: InnerReuse::Scan,
                        on_probes: vec![],
                        lateral: false,
                        parent_width: 0,
                        predicates: Default::default(),
                        output: JoinOutput::Matches,
                        left_nulls: None,
                    },
                }));
                Node::draft(OperatorKind::Projection {
                    input: Box::new(lookup),
                    expressions: Projection::from_items(items, 0),
                })
            } else {
                Node::draft(OperatorKind::Join {
                    outer,
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root: keyed(right, y, &right_key, &filters[1]),
                        output: layout.clone(),
                    })),
                    method: JoinMethod::HashPairs {
                        keys: vec![(InputSlot(x), InputSlot(y))],
                        build_left: n < m,
                        widths: (x + 1, y + 1),
                    },
                    condition: JoinCondition {
                        reuse: InnerReuse::Scan,
                        on_probes: vec![],
                        lateral: false,
                        parent_width: 0,
                        predicates: Default::default(),
                        output: JoinOutput::Matches,
                        left_nulls: None,
                    },
                })
            };
            children.push(Node::draft(OperatorKind::Projection {
                input: Box::new(join),
                expressions: Projection::from_items(visible.clone(), 0),
            }));
        }
        spec.filter.clear();
        *root = Node::draft(OperatorKind::Append { children });
        Ok(())
    }
}
