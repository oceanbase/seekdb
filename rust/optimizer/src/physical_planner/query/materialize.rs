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

//! Finalize rescan choices after join reordering, partition expansion and
//! parameterized path selection. These rewrites can introduce new inner
//! buffers or replace them with keyed probes.
use physical_plan::{
    AggregateExpr, Inner, InnerReuse, JoinMethod, Operator as Node, ProbeKind, Projection, ProjectionItem,
    ScalarProbe, ScanAccess,
};
use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};
use sql_types::postgres::routines::Volatility;

// Only repeat expressions whose calls are known to be immutable. In
// particular, a session call or a user-defined body can have side effects.
fn repeatable(expr: &PhysicalExpr) -> bool {
    match expr.kind() {
        Kind::Constant(_) | Kind::Input(_) | Kind::Parameter { .. } => true,
        Kind::Call { arguments, volatility: Volatility::Immutable, .. } =>
            arguments.iter().all(|arg| repeatable(arg)),
        Kind::NativeCompare(_, _, left, right) => repeatable(left) && repeatable(right),
        Kind::Convert { input } | Kind::BinaryCast { input } | Kind::IsNull(input)
        | Kind::IsNotNull(input) | Kind::Truth(input) | Kind::Not(input) => repeatable(input),
        Kind::And(args) | Kind::Or(args) => args.iter().all(|arg| repeatable(arg)),
        _ => false,
    }
}

fn probes<T, I>(items: &mut [ScalarProbe<T, I>]) {
    for probe in items {
        if disable(&mut probe.input) {
            if let ProbeKind::RowTest { materialize, .. } = &mut probe.kind {
                *materialize = false;
            }
        }
    }
}

fn branches<T, I>(children: &mut [Node<T, I>]) -> bool {
    // Visit every branch even when a sibling prevents re-execution.
    let mut reopen = true;
    for child in children {
        reopen &= disable(child);
    }
    reopen
}

fn inner_plan<T, I>(inner: &mut Inner<T, I>) -> bool {
    match inner {
        Inner::Table(_) => true,
        Inner::Query(plan) => disable(&mut plan.root) && plan.root.parameterized_function().is_none(),
    }
}

/// Remove optional buffers and report whether a parent loop may re-execute
/// this subtree. A rescan creates a new execution state, so preserve shared
/// results for initplans, row locks, sampling and volatile computations.
pub(super) fn disable<T, I>(node: &mut Node<T, I>) -> bool {
    match node {
        Node::Join { outer, inner, method, condition } => {
            let left = disable(outer);
            let right = inner_plan(inner);
            probes(&mut condition.on_probes);
            // Right/full joins need the inner row identities to emit
            // unmatched rows. A keyed probe has its own reuse policy.
            if right && matches!(method, JoinMethod::NestedLoop { probe: None })
                && !condition.lateral && condition.left_nulls.is_none()
                && matches!(condition.reuse, InnerReuse::Scan | InnerReuse::Materialize | InnerReuse::Filtered { .. })
            {
                // Filtered retains the complete predicates for its normal
                // out-of-memory fallback. The plain scan uses them too.
                condition.reuse = match inner {
                    Inner::Table(_) => InnerReuse::Scan,
                    Inner::Query(_) => InnerReuse::Rescan,
                };
            }
            left && right && condition.on_probes.is_empty() && !condition.lateral
                && condition.predicates.iter().all(|expr| repeatable(expr))
        }
        Node::SubqueryFilter { outer, inner, test, materialize, .. } => {
            disable(outer);
            if inner_plan(inner) && !test.builds_keys() {
                *materialize = false;
            }
            false
        }
        Node::IndexNestedLoopJoin(join) => {
            disable(&mut join.outer);
            probes(&mut join.condition.on_probes);
            false
        }
        Node::ScalarApply { outer, probes: items } => {
            disable(outer);
            probes(items);
            false
        }
        Node::Projection { input, expressions } => disable(input) && match expressions {
            Projection::Prefix(_) => true,
            Projection::Expressions { items, .. } => items.iter().all(|item| match item {
                ProjectionItem::Compute { expr, .. } => repeatable(expr),
                _ => true,
            }),
        },
        Node::Filter { input, predicates } =>
            disable(input) && predicates.iter().all(|expr| repeatable(expr)),
        Node::Aggregate { input, expressions, .. } => disable(input) && expressions.iter().all(|expr|
            !matches!(expr, AggregateExpr::User { .. } | AggregateExpr::SharedFinal { .. }
                | AggregateExpr::Ordered { .. } | AggregateExpr::OrderedSet(_))),
        Node::ProjectSet { input, targets } =>
            disable(input) && targets.iter().all(|expr| repeatable(expr)),
        Node::Gather { input, .. } | Node::Limit { input, .. } | Node::Sort { input, .. }
        | Node::SetOp { input, .. } | Node::Distinct { input, .. } => disable(input),
        Node::WindowAggregates { input, .. } | Node::WindowRows { input, .. }
        | Node::Page { input, .. } | Node::ScalarSubquery { input, .. }
        | Node::BindOuter { input } | Node::LockRows { input, .. } | Node::Sample { input, .. }
        | Node::Recursive { input, .. } | Node::FunctionScan { input: Some(input), .. } => {
            disable(input);
            false
        }
        Node::FunctionScan { input: None, functions, .. } =>
            functions.iter().all(|function| repeatable(&function.expression)),
        Node::Append { children } | Node::ValueRows { children } => branches(children),
        Node::MergeAppend { children, .. } => branches(children.as_mut()),
        Node::Scan { access, .. } => matches!(access, ScanAccess::Table(_) | ScanAccess::Secondary { .. } | ScanAccess::BitmapOr(_)),
        Node::Values { rows } => rows.iter().flatten().all(|expr| repeatable(expr)),
        Node::Images { .. } | Node::OneRow => true,
    }
}
