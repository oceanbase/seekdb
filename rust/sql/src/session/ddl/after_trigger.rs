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
use crate::rows::{AfterTrigger, DeferredChecks, TriggerCall};
use crate::session::AttemptSettings;

impl Session {
    pub(crate) fn defer_insert(
        &self,
        call: &TriggerCall<'_>,
        settings: &AttemptSettings,
        pending: &mut DeferredChecks,
    ) -> error::Result<bool> {
        if self.deferred.immediate {
            return Ok(false);
        }
        self.check_restricted("fire deferred trigger")?;
        let current = settings.snapshot();
        pending.queue(AfterTrigger {
            table: call.table.clone(),
            trigger: call.action.name.clone(),
            role: catalog::Oid(current.as_deref().unwrap_or(&self.settings).current_role()),
            new: call.new.ok_or_else(sql_error::invalid_row)?.to_vec(),
        });
        Ok(true)
    }

    pub(in crate::session) fn validate_pending(
        &self,
        tx: &engine::Transaction,
        pending: &DeferredChecks,
    ) -> error::Result<()> {
        // A trigger can enqueue more events. Finish the current batch before
        // firing those events, without recursing through the trigger chain.
        let mut next = self.fire_pending(tx, pending)?;
        while !next.pending_triggers().is_empty() {
            next = self.fire_pending(tx, &next)?;
        }
        next.validate(&self.instance, tx, self.search_path())
    }

    fn fire_pending(
        &self,
        tx: &engine::Transaction,
        pending: &DeferredChecks,
    ) -> error::Result<DeferredChecks> {
        let mut nested = DeferredChecks::default();
        for event in pending.pending_triggers() {
            let table = &event.table;
            let action = table.row_triggers(catalog::TriggerEvent::Insert)
                .find(|t| t.name == event.trigger).ok_or(catalog::Error::InvalidCatalog)?;
            let settings = AttemptSettings::default();
            let state = self.routine_settings(&self.environment(tx, &settings).access()?, event.role)?;
            settings.restore(Some(state.into()));
            self.run_trigger(tx, TriggerCall {
                transitions: None,
                table,
                event: catalog::TriggerEvent::Insert,
                action,
                old: None,
                new: Some(&event.new),
            }, &settings, &mut nested)?;
        }
        pending.validate(&self.instance, tx, self.search_path())?;
        Ok(nested)
    }
}
