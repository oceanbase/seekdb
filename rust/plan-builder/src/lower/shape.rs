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

//! Borrow operator shapes without traversing filters, samples or bindings.
//! Only the calling rewrite knows which wrappers it can preserve.

use optimizer::LogicalOperator;
use physical_plan::{
    Operator as Node, PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem as Item,
    ScanAccess,
};
use query::{RelationIndex, RelationRef};

/// An unlocked logical scan without TABLESAMPLE or index hints.
/// Rules requiring a particular snapshot, partition set or ONLY check those separately.
pub(super) fn logical_scan<'a, 'sql>(
    node: &'a LogicalOperator<'sql>,
) -> Option<(RelationIndex, &'a RelationRef<'sql>)> {
    match node {
        LogicalOperator::Scan {
            table,
            relation,
            lock: None,
        } if table.sampling.is_none() && table.index_hints.is_none() => Some((*relation, table)),
        _ => None,
    }
}

pub(super) fn scan_at(node: &LogicalOperator<'_>, index: usize) -> bool {
    logical_scan(node).is_some_and(|(relation, _)| relation.0 == index)
}

/// A serial scan of the entire table, with no range or point selection.
pub(super) fn full_scan<T, I>(node: &Node<T, I>) -> Option<&T> {
    match node {
        Node::Scan {
            table,
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
        } => Some(table),
        _ => None,
    }
}

/// A rewrite using the items alone cannot carry a projection's memo slots.
pub(super) fn unmemoized_items(expressions: &Projection) -> Option<&[Item]> {
    match expressions {
        Projection::Expressions {
            items,
            memo_slots: 0,
            ..
        } => Some(items),
        _ => None,
    }
}

pub(super) fn projection<T, I>(node: &Node<T, I>) -> Option<(&Node<T, I>, &[Item])> {
    let Node::Projection { input, expressions } = node else {
        return None;
    };
    Some((input, unmemoized_items(expressions)?))
}
