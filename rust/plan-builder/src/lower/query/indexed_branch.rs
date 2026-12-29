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

//! Keep the row layout of an indexed pair when a later join reads
//! non-key attributes of the driver. Only the probe can be index-only.
use super::PlanCatalog;
use physical_plan::{
    HeapFetch, IndexSearch, Inner, InnerReuse, JoinMethod, Operator as Node, PhysicalPlan,
    ScanAccess, TupleSearch,
};
use query::Predicate;
use sql_types::{ColumnDesc, RowLayout};

pub(super) struct Path {
    pub(super) keys: [u64; 3],
    pub(super) indexes: [sql_types::Oid; 3],
    pub(super) columns: Vec<ColumnDesc>,
}

impl Path {
    pub(super) fn apply<C: PlanCatalog>(
        mut self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        filter: &mut Vec<Predicate>,
    ) -> Result<(), C::Error> {
        let [a, b, c] = slots else { return Ok(()) };
        if self.columns.len() != a.len() + b.len() + c.len() || filter.len() != 1 {
            return Ok(());
        }
        let Node::Join {
            outer,
            inner,
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = root
        else {
            return Ok(());
        };
        let Inner::Table(tail) = inner else {
            return Ok(());
        };
        let Node::IndexNestedLoopJoin(pair) = &mut **outer else {
            return Ok(());
        };
        let Some(table) = super::shape::full_scan(&*pair.outer) else {
            return Ok(());
        };
        let [x, y, z] = self.keys;
        let (Some(i), Some(_), Some(_)) = (
            a.iter().position(|id| *id == x),
            b.iter().position(|id| *id == y),
            c.iter().position(|id| *id == z),
        ) else {
            return Ok(());
        };
        if pair.outer_slot.0 != i
            || pair.suffix.is_some()
            || condition.predicates.len() != 1
            || condition.lateral
        {
            return Ok(());
        }
        let [driver, lookup, range] = self.indexes;
        let driver = catalog.bind_index(table, driver)?;
        let lookup = catalog.bind_index(&pair.inner.table, lookup)?;
        let range = catalog.bind_index(tail, range)?;
        let Node::IndexNestedLoopJoin(mut pair) = std::mem::replace(&mut **outer, Node::OneRow)
        else {
            unreachable!()
        };
        let Node::Scan { access, .. } = &mut *pair.outer else {
            unreachable!()
        };
        *access = ScanAccess::Secondary {
            index: driver,
            key: IndexSearch::Tuple(TupleSearch {
                heap: Some(HeapFetch::Ordered),
                comparison: sql_types::postgres::Comparison::Eq,
                bound: vec![],
                bitmap: false,
            }),
        };
        let input = |table, index, key, columns| {
            Inner::Query(Box::new(PhysicalPlan {
                root: Node::Scan {
                    table,
                    access: ScanAccess::Secondary { index, key },
                },
                output: RowLayout::new(columns),
            }))
        };
        let last = self.columns.split_off(a.len() + b.len());
        let probe = input(
            pair.inner.table,
            lookup,
            IndexSearch::Outer {
                slot: pair.outer_slot,
                position: 0,
                covered: true,
            },
            self.columns.split_off(a.len()),
        );
        pair.condition.predicates = Default::default();
        pair.condition.lateral = true;
        pair.condition.reuse = InnerReuse::Scan;
        let Inner::Table(table) = std::mem::replace(inner, probe) else {
            unreachable!()
        };
        // Signed range endpoints exclude the separate NULL marker.
        let scan = input(
            table,
            range,
            IndexSearch::SignedRange {
                lower: i64::MIN,
                upper: i64::MAX,
            },
            last,
        );
        **outer = Node::Join {
            outer: pair.outer,
            inner: std::mem::replace(inner, scan),
            method: JoinMethod::NestedLoop { probe: None },
            condition: pair.condition,
        };
        condition.reuse = InnerReuse::Materialize;
        filter.clear();
        Ok(())
    }
}
