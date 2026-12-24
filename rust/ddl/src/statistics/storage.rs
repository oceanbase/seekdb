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

use crate::Ddl;
use catalog::{DropBehavior, Oid, RelationVersion, StatisticsDefinition, TableName};

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(crate) fn create_statistics(
        &self,
        table: TableName<'_>,
        version: RelationVersion,
        definition: StatisticsDefinition<'_>,
    ) -> error::Result<bool> {
        self.execute(|edit| Ok(edit.create_statistics(table, version, definition)?))
    }

    pub(crate) fn drop_statistics(&self, ids: &[Oid], behavior: DropBehavior) -> error::Result<()> {
        self.execute(|edit| {
            let roots = ids
                .iter()
                .map(|&id| edit.statistics_for_drop(id))
                .collect::<Result<Vec<_>, _>>()?;
            if !roots.is_empty() {
                self.delete_objects(&edit, &roots, behavior, &mut [])?;
            }
            Ok(())
        })
    }

    pub(crate) fn comment_statistics(&self, id: Oid, comment: Option<&str>) -> error::Result<()> {
        self.execute(|edit| Ok(edit.comment_statistics(id, comment)?))
    }

    pub(crate) fn statistics_target(&self, id: Oid, target: i64) -> error::Result<()> {
        self.execute(|edit| Ok(edit.statistics_target(id, target)?))
    }
}
