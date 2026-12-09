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

use std::marker::PhantomData;

use binding::{catalog::CatalogSnapshot, ParameterFacts, ParameterLookup, ProjectionTemplate};
use catalog_metadata::{name_matches, RelationLookup, Table, TableName};
use parser::Node;

pub(crate) struct Snapshot<T, E>(T, bool, PhantomData<fn() -> E>);

impl<T, E> Snapshot<T, E> {
    pub(crate) fn new(tables: T, parameters: bool) -> Self {
        Self(tables, parameters, PhantomData)
    }
}

impl<'a, T, E> CatalogSnapshot for Snapshot<T, E>
where
    T: Iterator<Item = (&'a [u8], &'a [u8], &'a Table)> + Clone,
{
    type Error = E;

    fn charset_collation(&self, name: &[u8]) -> Option<u16> {
        use sql_types::{CharacterSet, TextCollation, column::BINARY_COLLATION};

        let charset = CharacterSet::from_sql_name(name)?;
        Some(charset.default_collation().map_or(BINARY_COLLATION, TextCollation::catalog_id))
    }

    fn explicit_collation(&self, name: &[u8], source_collation: u16) -> Option<u16> {
        use sql_types::{TextCollation, column::BINARY_COLLATION};

        if source_collation == BINARY_COLLATION {
            return name.eq_ignore_ascii_case(b"binary").then_some(BINARY_COLLATION);
        }

        // The native text collations currently described by the SQL type system all use utf8mb4.
        TextCollation::from_catalog_id(source_collation)?;
        TextCollation::from_sql_name(name).map(TextCollation::catalog_id)
    }

    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<Result<RelationLookup, E>> {
        names.iter().map(|name| {
            let found = self.0.clone().find(|(database, table, _)| {
                name_matches(false, database, name.database)
                    && name_matches(false, table, name.name)
            });
            Ok(found.map_or(RelationLookup::Missing, |(_, _, table)| {
                RelationLookup::Table(Table {
                    id: table.id, version: table.version, has_triggers: table.has_triggers,
                    columns: table.columns.clone(),
                })
            }))
        }).collect()
    }
}

impl<T, E> ParameterFacts for Snapshot<T, E> {
    fn parameter(&self, _: usize) -> ParameterLookup {
        if self.1 { ParameterLookup::Prepare } else { ParameterLookup::Missing }
    }
    fn projection_template(&self, _: &Node) -> Option<ProjectionTemplate> { None }
}
