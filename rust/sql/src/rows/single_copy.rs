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

//! Safety gate for shipping a complete read plan to one debug worker.
use physical_plan::OperatorKind;
use super::{Access, BindingId, Oid};
use physical_plan::{
    IndexSearch, Inner, JoinMethod, Operator as Node, PrimaryKeySelection, PrimaryScan,
    Projection, ProjectionItem, ScanAccess,
};
use variables::{Key, Value};

pub(super) fn enabled(access: &Access<'_>, node: &Node<BindingId, Oid>) -> bool {
    let Some((_, settings)) = access.settings else {
        return false;
    };
    matches!(settings.get(Key::DebugParallelQuery), Some(Value::Text(mode)) if mode.eq_ignore_ascii_case("on"))
        && matches!(settings.get(Key::MaxParallelWorkersPerGather), Some(Value::Integer(n)) if *n > 0)
        && safe(access, node)
}

// The isolated reader has no session, function context or temporary tables.
// New operators must opt in once their dependencies can be transferred.
fn safe(access: &Access<'_>, node: &Node<BindingId, Oid>) -> bool {
    match node {
        Node { kind: OperatorKind::Limit { input, .. }, .. } => safe(access, input),
        Node { kind: OperatorKind::Projection { input, expressions }, .. } => {
            let plain = match expressions {
                Projection::Prefix(_) => true,
                Projection::Expressions { items, .. } => items
                    .iter()
                    .all(|p| matches!(p, ProjectionItem::Forward(_) | ProjectionItem::Constant(..))),
            };
            plain && safe(access, input)
        }
        Node { kind: OperatorKind::Append { children }, .. } => {
            !children.is_empty() && children.iter().all(|child| safe(access, child))
        }
        Node { kind: OperatorKind::MergeAppend { children, .. }, .. } => children.iter().all(|child| safe(access, child)),
        Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(inner),
            method,
            condition,
        }, .. } => {
            matches!(
                method,
                JoinMethod::NestedLoop { probe: None } | JoinMethod::HashPairs { .. }
            ) && condition.on_probes.is_empty()
                && condition.predicates.is_empty()
                && safe(access, outer)
                && safe(access, &inner.root)
        }
        Node { kind: OperatorKind::Scan {
            table,
            access: path,
        }, .. } => {
            let Ok(binding) = access.binding(table) else {
                return false;
            };
            !binding.table.is_temporary()
                && !binding.table.has_row_security()
                && match path {
                    ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)) => true,
                    ScanAccess::Secondary {
                        key: IndexSearch::OuterTuple { .. },
                        ..
                    } => true,
                    ScanAccess::Secondary {
                        key: IndexSearch::Tuple(search),
                        ..
                    } => search.bound.is_empty() && !search.bitmap,
                    _ => false,
                }
        }
        _ => false,
    }
}
