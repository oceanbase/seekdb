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

//! A strict equality to a projected key rejects a whole nullable
//! dimension. Propagate its fixed value to the other dimension scans,
//! retaining the correlated projection as the source of the probe key.
use physical_plan::OperatorKind;
use super::projected::split;
use super::*;
use physical_plan::{IndexSearch, ScanAccess};
use query::{ColumnIdentity, Var};
use sql_types::Oid;

pub(in super::super) struct Path {
    fact: Expr,
    ids: [u64; 4],
    value: i64,
    driver_width: usize,
}

fn equality(p: &Predicate, a: usize, b: usize) -> Option<(&Var, &Var)> {
    let Predicate::Compare {
        operator,
        left: Expr::Column(ColumnRef::Column(x)),
        right: Expr::Column(ColumnRef::Column(y)),
        ..
    } = p
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq)
        || ![x, y]
            .iter()
            .all(|v| v.column_type.sql_type.base_type().is_signed_integer())
    {
        return None;
    }
    let (x, y) = if x.relation.0 == a { (x, y) } else { (y, x) };
    (x.relation.0 == a && y.relation.0 == b).then_some((x, y))
}

impl Path {
    pub(in super::super) fn choose<C: PlanCatalog>(
        node: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
        catalog: &C,
    ) -> Option<Self> {
        let [test @ Predicate::Compare { operator, .. }] = spec.filter.as_slice() else {
            return None;
        };
        if !test.is_immutable()
            || !connects(test, &[0, 3])
            || access::key_comparison(*operator).is_none()
        {
            return None;
        }
        let (pair, branch, [link]) = split(node, JoinKind::Inner)? else {
            return None;
        };
        let (a, b, [ab]) = split(pair, JoinKind::Inner)? else {
            return None;
        };
        let (c, child, [cd]) = split(branch, JoinKind::Left)? else {
            return None;
        };
        let (d, derived, [ds]) = split(child, JoinKind::Inner)? else {
            return None;
        };
        if ![a, b, c, d]
            .into_iter()
            .enumerate()
            .all(|(i, n)| shape::scan_at(n, i))
        {
            return None;
        }
        let (fact, dim) = equality(ab, 0, 1)?;
        let (lhs, rhs) = equality(cd, 2, 3)?;
        let (local, output) = equality(ds, 3, 4)?;
        let (key, other) = equality(link, 0, 4)?;
        if fact != key
            || rhs != local
            || output != other
            || !matches!(output.identity,ColumnIdentity::Output(i) if i.0==0)
        {
            return None;
        }
        let LogicalPlan::Inline {
            input,
            lateral: false,
            row_presence: false,
            ..
        } = derived
        else {
            return None;
        };
        let LogicalPlan::Project { columns, input, .. } = &**input else {
            return None;
        };
        let [t] = columns.as_slice() else { return None };
        let Expr::Call {
            function: query::Function::DomainCast(..),
            operands,
            return_type,
            ..
        } = &t.expression
        else {
            return None;
        };
        let [Expr::SignedInteger { value, .. }] = operands.as_ref() else {
            return None;
        };
        if return_type.base_type().builtin() != Some(Oid::INT4) || i32::try_from(*value).is_err() {
            return None;
        }
        let LogicalPlan::Filter { input, predicates } = &**input else {
            return None;
        };
        let (driver, result, []) = split(input, JoinKind::Inner)? else {
            return None;
        };
        let LogicalPlan::Inline {
            input,
            lateral: true,
            ..
        } = result
        else {
            return None;
        };
        let LogicalPlan::Project { input, columns, .. } = &**input else {
            return None;
        };
        if !shape::scan_at(driver, 0)
            || !matches!(&**input, LogicalPlan::OneRow)
            || !predicates.iter().all(Predicate::is_immutable)
            || columns
                .iter()
                .any(|c| c.expression.contains_set_returning_call())
            || !columns.iter().any(|c| c.expression.references_outer())
        {
            return None;
        }
        let LogicalPlan::Scan { table, .. } = driver else {
            return None;
        };
        Some(Self {
            driver_width: catalog.scan_width(table)?,
            fact: Expr::Column(ColumnRef::Column(fact.clone())),
            ids: [
                fact.catalog_id()?.0,
                dim.catalog_id()?.0,
                lhs.catalog_id()?.0,
                rhs.catalog_id()?.0,
            ],
            value: *value,
        })
    }

