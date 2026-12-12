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

use super::{QueryError, Reply, Session, VariableValue};

fn role_name(name: &[u8]) -> Result<&str, QueryError> {
    let name = std::str::from_utf8(name).map_err(|_| QueryError::Syntax)?;
    if name.is_empty() || name.contains('\0') {
        return Err(QueryError::Syntax);
    }
    Ok(name)
}

impl Session {
    fn save_control(&mut self) {
        if self.active.is_some() && self.control_before.is_none() {
            self.control_before = Some((self.current_role.clone(), self.message_level));
        }
    }

    pub(super) fn set_message_level(&mut self, value: VariableValue<'_>) -> Result<(), QueryError> {
        const LEVELS: [&str; 9] = [
            "debug5", "debug4", "debug3", "debug2", "debug1", "log", "notice", "warning", "error",
        ];
        let level = match value {
            VariableValue::Default => "notice",
            VariableValue::Text(value) => LEVELS
                .into_iter()
                .find(|level| value.eq_ignore_ascii_case(level.as_bytes()))
                .ok_or_else(|| {
                    QueryError::semantic("22023", "invalid value for parameter \"client_min_messages\"")
                })?,
            _ => return Err(QueryError::Unsupported),
        };
        self.save_control();
        self.message_level = level;
        Ok(())
    }

    pub(super) fn change_role(
        &mut self,
        name: &[u8],
        create: Option<bool>,
        conditional: bool,
    ) -> Result<Reply, QueryError> {
        let name = role_name(name)?;
        if name.eq_ignore_ascii_case("root") || name.eq_ignore_ascii_case("none") {
            return Err(QueryError::semantic(
                "42939",
                format!("role name {name:?} is reserved"),
            ));
        }
        self.check_ddl_access()?;
        let changed = self
            .instance
            .change_role(self.active.as_ref(), name, create)
            .map_err(QueryError::storage)?;
        if !changed {
            let (code, reason) = if create.is_some() {
                ("42710", "already exists")
            } else {
                ("42704", "does not exist")
            };
            let message = format!("role {name:?} {reason}");
            if !conditional {
                return Err(QueryError::semantic(code, message));
            }
            self.notices.push(format!("{message}, skipping"));
        }
        Ok(Reply::Command(
            if create.is_some() {
                "CREATE ROLE"
            } else {
                "DROP ROLE"
            },
            None,
        ))
    }

    pub(super) fn assume_role(&mut self, name: Option<&[u8]>) -> Result<Reply, QueryError> {
        let name = name.map(role_name).transpose()?;
        if let Some(name) = name {
            let snapshot = self
                .instance
                .engine()
                .snapshot(self.active.as_ref())
                .map_err(QueryError::Transaction)?;
            if self
                .instance
                .role_login(&snapshot, name)
                .map_err(QueryError::storage)?
                .is_none()
            {
                return Err(QueryError::semantic(
                    "22023",
                    format!("role {name:?} does not exist"),
                ));
            }
        }
        self.save_control();
        self.current_role = name.map(str::to_owned);
        Ok(Reply::Command("SET", None))
    }
}
