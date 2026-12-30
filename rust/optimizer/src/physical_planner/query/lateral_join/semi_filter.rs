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

//! A correlated EXISTS consisting of strict comparisons can use a hash
//! bucket for candidate selection. Keep all tests on the join so a failed
//! residual never hides a later witness in the same bucket.
use physical_plan::OperatorKind;
use super::super::{LogicalPlan, PlanCatalog};
use super::*;
use physical_plan::ProbeKind;

pub(in super::super) fn estimate<C: PlanCatalog>(
    catalog: &C,
    outer: &LogicalPlan<'_>,
) -> Result<Option<bool>, C::Error> {
    let LogicalPlan::Join {
        left,
        right,
        kind: query::JoinKind::Inner,
        ..
    } = outer
    else {
        return Ok(None);
    };
    let (
        LogicalPlan::Scan {
            table: a,
            lock: None,
            ..
        },
        LogicalPlan::Scan {
            table: b,
            lock: None,
            ..
        },
    ) = (left.as_ref(), right.as_ref())
    else {
        return Ok(None);
    };
    let left = catalog.estimated_rows(a)?;
    let right = catalog.estimated_rows(b)?;
    Ok(Some(matches!((left,right),(Some(l),Some(r)) if l<=r)))
}

fn key(tests: &[Arc<PhysicalExpr>], width: usize) -> Option<Keys> {
    let mut key = None;
    for test in tests {
        let (op, a, b) = product::operands(test)?;
        let (a, b) = (a.input_slot()?, b.input_slot()?);
        let (l, r) = if a.0 < width { (a, b) } else { (b, a) };
        if l.0 >= width || r.0 < width || op == query::Comparison::NullSafeEq {
            return None;
        }
        if op == query::Comparison::Eq && key.replace((l, InputSlot(r.0 - width))).is_some() {
            return None;
        }
    }
    key.filter(|_| tests.len() > 1)
}

pub(in super::super) fn apply<T, I>(
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    build_left: bool,
) -> Option<()> {
    let [a, b] = slots else { return None };
    let width = a.len() + b.len();
    let Node { kind: OperatorKind::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    }, .. } = root
    else {
        return None;
    };
    if !items
        .iter()
        .all(|item| matches!(item,Item::Forward(s) if s.0<width))
    {
        return None;
    }
    let Node { kind: OperatorKind::Filter {
        input: apply,
        predicates,
    }, .. } = input.as_mut()
    else {
        return None;
    };
    // With comma joins the equality used for lookup can still be
    // waiting for recheck in WHERE. Move that test to the lower join.
    let (exists, extra) = match predicates.as_slice() {
        [e] => (e, None),
        [x, y] if x.input_slot().is_some() => (x, Some(y)),
        [x, y] => (y, Some(x)),
        _ => return None,
    };
    if exists.input_slot()?.0 != width {
        return None;
    }
    if let Some(test) = extra {
        let (op, x, y) = product::operands(test)?;
        let (x, y) = (x.input_slot()?.0, y.input_slot()?.0);
        if op != query::Comparison::Eq || x >= width || y >= width || (x < a.len()) == (y < a.len())
        {
            return None;
        }
    }
    let Node { kind: OperatorKind::ScalarApply { outer, probes }, .. } = apply.as_mut() else {
        return None;
    };
    let [probe] = probes.as_mut_slice() else {
        return None;
    };
    if probe.fixed_for_scan() || !matches!(probe.kind, ProbeKind::Exists(_)) {
        return None;
    }
    let Node { kind: OperatorKind::Projection {
        input: filter,
        expressions:
            Projection::Expressions {
                items: targets,
                memo_slots: 0,
                ..
            },
    }, .. } = &mut probe.input
    else {
        return None;
    };
    if !targets.iter().all(|t| matches!(t, Item::Constant(..))) {
        return None;
    }
    let Node { kind: OperatorKind::Filter {
        input: bind,
        predicates,
    }, .. } = filter.as_mut()
    else {
        return None;
    };
    let Node { kind: OperatorKind::BindOuter { input: scan }, .. } = bind.as_mut() else {
        return None;
    };
    shape::full_scan(scan)?;
    let (probe_key, hash_key) = key(predicates, width)?;
    let Node { kind: OperatorKind::Join {
        outer: first,
        inner: Inner::Table(_),
        condition,
        method,
    }, .. } = outer.as_mut()
    else {
        return None;
    };
    if condition.output != JoinOutput::Matches || condition.lateral {
        return None;
    }
    if let Some(test) = extra {
        if condition.parent_width != 0 || !condition.predicates.is_empty() {
            return None;
        }
        condition.predicates.push_predicate(test.clone());
    }
    // With a restriction on the smaller (or equally large) input, build
    // the underlying equijoin on that side before probing the semi join.
    if build_left
        && matches!(method, JoinMethod::Hash { .. })
        && matches!(first.as_ref(), Node { kind: OperatorKind::Filter { .. }, .. })
    {
        if let Some(pair) = equality(condition, a.len()) {
            *method = JoinMethod::HashPairs {
                keys: vec![pair],
                build_left: true,
                widths: (a.len(), b.len()),
            };
        }
    }
    let Node { kind: OperatorKind::Scan { table, .. }, .. } = std::mem::replace(scan.as_mut(), Node::draft(OperatorKind::OneRow)) else {
        unreachable!()
    };
    **input = Node::draft(OperatorKind::Join {
        outer: std::mem::replace(outer, Box::new(Node::draft(OperatorKind::OneRow))),
        inner: Inner::Table(table),
        method: JoinMethod::Hash {
            outer: vec![probe_key],
            inner: hash_key,
        },
        condition: JoinCondition {
            output: JoinOutput::Semi,
            predicates: std::mem::take(predicates),
            on_probes: vec![],
            parent_width: 0,
            left_nulls: None,
            lateral: false,
            reuse: InnerReuse::Scan,
        },
    });
    Some(())
}
