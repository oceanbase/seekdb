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

//! Avoid forming a complete product when a lateral VALUES list uses only
//! the first scan and is joined to the second on a single integer key.
//! A zero-width aggregate input observes multiplicities only.
use physical_plan::OperatorKind;
use super::super::{merge_group, PlanCatalog};
use super::*;
use physical_plan::{IndexSearch, ScanAccess};

struct Keys {
    driver: InputSlot,
    lookup: InputSlot,
    single: bool,
}

fn inspect<T, I>(node: &Node<T, I>, slots: &[Vec<u64>]) -> Option<Keys> {
    let [a, b, v] = slots else { return None };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(values),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = node
    else {
        return None;
    };
    if !condition.lateral
        || !matches!(condition.output, JoinOutput::Matches)
        || v.len() != 1
        || condition.reuse != InnerReuse::Scan
        || values.output.columns().len() != 1
    {
        return None;
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(_),
        condition: cross,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = outer.as_ref()
    else {
        return None;
    };
    if shape::full_scan(outer).is_none() || cross.lateral
        || cross.left_nulls.is_some()
        || !matches!(cross.output, JoinOutput::Matches)
        || !cross.on_probes.is_empty()
        || !cross.predicates.is_empty()
        || cross.parent_width != 0
        || !matches!(cross.reuse, InnerReuse::Scan | InnerReuse::Materialize)
    {
        return None;
    }
    let (column, key) = equality(condition, a.len() + b.len())?;
    let (_, x, y) = product::operands(condition.predicates.first()?)?;
    if x.result_type().oid() != y.result_type().oid() || column.0 >= a.len() + b.len() {
        return None;
    }
    if key.0 != 0 || column.0 < a.len() {
        return None;
    }
    let (arms, single) = match &values.root {
        Node { kind: OperatorKind::ValueRows { children }, .. } => (children.as_slice(), false),
        n => (std::slice::from_ref(n), true),
    };
    let mut driver = None;
    for arm in arms {
        let Node { kind: OperatorKind::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        }, .. } = arm
        else {
            return None;
        };
        if !matches!(&**input,Node { kind: OperatorKind::BindOuter{input}, .. } if matches!(**input,Node { kind: OperatorKind::OneRow, .. })) {
            return None;
        }
        match items.as_slice() {
            [Item::Forward(slot)] if slot.0 < a.len() => {
                if *driver.get_or_insert(*slot) != *slot {
                    return None;
                }
            }
            [Item::Constant(..)] => {}
            _ => return None,
        }
    }
    Some(Keys {
        driver: driver?,
        lookup: InputSlot(column.0 - a.len()),
        single,
    })
}

pub(in super::super) fn apply<C: PlanCatalog>(
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    catalog: &C,
) -> Result<(), C::Error> {
    if !catalog.index_scans_enabled() {
        return Ok(());
    }
    let Node { kind: OperatorKind::Aggregate { input, .. }, .. } = root else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Prefix(0),
    }, .. } = input.as_mut()
    else {
        return Ok(());
    };
    let Some(keys) = inspect(input, slots) else {
        return Ok(());
    };
    let methods = catalog.join_methods();
    if keys.single && !methods.merge || !keys.single && !methods.nested_loop {
        return Ok(());
    }
    let Node { kind: OperatorKind::Join { outer, .. }, .. } = input.as_ref() else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(right),
        ..
    }, .. } = outer.as_ref()
    else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Scan { table: left, .. }, .. } = outer.as_ref() else {
        return Ok(());
    };
    let l = slots[0][keys.driver.0];
    let r = slots[1][keys.lookup.0];
    let Some(lhs) = catalog
        .covering_index(left, &[l], &[l])?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    else {
        return Ok(());
    };
    let Some(rhs) = catalog
        .covering_index(right, &[r], &[r])?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(values),
        mut condition,
        ..
    }, .. } = std::mem::replace(input.as_mut(), Node::draft(OperatorKind::OneRow))
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        mut outer,
        inner: Inner::Table(table),
        condition: mut cross,
        ..
    }, .. } = *outer
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Scan { access, .. }, .. } = outer.as_mut() else {
        unreachable!()
    };
    *access = merge_group::scan(lhs);
    let layout = values.output.clone();
    condition.predicates = Default::default();
    cross.reuse = InnerReuse::Scan;
    let (outer, access, method, condition) = if keys.single {
        (
            outer,
            merge_group::scan(rhs),
            JoinMethod::Merge {
                keys: vec![(keys.driver, InputSlot(0))],
            },
            cross,
        )
    } else {
        let slot = InputSlot(slots[0].len());
        let outer = Box::new(Node::draft(OperatorKind::Join {
            outer,
            inner: Inner::Query(values),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        }));
        let path = ScanAccess::Secondary {
            index: rhs.storage,
            key: IndexSearch::Outer {
                slot,
                position: 0,
                covered: true,
            },
        };
        cross.lateral = true;
        if catalog.memoize_enabled() {
            cross.reuse = InnerReuse::Memoize { slot, column: r }
        }
        (outer, path, JoinMethod::NestedLoop { probe: None }, cross)
    };
    let scan = Node::draft(OperatorKind::Scan { table, access });
    let source = Node::draft(OperatorKind::Projection {
        input: Box::new(scan),
        expressions: Projection::from_items(vec![Item::Forward(keys.lookup)], 0),
    });
    let inner = Inner::Query(Box::new(PhysicalPlan {
        root: source,
        output: layout,
    }));
    **input = Node::draft(OperatorKind::Join {
        outer,
        inner,
        method,
        condition,
    });
    Ok(())
}
