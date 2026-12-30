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

use crate::LogicalPlan;
use query::{JoinKind, Predicate};

/// A left-deep chain of unlocked inner joins over plain scans. Borrowing
/// keeps the tree intact when the search declines or costs tie.
pub(crate) struct Spine<'a, 'sql> {
    pub(crate) tables: Vec<&'a mut LogicalPlan<'sql>>,
    pub(crate) joins: Vec<&'a mut Vec<Predicate>>,
}

impl<'a, 'sql> Spine<'a, 'sql> {
    pub(crate) fn borrow(node: &'a mut LogicalPlan<'sql>, n: usize) -> Option<Self> {
        Self::borrow_with(node, n, |_| false)
    }

    pub(crate) fn borrow_with(
        mut node: &'a mut LogicalPlan<'sql>,
        n: usize,
        independent: impl Fn(&LogicalPlan<'_>) -> bool,
    ) -> Option<Self> {
        if n < 2 {
            return None;
        }
        let mut tables = Vec::with_capacity(n);
        let mut joins = Vec::with_capacity(n - 1);
        for slot in (1..n).rev() {
            let LogicalPlan::Join {
                left,
                right,
                kind: JoinKind::Inner,
                lock: None,
                conditions,
                on_probes,
            } = node
            else {
                return None;
            };
            if !on_probes.is_empty() {
                return None;
            }
            tables.push(scan(right, slot, &independent)?);
            joins.push(conditions);
            node = left;
        }
        tables.push(scan(node, 0, &independent)?);
        tables.reverse();
        joins.reverse();
        Some(Self { tables, joins })
    }
}

fn scan<'a, 'sql>(
    node: &'a mut LogicalPlan<'sql>,
    slot: usize,
    independent: &impl Fn(&LogicalPlan<'_>) -> bool,
) -> Option<&'a mut LogicalPlan<'sql>> {
    let leaf = match &*node {
        LogicalPlan::Filter { input, .. } => input.as_ref(),
        input => input,
    };
    (plain_scan(leaf, slot) || independent(node)).then_some(node)
}

pub(crate) fn plain_scan(node: &LogicalPlan<'_>, slot: usize) -> bool {
    matches!(node,
        LogicalPlan::Scan {
            table,
            relation,
            lock: None,
        } if relation.0 == slot
            && table.index_hints.is_none()
            && table.partitions.is_none()
            && table.snapshot.is_none()
            && table.sampling.is_none()
            && !table.returning_image)
}
