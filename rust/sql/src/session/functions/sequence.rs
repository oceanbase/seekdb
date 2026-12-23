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

use super::{oid_arg, Calls, Diagnostic, ScalarValue, SessionFunction, SqlState};
use sql_types::postgres::Oid;

impl Calls<'_> {
    pub(super) fn sequence_record(
        &self, function: SessionFunction, id: &ScalarValue,
    ) -> error::Result<Vec<ScalarValue>> {
        let role = Oid(self.session.settings.current_role());
        let oid = oid_arg(id)?;
        if function == SessionFunction::SequenceParameters {
            return Ok(self.access.resolver()?.sequence_parameters(oid, role)?);
        }
        let tx = self.access.owner.ok_or(scalar::Error::MissingInput)?;
        let edit = self.access.instance.engine().catalog_transaction(tx);
        Ok(self.access.instance.catalog()?.sequence_data(&edit, oid, role, self.access.path)?)
    }

    pub(super) fn sequence_function(
        &self,
        function: SessionFunction,
        arguments: &[ScalarValue],
    ) -> error::Result<ScalarValue> {
        use SessionFunction::*;
        match (function, arguments) {
            (SequenceParameters | SequenceData, [id]) => {
                let types = function
                    .output_fields()
                    .iter()
                    .map(|(_, ty)| ty.sql_type())
                    .collect::<Vec<_>>();
                Ok(scalar::record::construct(
                    self.sequence_record(function, id)?,
                    &types,
                )?)
            }
            (SequenceLastValue, [id]) => {
                let tx = self.access.owner.ok_or(scalar::Error::MissingInput)?;
                let edit = self.access.instance.engine().catalog_transaction(tx);
                let role = Oid(self.session.settings.current_role());
                let value =
                    self.access
                        .resolver()?
                        .sequence_last_value(oid_arg(id)?, role, &edit)?;
                Ok(value.map_or(ScalarValue::NULL, ScalarValue::bigint))
            }
            (SetValue, [id, value, flags @ ..]) => {
                let oid = oid_arg(id)?;
                let tx = self.access.owner.ok_or(scalar::Error::MissingInput)?;
                let edit = self.access.instance.engine().catalog_transaction(tx);
                let sequence = self.access.instance.catalog()?.sequence(
                    &edit,
                    oid,
                    catalog::Oid(self.session.settings.current_role()),
                    catalog::SequenceAccess::Set,
                )?;
                if tx.is_read_only() && !sequence.is_temporary() {
                    return Err(Diagnostic::error(
                        SqlState::READ_ONLY_SQL_TRANSACTION,
                        "cannot execute setval() in a read-only transaction",
                    )
                    .into());
                }
                if self.session.in_parallel() {
                    return Err(crate::diagnostic::parallel_write("setval()"));
                }
                let value = value
                    .as_i64()
                    .map_err(scalar::Error::from)?
                    .ok_or_else(sql_error::invalid_row)?;
                let called = match flags {
                    [] => true,
                    [flag] => flag.as_i64().map_err(scalar::Error::from)? == Some(1),
                    _ => return Err(sql_error::invalid_row()),
                };
                self.session
                    .sequences
                    .borrow_mut()
                    .set(&sequence, &edit, value, called)?;
                Ok(ScalarValue::bigint(value))
            }
            (CurrentValue, [id]) => {
                let oid = oid_arg(id)?;
                let tx = self.access.owner.ok_or(scalar::Error::MissingInput)?;
                let sequence = self.access.instance.catalog()?.sequence(
                    &self.access.instance.engine().catalog_transaction(tx),
                    oid,
                    catalog::Oid(self.session.settings.current_role()),
                    catalog::SequenceAccess::Current,
                )?;
                let current = self
                    .session
                    .sequences
                    .borrow()
                    .current(oid)
                    .ok_or_else(|| {
                        Diagnostic::error(
                            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                            format!(
                                r#"currval of sequence "{}" is not yet defined in this session"#,
                                sequence.name()
                            ),
                        )
                    })?;
                Ok(ScalarValue::bigint(current))
            }
            (LastValue, []) => {
                let cache = self.session.sequences.borrow();
                if let Some(oid) = cache.last() {
                    if self.access.resolver()?.relation_label(oid)?.is_some() {
                        let tx = self.access.owner.ok_or(scalar::Error::MissingInput)?;
                        self.access.instance.catalog()?.sequence(
                            &self.access.instance.engine().catalog_transaction(tx),
                            oid,
                            catalog::Oid(self.session.settings.current_role()),
                            catalog::SequenceAccess::Current,
                        )?;
                        return Ok(ScalarValue::bigint(
                            cache.current(oid).ok_or_else(sql_error::invalid_row)?,
                        ));
                    }
                }
                Err(Diagnostic::error(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    "lastval is not yet defined in this session",
                )
                .into())
            }
            _ => Err(sql_error::invalid_row()),
        }
    }
}
