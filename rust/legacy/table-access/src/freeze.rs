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

use std::cmp::Ordering;

use crate::bridge::ffi;
use crate::watermark::parse_watermark;
use crate::{
    catalog::timestamp_micros, checked, write_transaction, CatalogTable, Error, FieldValue, Result,
};

/// Select and persist a freeze boundary. The cache owner receives its receipt
/// only after the transaction, its runtime lock and its watermark lock finish.
pub(crate) fn record(
    cached_frozen: u64,
    data_version: i64,
    lock_timeout_us: i64,
    clock: impl FnOnce() -> Result<u64>,
) -> Result<(u64, i64)> {
    const RETRY: i32 = -4023; // OB_EAGAIN
    const MAX_SCN: u64 = (1 << 62) - 1;
    write_transaction(|statement| {
        checked(statement.engine.as_mut().lock_runtime_ddl(lock_timeout_us))?;
        let watermark = {
            let cell = statement.lock_unique_cell("__all_global_stat", "snapshot_gc_scn")?;
            parse_watermark(cell.value().ok_or(Error::NullValue)?)?
        };
        let mut durable_frozen = 0;
        let mut pinned = 0;
        checked(ffi::read_freeze_bounds(&mut durable_frozen, &mut pinned))?;
        match cached_frozen.cmp(&durable_frozen) {
            Ordering::Less => return Err(Error::Engine(RETRY)),
            Ordering::Greater => return Err(Error::Unexpected),
            Ordering::Equal => {}
        }
        let scn = clock()?;
        if scn <= watermark.max(durable_frozen).max(pinned) || scn > MAX_SCN {
            return Err(Error::Unexpected);
        }
        let mut schema_version = 0;
        checked(ffi::read_freeze_schema_version(scn, &mut schema_version))?;
        let table = CatalogTable::FreezeInfo;
        let layout = crate::tables::live_table_version(&statement.reader(), table)?;
        let now = FieldValue::TimestampMicros(timestamp_micros()?);
        statement.insert_tuple(
            table,
            layout,
            [
                ("frozen_scn", FieldValue::Unsigned(scn)),
                ("schema_version", FieldValue::Integer(schema_version)),
                ("data_version", FieldValue::Integer(data_version)),
                ("gmt_create", now),
                ("gmt_modified", now),
            ],
        )?;
        Ok((scn, schema_version))
    })
}
