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

use crate::{environment::SessionEnvironment, SessionState, SettingScope};
use std::cell::RefCell;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionError {
    UnknownSetting,
}

/// Owned changes, detached from both the engine snapshot and the connection.
pub struct SessionChanges(pub(crate) Option<SessionEnvironment>);

impl SessionChanges {
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }
}

/// One execution attempt. Dropping it discards any unpublished changes.
pub struct StatementSession<'state> {
    state: &'state SessionState,
    changes: RefCell<Option<SessionEnvironment>>,
}

impl<'state> StatementSession<'state> {
    pub(crate) fn new(state: &'state SessionState) -> Self {
        Self {
            state,
            changes: RefCell::new(None),
        }
    }

    pub fn random(&self) -> std::sync::MutexGuard<'_, crate::RandomStream> {
        self.state
            .random
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn client_id(&self) -> u32 {
        self.state.client_id()
    }

    pub fn setting(&self, name: &str) -> Option<String> {
        self.changes
            .borrow()
            .as_ref()
            .unwrap_or(&self.state.environment)
            .setting(name)
    }

    pub fn stage_setting(
        &self,
        name: &str,
        value: &str,
        scope: SettingScope,
    ) -> Result<(), SessionError> {
        if !name.eq_ignore_ascii_case("application_name") {
            return Err(SessionError::UnknownSetting);
        }
        self.changes
            .borrow_mut()
            .get_or_insert_with(|| self.state.environment.clone())
            .set_application(value, scope);
        Ok(())
    }

    pub fn into_changes(self) -> SessionChanges {
        SessionChanges(self.changes.into_inner())
    }
}
