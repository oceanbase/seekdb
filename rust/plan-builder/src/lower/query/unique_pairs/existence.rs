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

//! Decorrelate EXISTS across a product using an ordered pair of equalities.
//! Each candidate pair must contribute once, regardless of the number of
//! witnesses. Neither input to the product can lose duplicate rows.
use super::*;
use optimizer::physical_planner::apply::pair::PairProbe;
use physical_plan::{HeapFetch, ScalarProbe};

pub(in super::super) struct BoundPair {
    path: PairProbe,
    fields: [usize; 2],
}

pub(in super::super) fn bind<C: PlanCatalog>(
    catalog: &C,
    path: PairProbe,
    probes: &[(usize, optimizer::ScalarProbe<'_>)],
) -> Result<BoundPair, C::Error> {
    let [(_, optimizer::ScalarProbe::Rows(probe))] = probes else {
        return Err(Unsupported.into());
    };
    let LogicalOperator::Scan { table, .. } = &probe.input else {
        return Err(Unsupported.into());
    };
    let [first, second] = path.keys.witnesses;
    let slot = |id| {
        catalog
            .scan_slot(table, id)
            .ok_or(crate::lower::InvalidPlan::UnboundColumn)
    };
    let fields = [slot(first)?, slot(second)?];
    Ok(BoundPair { path, fields })
}

fn covered<T, I>(table: T, index: I, search: IndexSearch) -> Node<T, I> {
    Node::Scan {
        table,
        access: ScanAccess::Secondary { index, key: search },
    }
}

fn point(slot: usize) -> IndexSearch {
    IndexSearch::Outer {
        slot: InputSlot(slot),
        position: 0,
        covered: true,
    }
}

fn scan<T, I>(root: &mut Node<T, I>) -> Option<&mut Node<T, I>> {
    match root {
        Node::Projection { input, .. } | Node::Filter { input, .. } | Node::BindOuter { input } => {
            scan(input)
        }
        n if super::super::shape::full_scan(n).is_some() => Some(n),
        _ => None,
    }
}

impl BoundPair {
    pub(in super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        probes: &mut [ScalarProbe<C::Table, C::Index>],
    ) -> Result<Option<[u64; 2]>, C::Error> {
        let [probe] = probes else { return Ok(None) };
        let Node::Join {
            outer,
            inner: Inner::Table(r),
            ..
        } = root
        else {
            return Ok(None);
        };
        let (Some(first), Some(pair)) = (scan(outer), scan(&mut probe.input)) else {
            return Ok(None);
        };
        let (Node::Scan { table: l, .. }, Node::Scan { table: w, .. }) = (&*first, &*pair) else {
            return Ok(None);
        };
        let [x, y] = self.path.keys.candidates;
        let left = catalog.bind_index(l, self.path.left)?;
        let right = catalog.bind_index(r, self.path.right)?;
        let pair_index = catalog.bind_index(w, self.path.witness)?;
        let a = slots[0].iter().position(|v| *v == x).ok_or(Unsupported)?;
        let b = slots[1].iter().position(|v| *v == y).ok_or(Unsupported)?;
        let Node::Scan { table: l, .. } = std::mem::replace(first, Node::OneRow) else {
            unreachable!()
        };
        let Node::Scan { table: w, .. } = std::mem::replace(pair, Node::OneRow) else {
            unreachable!()
        };
        let Node::Join {
            inner: Inner::Table(r),
            ..
        } = std::mem::replace(root, Node::OneRow)
        else {
            unreachable!()
        };
        let range = IndexSearch::Tuple(TupleSearch {
            heap: Some(HeapFetch::Member {
                position: 0,
                covered: true,
            }),
            bitmap: false,
            comparison: sql_types::postgres::Comparison::Lt,
            bound: vec![values::ScalarValue::bigint(self.path.keys.upper)],
        });
        let driver = project(covered(l, left, range), [a]);
        let [lcol, rcol] = self.path.keys.layout.clone();
        let candidates = if self.path.keys.unique {
            let rows = project(covered(w, pair_index, point(0)), self.fields);
            let join = Node::Join {
                outer: Box::new(driver),
                inner: query(rows, self.path.keys.layout.to_vec()),
                method: JoinMethod::NestedLoop { probe: None },
                condition: condition(InnerReuse::Scan, true),
            };
            project(join, [0, 2])
        } else {
            let rows = project(index(w, pair_index), self.fields);
            let distinct = Node::Distinct {
                input: Box::new(rows),
                keys: vec![key(InputSlot(0)), key(InputSlot(1))],
                input_layout: Arc::new(RowLayout::new(self.path.keys.layout.to_vec())),
            };
            let join = Node::Join {
                outer: Box::new(distinct),
                inner: query(driver, vec![lcol]),
                method: JoinMethod::Merge {
                    keys: vec![(InputSlot(0), InputSlot(0))],
                },
                condition: condition(InnerReuse::Scan, false),
            };
            project(join, [2, 1])
        };
        let matches = project(covered(r, right, point(1)), [b]);
        let join = Node::Join {
            outer: Box::new(candidates),
            inner: query(matches, vec![rcol]),
            method: JoinMethod::NestedLoop { probe: None },
            condition: condition(InnerReuse::Scan, true),
        };
        *root = project(join, [0, 2]);
        Ok(Some(self.path.keys.candidates))
    }
}