    pub(in super::super) fn build<C: PlanCatalog>(
        self,
        node: LogicalPlan<'_>,
        spec: &mut ProjectionSpec<'_>,
        catalog: &mut C,
        parameters: &mut BTreeMap<usize, SqlType>,
    ) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
        let LogicalPlan::Join { left, right, .. } = node else {
            return Err(Unsupported.into());
        };
        let LogicalPlan::Join {
            left: a, right: b, ..
        } = *left
        else {
            return Err(Unsupported.into());
        };
        let LogicalPlan::Join { left: c, right, .. } = *right else {
            return Err(Unsupported.into());
        };
        let LogicalPlan::Join {
            left: d, right: e, ..
        } = *right
        else {
            return Err(Unsupported.into());
        };
        let mut sources = Vec::new();
        let mut layouts = Vec::new();
        let mut slots = Vec::new();
        let mut origins = Vec::new();
        let mut keys = Vec::new();
        for (i, leaf) in [a, b, c, d, e].into_iter().enumerate() {
            let source = input(*leaf, &[], &[], &[], catalog, parameters)?;
            let mut columns = Vec::new();
            source.append_columns(&mut columns)?;
            if let Some(id) = self.ids.get(i) {
                keys.push(InputSlot(
                    source
                        .slots
                        .iter()
                        .position(|v| v == id)
                        .ok_or(Unsupported)?,
                ));
            }
            slots.push(source.slots);
            origins.push(source.origin);
            sources.push(source.source);
            layouts.push(columns);
        }
        let [a, b, c, d, e] = <[Inner<_, _>; 5]>::try_from(sources).map_err(|_| Unsupported)?;
        let mut residual = spec.filter.pop().ok_or(Unsupported)?;
        let order = [4, 0, 1, 3, 2];
        residual.substitute_columns(&mut |mut v, _| {
            v.relation = RelationIndex(order.iter().position(|i| *i == v.relation.0)?);
            Some(Expr::Column(ColumnRef::Column(v)))
        });
        let mut bindings = PhysicalExprBuilder::join(order.iter().map(|&i| slots[i].as_slice()).collect());
        let residual = bindings.predicate(&residual)?;
        parameters.extend(bindings.parameter_types());

        // Keep the lateral result and the domain conversion together.
        // They must run for each qualifying driver, including duplicate keys.
        let Inner::Query(project) = e else {
            return Err(Unsupported.into());
        };
        let Node { kind: OperatorKind::Projection { input, expressions }, .. } = project.root else {
            return Err(Unsupported.into());
        };
        let Node { kind: OperatorKind::Join {
            outer: driver,
            inner: Inner::Query(result),
            ..
        }, .. } = *input
        else {
            return Err(Unsupported.into());
        };
        let seed = Node::draft(OperatorKind::Projection {
            input: Box::new(result.root),
            expressions,
        });
        let restricted = |i: usize, source| -> Result<_, C::Error> {
            let key = keys[i];
            let ty = layouts[i][key.0].sql_type.clone();
            let predicate = PhysicalExpr::try_new(
                physical_expr::PhysicalExprKind::NativeCompare(
                    Comparison::Eq,
                    None,
                    PhysicalExpr::input(key, ty),
                    PhysicalExpr::constant(
                        values::ScalarValue::bigint(self.value),
                        Oid::INT4.sql_type(),
                    ),
                ),
                Oid::BOOL.sql_type(),
            )
            .map_err(|_| Unsupported)?;
            Ok(plan(
                Node::draft(OperatorKind::Filter {
                    input: Box::new(outer_node(source)),
                    predicates: physical_expr::ExpressionGroup::predicates(vec![predicate]),
                }),
                layouts[i].clone(),
            ))
        };
        let fact = match &a {
            Inner::Table(table) => catalog.parameter_index(table, &self.fact)?,
            _ => None,
        };
        let probe = if let Some((index, position)) = fact {
            let Inner::Table(table) = a else {
                return Err(Unsupported.into());
            };
            let lookup = Node::draft(OperatorKind::Scan {
                table,
                access: ScanAccess::Secondary {
                    index,
                    key: IndexSearch::Outer {
                        position,
                        covered: false,
                        slot: InputSlot(0),
                    },
                },
            });
            lateral(seed, plan(lookup, layouts[0].clone()))
        } else {
            product(seed, restricted(0, a)?, vec![])
        };
        let width = slots[4].len() + slots[0].len();
        let hash = Node::draft(OperatorKind::Join {
            outer: Box::new(probe),
            inner: b,
            method: JoinMethod::HashPairs {
                keys: vec![(InputSlot(slots[4].len() + keys[0].0), keys[1])],
                build_left: true,
                widths: (width, slots[1].len()),
            },
            condition: condition(vec![]),
        });
        let branch = product(
            product(hash, restricted(3, d)?, vec![residual]),
            restricted(2, c)?,
            vec![],
        );
        let columns = order
            .iter()
            .flat_map(|&i| layouts[i].iter().cloned())
            .collect();
        let joined = lateral(*driver, plan(branch, columns));
        let mut starts = [0; 5];
        let mut offset = self.driver_width;
        for i in order {
            starts[i] = offset;
            offset += slots[i].len();
        }
        let items = slots
            .iter()
            .enumerate()
            .flat_map(|(i, cols)| {
                (starts[i]..starts[i] + cols.len()).map(|s| ProjectionItem::Forward(InputSlot(s)))
            })
            .collect();
        Ok((
            Node::draft(OperatorKind::Projection {
                input: Box::new(joined),
                expressions: Projection::from_items(items, 0),
            }),
            slots,
            origins,
        ))
    }
}

pub(super) fn lateral<T, I>(outer: Node<T, I>, inner: Inner<T, I>) -> Node<T, I> {
    Node::draft(OperatorKind::Join {
        outer: Box::new(outer),
        inner,
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            lateral: true,
            ..condition(vec![])
        },
    })
}
