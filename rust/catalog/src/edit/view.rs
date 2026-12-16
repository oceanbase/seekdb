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

use super::*;
use query::{codec, Query};

impl CatalogEdit<'_> {
    pub fn stage_create_view(&self, name: TableName<'_>, query: Query<'_>) -> Result<(), Error> {
        self.require_vacant_table(name)?;
        let w = self.writer();
        let class = Class::relation(
            w.oid()?,
            name.table,
            w.read
                .namespace(name.schema)?
                .ok_or(Error::SchemaNotFound)?,
            LocalTabletId(0),
            "v",
            w.oid()?,
            query.projection.len(),
        );
        let attributes = query
            .projection
            .iter()
            .enumerate()
            .map(|(i, t)| Attribute::view_output(class.oid, i, t))
            .collect::<Result<Vec<_>, _>>()?;
        let (bytes, references) =
            codec::encode_definition(query, &w.read.resolver()).map_err(|error| match error {
                codec::Error::Catalog(e) => e,
                _ => Error::UnsupportedView,
            })?;
        let rule = Rewrite::select(
            w.oid()?,
            class.oid,
            String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?,
        );
        w.insert_relation(&class)?;
        for attribute in attributes {
            w.insert(&attribute)?;
        }
        w.insert(&rule)?;
        for edge in rule.dependencies(&references)? {
            w.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
        }
        Ok(())
    }

    pub fn lock_view_for_drop(&self, name: TableName<'_>) -> Result<ObjectAddress, Error> {
        let class = self.lock_class(name, "v", catalog_storage::ObjectLockMode::AccessExclusive)?;
        Ok(ObjectAddress::relation(class.oid))
    }
}
