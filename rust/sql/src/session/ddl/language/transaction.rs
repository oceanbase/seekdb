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

use super::{DeferredChecks, Diagnostic, Invocation, Notices, Session, SqlState};
use std::cell::{Cell, RefCell};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct Transactions {
    pub(super) current: RefCell<Option<Arc<engine::Transaction>>>,
    pub(super) atomic: Cell<bool>,
    keep: RefCell<Option<Vec<catalog::Oid>>>,
    committed_settings: RefCell<Option<Box<variables::SessionSettings>>>,
    ended: Cell<bool>,
}

impl Session {
    pub(in crate::session::ddl) fn run_top_level_block(
        &mut self,
        language: Option<&[u8]>,
        source: &[u8],
        notices: &mut Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
    ) -> error::Result<()> {
        let state = Transactions::default();
        let mut checks = DeferredChecks::default();
        let attempt = super::functions::AttemptSettings::default();
        let result = {
            let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
            let notice = |message| self.function_notice(message);
            let ddl = self.ddl_context(tx)?.with_notice(&notice);
            self.run_inline_body(
                &ddl,
                (language, source),
                notices,
                &attempt,
                &mut checks,
                Some(&state),
            )
        };
        if state.ended.get() {
            self.active = None;
        } else if let Some(tx) = state.current.into_inner() {
            self.active = Some(Arc::try_unwrap(tx).map_err(|_| sql_error::invalid_row())?);
        }
        if let Some(keep) = state.keep.into_inner() {
            self.delete_rows = keep;
        }
        if let Some(committed) = state.committed_settings.into_inner() {
            self.publish_settings(Some(committed))?;
        }
        *settings = attempt.into_inner();
        self.deferred
            .finish_command(checks, &self.activity.constraints);
        result
    }
}

impl Invocation<'_, '_> {
    pub(super) fn finish_transaction(&self, commit: bool, chain: bool) -> error::Result<()> {
        let invalid =
            |message| Diagnostic::error(SqlState::INVALID_TRANSACTION_TERMINATION, message);
        let state = self
            .transactions
            .ok_or_else(|| invalid("invalid transaction termination"))?;
        if state.atomic.get() {
            return Err(invalid(if commit {
                "cannot commit while a subtransaction is active"
            } else {
                "cannot roll back while a subtransaction is active"
            })
            .into());
        }
        let env = self.environment();
        let old = env.transaction();
        let session = self.session;
        let engine = session.instance.engine();
        let mut checks = self.pending.borrow_mut();
        let pending = checks.as_deref_mut().ok_or_else(sql_error::invalid_row)?;
        session
            .portals
            .hold_pinned(session, old, pending, self.run)?;
        if commit {
            let names = session.activity.cursors.borrow().holdable_names();
            for name in names {
                if session.activity.cursors.borrow().cursor_id(&name).is_none() {
                    continue;
                }
                let cursor_checks = RefCell::default();
                if let Some(settings) = session.start_cursor(
                    &name,
                    &env.access()?,
                    self.run.control,
                    Some(&cursor_checks),
                )? {
                    self.run.settings.replace(Some(settings));
                }
                session.detach_cursor(&name)?;
                pending.finish_command(cursor_checks.into_inner(), &session.activity.constraints);
            }
            let actions =
                pending.validate(session, &session.instance, old, session.search_path())?;
            let keep = session.apply_on_commit_to(
                old,
                &actions,
                state
                    .keep
                    .borrow()
                    .as_deref()
                    .unwrap_or(&session.delete_rows),
            )?;
            session.commit_transaction(old, env.settings())?;
            if let Some(settings) = self.run.settings.borrow_mut().as_mut() {
                settings.finish(true);
            }
            state.keep.replace(Some(keep));
            state
                .committed_settings
                .replace(self.run.settings.borrow().clone());
        } else {
            engine.abort(old)?;
            self.run
                .settings
                .replace(state.committed_settings.borrow().clone());
        }
        state.ended.set(true);
        *pending = DeferredChecks::default();
        session.activity.constraints.reset();
        session.routine_records.borrow_mut().finish(commit);
        session
            .activity
            .cursors
            .borrow_mut()
            .end_transaction(commit);
        let (isolation, read_only) = if chain {
            (old.isolation(), old.top_level_read_only())
        } else {
            (session.next_isolation(), session.read_only())
        };
        let tx = session.start_transaction(isolation, read_only, false)?;
        state.current.replace(Some(Arc::new(tx)));
        state.ended.set(false);
        Ok(())
    }
}
