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
use column_batch::{ColumnWriter, DataChunk};
use super::query::columnar::Columns;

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

/// A fused ScalarApply projection can forward outer columns without
/// decoding them. Only scalar expressions and lazy probes request values.
pub(super) fn project_slots(
    projection: &Projection,
    input: &DataChunk,
    position: usize,
    get: impl Fn(usize) -> Result<ScalarValue, Error>,
    params: &[ScalarValue],
    eval: EvalContext<'_>,
    workspace: &ExpressionWorkspace,
    columns: &mut Columns<'_>,
) -> Result<bool, Error> {
    let forward = |index: usize, writer: &mut ColumnWriter<'_>| -> Result<(), Error> {
        match input.columns().get(index) {
            Some(vector) => writer.append_from(vector, position)?,
            None => writer.append(&get(index)?)?,
        }
        Ok(())
    };
    let items = match projection {
        Projection::Prefix(width) => return columns.append_fields(*width, forward),
        Projection::Expressions { items, .. } => items,
    };
    // Forwarded probes precede computed targets in the original evaluation
    // order. The lazy slot keeps the result until the output is written.
    for item in items {
        if let ProjectionItem::Forward(slot) = item {
            if slot.0 >= input.columns().len() {
                get(slot.0)?;
            }
        }
    }
    let read = |slot: physical_expr::InputSlot, _: &sql_types::SqlType| get(slot.0);
    let evaluation = workspace.borrowed(&read, params, eval)?;
    columns.append_fields(items.len(), |index, writer| {
        match &items[index] {
            ProjectionItem::Forward(slot) => forward(slot.0, writer)?,
            ProjectionItem::Constant(value, _) => writer.append(value)?,
            ProjectionItem::Compute { expr, result_type } => {
                let (slot, value) = evaluation.output(expr)?;
                if slot != index {
                    return Err(Error::InvalidProgram);
                }
                validate_projection_result(&value, expr.result_type(), result_type)?;
                writer.append(&value)?;
            }
        }
        Ok(())
    })
}
