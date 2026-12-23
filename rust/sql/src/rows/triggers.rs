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

use super::{
    transitions::{AfterImage, Image, TransitionRows},
    DeferredChecks,
};
use catalog::{Relation, StatementTrigger, TriggerEvent};
use std::borrow::Cow;
use values::ScalarValue;

pub(crate) struct TriggerCall<'a> {
    pub transitions: Option<&'a TransitionRows<'a>>,
    pub table: &'a Relation,
    pub event: TriggerEvent,
    pub action: &'a StatementTrigger,
    pub old: Option<&'a [ScalarValue]>,
    pub new: Option<&'a [ScalarValue]>,
}

struct AfterRow {
    table: Relation,
    event: TriggerEvent,
    old: Option<AfterImage>,
    new: Option<AfterImage>,
}

pub(crate) struct Triggers<'a> {
    session: &'a crate::Session,
    tx: &'a engine::Transaction,
    pub settings: &'a crate::session::AttemptSettings,
    pending: DeferredChecks,
    budget: &'a executor::MemoryBudget,
    reserved: executor::Reservation<'a>,
    after: Vec<AfterRow>,
    pub transitions: TransitionRows<'a>,
}

impl<'a> Triggers<'a> {
    pub fn new(
        session: &'a crate::Session,
        tx: &'a engine::Transaction,
        budget: &'a executor::MemoryBudget,
        settings: &'a crate::session::AttemptSettings,
    ) -> Self {
        Self {
            session,
            tx,
            settings,
            pending: Default::default(),
            budget,
            reserved: budget.reserve(),
            after: Vec::new(),
            transitions: TransitionRows::new(budget),
        }
    }

    pub fn nested(&self) -> Self {
        Self::new(self.session, self.tx, self.budget, self.settings)
    }

    pub fn before<'r>(
        &mut self,
        root: &Relation,
        table: &Relation,
        event: TriggerEvent,
        old: Option<&[ScalarValue]>,
        row: &'r [ScalarValue],
    ) -> error::Result<Option<Cow<'r, [ScalarValue]>>> {
        let mut tuple = Cow::Borrowed(row);
        let delete = matches!(event, TriggerEvent::Delete);
        for action in table.row_triggers(event).filter(|t| t.before()) {
            let call = TriggerCall {
                transitions: None,
                table,
                event,
                action,
                old,
                new: (!delete).then_some(&tuple),
            };
            let Some(result) = self.session.run_trigger(self.tx, call, self.settings, &mut self.pending)? else {
                return Ok(None);
            };
            if matches!(event, TriggerEvent::Insert)
                && action.inherited
                && !belongs_to(root, table, &result)?
            {
                let mut report = sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    "moving row to another partition during a BEFORE FOR EACH ROW trigger is not supported");
                report.detail = Some(format!(
                    r#"Before executing trigger "{}", the row was to be in partition "{}.{}"."#,
                    action.name, table.schema_name, table.name
                ));
                return Err(report.into());
            }
            if !delete {
                tuple = Cow::Owned(result);
            }
        }
        Ok(Some(tuple))
    }

    pub fn capture(
        &mut self,
        table: &Relation,
        event: TriggerEvent,
        old: Option<&[ScalarValue]>,
        new: Option<&[ScalarValue]>,
    ) -> error::Result<()> {
        let after = table.row_triggers(event).any(|t| !t.before());
        let old = self.transitions.capture(
            table,
            Image::Old,
            old,
            after.then_some(&mut self.reserved),
        )?;
        let new = self.transitions.capture(
            table,
            Image::New,
            new,
            after.then_some(&mut self.reserved),
        )?;
        if after {
            self.reserved.reserve_slot(&mut self.after)?;
            self.after.push(AfterRow {
                table: table.clone(),
                event,
                old,
                new,
            });
        }
        Ok(())
    }

    pub fn finish_rows(&mut self, pending: &mut DeferredChecks) -> error::Result<()> {
        pending.append(std::mem::take(&mut self.pending));
        let _reserved = std::mem::replace(&mut self.reserved, self.budget.reserve());
        for row in std::mem::take(&mut self.after) {
            let old = self.transitions.resolve(&row.table, Image::Old, &row.old)?;
            let new = self.transitions.resolve(&row.table, Image::New, &row.new)?;
            for action in row.table.row_triggers(row.event).filter(|t| !t.before()) {
                let call = TriggerCall {
                    transitions: Some(&self.transitions),
                    table: &row.table,
                    event: row.event,
                    action,
                    old: old.as_deref(),
                    new: new.as_deref(),
                };
                if action.deferred && self.session.defer_insert(&call, self.settings, pending)? {
                    continue;
                }
                self.session.run_trigger(self.tx, call, self.settings, pending)?;
            }
        }
        Ok(())
    }
}

pub(super) fn belongs_to(
    root: &Relation,
    leaf: &Relation,
    row: &[ScalarValue],
) -> error::Result<bool> {
    match root.route(&leaf.parent_values(row)?) {
        Ok(target) => Ok(target.oid() == leaf.oid()),
        Err(error)
            if matches!(
                error.downcast_ref(),
                Some(catalog::Error::PartitionViolation | catalog::Error::NoPartition { .. })
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}
