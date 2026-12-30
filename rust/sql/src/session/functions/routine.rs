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

//! Language dispatch lives here. Expression evaluation only knows the bound
//! routine signature and whether the destination accepts a set.
use super::{Calls, ScalarValue};
use sql_types::postgres::routines::{RoutineCall, RoutineLanguage};

impl Calls<'_> {
    pub(super) fn invoke_routine(
        &self,
        call: RoutineCall,
        args: &[ScalarValue],
    ) -> error::Result<ScalarValue> {
        let mut pending = self.checks.map(|queue| queue.borrow_mut());
        match call.language {
            RoutineLanguage::Sql => self.session.call_sql_source(
                self.access,
                call.oid,
                call.types,
                args,
                None,
                pending.as_deref_mut(),
                self.attempt(),
            ),
            language => self.session.invoke_language(
                language,
                self.access,
                call.oid,
                call.types,
                args,
                None,
                pending.as_deref_mut(),
                self.attempt(),
            ),
        }
    }

    pub(super) fn invoke_routine_set(
        &self,
        call: RoutineCall,
        args: &[ScalarValue],
        set: sql_function::SetContext<'_>,
        result: &sql_types::SqlType,
    ) -> error::Result<Vec<Vec<ScalarValue>>> {
        let mut pending = self.checks.map(|queue| queue.borrow_mut());
        let mut rows = Vec::new();
        if call.language == RoutineLanguage::Sql {
            let scan = !set.fields.is_empty();
            self.session.call_sql_source(
                self.access,
                call.oid,
                call.types,
                args,
                Some((set, &mut rows)),
                pending.as_deref_mut(),
                self.attempt(),
            )?;
            if scan {
                for (index, (_, ty)) in result
                    .record_fields()
                    .unwrap_or_default()
                    .iter()
                    .enumerate()
                {
                    if ty.numeric_spec().is_none() {
                        continue;
                    }
                    let input =
                        physical_expr::PhysicalExpr::input(physical_expr::InputSlot(index), ty.oid().sql_type());
                    let kind = physical_expr::PhysicalExprKind::assignment(
                        input,
                        ty,
                        values::OverflowPolicy::Error,
                    )
                    .ok_or_else(sql_error::unsupported)?;
                    let assign = physical_expr::PhysicalExpr::try_new(kind, ty.clone())?;
                    self.evaluate(|eval| {
                        for row in &mut rows {
                            let value = physical_expr::ColumnEvaluation::values(row, &[], eval).value(&assign)?;
                            row[index] = value;
                        }
                        Ok(())
                    })?;
                }
            }
            return Ok(rows);
        }
        self.session.invoke_language(
            call.language,
            self.access,
            call.oid,
            call.types,
            args,
            Some((
                sql_spi::Set {
                    fields: set.fields,
                    reserve: set.reserve,
                },
                &mut rows,
            )),
            pending.as_deref_mut(),
            self.attempt(),
        )?;
        Ok(rows)
    }
}
