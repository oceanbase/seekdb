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

//! SQL defaults in the fresh installation's catalog transaction.

use crate::FieldValue::{Bytes, DecimalInteger, Null, TimestampMicros, Unsigned};
use crate::catalog::timestamp_micros;
use crate::tables::live_table_version;
use crate::{CatalogTable, Result, Statement};

const OPTIMIZER_PREFERENCES: [(&[u8], Option<&[u8]>); 22] = [
    (b"CASCADE", Some(b"DBMS_STATS.AUTO_CASCADE")),
    (b"DEGREE", None),
    (b"ESTIMATE_PERCENT", Some(b"DBMS_STATS.AUTO_SAMPLE_SIZE")),
    (b"INCREMENTAL", Some(b"FALSE")),
    (b"INCREMENTAL_LEVEL", Some(b"PARTITION")),
    (b"GRANULARITY", Some(b"AUTO")),
    (b"METHOD_OPT", Some(b"FOR ALL COLUMNS SIZE AUTO")),
    (b"NO_INVALIDATE", Some(b"DBMS_STATS.AUTO_INVALIDATE")),
    (b"OPTIONS", Some(b"GATHER")),
    (b"STALE_PERCENT", Some(b"10")),
    (b"APPROXIMATE_NDV", Some(b"TRUE")),
    (b"ESTIMATE_BLOCK", Some(b"TRUE")),
    (b"BLOCK_SAMPLE", Some(b"FALSE")),
    (b"ONLINE_ESTIMATE_PERCENT", Some(b"1")),
    (b"ASYNC_GATHER_STALE_RATIO", Some(b"2")),
    (b"ASYNC_GATHER_SAMPLE_SIZE", Some(b"1000000")),
    (b"ASYNC_GATHER_FULL_TABLE_SIZE", Some(b"10000000")),
    (b"ASYNC_STALE_MAX_TABLE_SIZE", Some(b"100000000")),
    (b"HIST_EST_PERCENT", Some(b"DBMS_STATS.AUTO_SAMPLE_SIZE")),
    (b"HIST_BLOCK_SAMPLE", Some(b"FALSE")),
    (b"GATHER_STATS_BATCH_SIZE", Some(b"16")),
    (b"AUTO_SAMPLE_ROW_COUNT", Some(b"5000000")),
];

pub(crate) fn seed_optimizer_preferences(statement: &mut Statement<'_>) -> Result<()> {
    const RETENTION_DAYS: i64 = 31;
    let table = CatalogTable::OptimizerPreferences;
    let layout = live_table_version(&statement.reader(), table)?;
    let now = timestamp_micros()?;
    let modified = TimestampMicros(now);
    let collection_time = TimestampMicros(now / 1_000_000 * 1_000_000);
    let entries = std::iter::once((
        &b"STATS_RETENTION"[..],
        DecimalInteger(RETENTION_DAYS),
        Null,
    ))
    .chain(OPTIMIZER_PREFERENCES.map(|(name, text)| (name, Null, text.map_or(Null, Bytes))));
    for (name, number, text) in entries {
        statement.insert_tuple(
            table,
            layout,
            [
                ("gmt_create", modified),
                ("gmt_modified", modified),
                ("sname", Bytes(name)),
                ("sval1", number),
                ("sval2", collection_time),
                ("spare1", Null),
                ("spare2", Null),
                ("spare3", Null),
                ("spare4", text),
                ("spare5", Null),
                ("spare6", Null),
            ],
        )?;
    }
    Ok(())
}

/// Publish the default Cartesian reference in the caller's bootstrap transaction.
pub(crate) fn seed_spatial_reference(statement: &mut Statement<'_>) -> Result<()> {
    let table = CatalogTable::SpatialReferenceSystems;
    let layout = live_table_version(&statement.reader(), table)?;
    let now = TimestampMicros(timestamp_micros()?);
    let minimum = DecimalInteger(i64::from(i32::MIN));
    let maximum = DecimalInteger(i64::from(i32::MAX));
    statement.insert_tuple(
        table,
        layout,
        [
            ("gmt_create", now),
            ("gmt_modified", now),
            ("srs_id", Unsigned(0)),
            ("srs_version", Unsigned(1)),
            ("srs_name", Bytes(b"")),
            ("organization", Null),
            ("organization_coordsys_id", Null),
            ("definition", Bytes(b"")),
            ("minX", minimum),
            ("maxX", maximum),
            ("minY", minimum),
            ("maxY", maximum),
            ("proj4text", Bytes(b"")),
            ("description", Null),
        ],
    )
}
