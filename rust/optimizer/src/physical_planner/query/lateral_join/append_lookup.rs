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

//! Drive a UNION ALL equality from a bounded singleton. A strict key
//! rejects NULL extensions between the equality and its lateral consumer.
//! A table arm can seek the outer key while literal arms keep their own
//! equality checks, including duplicates.
use physical_plan::OperatorKind;
use super::super::{LogicalPlan, PlanCatalog};
use super::*;
use physical_plan::{IndexSearch, ScanAccess};
use query::{ColumnRef, Expr};
use sql_types::ColumnDesc;

pub(in super::super) struct Key {
    slot: usize,
    column: u64,
}

fn branch<'a, 's>(mut n: &'a LogicalPlan<'s>) -> Option<(&'a query::RelationRef<'s>, u64)> {
    let LogicalPlan::Join {
        left,
        right,
        lock: None,
        ..
    } = n
    else {
        return None;
    };
    if !matches!(**right, LogicalPlan::Inline { lateral: true, .. }) {
        return None;
    }
    n = left;
    loop {
        match n {
            LogicalPlan::Join {
                left, lock: None, ..
            } => n = left,
            LogicalPlan::Inline {
                input,
                lateral: false,
                ..
            }
            | LogicalPlan::Project { input, .. }
            | LogicalPlan::Filter { input, .. } => n = input,
            LogicalPlan::Set {
                operator: sql_types::query::SetOperator::UnionAll,
                branches,
                values: false,
            } => {
                let (LogicalPlan::Project { input, columns, .. }, query::SetBranchExecution::Read) =
                    branches.first()?
                else {
                    return None;
                };
                let [entry] = columns.as_slice() else {
                    return None;
                };
                let Expr::Column(ColumnRef::Column(v)) = &entry.expression else {
                    return None;
                };
                let LogicalPlan::Scan {
                    table, lock: None, ..
                } = &**input
                else {
                    return None;
                };
                if table.sampling.is_some()
                    || table.index_hints.is_some()
                    || !v.column_type.sql_type.is_signed_integer()
                {
                    return None;
                }
                return Some((table, v.catalog_id()?.0));
            }
            _ => return None,
        }
    }
}
pub(in super::super) fn request<C: PlanCatalog>(
    node: &LogicalPlan<'_>,
    catalog: &C,
) -> Result<Option<Key>, C::Error> {
    let Some((table, column)) = branch(node) else {
        return Ok(None);
    };
    let Some(slot) = catalog.scan_slot(table, column) else {
        return Ok(None);
    };
    if !catalog.strict_join_key(table, column)? {
        return Ok(None);
    }
    Ok(Some(Key { slot, column }))
}

fn pair<T, I>(
    node: &Node<T, I>,
) -> Option<(&Node<T, I>, &PhysicalPlan<T, I>, &JoinCondition<T, I>)> {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(plan),
        condition: c,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = node
    else {
        return None;
    };
    if !c.on_probes.is_empty()
        || c.parent_width != 0
        || !matches!(c.reuse, InnerReuse::Scan | InnerReuse::Materialize)
    {
        return None;
    }
    Some((outer, plan, c))
}

struct Lookup<'a, T> {
    table: &'a T,
    projected: Vec<Item>,
    guard: Arc<PhysicalExpr>,
    columns: Vec<ColumnDesc>,
}

