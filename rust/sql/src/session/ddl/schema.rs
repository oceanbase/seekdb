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

use super::Session;
use sql_error::{Diagnostic, SqlState};
use variables::{Key, SessionSettings};

impl Session {
    // Schema elements resolve unqualified references in the new namespace
    // first. Scope both the role and the path to this command, even on error.
    pub(super) fn enter_schema(&mut self, name: &str, owner: Option<&str>) -> error::Result<SessionSettings> {
        // CREATE is checked as the invoker before AUTHORIZATION switches
        // the identity for the schema and its contained statements.
        let actor = catalog::Oid(self.execution_settings().current_role());
        self.read_access()?.resolver()?.require_database(actor, sql_types::postgres::acl::Privileges::CREATE)?;
        let mut scoped = self.settings.clone();
        if let Some(owner) = owner {
            let (role, superuser) = self.read_access()?.resolver()?.role_identity(owner)?;
            if !self.read_access()?.resolver()?.has_role_id(actor, role, "SET")? {
                return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                    format!(r#"must be able to SET ROLE "{owner}""#)).into());
            }
            scoped.set_identity(false, Some((role.0, owner.to_owned(), superuser)), false, false);
        }
        let name = if name.is_empty() { scoped.current_user() } else { name };
        let path = std::iter::once(name)
            .chain(scoped.search_path().iter().map(String::as_str))
            .map(|part| format!("\"{}\"", part.replace('"', "\"\"")))
            .collect::<Vec<_>>().join(", ");
        let value = scoped.parse(Key::SearchPath, &path)?;
        scoped.assign(Key::SearchPath, Some(value), false, false);
        Ok(std::mem::replace(&mut self.settings, scoped))
    }
}
