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

//! View definitions and rewrite rules.
pub(crate) mod as_query;

use super::Ddl;
use catalog::TableName;

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(crate) fn create_view(
        &self,
        name: TableName<'_>,
        query: query::Query<'_>,
        replace: bool,
        options: &[catalog::RelationOption<'_>],
    ) -> error::Result<()> {
        self.execute(|catalog| {
            let change = catalog.stage_create_view(name, query, replace, options)?;
            self.rebuild_record_indexes(self.project_records(&catalog, change)?)
        })
    }

    pub(crate) fn alter_view(
        &self,
        name: TableName<'_>,
        change: catalog::ViewChange<'_>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_alter_view(name, change)?))
    }
}
