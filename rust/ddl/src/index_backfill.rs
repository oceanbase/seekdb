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

use std::num::NonZeroU64;
use std::ops::Bound::Unbounded;

use engine::{Mutation, ScanRange, StagedTablet, Statement, TabletId};

use super::Ddl;

type IndexKey<'a> = dyn FnMut(&[u8], &[u8]) -> error::Result<Option<Vec<u8>>> + 'a;

fn insert_backfill_key(
    target: &StagedTablet<'_>,
    statement: &Statement,
    unique: bool,
    key: &[u8],
    primary: &[u8],
) -> error::Result<()> {
    let mutation = if unique {
        Mutation::insert(key, primary)
    } else {
        Mutation::put(key, primary)
    };
    target
        .write(statement, mutation)
        .map_err(error::Error::from)
}

impl Ddl<'_> {
    pub(super) fn backfill_index(
        &self,
        target: &StagedTablet<'_>,
        table: TabletId,
        revision: NonZeroU64,
        unique: bool,
        project: &mut IndexKey<'_>,
    ) -> error::Result<()> {
        let tx = target.transaction();
        // The Share lock excludes SQL writers. Fence stale write targets
        // and scan the caller's view, including its earlier private changes.
        self.storage
            .stage_tablet_write_revision(tx, table, revision)?;
        let initial = self.storage.catalog_snapshot(tx)?;
        let source = self.storage.read(table, &initial, None)?;
        let rows = source.scan(ScanRange {
            lower: Unbounded,
            upper: Unbounded,
            reverse: false,
            limit: usize::MAX,
        })?;
        self.with_statement(|statement| {
            for row in rows {
                let (primary, row) = row?;
                if let Some(key) = project(&primary, &row.value)? {
                    insert_backfill_key(target, statement, unique, &key, &primary)?;
                    engine::catalog_step("backfill");
                }
            }
            Ok(())
        })
    }
}
