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

//! (A LEFT B) LEFT unnest(A) can hash B once per array when the second
//! join requires a non-null B key. Keep the A/B test above the hash join
//! and below the null extension of the whole branch.
use physical_plan::OperatorKind;
use super::*;
use sql_types::postgres::routines::SessionFunction;

fn argument(expr: &PhysicalExpr) -> Option<InputSlot> {
    let args = match expr.kind() {
        Kind::Call {
            function,
            arguments,
            ..
        } if matches!(function.row_function(), Some(SessionFunction::Unnest(_))) => {
            arguments.as_ref()
        }
        Kind::SessionCall {
            function: SessionFunction::Unnest(_),
            arguments, ..
        } => arguments.as_slice(),
        _ => return None,
    };
    let [arg] = args else { return None };
    match arg.kind() {
        Kind::Input(slot) => Some(*slot),
        _ => None,
    }
}

struct Path {
    function: Arc<PhysicalExpr>,
    filter: Arc<PhysicalExpr>,
    keys: Keys,
    width: usize,
}

impl Path {
    fn inspect<T, I>(root: &Node<T, I>, slots: &[Vec<u64>]) -> Option<Self> {
        let [a, b, c] = slots else { return None };
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(unnest),
            condition: top,
            ..
        }, .. } = root
        else {
            return None;
        };
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(rows),
            condition: lower,
            ..
        }, .. } = outer.as_ref()
        else {
            return None;
        };
        let Node { kind: OperatorKind::FunctionScan {
            functions,
            ordinality: false,
            input: None,
            ..
        }, .. } = &unnest.root
        else {
            return None;
        };
        let [member] = functions.as_slice() else {
            return None;
        };
        let function = &member.expression;
        if !matches!(**outer, Node { kind: OperatorKind::Values { .. }, .. })
            || !matches!(rows.root, Node { kind: OperatorKind::Values { .. }, .. })
            || top.lateral
            || lower.lateral
            || !matches!(top.output, JoinOutput::PreserveLeft { .. })
            || !matches!(lower.output, JoinOutput::PreserveLeft { .. })
            || c.len() != 1
            || argument(function)?.0 >= a.len()
        {
            return None;
        }
        equality(lower, a.len())?;
        let (left, right) = equality(top, a.len() + b.len())?;
        let key = InputSlot(left.0.checked_sub(a.len())?);
        if key.0 >= b.len() || right.0 != 0 {
            return None;
        }
        Some(Self {
            function: filter(function, a.len())?,
            filter: filter(&lower.predicates[0], a.len())?,
            keys: (key, right),
            width: b.len(),
        })
    }
}

pub(super) fn reduce<T, I>(
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    rebind: impl FnOnce(&Arc<PhysicalExpr>, &Arc<PhysicalExpr>),
) -> Result<bool, Unsupported> {
    let Some(path) = Path::inspect(root, slots) else {
        return Ok(false);
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(mut function),
        mut condition,
        ..
    }, .. } = std::mem::replace(root, Node::draft(OperatorKind::OneRow))
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(rows),
        condition: mut top,
        ..
    }, .. } = *outer
    else {
        unreachable!()
    };
    // A bare FunctionScan consumes Input from the adjacent left tuple.
    // It now runs inside the parameterized branch, where A is the parent.
    let Node { kind: OperatorKind::FunctionScan { functions, .. }, .. } = &mut function.root else {
        unreachable!()
    };
    let argument = &mut functions[0].expression;
    rebind(argument, &path.function);
    *argument = path.function;
    let mut columns = rows.output.columns().to_vec();
    columns.extend(function.output.columns().iter().cloned());
    condition.lateral = false;
    condition.reuse = InnerReuse::Scan;
    // The hash join uses the same strict integer equality as the ON test.
    condition.predicates = Default::default();
    let hash = Node::draft(OperatorKind::Join {
        outer: Box::new(rows.root),
        inner: Inner::Query(function),
        condition,
        method: JoinMethod::HashPairs {
            keys: vec![path.keys],
            widths: (path.width, 1),
            build_left: true,
        },
    });
    top.lateral = true;
    top.output = JoinOutput::PreserveLeft {
        null_width: columns.len(),
    };
    top.reuse = InnerReuse::Scan;
    top.predicates = Default::default();
    let branch = Node::draft(OperatorKind::Filter {
        input: Box::new(hash),
        predicates: physical_expr::ExpressionGroup::predicates(vec![path.filter]),
    });
    *root = Node::draft(OperatorKind::Join {
        outer,
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: branch,
            output: RowLayout::new(columns),
        })),
        condition: top,
        method: JoinMethod::NestedLoop { probe: None },
    });
    Ok(true)
}
