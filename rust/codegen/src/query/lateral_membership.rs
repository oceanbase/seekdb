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

//! Build an integer membership table once per LATERAL invocation when
//! every VALUES branch reads only the enclosing row or a literal.
use executor::plan::{
    Inner, PhysicalNode as Node, PhysicalPlan, ProbeKind, Projection, ProjectionItem, ScalarProbe,
    SubqueryTest,
};
use query::{Expr, Predicate};
use scalar::{InputSlot, PhysicalExprKind};
use sql_types::{postgres::builtins::procedure, ColumnDesc, RowLayout};

fn fixed<T, I>(node: &Node<T, I>, prefix: usize) -> bool {
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = node
    else {
        return false;
    };
    let Node::BindOuter { input } = input.as_ref() else {
        return false;
    };
    matches!(input.as_ref(), Node::OneRow)
        && match items.as_slice() {
            [ProjectionItem::Forward(slot)] => slot.0 < prefix,
            [ProjectionItem::Constant(_)] => true,
            _ => false,
        }
}

pub(super) fn take<T, I>(
    filters: &[Predicate],
    probes: &mut Vec<ScalarProbe<T, I>>,
    prefix: usize,
    width: usize,
) -> Option<(Inner<T, I>, SubqueryTest)> {
    let [Predicate::Truth(Expr::Subquery { .. })] = filters else {
        return None;
    };
    let [probe] = probes.as_slice() else {
        return None;
    };
    let ProbeKind::RowTest {
        comparison,
        any: true,
        ..
    } = &probe.kind
    else {
        return None;
    };
    let Node::ValueRows { children } = &probe.input else {
        return None;
    };
    if !children.iter().all(|node| fixed(node, prefix)) {
        return None;
    }
    let PhysicalExprKind::Call {
        function,
        arguments,
        ..
    } = comparison.kind()
    else {
        return None;
    };
    if !matches!(
        function.oid(),
        procedure::INT2EQ | procedure::INT4EQ | procedure::INT8EQ
    ) {
        return None;
    }
    let [subject, value] = arguments.as_ref() else {
        return None;
    };
    let slot = subject.input_slot()?;
    if !(prefix..prefix + width).contains(&slot.0) || value.input_slot()?.0 != prefix + width {
        return None;
    }
    let output = RowLayout::new(vec![ColumnDesc::new(value.result_type().clone(), true)]);
    let test = SubqueryTest::Quantified {
        comparison: comparison.clone(),
        any: true,
        text: None,
        floating: None,
        pair: None,
        membership: Some((slot, InputSlot(0))),
    };
    let root = probes.pop()?.input;
    Some((Inner::Query(Box::new(PhysicalPlan { root, output })), test))
}
