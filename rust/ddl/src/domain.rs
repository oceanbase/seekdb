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

use super::{Ddl, DropBehavior};
use catalog::{Oid, TableName};
use sql_types::SqlType;

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub fn create_domain(
        &self,
        name: TableName<'_>,
        base: SqlType,
        default: Option<query::Expr>,
        checks: Vec<query::Expr>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_domain(name, base, default, checks)?))
    }

    pub fn create_range(&self, name: TableName<'_>, spec: catalog::RangeSpec<'_>) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_range(name, spec)?))
    }

    pub fn create_enum(&self, name: TableName<'_>, labels: &[&str]) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_enum(name, labels)?))
    }

    pub fn drop_types(
        &self,
        mut oids: Vec<Oid>,
        behavior: DropBehavior,
        domain: bool,
        path: catalog::SearchPath<'_>,
    ) -> error::Result<Vec<String>> {
        // Lock in canonical order. A dependency between two explicit
        // targets is satisfied by the same DROP, even under RESTRICT.
        oids.sort_unstable();
        oids.dedup();
        self.execute(|catalog| {
            let targets = oids.into_iter()
                .map(|oid| catalog.type_for_drop(oid, domain))
                .collect::<Result<Vec<_>, _>>()?;
            self.delete_with_notices(&catalog, &targets, behavior, &mut [], path)
        })
    }
}
