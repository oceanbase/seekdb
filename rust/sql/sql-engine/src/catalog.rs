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

use std::cell::RefCell;

use binding::{catalog::CatalogSnapshot, ParameterFacts, ParameterLookup, ProjectionTemplate};
use catalog_metadata::{RelationLookup, TableName};
use parser::Node;

type NoPartitionLookup = fn(u64, &[u8]) -> Option<Vec<u64>>;

pub(crate) struct Snapshot<F, P = NoPartitionLookup> {
    lookup: RefCell<F>,
    partitions: P,
    parameters: bool,
}

impl<F> Snapshot<F> {
    pub(crate) fn new(lookup: F, parameters: bool) -> Self {
        Self::with_partitions(lookup, |_, _| None, parameters)
    }
}

impl<F, P> Snapshot<F, P> {
    pub(crate) fn with_partitions(lookup: F, partitions: P, parameters: bool) -> Self {
        Self { lookup: RefCell::new(lookup), partitions, parameters }
    }
}

impl<F, P, E> CatalogSnapshot for Snapshot<F, P>
where
    F: FnMut(&TableName<'_>) -> Result<RelationLookup, E>,
    P: Fn(u64, &[u8]) -> Option<Vec<u64>>,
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

    fn read_partition_ids(&self, table: u64, name: &[u8]) -> Option<Vec<u64>> {
        (self.partitions)(table, name)
    }

    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<Result<RelationLookup, E>> {
        let mut lookup = self.lookup.borrow_mut();
        names.iter().map(&mut *lookup).collect()
    }
}

impl<F, P> ParameterFacts for Snapshot<F, P> {
    fn parameter(&self, _: usize) -> ParameterLookup {
        if self.parameters { ParameterLookup::Prepare } else { ParameterLookup::Missing }
    }
    fn projection_template(&self, _: &Node) -> Option<ProjectionTemplate> { None }
}
