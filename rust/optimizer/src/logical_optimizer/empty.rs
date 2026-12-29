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
use crate::LogicalOperator;
use crate::logical_plan::logical_scan;
use query::{JoinKind, Predicate};

fn plain(input: &LogicalOperator<'_>) -> bool {
    match input {
        LogicalOperator::Join {
            left,
            right,
            lock: None,
            on_probes,
            ..
        } => on_probes.is_empty() && plain(left) && plain(right),
        other => logical_scan(other).is_some(),
    }
}

fn rejects(input: &LogicalOperator<'_>, infer_bounds: bool) -> bool {
    use LogicalOperator::*;
    match input {
        Inline {
            input,
            lateral: false,
            common_table: false,
            view: None,
            ..
        } => {
            // Restrict this proof to a single derived scope. A child with a
            // limit, aggregation, side effects or independent probes is opaque.
            matches!(source(input), Some((scan, tests)) if plain(scan) && empty(scan, tests, infer_bounds))
        }
        Join {
            kind,
            left,
            right,
            conditions,
            lock: None,
            on_probes,
            ..
        } if on_probes.is_empty() => match kind {
            JoinKind::Inner => {
                contradiction(conditions)
                    || rejects(left, infer_bounds)
                    || rejects(right, infer_bounds)
            }
            JoinKind::Left => rejects(left, infer_bounds),
            JoinKind::Right => rejects(right, infer_bounds),
            JoinKind::Full => rejects(left, infer_bounds) && rejects(right, infer_bounds),
            _ => false,
        },
        _ => false,
    }
}

fn source<'a, 'sql>(
    root: &'a LogicalOperator<'sql>,
) -> Option<(&'a LogicalOperator<'sql>, &'a [Predicate])> {
    let LogicalOperator::Project { input, columns, .. } = root else {
        return None;
    };
    if columns
        .iter()
        .any(|item| item.expression.contains_window() || item.expression.contains_aggregate())
    {
        return None;
    }
    match input.as_ref() {
        LogicalOperator::Filter { input, predicates } => Some((input, predicates)),
        other => Some((other, &[])),
    }
}

fn empty(input: &LogicalOperator<'_>, tests: &[Predicate], infer_bounds: bool) -> bool {
    use LogicalOperator::*;
    let bounded = matches!(input, Inline {
        input, lateral: false, common_table: false, view: None, ..
    } if matches!(input.as_ref(), Limit { .. } | Page { .. }));
    let joined = matches!(input, Join { lock: None, on_probes, .. } if on_probes.is_empty());
    let eligible = bounded
        || joined && tests.iter().any(|test| matches!(test, Predicate::Truth(_)))
        || tests.len() >= 2 && plain(input);
    eligible && contradiction(tests)
        || joined && rejects(input, infer_bounds)
        || infer_bounds && impossible_bounds(input, tests)
}

// Only true inner-join requirements may participate in the proof.
fn impossible_bounds<'a>(input: &'a LogicalOperator<'_>, tests: &'a [Predicate]) -> bool {
    use LogicalOperator::*;
    if tests.len() > 64 || (tests.len() < 2 && !matches!(input, Join { .. })) {
        return false;
    }
    let mut pending = vec![input];
    let mut predicates = Vec::new();
    let mut nodes = 0;
    while let Some(node) = pending.pop() {
        nodes += 1;
        if nodes > 64 {
            return false;
        }
        match node {
            Scan { relation, .. } if crate::logical_plan::join::plain_scan(node, relation.0) => (),
            Join {
                left,
                right,
                kind: JoinKind::Inner,
                lock: None,
                conditions,
                on_probes,
                ..
            } if on_probes.is_empty() && predicates.len() + conditions.len() <= 64 => {
                predicates.extend(conditions);
                pending.extend([left.as_ref(), right.as_ref()]);
            }
            _ => return false,
        }
    }
    tests.len() + predicates.len() >= 2
        && super::bounds::incompatible(tests.iter().chain(predicates))
}

pub(super) fn proven<C: super::scopes::Catalog>(
    root: &mut LogicalOperator<'_>,
    catalog: C,
) -> Result<bool, C::Error> {
    let rejects = |node: &LogicalOperator<'_>, infer| {
        source(node).is_some_and(|(input, tests)| empty(input, tests, infer))
    };
    if !rejects(root, true) {
        return Ok(false);
    }
    // A gate skips every sibling of an empty input, including row policies.
    // Only pay for catalog checks after finding a contradiction.
    let mut infer_bounds = true;
    let mut policy = false;
    root.walk(super::Traversal::TopDown, &mut |node| {
        if let LogicalOperator::Scan { table, .. } | LogicalOperator::Sample { table, .. } = node {
            if !catalog.repeatable_scan(table.id, table.only)? {
                infer_bounds = false;
                policy |= catalog.has_row_security(table.id)?;
            }
        }
        Ok::<_, C::Error>(())
    })?;
    Ok(!policy && (infer_bounds || rejects(root, false)))
}
