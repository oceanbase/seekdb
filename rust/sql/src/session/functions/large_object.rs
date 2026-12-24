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

use super::{Calls, Key, ScalarValue, SessionFunction, oid_arg};
use catalog::Oid;
use sql_error::{Diagnostic, SqlState};

struct Descriptor {
    oid: Oid,
    writable: bool,
    offset: i64,
}

#[derive(Default)]
pub(in crate::session) struct Descriptors {
    transaction: Option<u64>,
    entries: Vec<Option<Descriptor>>,
}

fn number(arg: &ScalarValue) -> error::Result<i64> {
    arg.as_i64()
        .map_err(executor::expression::Error::from)?
        .ok_or_else(sql_error::invalid_row)
}

fn bytes(arg: &ScalarValue) -> error::Result<&[u8]> {
    arg.as_bytes()
        .map_err(executor::expression::Error::from)?
        .ok_or_else(sql_error::invalid_row)
}

impl Descriptors {
    fn open(&mut self, oid: Oid, writable: bool) -> ScalarValue {
        let slot = self
            .entries
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.entries.len());
        let entry = Some(Descriptor {
            oid,
            writable,
            offset: 0,
        });
        if slot == self.entries.len() {
            self.entries.push(entry);
        } else {
            self.entries[slot] = entry;
        }
        ScalarValue::bigint(slot as i64)
    }

    fn get(&mut self, id: i64, write: bool) -> error::Result<&mut Descriptor> {
        let entry = self
            .entries
            .get_mut(id as usize)
            .and_then(Option::as_mut)
            .ok_or_else(|| {
                Diagnostic::error(
                    SqlState::UNDEFINED_OBJECT,
                    format!("invalid large-object descriptor: {id}"),
                )
            })?;
        if write && !entry.writable {
            return Err(Diagnostic::error(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("large object descriptor {id} was not opened for writing"),
            )
            .into());
        }
        Ok(entry)
    }
}

impl Calls<'_> {
    pub(super) fn large_object_function(
        &self,
        function: SessionFunction,
        args: &[ScalarValue],
    ) -> error::Result<ScalarValue> {
        use SessionFunction::*;
        let tx = self.access.owner.ok_or(executor::expression::Error::MissingInput)?;
        let engine = self.access.instance.engine();
        let storage = engine.catalog_transaction(tx);
        let database = self.access.instance.catalog()?;
        if matches!(function, LoCreate | LoUnlink) {
            database.pin_roles(&storage)?;
        }
        let snapshot = engine.catalog_snapshot(tx)?;
        let catalog = database.edit(&storage, &snapshot).as_role(self.access.actor()?)?;
        let settings = self.access.settings.map_or(&self.session.settings, |(_, settings)| settings);
        let compat = settings.boolean(Key::LoCompatPrivileges);
        let mut handles = self.session.large_objects.borrow_mut();
        if handles.transaction != Some(tx.id()) {
            handles.entries.clear();
            handles.transaction = Some(tx.id());
        }
        let write = || -> error::Result<()> {
            if tx.is_read_only() {
                return Err(Diagnostic::error(
                    SqlState::READ_ONLY_SQL_TRANSACTION,
                    "cannot write large objects in a read-only transaction",
                )
                .into());
            }
            Ok(())
        };
        match (function, args) {
            (LoCreate, [id]) => {
                write()?;
                Ok(ScalarValue::bigint(i64::from(
                    catalog.create_large_object(oid_arg(id)?)?,
                )))
            }
            (LoUnlink, [id]) => {
                write()?;
                let oid = oid_arg(id)?;
                catalog.unlink_large_object(oid, compat)?;
                for slot in &mut handles.entries {
                    if slot.as_ref().is_some_and(|h| h.oid == oid) {
                        *slot = None;
                    }
                }
                Ok(ScalarValue::bigint(1))
            }
            (LoOpen, [id, mode]) => {
                const INV_WRITE: i64 = 0x20000;
                const INV_READ: i64 = 0x40000;
                let mode = number(mode)?;
                if mode & (INV_READ | INV_WRITE) == 0 {
                    return Err(Diagnostic::error(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("invalid flags for opening a large object: {mode}"),
                    )
                    .into());
                }
                let oid = oid_arg(id)?;
                let writable = mode & INV_WRITE != 0;
                if writable {
                    write()?;
                }
                catalog.check_large_object(oid, writable, compat)?;
                Ok(handles.open(oid, writable))
            }
            (LoClose, [fd]) => {
                let id = number(fd)?;
                handles.get(id, false)?;
                handles.entries[id as usize] = None;
                Ok(ScalarValue::bigint(0))
            }
            (LoRead, [fd, length]) => {
                let h = handles.get(number(fd)?, false)?;
                let data = catalog.read_large_object(h.oid, h.offset, Some(number(length)?))?;
                h.offset += data.len() as i64;
                Ok(ScalarValue::binary(data.into()))
            }
            (LoWrite, [fd, value]) => {
                write()?;
                let h = handles.get(number(fd)?, true)?;
                let data = bytes(value)?;
                catalog.write_large_object(h.oid, h.offset, data)?;
                h.offset += data.len() as i64;
                Ok(ScalarValue::bigint(data.len() as i64))
            }
            (LoTruncate, [fd, length]) => {
                write()?;
                let h = handles.get(number(fd)?, true)?;
                catalog.truncate_large_object(h.oid, number(length)?)?;
                Ok(ScalarValue::bigint(0))
            }
            (LoGet, [id, tail @ ..]) => {
                let (offset, length) = match tail {
                    [] => (0, None),
                    [at, count] => (number(at)?, Some(number(count)?)),
                    _ => return Err(sql_error::invalid_row()),
                };
                let oid = oid_arg(id)?;
                catalog.check_large_object(oid, false, compat)?;
                Ok(ScalarValue::binary(
                    catalog.read_large_object(oid, offset, length)?.into(),
                ))
            }
            (LoPut, [id, at, value]) => {
                write()?;
                let oid = oid_arg(id)?;
                catalog.check_large_object(oid, true, compat)?;
                catalog.write_large_object(oid, number(at)?, bytes(value)?)?;
                Ok(ScalarValue::binary(Vec::new().into()))
            }
            // Access to server files is not implemented. Function EXECUTE
            // privileges are checked during binding, before reaching this arm.
            (LoImport | LoExport, _) => Err(sql_error::unsupported()),
            _ => Err(sql_error::invalid_row()),
        }
    }
}
