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

//! Propagate a fixed integer along left joins of unique keys. A point
//! bound is only a necessary condition on a nullable input. If its
//! predecessor can be null-extended, keep the join equality as well.
use super::{
    ColumnOrigin, LogicalOperator, PlanCatalog, ProjectionSpec, Unsupported, input, outer_node,
};
use physical_expr::{InputSlot, PhysicalExpr, PhysicalExprKind};
use physical_plan::{
    HeapFetch, IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput,
    Operator as Node, PhysicalPlan, ScanAccess, TupleSearch,
};
use query::{Comparison, JoinKind};
use sql_types::{Oid, RowLayout, SqlType};
use std::collections::BTreeMap;
use values::ScalarValue;

fn comparison(
    left: InputSlot,
    right: std::sync::Arc<PhysicalExpr>,
) -> Result<std::sync::Arc<PhysicalExpr>, Unsupported> {
    PhysicalExpr::try_new(
        PhysicalExprKind::NativeCompare(
            Comparison::Eq,
            None,
            PhysicalExpr::input(left, Oid::INT4.sql_type()),
            right,
        ),
        Oid::BOOL.sql_type(),
    )
    .map_err(|_| Unsupported)
}

pub(super) fn build<C: PlanCatalog>(
    path: optimizer::physical_planner::join::point::Chain,
    plan: LogicalOperator<'_>,
    spec: &mut ProjectionSpec<'_>,
    catalog: &mut C,
    parameters: &mut BTreeMap<usize, SqlType>,
) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
    let reverse = path.kind == JoinKind::Right;
    let mut pending = vec![plan];
    let mut slots = Vec::new();
    let mut origins = Vec::new();
    let mut prefix = None;
    let mut chain = None;
    let mut columns = Vec::new();
    let mut previous = InputSlot(0);
    let mut first = InputSlot(0);
    while let Some(node) = pending.pop() {
        if let LogicalOperator::Join { left, right, .. } = node {
            if reverse {
                pending.push(*left);
                pending.push(*right);
            } else {
                pending.push(*right);
                pending.push(*left);
            }
            continue;
        }
        let i = slots.len();
        let scan = input(node, &[], &slots, &[], catalog, parameters)?;
        let position = if reverse { 1 - i } else { i };
        let id = path.ids[position];
        let key = InputSlot(
            scan.slots
                .iter()
                .position(|n| *n == id)
                .ok_or(Unsupported)?,
        );
        let width = columns.len();
        if i >= path.seed {
            scan.append_columns(&mut columns)?;
        }
        slots.push(scan.slots);
        origins.push(scan.origin);
        if i < path.seed {
            prefix = Some((outer_node(scan.source), key));
            continue;
        }
        let Inner::Table(table) = scan.source else {
            return Err(Unsupported.into());
        };
        let bound = ScalarValue::bigint(path.value);
        let root = if let Some(index) = path.indexes[position] {
            let index = catalog.bind_index(&table, index)?;
            Node::Scan {
                table,
                access: ScanAccess::Secondary {
                    index,
                    key: IndexSearch::Tuple(TupleSearch {
                        bound: vec![bound],
                        comparison: Comparison::Eq,
                        bitmap: false,
                        heap: Some(HeapFetch::Member {
                            position: 0,
                            covered: true,
                        }),
                    }),
                },
            }
        } else {
            Node::Filter {
                input: Box::new(outer_node(Inner::Table(table))),
                predicates: physical_expr::ExpressionGroup::predicates(vec![comparison(
                    key,
                    PhysicalExpr::constant(bound, Oid::INT4.sql_type()),
                )?]),
            }
        };
        let current = InputSlot(width + key.0);
        chain = Some(if let Some(outer) = chain {
            let layout = RowLayout::new(columns[width..].to_vec());
            for col in &mut columns[width..] {
                col.nullable = true;
            }
            let predicates = if i == 1 {
                Vec::new()
            } else {
                vec![comparison(
                    previous,
                    PhysicalExpr::input(current, Oid::INT4.sql_type()),
                )?]
            };
            Node::Join {
                outer: Box::new(outer),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root,
                    output: layout,
                })),
                method: JoinMethod::NestedLoop { probe: None },
                condition: JoinCondition {
                    predicates: physical_expr::ExpressionGroup::predicates(predicates),
                    output: if path.kind == JoinKind::Inner {
                        JoinOutput::Matches
                    } else {
                        JoinOutput::PreserveLeft {
                            null_width: columns.len() - width,
                        }
                    },
                    reuse: InnerReuse::Scan,
                    on_probes: vec![],
                    lateral: false,
                    left_nulls: None,
                    parent_width: 0,
                },
            }
        } else {
            first = key;
            root
        });
        previous = current;
    }
    let mut root = chain.ok_or(Unsupported)?;
    if let Some((outer, key)) = prefix {
        let rhs = InputSlot(slots[0].len() + first.0);
        let width = columns.len();
        root = Node::Join {
            outer: Box::new(outer),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root,
                output: RowLayout::new(columns),
            })),
            method: JoinMethod::Hash {
                outer: vec![key],
                inner: first,
            },
            condition: JoinCondition {
                predicates: physical_expr::ExpressionGroup::predicates(vec![comparison(
                    key,
                    PhysicalExpr::input(rhs, Oid::INT4.sql_type()),
                )?]),
                output: JoinOutput::PreserveLeft { null_width: width },
                reuse: InnerReuse::Scan,
                on_probes: vec![],
                lateral: false,
                left_nulls: None,
                parent_width: 0,
            },
        };
    }
    if reverse {
        use physical_plan::{Projection, ProjectionItem};
        let split = slots[0].len();
        let items = (split..split + slots[1].len())
            .chain(0..split)
            .map(|i| ProjectionItem::Forward(InputSlot(i)))
            .collect();
        root = Node::Projection {
            input: Box::new(root),
            expressions: Projection::from_items(items, 0),
        };
        slots.reverse();
        origins.reverse();
    }
    spec.filter.clear();
    Ok((root, slots, origins))
}

