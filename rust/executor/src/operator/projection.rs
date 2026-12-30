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

use physical_plan::{validate_projection_result, Projection, ProjectionItem};
use values::ScalarValue;
use physical_expr::{Error, EvalContext, ExpressionWorkspace};

pub(super) use physical_plan::scan_slots;

pub(crate) trait ProjectionExt {
    fn workspace(&self) -> ExpressionWorkspace;

}

impl ProjectionExt for Projection {
    fn workspace(&self) -> ExpressionWorkspace {
        match self {
            Self::Prefix(_) => ExpressionWorkspace::default(),
            Self::Expressions { layout, memo_slots, .. } => layout.workspace(*memo_slots),
        }
    }

}

pub(super) fn project_slots<'v>(
    projection: &Projection,
    get: impl Fn(usize) -> Result<&'v ScalarValue, Error>,
    params: &[ScalarValue],
    eval: EvalContext<'_>,
    workspace: &ExpressionWorkspace,
) -> Result<Vec<ScalarValue>, Error> {
    let items = match projection {
        Projection::Prefix(width) => return (0..*width).map(|i| get(i).cloned()).collect(),
        Projection::Expressions { items, .. } => items,
    };
    let mut result = Vec::with_capacity(items.len());
    for item in items {
        result.push(match item {
            ProjectionItem::Forward(slot) => get(slot.0)?.clone(),
            ProjectionItem::Constant(value, _) => value.clone(),
            ProjectionItem::Compute { .. } => ScalarValue::NULL,
        });
    }
    workspace.borrowed(&|slot, _| get(slot.0).cloned(), params, eval)?.project(
        items.iter().filter_map(|item| match item {
            ProjectionItem::Compute { expr, .. } => Some(expr.as_ref()),
            _ => None,
        }),
        |slot, value| {
            let Some(ProjectionItem::Compute { expr, result_type }) = items.get(slot) else {
                return Err(Error::InvalidProgram);
            };
            validate_projection_result(&value, expr.result_type(), result_type)?;
            result[slot] = value;
            Ok(())
        },
    )?;
    Ok(result)
}
