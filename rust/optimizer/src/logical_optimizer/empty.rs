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

//! Prove a statement empty on its logical inputs, before placing filters.
//! An aggregate without grouping can still produce a row on empty input.
use super::contradiction;
use crate::logical_plan::logical_scan;
use crate::LogicalOperator;
use query::{JoinKind, Predicate};

fn plain(input: &LogicalOperator<'_>) -> bool {
    match input {
        LogicalOperator::Join { left, right, lock: None, on_probes, .. } => {
            on_probes.is_empty() && plain(left) && plain(right)
        }
        other => logical_scan(other).is_some(),
    }
}

fn rejects(input: &LogicalOperator<'_>) -> bool {
    use LogicalOperator::*;
    match input {
        Inline { input, lateral: false, common_table: false, view: None, .. } => {
            // Restrict this proof to a single derived scope. A child with a
            // limit, aggregation, side effects or independent probes is opaque.
            matches!(source(input), Some((scan, tests)) if plain(scan) && empty(scan, tests))
        }
        Join { kind, left, right, conditions, lock: None, on_probes, .. }
            if on_probes.is_empty() => match kind {
                JoinKind::Inner => contradiction(conditions) || rejects(left) || rejects(right),
                JoinKind::Left => rejects(left),
                JoinKind::Right => rejects(right),
                JoinKind::Full => rejects(left) && rejects(right),
                _ => false,
            },
        _ => false,
    }
}

fn source<'a, 'sql>(root: &'a LogicalOperator<'sql>) -> Option<(&'a LogicalOperator<'sql>, &'a [Predicate])> {
    let LogicalOperator::Project { input, columns, .. } = root else {
        return None;
    };
    if columns.iter().any(|item| item.expression.contains_window() || item.expression.contains_aggregate()) {
        return None;
    }
    match input.as_ref() {
        LogicalOperator::Filter { input, predicates } => Some((input, predicates)),
        other => Some((other, &[])),
    }
}

fn empty(input: &LogicalOperator<'_>, tests: &[Predicate]) -> bool {
    use LogicalOperator::*;
    let bounded = matches!(input, Inline {
        input, lateral: false, common_table: false, view: None, ..
    } if matches!(input.as_ref(), Limit { .. } | Page { .. }));
    let joined = matches!(input, Join { lock: None, on_probes, .. } if on_probes.is_empty());
    let eligible = bounded
        || joined && tests.iter().any(|test| matches!(test, Predicate::Truth(_)))
        || tests.len() >= 2 && plain(input);
    eligible && contradiction(tests) || joined && rejects(input)
}

pub(super) fn proven(root: &LogicalOperator<'_>) -> bool {
    source(root).is_some_and(|(input, tests)| empty(input, tests))
}
