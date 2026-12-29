// Copyright (c) 2025 OceanBase.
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

use super::{missing, ObjectNames, Portals, Reply, Session, State};
use crate::{PreparedStatement, SelectColumn};
use sql_error::{Diagnostic, SqlState};
use std::sync::Arc;
use values::ScalarValue;

#[derive(Clone)]
pub struct PortalDescription {
    pub statement: Option<Arc<PreparedStatement>>,
    pub formats: Vec<i16>,
}

impl PortalDescription {
    pub fn columns(&self) -> &[SelectColumn] {
        self.statement.as_ref().map_or(&[], |s| &s.metadata.columns)
    }
}

impl Portals {
    pub(in crate::session) fn fail_since(&mut self, mark: u64) {
        self.entries.retain(|_, portal| {
            if portal.serial <= mark {
                return true;
            }
            portal.state = State::Failed;
            portal.wire.is_some()
        });
    }

    pub(in crate::session) fn abort_transaction(&mut self) -> Self {
        let entries = self.entries.extract_if(.., |_, portal| {
            if portal.wire.is_none() {
                return false;
            }
            portal.state = State::Failed;
            true
        }).collect();
        Self { entries, serial: self.serial }
    }

    pub(in crate::session) fn restore_failed(&mut self, failed: Self) {
        self.entries.extend(failed.entries);
    }
}

impl Session {
    pub fn bind_portal(
        &mut self,
        name: &str,
        statement: Option<Arc<PreparedStatement>>,
        mut parameters: Vec<ScalarValue>,
        formats: Vec<i16>,
    ) -> error::Result<()> {
        self.portals.available(name)?;
        if name.is_empty() {
            self.close_portal(name)?;
        }
        let sql = statement.as_ref().map_or(&[][..], |stmt| stmt.sql.as_bytes());
        if let Some(stmt) = &statement {
            let types = stmt.metadata.binding_parameters();
            if crate::relation_names::has_names(types, &parameters) {
                let access = self.read_access()?;
                parameters = crate::relation_names::bind(&access, types, &parameters)?.into_owned();
            }
        }
        let portals = self.activity.cursors.get_mut();
        portals.begin(name, sql)?;
        let portal = portals.entries.get_mut(name).ok_or_else(|| missing(name))?;
        portal.wire = Some(PortalDescription { statement, formats });
        portal.state = State::Bound(parameters);
        Ok(())
    }

    pub fn close_portal(&mut self, name: &str) -> error::Result<()> {
        let portals = self.activity.cursors.get_mut();
        if portals.contains(name) {
            portals.close(name)?;
        } else if self.portals.contains(name) {
            self.portals.close(name, false)?;
        }
        Ok(())
    }

    pub(in crate::session) fn clear_bound_portals(&mut self) {
        self.activity.cursors.get_mut().entries.retain(|_, portal| portal.wire.is_none());
    }

    pub fn portal_description(&self, name: &str) -> error::Result<PortalDescription> {
        self.activity.cursors.borrow().entries.get(name)
            .and_then(|portal| portal.wire.clone()).ok_or_else(|| missing(name))
    }

    pub fn execute_portal(
        &mut self, name: &str, limit: usize, failed: bool,
        emit: impl FnMut(&[SelectColumn], Vec<Vec<ScalarValue>>, ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<Option<Reply>> {
        let description = self.portal_description(name)?;
        let Some(statement) = description.statement else { return Ok(Some(Reply::Empty)) };
        if failed {
            self.check_transaction_exit(statement.sql.as_bytes(), false)?;
        }
        let portal = self.activity.cursors.get_mut().entries.get_mut(name).ok_or_else(|| missing(name))?;
        let State::Bound(values) = &mut portal.state else {
            return Err(Diagnostic::error(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!(r#"portal "{name}" cannot be run"#)).into());
        };
        if limit > 0 && !statement.metadata.columns.is_empty() {
            return Err(sql_error::unsupported());
        }
        let values = std::mem::take(values);
        let serial = portal.serial;
        portal.state = State::Running;
        let result = self.query(statement.sql.as_bytes(), Some((&statement.metadata, &values)), failed, emit);
        if let Some(portal) = self.activity.cursors.get_mut().entries.get_mut(name) {
            if portal.serial == serial && matches!(portal.state, State::Running) {
                portal.state = if result.is_ok() { State::Done } else { State::Failed };
            }
        }
        result.map(Some)
    }
}
