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

//! Statement services for scalar expressions. Reuse the locked counter
//! across rows, and preserve engine errors through the scalar callback.
use crate::{rows::Access, RelationNames};
use sql_types::postgres::Oid;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};
use values::ScalarValue;

impl Access<'_> {
    pub(crate) fn evaluate<T>(
        &self,
        timestamp: i64,
        sequences: &RefCell<catalog::SequenceSession>,
        run: impl FnOnce(&RelationNames<'_>, scalar::EvalContext<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let names = RelationNames::new(self);
        let counters = RefCell::new(BTreeMap::new());
        let failure = Cell::new(None);
        let next = |oid: Oid| -> error::Result<i64> {
            let tx = self.owner.ok_or_else(sql_error::invalid_row)?;
            let mut counters = counters.borrow_mut();
            let counter = match counters.entry(oid) {
                std::collections::btree_map::Entry::Occupied(counter) => counter.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let role = match self.settings {
                        Some((_, settings)) => Oid(settings.current_role()),
                        None => self.resolver()?.current_role()?,
                    };
                    entry.insert(self.instance.catalog()?.sequence(
                        &self.instance.engine().catalog_transaction(tx), oid, role, catalog::SequenceAccess::Next,
                    )?)
                }
            };
            if tx.is_read_only() && !counter.is_temporary() {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::READ_ONLY_SQL_TRANSACTION,
                    "cannot execute nextval() in a read-only transaction").into());
            }
            Ok(sequences.borrow_mut().next(counter, &self.instance.engine().catalog_transaction(tx))?)
        };
        let report = |error| {
            failure.set(Some(error));
            scalar::Error::InvalidRow
        };
        let next_value = |oid| next(oid).map_err(report);
        let serial_sequence = |name: &str, column: &str| {
            let lookup = || -> error::Result<ScalarValue> {
                let (schema, table) =
                    parser::postgres_object_name(name).ok_or_else(sql_error::syntax)?;
                let name = catalog::TableName {
                    schema: schema.as_deref().unwrap_or_default(),
                    table: &table,
                };
                let sequence = self.resolver()?.owned_sequence(name, column)?;
                Ok(sequence.map_or(ScalarValue::NULL, crate::system_view::text))
            };
            lookup().map_err(report)
        };
        let relation_reference = |value: &ScalarValue| names.convert(value);
        let definition = |key: &ScalarValue, pretty| crate::system_view::definition(self, key, pretty);
        let context = scalar::EvalContext {
            next_value: Some(&next_value),
            serial_sequence: Some(&serial_sequence),
            relation_reference: Some(&relation_reference),
            view_definition: Some(&definition),
            statement_timestamp: Some(timestamp),
            ..Default::default()
        };
        let result = run(&names, context);
        match failure.take() {
            Some(error) => Err(error),
            None => result,
        }
    }
}
