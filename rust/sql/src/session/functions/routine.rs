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

impl crate::session::Session {
    pub(crate) fn unresolved_routine_argument(
        call: RoutineCall,
        name: &str,
        ty: sql_types::Oid,
    ) -> error::Error {
        match call.language {
            RoutineLanguage::PlPgSql => Self::unresolved_block_argument(name, ty),
            RoutineLanguage::Sql => sql_error::unsupported(),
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
                args,
                pending.as_deref_mut(),
                self.attempt(),
            ),
            RoutineLanguage::PlPgSql => self.session.call_block(
                self.access,
                call.oid,
                call.types,
                args,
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
    ) -> error::Result<Vec<Vec<ScalarValue>>> {
        let mut pending = self.checks.map(|queue| queue.borrow_mut());
        match call.language {
            RoutineLanguage::PlPgSql => self.session.block_rows(
                self.access,
                call.oid,
                call.types,
                args,
                set,
                pending.as_deref_mut(),
                self.attempt(),
            ),
            RoutineLanguage::Sql => Err(sql_error::unsupported()),
        }
    }
}
