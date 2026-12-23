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

//! SECURITY_RESTRICTED_OPERATION is inherited by nested SQL functions.
//! Keep the restriction separate from the effective role: it also applies
//! to a superuser refreshing a view owned by that same superuser.

use super::Session;
use crate::DdlStatement;
use sql_error::{Diagnostic, SqlState};

struct Restore<'a>(&'a std::cell::Cell<bool>, bool);

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

impl Session {
    pub(super) fn restricted_operation<T>(&self, run: impl FnOnce() -> T) -> T {
        let flag = &self.security_restricted;
        let _restore = Restore(flag, flag.replace(true));
        run()
    }

    pub(in crate::session) fn check_restricted(&self, operation: &str) -> error::Result<()> {
        if self.security_restricted.get() {
            return Err(Diagnostic::error(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("cannot {operation} within security-restricted operation"),
            )
            .into());
        }
        Ok(())
    }

    pub(super) fn check_type_namespace(&self, command: &DdlStatement<'_>) -> error::Result<()> {
        let in_temp = |schema: Option<&[u8]>| schema == Some(b"pg_temp");
        let temporary = match command {
            DdlStatement::CreateDomain(name, ..) | DdlStatement::CreateEnum(name, ..) => {
                in_temp(name.schema)
            }
            DdlStatement::CreateRange(name, options) => {
                in_temp(name.schema)
                    || options.iter().any(|option| {
                        matches!(option.range_option(), Some(parser::RangeOption::Multirange(name))
                    if in_temp(name.schema.map(parser::Node::as_text)))
                    })
            }
            _ => false,
        };
        if temporary {
            self.check_restricted("create a type in a temporary schema")?;
        }
        Ok(())
    }
}
