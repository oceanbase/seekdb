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
use super::{Access, AttemptSettings, Calls, ScalarValue};
use sql_types::postgres::routines::{RoutineCall, RoutineLanguage};

/// A routine can run from a SQL expression or directly from a DDL operation.
/// Keep access, the active attempt and any shareable services together.
pub(in crate::session) enum RoutineCaller<'a> {
    Statement(&'a Calls<'a>),
    Standalone(&'a Access<'a>, &'a AttemptSettings),
}

impl<'a> RoutineCaller<'a> {
    pub(in crate::session) fn parts(self) -> (&'a Access<'a>, &'a AttemptSettings, Option<&'a Calls<'a>>) {
        match self {
            Self::Statement(calls) => (calls.access, calls.attempt(), Some(calls)),
            Self::Standalone(access, settings) => (access, settings, None),
        }
    }
}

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
                RoutineCaller::Statement(self),
                call.oid,
                call.types,
                args,
                None,
                pending.as_deref_mut(),
            ),
        }
    }

    pub(super) fn invoke_routine_set(
        &self,
        call: RoutineCall,
        args: &[ScalarValue],
        set: sql_function::SetContext<'_>,
    ) -> error::Result<Vec<Vec<ScalarValue>>> {
        let mut pending = self.checks.map(|queue| queue.borrow_mut());
        let mut rows = Vec::new();
        if call.language == RoutineLanguage::Sql {
            self.session.call_sql_source(
                self.access,
                call.oid,
                call.types,
                args,
                Some((set, &mut rows)),
                pending.as_deref_mut(),
                self.attempt(),
            )?;
            return Ok(rows);
        }
        self.session.invoke_language(
            call.language,
            RoutineCaller::Statement(self),
            call.oid,
            call.types,
            args,
            Some(sql_spi::Set {
                fields: set.fields,
                receiver: &mut |row: sql_spi::Row| {
                    let limit = || sql_error::Diagnostic::error(sql_error::SqlState::OUT_OF_MEMORY, "query memory limit exceeded");
                    let bytes = row.iter().fold(
                        row.capacity().saturating_mul(std::mem::size_of::<ScalarValue>()),
                        |n, value| n.saturating_add(value.retained_payload_bytes()),
                    );
                    let extra = if rows.len() == rows.capacity() { rows.capacity().max(4) } else { 0 };
                    if !(set.reserve)(bytes.saturating_add(extra.saturating_mul(std::mem::size_of_val(&row)))) {
                        return Err(limit().into());
                    }
                    rows.try_reserve_exact(extra).map_err(|_| limit())?;
                    rows.push(row);
                    Ok(())
                },
            }),
            pending.as_deref_mut(),
        )?;
        Ok(rows)
    }
}
