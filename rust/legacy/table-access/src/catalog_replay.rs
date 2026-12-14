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

use crate::ffi::{CatalogDeltaStorage, JournalReplayKind, JournalReplayStorage, TableKeyMutation};
use crate::{checked, CatalogTable, Error, Result};
use sql_types::is_table_ddl_operation;
use std::pin::Pin;

const CACHE_UNAVAILABLE: Error = Error::Engine(-4014);
const KEY_ABSENT: i32 = -4201;

fn classify(code: i64) -> JournalReplayKind {
    use JournalReplayKind as Kind;

    // OP_TYPE_DEF in ob_schema_service.h records these persisted bounds.
    // The endpoints and signal-only operations do not change cache keys.
    match code {
        code if is_table_ddl_operation(code) => Kind::Table,
        202..=299 => Kind::Database,
        402..=499 => Kind::User,
        502..=599 => Kind::DatabasePrivilege,
        602..=699 => Kind::TablePrivilege,
        702..=799 => Kind::Outline,
        1202..=1249 => Kind::Routine,
        1252..=1299 => Kind::Package,
        1402..=1499 => Kind::SystemVariable,
        1952..=1959 => Kind::Trigger,
        1972..=1979 => Kind::SystemPrivilege,
        1982..=1989 => Kind::ObjectPrivilege,
        2022..=2029 => Kind::MockForeignKeyParent,
        2062..=2069 => Kind::RoutinePrivilege,
        2072..=2079 => Kind::ColumnPrivilege,
        2112..=2119 => Kind::AiModel,
        2132..=2139 => Kind::MySqlObjectPrivilege,
        _ => Kind::Ignored,
    }
}

pub(crate) fn collect_keys(mut storage: Pin<&mut JournalReplayStorage>, reverse: bool) -> Result<()> {
    checked(storage.as_mut().prepare_keys())?;
    let count = storage.len();
    for step in 0..count {
        let index = if reverse { count - 1 - step } else { step };
        let code = storage.operation_code(index);
        match classify(code) {
            JournalReplayKind::Table => collect_table_key(storage.as_mut(), index, code, reverse)?,
            JournalReplayKind::Ignored => {}
            kind => checked(storage.as_mut().collect_key(index, kind, reverse))?,
        }
    }
    if !reverse {
        checked(storage.collect_non_system_tables())?;
    }
    Ok(())
}

fn removes_table(code: i64, reverse: bool) -> bool {
    const DROP_TABLE: i64 = 2;
    const CREATE_TABLE: i64 = 4;
    const DROP_INDEX: i64 = 18;
    const DROP_VIEW: i64 = 19;
    const CREATE_INDEX: i64 = 20;
    const CREATE_VIEW: i64 = 21;
    const TRUNCATE_CREATE: i64 = 22;
    const TRUNCATE_DROP: i64 = 23;
    const CREATE_GLOBAL_INDEX: i64 = 40;
    const DROP_GLOBAL_INDEX: i64 = 43;

    // Only physical removal and its inverse alter the delete set. Recycling
    // and modifications fetch the definition at the target version.
    if reverse {
        matches!(code, CREATE_TABLE | CREATE_INDEX | CREATE_VIEW | TRUNCATE_CREATE | CREATE_GLOBAL_INDEX)
    } else {
        matches!(code, DROP_TABLE | DROP_INDEX | DROP_VIEW | TRUNCATE_DROP | DROP_GLOBAL_INDEX)
    }
}

fn collect_table_key(
    mut storage: Pin<&mut JournalReplayStorage>,
    index: usize,
    code: i64,
    reverse: bool,
) -> Result<()> {
    let key = storage.replay_table_key(index);
    if key.id == CatalogTable::CoreCells as u64 {
        return Ok(());
    }

    let mut exists = false;
    if reverse {
        checked(storage.cached_table_exists(key.id, &mut exists))?;
    }
    if !removes_table(code, reverse) {
        return checked(storage.mutate_table_key(&key, TableKeyMutation::Fetch, !reverse))
            .map_err(|_| Error::Unexpected);
    }
    match storage.as_mut().mutate_table_key(&key, TableKeyMutation::EraseFetch, false) {
        0 | KEY_ABSENT => {}
        _ => return Err(Error::Unexpected),
    }
    if !reverse {
        checked(storage.cached_table_exists(key.id, &mut exists))?;
    }
    if exists {
        checked(storage.mutate_table_key(&key, TableKeyMutation::Remove, !reverse))
            .map_err(|_| Error::Unexpected)?;
    }
    Ok(())
}

pub(crate) fn apply_keys(mut storage: Pin<&mut CatalogDeltaStorage>) -> Result<()> {
    if !storage.available() {
        return Err(CACHE_UNAVAILABLE);
    }
    checked(storage.as_mut().load_runtime_variables())?;
    checked(storage.as_mut().fetch_definitions())?;
    checked(storage.as_mut().apply_definitions())?;
    checked(storage.as_mut().apply_full_table_definitions())?;
    checked(storage.verify_cache())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_cache_changes_inside_each_persisted_range() {
        use JournalReplayKind as Kind;

        for (begin, end, expected) in [
            (1, 100, Kind::Table),
            (201, 300, Kind::Database),
            (401, 500, Kind::User),
            (501, 600, Kind::DatabasePrivilege),
            (601, 700, Kind::TablePrivilege),
            (701, 800, Kind::Outline),
            (1201, 1250, Kind::Routine),
            (1251, 1300, Kind::Package),
            (1401, 1500, Kind::SystemVariable),
            (1951, 1960, Kind::Trigger),
            (1971, 1980, Kind::SystemPrivilege),
            (1981, 1990, Kind::ObjectPrivilege),
            (2021, 2030, Kind::MockForeignKeyParent),
            (2061, 2070, Kind::RoutinePrivilege),
            (2071, 2080, Kind::ColumnPrivilege),
            (2111, 2120, Kind::AiModel),
            (2131, 2140, Kind::MySqlObjectPrivilege),
        ] {
            assert!(classify(begin) == Kind::Ignored);
            assert!(classify(begin + 1) == expected);
            assert!(classify(end - 1) == expected);
            assert!(classify(end) == Kind::Ignored);
        }
        for ignored in [-1, 0, 1507, 2032, 2042, 2052, 2141] {
            assert!(classify(ignored) == Kind::Ignored);
        }
    }

    #[test]
    fn reverses_creation_and_removal_without_treating_recycling_as_removal() {
        for (created, dropped) in [(4, 2), (20, 18), (21, 19), (22, 23), (40, 43)] {
            assert!(!removes_table(created, false));
            assert!(removes_table(created, true));
            assert!(removes_table(dropped, false));
            assert!(!removes_table(dropped, true));
        }
        for changed in [3, 14, 25, 26, 27, 28, 31, 33, 34, 44, 47, 48, 59] {
            assert!(!removes_table(changed, false));
            assert!(!removes_table(changed, true));
        }
    }
}