fn inspect<'a, T, I>(root: &'a Node<T, I>, slot: usize) -> Option<Lookup<'a, T>> {
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Prefix(2),
    }, .. } = root
    else {
        return None;
    };
    let (left, consumer, top) = pair(input)?;
    if !top.lateral
        || top.left_nulls.is_some()
        || top.output != JoinOutput::Matches
        || !qualify::unconditional(top)
    {
        return None;
    }
    let Node { kind: OperatorKind::Limit {
        input,
        count: 1,
        offset: 0,
    }, .. } = &consumer.root
    else {
        return None;
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Prefix(1),
    }, .. } = &**input
    else {
        return None;
    };
    if !matches!(&**input,Node { kind: OperatorKind::BindOuter{input}, .. } if matches!(**input,Node { kind: OperatorKind::OneRow, .. })) {
        return None;
    }
    let (filter, [Item::Forward(InputSlot(selected))]) = shape::projection(left)? else {
        return None;
    };
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = filter else {
        return None;
    };
    let [test] = predicates.as_slice() else {
        return None;
    };
    let Kind::IsNotNull(field) = test.kind() else {
        return None;
    };
    let (join, items) = shape::projection(input)?;
    let (projected, singleton, c) = pair(join)?;
    if c.lateral
        || !qualify::unconditional(c)
        || !unit::constant(&singleton.root)
        || matches!(c.output, JoinOutput::Anti | JoinOutput::Semi)
    {
        return None;
    }
    let (source, expressions) = shape::projection(projected)?;
    if *selected >= expressions.len()
        || !matches!(items.get(*selected),Some(Item::Forward(i)) if i.0==*selected)
        || !matches!(
            items.get(field.input_slot()?.0),
            Some(Item::Forward(InputSlot(0)))
        )
        || !matches!(expressions.first(), Some(Item::Forward(InputSlot(0))))
        || !items
            .iter()
            .all(|i| matches!(i, Item::Constant(..) | Item::Forward(_)))
    {
        return None;
    }
    let (append, driver, link) = pair(source)?;
    if link.lateral
        || link.output != JoinOutput::Matches
        || equality(link, 1)? != (InputSlot(0), InputSlot(0))
    {
        return None;
    }
    let [test] = link.predicates.as_slice() else {
        return None;
    };
    let (query::Comparison::Eq, a, b) = product::operands(test)? else {
        return None;
    };
    if a.result_type() != b.result_type() {
        return None;
    }
    let Node { kind: OperatorKind::Limit {
        input,
        count: 1,
        offset: 0,
    }, .. } = &driver.root
    else {
        return None;
    };
    if !unit::constant(input) || driver.output.columns().len() != 1 {
        return None;
    }
    let Node { kind: OperatorKind::Append { children }, .. } = append else {
        return None;
    };
    let (first, constants) = children.split_first()?;
    if constants.is_empty() || !constants.iter().all(unit::constant) {
        return None;
    }
    let scan = match first {
        Node { kind: OperatorKind::Projection { input, expressions: Projection::Prefix(1) }, .. } if slot == 0 => input.as_ref(),
        _ => {
            let (scan, [Item::Forward(i)]) = shape::projection(first)? else { return None };
            if i.0 != slot { return None; }
            scan
        }
    };
    let table = shape::full_scan(scan)?;
    let mut columns = Vec::new();
    let projected=expressions.iter().map(|item|match item{
        Item::Forward(i) if i.0<2=>{
            columns.push(ColumnDesc::new(a.result_type().clone(),true));
            Some(Item::Forward(InputSlot(1-i.0)))},
        Item::Compute{expr,result_type} if matches!(expr.kind(),Kind::FirstNonNull{inputs,..} if inputs.iter().all(|e|e.input_slot().is_some()))=>{
            columns.push(ColumnDesc::new(result_type.clone(),true));
            Some(Item::Compute{expr:remap(expr,&|i|1usize.checked_sub(i))?,result_type:result_type.clone()})},
        _=>None
    }).collect::<Option<_>>()?;
    columns.extend_from_slice(consumer.output.columns());
    Some(Lookup {
        table,
        projected,
        guard: remap(test, &|i| 1usize.checked_sub(i))?,
        columns,
    })
}
pub(in super::super) fn apply<C: PlanCatalog>(
    root: &mut Node<C::Table, C::Index>,
    catalog: &C,
    key: Key,
) -> Result<(), C::Error> {
    let Some(Lookup {
        table,
        projected,
        guard,
        columns,
    }) = inspect(root, key.slot)
    else {
        return Ok(());
    };
    if !catalog.required_input(table, key.slot)? {
        return Ok(());
    }
    let Some(index) = catalog
        .strict_point_index(table, key.column)?
        .filter(|i| !i.fetch_heap && i.positions == [0])
    else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Projection { input, .. }, .. } = std::mem::replace(root, Node::draft(OperatorKind::OneRow)) else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(mut consumer),
        condition: top,
        method,
    }, .. } = *input
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = *outer
    else {
        unreachable!()
    };
    let Item::Forward(selected) = items[0] else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Filter { input, .. }, .. } = *input else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Projection { input, .. }, .. } = *input else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join { outer, .. }, .. } = *input else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Projection { input, .. }, .. } = *outer else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        mut outer,
        inner: Inner::Query(driver),
        mut condition,
        ..
    }, .. } = *input
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Append { children }, .. } = outer.as_mut() else {
        unreachable!()
    };
    let (first, constants) = children.split_first_mut().unwrap();
    let Node { kind: OperatorKind::Projection { input, .. }, .. } = first else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Scan { access, .. }, .. } = input.as_mut() else {
        unreachable!()
    };
    *access = ScanAccess::Secondary {
        index: index.storage,
        key: IndexSearch::Outer {
            slot: InputSlot(0),
            position: 0,
            covered: true,
        },
    };
    for branch in constants {
        let row = Box::new(std::mem::replace(branch, Node::draft(OperatorKind::OneRow)));
        *branch = project(
            Node::draft(OperatorKind::Filter {
                input: Box::new(Node::draft(OperatorKind::BindOuter { input: row })),
                predicates: physical_expr::ExpressionGroup::predicates(vec![guard.clone()]),
            }),
            vec![Item::Forward(InputSlot(1))],
        );
    }
    let Node { kind: OperatorKind::Limit { input, .. }, .. } = &mut consumer.root else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Projection { expressions, .. }, .. } = input.as_mut() else {
        unreachable!()
    };
    *expressions = Projection::from_items(vec![Item::Forward(selected)], 0);
    let width = projected.len();
    let values = project(Node::draft(OperatorKind::BindOuter { input: outer }), projected);
    let right = Node::draft(OperatorKind::Join {
        outer: Box::new(values),
        inner: Inner::Query(consumer),
        condition: top,
        method,
    });
    condition.predicates = Default::default();
    condition.reuse = InnerReuse::Scan;
    condition.lateral = true;
    let join = Node::draft(OperatorKind::Join {
        outer: Box::new(driver.root),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: right,
            output: RowLayout::new(columns),
        })),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    });
    *root = project(
        join,
        vec![
            Item::Forward(InputSlot(1 + selected.0)),
            Item::Forward(InputSlot(1 + width)),
        ],
    );
    Ok(())
}
