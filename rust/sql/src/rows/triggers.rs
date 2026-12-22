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

use super::{transitions::TransitionRows, DeferredChecks};
use catalog::{Relation, StatementTrigger, TriggerEvent};
use std::borrow::Cow;
use values::ScalarValue;

pub(crate) struct TriggerCall<'a> {
    pub transitions: Option<&'a TransitionRows>,
    pub table: &'a Relation,
    pub event: TriggerEvent,
    pub action: &'a StatementTrigger,
    pub old: Option<&'a [ScalarValue]>,
    pub new: Option<&'a [ScalarValue]>,
}

struct AfterRow {
    table: Relation,
    event: TriggerEvent,
    old: Option<Vec<ScalarValue>>,
    new: Option<Vec<ScalarValue>>,
}

pub(crate) struct Triggers<'a> {
    session: &'a crate::Session,
    tx: &'a engine::Transaction,
    pending: DeferredChecks,
    after: Vec<AfterRow>,
    pub transitions: TransitionRows,
}

impl<'a> Triggers<'a> {
    pub fn new(session: &'a crate::Session, tx: &'a engine::Transaction) -> Self {
        Self {
            session,
            tx,
            pending: Default::default(),
            after: Vec::new(),
            transitions: Default::default(),
        }
    }

    pub fn nested(&self) -> Self {
        Self::new(self.session, self.tx)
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
            let Some(result) = self.session.run_trigger(self.tx, call, &mut self.pending)? else {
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
        self.transitions.capture(table, old, new)?;
        if table.row_triggers(event).any(|t| !t.before()) {
            self.after.push(AfterRow {
                table: table.clone(),
                event,
                old: old.map(<[_]>::to_vec),
                new: new.map(<[_]>::to_vec),
            });
        }
        Ok(())
    }

    pub fn finish_rows(&mut self, pending: &mut DeferredChecks) -> error::Result<()> {
        pending.append(std::mem::take(&mut self.pending));
        for row in self.after.drain(..) {
            for action in row.table.row_triggers(row.event).filter(|t| !t.before()) {
                let call = TriggerCall {
                    transitions: Some(&self.transitions),
                    table: &row.table,
                    event: row.event,
                    action,
                    old: row.old.as_deref(),
                    new: row.new.as_deref(),
                };
                self.session.run_trigger(self.tx, call, pending)?;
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
