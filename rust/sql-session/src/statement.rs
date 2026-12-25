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

#[cfg(test)]
mod tests {
    use super::*;
    use SettingScope::{Local, Session};

    fn application(state: &SessionState) -> String {
        state.begin_statement().setting("application_name").unwrap()
    }

    fn set(state: &mut SessionState, value: &str, scope: SettingScope, in_transaction: bool) {
        let attempt = state.begin_statement();
        attempt
            .stage_setting("application_name", value, scope)
            .unwrap();
        let changes = attempt.into_changes();
        state.publish(changes, in_transaction);
    }

    #[test]
    fn only_a_successful_attempt_can_publish_its_own_writes() {
        let mut state = SessionState::new(1);
        state.register_backend(13, "reader");
        let attempt = state.begin_statement();
        assert_eq!(attempt.client_id(), 13);
        assert_eq!(
            attempt.setting("APPLICATION_NAME").as_deref(),
            Some("reader")
        );
        assert_eq!(
            attempt.setting("search_path").as_deref(),
            Some("\"$user\", public")
        );
        assert_eq!(
            attempt.stage_setting("search_path", "", Session),
            Err(SessionError::UnknownSetting)
        );
        assert!(attempt.into_changes().is_empty());

        let failed = state.begin_statement();
        failed
            .stage_setting("application_name", "bad", Session)
            .unwrap();
        assert_eq!(failed.setting("application_name").as_deref(), Some("bad"));
        assert_eq!(application(&state), "reader");
        drop(failed);
        set(&mut state, "local", Local, false);
        assert_eq!(application(&state), "reader");
        set(&mut state, "client\n", Session, false);
        assert_eq!(application(&state), "client?");
        assert_eq!(application(&SessionState::new(2)), "");
    }

    #[test]
    fn rollback_and_release_track_path_and_application_in_the_same_scope() {
        for commit in [true, false] {
            let mut state = SessionState::new(1);
            state.register_backend(1, "reader");
            set(&mut state, "outer", Session, true);
            state.set_search_path(vec!["report".into()], Session, true);
            state.savepoint(b"s");
            state.set_search_path(vec!["other".into()], Local, true);
            set(&mut state, "inner", Local, true);
            state.savepoint(b"nested");
            assert_eq!(application(&state), "inner");
            assert_eq!(state.path_setting(), "other");
            state.rollback_to(b"s");
            assert_eq!(state.last_savepoint(), Some(&b"s"[..]));
            assert_eq!(application(&state), "outer");
            assert_eq!(state.path_setting(), "report");
            set(&mut state, "last", Local, true);
            state.release(b"s");
            assert_eq!(application(&state), "last");
            assert_eq!(state.last_savepoint(), None);
            state.finish(commit);
            assert_eq!(application(&state), if commit { "outer" } else { "reader" });
            assert_eq!(
                state.path_setting(),
                if commit {
                    "report"
                } else {
                    "\"$user\", public"
                }
            );
        }
    }
}
