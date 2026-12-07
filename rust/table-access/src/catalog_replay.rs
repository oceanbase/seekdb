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

use crate::ffi::{CatalogDeltaStorage, JournalReplayKind, JournalReplayStorage};
use crate::{checked, Error, Result};
use sql_types::is_table_ddl_operation;
use std::pin::Pin;

const CACHE_UNAVAILABLE: Error = Error::Engine(-4014);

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
        let kind = classify(storage.operation_code(index));
        if kind != JournalReplayKind::Ignored {
            checked(storage.as_mut().collect_key(index, kind, reverse))?;
        }
    }
    if !reverse {
        checked(storage.collect_non_system_tables())?;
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
}