pub(super) use optimizer::physical_planner::join::point::Access;

use optimizer::physical_planner::join::point::lookup::Driver;

pub(super) fn seek<C: PlanCatalog>(
    catalog: &C,
    node: &mut Node<C::Table, C::Index>,
    driver: Driver,
) -> Result<(), C::Error> {
    let Node::Scan { table, access } = node else {
        return Err(Unsupported.into());
    };
    let (index, key) = match driver {
        Driver::Point(index, value) => (index, IndexSearch::Point(value)),
        Driver::Covered(index, value) => (index, covered(value)),
        Driver::Range {
            index,
            lower,
            upper,
        } => (index, IndexSearch::SignedRange { lower, upper }),
    };
    *access = ScanAccess::Secondary {
        index: catalog.bind_index(table, index)?,
        key,
    };
    Ok(())
}

fn covered(value: ScalarValue) -> IndexSearch {
    IndexSearch::Tuple(TupleSearch {
        heap: Some(HeapFetch::Member {
            position: 0,
            covered: true,
        }),
        bound: vec![value],
        comparison: Comparison::Eq,
        bitmap: false,
    })
}

pub(super) fn probe<C: PlanCatalog>(
    catalog: &C,
    inner: &mut super::Input<C::Table, C::Index>,
    slot: InputSlot,
    index: Oid,
) -> Result<bool, C::Error> {
    let Inner::Table(table) = &inner.source else {
        return Ok(false);
    };
    let access = ScanAccess::Secondary {
        index: catalog.bind_index(table, index)?,
        key: IndexSearch::Outer {
            slot,
            position: 0,
            covered: true,
        },
    };
    super::reduce::install_scan::<C>(&mut inner.source, &inner.slots, &inner.columns, access)
}

pub(super) fn multiple<C: PlanCatalog>(
    catalog: &C,
    inner: &mut super::Input<C::Table, C::Index>,
    slots: &[u64],
    index: Oid,
    columns: &[u64],
    tuple: bool,
) -> Result<bool, C::Error> {
    let Inner::Table(table) = &inner.source else {
        return Ok(false);
    };
    let slots = columns
        .iter()
        .map(|column| {
            slots
                .iter()
                .position(|id| id == column)
                .map(InputSlot)
                .ok_or(Unsupported)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let index = catalog.bind_index(table, index)?;
    let key = if tuple {
        IndexSearch::OuterTuple {
            slots,
            covered: true,
        }
    } else {
        IndexSearch::OuterAny(slots)
    };
    super::coalesced::indexed::<C>(inner, index, key)
}
// A left-deep chain may only need one key of its wide driving table.
// Later unconditional joins may repeat those rows but do not need more
// attributes from the driver.
pub(super) fn cover_driver<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    index: Oid,
) -> Result<bool, C::Error> {
    let Node::Scan { table, access } = root else {
        return Ok(false);
    };
    let storage = catalog.bind_index(table, index)?;
    let index = super::OrderedIndex {
        storage,
        positions: vec![0],
        fetch_heap: false,
    };
    *access = super::merge_group::scan(index);
    Ok(true)
}
// An expression evaluated after null extension may read the key even
// when it cannot be used to restrict the right scan itself.
pub(super) fn restrict_nested<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    index: Oid,
    value: i64,
) -> Result<(), C::Error> {
    let Node::Join {
        inner: Inner::Query(plan),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
        ..
    } = root
    else {
        return Ok(());
    };
    if condition.predicates.len() != 1
        || condition.lateral
        || condition.left_nulls.is_some()
        || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
    {
        return Ok(());
    }
    let Node::Join {
        outer,
        condition: child,
        ..
    } = &mut plan.root
    else {
        return Ok(());
    };
    if !matches!(child.output, JoinOutput::PreserveLeft { .. }) || child.left_nulls.is_some() {
        return Ok(());
    }
    let Node::Scan { table, access } = &mut **outer else {
        return Ok(());
    };
    if !matches!(
        access,
        ScanAccess::Table(physical_plan::PrimaryScan::Serial(
            physical_plan::PrimaryKeySelection::Full
        ))
    ) {
        return Ok(());
    }
    *access = ScanAccess::Secondary {
        index: catalog.bind_index(table, index)?,
        key: covered(ScalarValue::bigint(value)),
    };
    condition.predicates = Default::default();
    Ok(())
}
