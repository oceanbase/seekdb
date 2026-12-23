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

//! AFTER INSERT constraint triggers keep their execution identity until
//! SET CONSTRAINTS or commit. A restricted query may never leave work for
//! the outer transaction to run with a different security context.

use super::Session;
use crate::rows::{Access, AfterTrigger, DeferredChecks};

impl Session {
    pub(in crate::session) fn after_rows(
        &self,
        access: &Access<'_>,
        table: &catalog::Relation,
        event: catalog::TriggerEvent,
        rows: u64,
        pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        if rows == 0 {
            return Ok(());
        }
        for trigger in table.row_triggers(event).filter(|t| t.deferred) {
            let catalog::TriggerProgram::Perform { line, query } = &trigger.program else {
                return Err(catalog::Error::InvalidCatalog.into());
            };
            let action = AfterTrigger {
                relation: table.oid(),
                role: access.actor()?,
                function: trigger.function.clone(),
                query: query.clone(),
                line: *line,
                rows,
            };
            if self.deferred.immediate {
                self.fire_after_trigger(access, &action)?;
            } else {
                self.check_restricted("fire deferred trigger")?;
                pending.queue(action);
            }
        }
        Ok(())
    }

    fn fire_after_trigger(&self, access: &Access<'_>, action: &AfterTrigger) -> error::Result<()> {
        for _ in 0..action.rows {
            if let Err(error) = self.perform(access, &action.query) {
                let mut report = crate::diagnostic::into_diagnostic(error)?;
                let query = std::str::from_utf8(&action.query)?.trim();
                let frame = format!(
                    "SQL statement \"{query}\"\nPL/pgSQL function {}() line {} at PERFORM",
                    action.function, action.line
                );
                report.context = Some(match report.context {
                    Some(inner) => format!("{inner}\n{frame}"),
                    None => frame,
                });
                return Err(report.into());
            }
        }
        Ok(())
    }

    pub(in crate::session) fn validate_pending(
        &self,
        tx: &engine::Transaction,
        pending: &DeferredChecks,
    ) -> error::Result<()> {
        for action in pending.pending_triggers() {
            let outer = Access {
                owner: Some(tx),
                instance: &self.instance,
                path: self.search_path(),
                snapshot: self.instance.engine().snapshot(Some(tx))?,
                bindings: Default::default(),
                reads: None,
                settings: Some((self.config.as_ref(), &self.settings)),
            };
            let settings = self.routine_settings(&outer, action.role)?;
            let access = Access {
                path: catalog::SearchPath::new(settings.search_path(), settings.current_user()),
                settings: Some((self.config.as_ref(), &settings)),
                ..outer
            };
            self.fire_after_trigger(&access, action)?;
        }
        pending.validate(&self.instance, tx, self.search_path())
    }
}
