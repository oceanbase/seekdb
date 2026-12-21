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
            arguments,
        } => arguments.as_slice(),
        _ => return None,
    };
    let [arg] = args else { return None };
    match arg.kind() {
        Kind::Input(slot) => Some(*slot),
        _ => None,
    }
}

fn filter(expr: &Arc<PhysicalExpr>, width: usize) -> Option<Arc<PhysicalExpr>> {
    let ty = expr.result_type().clone();
    if let Some(slot) = expr.input_slot() {
        return if slot.0 < width {
            PhysicalExpr::try_new(Kind::OuterInput(slot), ty).ok()
        } else {
            Some(PhysicalExpr::input(InputSlot(slot.0 - width), ty))
        };
    }
    let kind = expr
        .kind()
        .clone()
        .try_map_children(|arg| filter(&arg, width).ok_or(()))
        .ok()?;
    PhysicalExpr::try_new(kind, ty).ok()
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
        let Node::Join {
            outer,
            inner: Inner::Query(unnest),
            condition: top,
            ..
        } = root
        else {
            return None;
        };
        let Node::Join {
            outer,
            inner: Inner::Query(rows),
            condition: lower,
            ..
        } = outer.as_ref()
        else {
            return None;
        };
        let Node::FunctionScan {
            function,
            ordinality: false,
            input: None,
            ..
        } = &unnest.root
        else {
            return None;
        };
        if !matches!(**outer, Node::Values { .. })
            || !matches!(rows.root, Node::Values { .. })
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

pub(super) fn reduce<T, I>(root: &mut Node<T, I>, slots: &[Vec<u64>]) -> Result<bool, Unsupported> {
    let Some(path) = Path::inspect(root, slots) else {
        return Ok(false);
    };
    let Node::Join {
        outer,
        inner: Inner::Query(mut function),
        mut condition,
        ..
    } = std::mem::replace(root, Node::OneRow)
    else {
        unreachable!()
    };
    let Node::Join {
        outer,
        inner: Inner::Query(rows),
        condition: mut top,
        ..
    } = *outer
    else {
        unreachable!()
    };
    // A bare FunctionScan consumes Input from the adjacent left tuple.
    // It now runs inside the parameterized branch, where A is the parent.
    let Node::FunctionScan {
        function: argument, ..
    } = &mut function.root
    else {
        unreachable!()
    };
    *argument = path.function;
    let mut columns = rows.output.columns().to_vec();
    columns.extend(function.output.columns().iter().cloned());
    condition.lateral = false;
    condition.reuse = InnerReuse::Scan;
    // The hash join uses the same strict integer equality as the ON test.
    condition.predicates.clear();
    let hash = Node::Join {
        outer: Box::new(rows.root),
        inner: Inner::Query(function),
        condition,
        method: JoinMethod::HashPairs {
            keys: vec![path.keys],
            widths: (path.width, 1),
            build_left: true,
        },
    };
    top.lateral = true;
    top.output = JoinOutput::PreserveLeft {
        null_width: columns.len(),
    };
    top.reuse = InnerReuse::Scan;
    top.predicates.clear();
    let branch = Node::Filter {
        input: Box::new(hash),
        predicates: vec![path.filter],
    };
    *root = Node::Join {
        outer,
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: branch,
            output: RowLayout::new(columns),
        })),
        condition: top,
        method: JoinMethod::NestedLoop { probe: None },
    };
    Ok(true)
}
