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

use super::{BaseRow, Engine, Error, InsertBase, Mutation, Recovery, Transaction, WriteTarget};
use wal::{Next, Stream};

// Drive the same open, coverage validation, replay, seal and promotion steps as the LS.
// These fixtures contain a single transaction service and need no replay dispatcher.
pub(super) fn replay_wal(
    wal: Stream,
    image: Option<&[u8]>,
    installed: &[super::TabletPublication],
) -> Result<Engine, Error> {
    let mut recovery = Recovery::open(wal.clone(), image)?;
    recovery.validate_physical_coverage(installed)?;
    let start = image.map(super::Checkpoint::inspect_position).transpose()?.map_or(0, |pos| pos.curr_lsn);
    let progress = wal.progress().map_err(Error::Wal)?;
    let mut cursor = wal.cursor(start, false);
    loop {
        match cursor.next(progress.end_scn).map_err(Error::Wal)? {
            Next::Entry if cursor.end_lsn() <= progress.end_lsn => {
                recovery.apply_record(cursor.lsn(), cursor.scn(), cursor.payload())?;
            }
            Next::End => {
                recovery.seal(progress.end_lsn)?;
                return recovery.promote();
            }
            _ => return Err(Error::InvalidLog),
        }
    }
}

pub(super) fn fixture_write(
    engine: &Engine,
    tx: &Transaction,
    target: impl Into<WriteTarget>,
    rows: &[Mutation<'_>],
) -> Result<(), Error> {
    let statement = engine.begin_statement(tx)?;
    let result = engine.write_statement_batch(tx, &statement, target, rows);
    let end = engine.end_statement(tx, &statement, result.is_err());
    result.and(end)
}

pub(super) fn fixture_insert(
    engine: &Engine,
    tx: &Transaction,
    target: impl Into<WriteTarget>,
    rows: &[Mutation<'_>],
) -> Result<(), Error> {
    let absent = vec![BaseRow::Absent; rows.len()];
    fixture_insert_with_base(engine, tx, target, rows, empty_base(&absent))
}

pub(super) fn fixture_insert_with_base(
    engine: &Engine,
    tx: &Transaction,
    target: impl Into<WriteTarget>,
    rows: &[Mutation<'_>],
    base: InsertBase<'_>,
) -> Result<(), Error> {
    let statement = engine.begin_statement(tx)?;
    let result = engine.insert_statement_batch(tx, &statement, target, rows, base);
    let end = engine.end_statement(tx, &statement, result.is_err());
    result.and(end)
}

pub(super) fn empty_base(rows: &[BaseRow]) -> InsertBase<'_> {
    InsertBase { upper_version: 0, physical_after: 0, physical_through: 0, rows }
}
