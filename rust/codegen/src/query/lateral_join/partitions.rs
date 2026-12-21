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

//! Correlated scans on matching partition keys. Keep the rate, seed
//! and scan restrictions bound to the current driver row.
use super::super::{outer_node, PlanCatalog};
use super::*;
use executor::plan::{PrimaryKeySelection, PrimaryScan, ScanAccess};

fn table<T, I>(node: &Node<T, I>) -> Option<&T> {
    let Node::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    } = node
    else {
        return None;
    };
    Some(table)
}

pub(in super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
) -> Result<(), C::Error> {
    let [driver, _] = slots else { return Ok(()) };
    let Node::Join {
        outer,
        inner: Inner::Query(q),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    } = &*root
    else {
        return Ok(());
    };
    if !condition.lateral
        || condition.output != JoinOutput::Matches
        || condition.reuse != InnerReuse::Scan
    {
        return Ok(());
    }
    let width = driver.len();
    let Some((probe, key)) = equality(condition, width) else {
        return Ok(());
    };
    let Node::Projection { input, expressions } = &q.root else {
        return Ok(());
    };
    let Projection::Expressions {
        items,
        memo_slots: 0,
    } = expressions
    else {
        return Ok(());
    };
    if !items
        .iter()
        .all(|i| matches!(i,Item::Forward(s) if s.0>=width))
    {
        return Ok(());
    }
    let Some(Item::Forward(slot)) = items.get(key.0) else {
        return Ok(());
    };
    let Node::BindOuter { input } = &**input else {
        return Ok(());
    };
    let Node::Sample {
        input,
        tid,
        block,
        percent,
        seed: Some(seed),
    } = &**input
    else {
        return Ok(());
    };
    let (Some(left), Some(right)) = (table(outer), table(input)) else {
        return Ok(());
    };
    let Some(id) = catalog.stored_column(right, slot.0 - width)? else {
        return Ok(());
    };
    let pairs =
        catalog.aligned_partitions([left, right], [driver[probe.0], id], i64::MIN..=i64::MAX)?;
    if pairs.is_empty() {
        return Ok(());
    }
    let Some(test) = remap(&condition.predicates[0], &|s| {
        if s < width {
            Some(s)
        } else {
            let Item::Forward(field) = items.get(s - width)? else {
                return None;
            };
            Some(field.0)
        }
    }) else {
        return Ok(());
    };
    let children = pairs
        .into_iter()
        .map(|[(l, _), (r, _)]| {
            let sample = Node::Sample {
                input: Box::new(outer_node(Inner::Table(r))),
                tid: *tid,
                block: *block,
                percent: percent.clone(),
                seed: Some(seed.clone()),
            };
            let filtered = Node::Filter {
                input: Box::new(Node::BindOuter {
                    input: Box::new(sample),
                }),
                predicates: vec![test.clone()],
            };
            let root = Node::Projection {
                input: Box::new(filtered),
                expressions: expressions.clone(),
            };
            Node::Join {
                outer: Box::new(outer_node(Inner::Table(l))),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root,
                    output: q.output.clone(),
                })),
                method: JoinMethod::NestedLoop { probe: None },
                condition: JoinCondition {
                    reuse: InnerReuse::Scan,
                    on_probes: vec![],
                    lateral: true,
                    parent_width: 0,
                    predicates: vec![],
                    output: JoinOutput::Matches,
                    left_nulls: None,
                },
            }
        })
        .collect();
    *root = Node::Append { children };
    Ok(())
}
