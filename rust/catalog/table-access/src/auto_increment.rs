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

//! The durable sequence row for a SQL AUTO_INCREMENT column.

use std::time::Duration;

use crate::catalog::timestamp_micros;
use crate::tables::live_table_version;
use crate::{with_transaction, CatalogTable, Error, FieldValue, PrimaryKey, Result, Statement};

const TABLE: CatalogTable = CatalogTable::AutoIncrement;

pub(crate) fn create(statement: &mut Statement<'_>, table: i64, column: i64) -> Result<()> {
    use FieldValue::{Integer, Null, TimestampMicros, Unsigned};

    let version = live_table_version(&statement.reader(), TABLE)?;
    let now = TimestampMicros(timestamp_micros()?);
    statement.insert_tuple(TABLE, version, [
        ("sequence_key", Integer(table)),
        ("column_id", Integer(column)),
        ("sequence_name", Null),
        ("sequence_value", Unsigned(1)),
        ("sync_value", Unsigned(0)),
        ("truncate_version", Integer(-1)),
        ("gmt_create", now),
        ("gmt_modified", now),
    ])
}

/// Generate a value or synchronize the sequence with an explicit positive key.
/// The sequence commits independently of the inserting transaction, including
/// when its row write later fails or rolls back.
pub fn advance(
    table: u64, column: u64, explicit: Option<u64>, max: u64, deadline: i64,
) -> Result<u64> {
    let table = i64::try_from(table).map_err(|_| Error::InvalidArgument)?;
    let column = i64::try_from(column).map_err(|_| Error::InvalidArgument)?;
    loop {
        let result = with_transaction(false, deadline, |engine| {
            let mut statement = Statement { engine };
            statement.lock_integer_keys(TABLE, &[[table, column]])?;
            advance_locked(&mut statement, table, column, explicit, max)
        });
        match result {
            Err(Error::Engine(-6001 | -6005)) if timestamp_micros()? < deadline => {
                std::thread::sleep(Duration::from_millis(1));
            }
            result => return result,
        }
    }
}

fn advance_locked(
    statement: &mut Statement<'_>, table: i64, column: i64, explicit: Option<u64>, max: u64,
) -> Result<u64> {
    use FieldValue::{Integer, Null, TimestampMicros, Unsigned};

    let reader = statement.reader();
    let version = live_table_version(&reader, TABLE)?;
    let row = reader.get_key(
        TABLE, PrimaryKey::IntegerPair(table, column),
        &["sequence_name", "sequence_value", "sync_value", "truncate_version", "gmt_create", "gmt_modified"],
        |row| Ok((
            row.bytes(0)?.map(<[u8]>::to_vec),
            row.unsigned(1)?.ok_or(Error::InvalidData)?,
            row.unsigned(2)?.ok_or(Error::InvalidData)?,
            row.integer(3)?.ok_or(Error::InvalidData)?,
            row.timestamp_micros(4)?,
            row.timestamp_micros(5)?,
        )),
    )?.ok_or(Error::InvalidData)?;
    let (name, next, synced, truncate, created, modified) = row;
    let (value, new_next, new_synced) = if let Some(explicit) = explicit {
        if explicit <= synced || explicit < next {
            return Ok(explicit);
        }
        (explicit, next, explicit)
    } else {
        let value = next.max(synced.saturating_add(1));
        if value > max {
            return Err(Error::Engine(-5184));
        }
        (value, value.checked_add(1).ok_or(Error::InvalidArgument)?, synced)
    };
    let name = name.as_deref().map_or(Null, FieldValue::Bytes);
    let timestamp = |value: Option<i64>| value.map_or(Null, TimestampMicros);
    statement.update_tuple(TABLE, version, [
        ("sequence_key", Integer(table), Integer(table)),
        ("column_id", Integer(column), Integer(column)),
        ("sequence_name", name, name),
        ("sequence_value", Unsigned(next), Unsigned(new_next)),
        ("sync_value", Unsigned(synced), Unsigned(new_synced)),
        ("truncate_version", Integer(truncate), Integer(truncate)),
        ("gmt_create", timestamp(created), timestamp(created)),
        ("gmt_modified", timestamp(modified), TimestampMicros(timestamp_micros()?)),
    ])?;
    Ok(value)
}
