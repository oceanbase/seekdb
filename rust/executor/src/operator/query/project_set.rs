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

use physical_expr::{Error, EvalContext, PhysicalExpr};
use std::sync::Arc;
use values::ScalarValue;

use physical_expr::SetRows;

/// Each input row owns one cursor per set-valued target. A short set supplies
/// NULL until the longest one ends. An empty group produces no output rows.
pub(super) struct Expansion {
    input: Vec<ScalarValue>,
    sets: Vec<SetTarget>,
}

enum Rows {
    Set(SetRows),
    Json(Box<physical_expr::JsonRows>),
}

struct SetTarget {
    slot: usize,
    rows: Rows,
    fields: Option<Vec<sql_types::SqlType>>,
}

impl Expansion {
    pub(super) fn new(
        input: Vec<ScalarValue>,
        targets: &[Arc<PhysicalExpr>],
        params: &[ScalarValue],
        eval: EvalContext<'_>,
    ) -> Result<Self, Error> {
        let mut sets = Vec::new();
        for (slot, expr) in targets.iter().enumerate() {
            if expr.returns_set() {
                let rows = match expr.stream_json_rows(&input, params, eval, &mut |_| true)? {
                    Some(stream) => Rows::Json(Box::new(stream)),
                    None => Rows::Set(expr.evaluate_set_with_values(&input, params, eval)?),
                };
                // A function scan exposes each column separately. In a
                // target list each row occupies a single composite slot.
                let ty = expr.result_type().base_type();
                // Stored routines without a scan descriptor already return
                // one record value per row, including a typed NULL record.
                let packed = matches!(expr.kind(), physical_expr::PhysicalExprKind::SessionCall {
                    function: sql_types::postgres::routines::SessionFunction::Stored(_), fields, ..
                } if fields.is_empty());
                let fields = if packed {
                    None
                } else if ty.is_composite() {
                    Some(eval.functions.services.composite_types(ty.oid())?)
                } else {
                    ty.record_fields().filter(|fields| !fields.is_empty()).map(|fields| fields.iter().map(|(_, ty)| ty.clone()).collect())
                };
                sets.push(SetTarget { slot, rows, fields });
            }
        }
        Ok(Self { input, sets })
    }

    pub(super) fn advance(
        &mut self,
        targets: &[Arc<PhysicalExpr>],
        params: &[ScalarValue],
        eval: EvalContext<'_>,
    ) -> Result<Option<Vec<ScalarValue>>, Error> {
        let mut row = vec![ScalarValue::NULL; targets.len()];
        let mut produced = false;
        for SetTarget { slot, rows, fields } in &mut self.sets {
            let next = match rows {
                Rows::Set(rows) => rows.next().transpose()?,
                Rows::Json(rows) => rows.next_row(params, eval)?,
            };
            if let Some(mut item) = next {
                row[*slot] = if let Some(fields) = fields {
                    if fields.len() != item.len() { return Err(Error::InvalidRow); }
                    physical_expr::record::construct(item, fields)?
                } else {
                    if item.len() != 1 { return Err(Error::InvalidRow); }
                    item.pop().unwrap()
                };
                produced = true;
            }
        }
        // PostgreSQL evaluates scalar targets on every expansion attempt,
        // including the call that discovers that all sets are exhausted.
        for (slot, expr) in targets.iter().enumerate() {
            if !expr.returns_set() {
                row[slot] = expr.evaluate_with_values(&self.input, params, eval)?;
            }
        }
        Ok(produced.then_some(row))
    }
}
