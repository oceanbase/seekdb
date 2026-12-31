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

//! Regroup a restricted nullable input before a parameterized scan.
//! (X LEFT C ON c=k) LEFT D ON c=d can materialize (C LEFT D)
//! independently of X. Strict equality rejects a null-extended C.
use physical_plan::OperatorKind;
use super::super::lateral_join::remap;
use super::*;
use physical_expr::PhysicalExprKind as Kind;
use sql_types::{postgres::routines::Volatility, ColumnDesc};

type Test = Arc<PhysicalExpr>;

fn same_equality<'a>(test: &'a Test, other: &Test) -> Option<(&'a Test, &'a Test)> {
    let Kind::Call {
        function,
        arguments,
        volatility: Volatility::Immutable,
        ..
    } = test.kind()
    else {
        return None;
    };
    let Kind::Call {
        function: original,
        volatility: Volatility::Immutable,
        ..
    } = other.kind()
    else {
        return None;
    };
    if function.comparison() != Some(Comparison::Eq)
        || !function.is_strict()
        || function.oid() != original.oid()
        || function.input_collation() != original.input_collation()
    {
        return None;
    }
    let [a, b] = arguments.as_ref() else {
        return None;
    };
    // A text constant can retain a varchar typmod in its physical
    // payload. Check the bound equality above and the variable types
    // here, without reinterpreting the literal as another operator.
    let input = if a.input_slot().is_some() { a } else { b };
    let ty = input.result_type();
    (ty.is_signed_integer() || ty.oid() == sql_types::Oid::TEXT).then_some((a, b))
}

fn restriction(test: &Test, other: &Test) -> Option<usize> {
    let (a, b) = same_equality(test, other)?;
    let (column, value) = if a.input_slot().is_some() {
        (a, b)
    } else {
        (b, a)
    };
    matches!(value.kind(), Kind::Constant(_)).then_some(column.input_slot()?.0)
}

fn partner(test: &Test, column: usize) -> Option<usize> {
    let (a, b) = same_equality(test, test)?;
    if a.result_type() != b.result_type() {
        return None;
    }
    let (a, b) = (a.input_slot()?.0, b.input_slot()?.0);
    if a == column {
        Some(b)
    } else {
        (b == column).then_some(a)
    }
}

fn test<T, I>(c: &JoinCondition<T, I>) -> Option<&Test> {
    let [p] = c.predicates.as_slice() else {
        return None;
    };
    (!c.lateral && c.left_nulls.is_none() && c.on_probes.is_empty() && c.parent_width == 0)
        .then_some(p)
}

fn filter<T, I>(input: Node<T, I>, predicate: Test) -> Node<T, I> {
    Node::draft(OperatorKind::Filter {
        input: Box::new(input),
        predicates: physical_expr::ExpressionGroup::predicates(vec![predicate]),
    })
}

fn replace<T, I>(input: &mut Node<T, I>) -> Node<T, I> {
    std::mem::replace(input, Node::draft(OperatorKind::OneRow))
}

fn regroup<T, I>(node: &mut Node<T, I>, layout: &[ColumnDesc]) -> Option<()> {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(_),
        condition: last,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = node
    else {
        return None;
    };
    let Node { kind: OperatorKind::Join {
        inner: Inner::Table(_),
        condition: first,
        method: JoinMethod::NestedLoop { probe: None },
        ..
    }, .. } = outer.as_ref()
    else {
        return None;
    };
    let JoinOutput::PreserveLeft { null_width: d } = last.output else {
        return None;
    };
    let JoinOutput::PreserveLeft { null_width: c } = first.output else {
        return None;
    };
    let end = layout.len().checked_sub(d)?;
    let start = end.checked_sub(c)?;
    let link = test(last)?;
    let local = test(first)?;
    let column = restriction(local, link)?;
    let key = partner(link, column)?;
    if !(start..end).contains(&column) || !(end..layout.len()).contains(&key) {
        return None;
    }
    let left = remap(local, &|i| i.checked_sub(start))?;
    let right = remap(local, &|_| Some(key - end))?;
    let join = remap(link, &|i| i.checked_sub(start))?;
    let Node { kind: OperatorKind::Join {
        outer,
        inner: right_input,
        ..
    }, .. } = replace(node)
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: left_input,
        ..
    }, .. } = *outer
    else {
        unreachable!()
    };
    let mut branch = condition(vec![join]);
    branch.output = JoinOutput::PreserveLeft { null_width: d };
    let subtree = Node::draft(OperatorKind::Join {
        outer: Box::new(filter(outer_node(left_input), left)),
        inner: plan(
            filter(outer_node(right_input), right),
            layout[end..].to_vec(),
        ),
        method: JoinMethod::NestedLoop { probe: None },
        condition: branch,
    });
    let mut preserved = condition(vec![]);
    preserved.output = JoinOutput::PreserveLeft { null_width: c + d };
    preserved.reuse = InnerReuse::Materialize;
    *node = Node::draft(OperatorKind::Join {
        outer,
        inner: plan(subtree, layout[start..].to_vec()),
        condition: preserved,
        method: JoinMethod::NestedLoop { probe: None },
    });
    Some(())
}

// The driver has a fixed key. A comparison with a lateral result can
// therefore run on that result, above LIMIT, without a second parameter.
pub(in super::super) fn apply<T, I>(
    mut root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    layout: &[ColumnDesc],
) -> Option<()> {
    if layout.is_empty() {
        return None;
    }
    while let Node { kind: OperatorKind::Projection { input, .. }, .. } = root {
        root = input
    }
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = root else {
        return None;
    };
    let [comparison] = predicates.as_slice() else {
        return None;
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(probe),
        condition: parameters,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = input.as_mut()
    else {
        return None;
    };
    if !parameters.lateral
        || !matches!(parameters.output, JoinOutput::Matches)
        || !parameters.predicates.is_empty()
        || parameters.left_nulls.is_some()
        || !parameters.on_probes.is_empty()
        || !matches!(parameters.reuse, InnerReuse::MemoizeBinary { .. })
        || !matches!(probe.root, Node { kind: OperatorKind::Limit { .. }, .. })
    {
        return None;
    }
    let width = layout.len().checked_sub(probe.output.len())?;
    regroup(outer, &layout[..width])?;
    let Node { kind: OperatorKind::Join { outer: driver, .. }, .. } = outer.as_mut() else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        outer: first,
        condition: c,
        method: JoinMethod::NestedLoop { probe: None },
        ..
    }, .. } = driver.as_mut()
    else {
        return None;
    };
    if !matches!(c.output, JoinOutput::Matches) || !matches!(**first, Node { kind: OperatorKind::Scan { .. }, .. }) {
        return None;
    }
    let local = test(c)?;
    let column = restriction(local, comparison)?;
    let key = partner(comparison, column)?.checked_sub(width)?;
    if column >= slots.first()?.len() || key >= probe.output.len() {
        return None;
    }
    let derived = remap(local, &|_| Some(key))?;
    **first = filter(replace(first), local.clone());
    c.predicates = Default::default();
    c.reuse = InnerReuse::Scan;
    probe.root = filter(replace(&mut probe.root), derived);
    *root = replace(input);
    Some(())
}
