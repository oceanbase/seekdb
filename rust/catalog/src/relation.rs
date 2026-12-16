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

use crate::{Error, Oid, RelationVersion, Result, Table};
use storage_row::TabletId;
use row_store::{IndexEncoding, IndexTarget, LeafStorage, RowCodec};
use std::{num::NonZeroU64, sync::Arc};

#[derive(Clone)]
pub struct Index {
    pub oid: Oid,
    pub encoding: IndexEncoding,
    pub tablet: TabletId,
    pub column: u64,
    pub name: Vec<u8>,
    pub unique: bool,
}

/// Immutable catalog descriptor. A schema rename can change the qualified
/// name without rebuilding the descriptor cached by relation ID.
#[derive(Clone)]
pub struct Relation {
    descriptor: Arc<RelationDescriptor>,
    pub schema_name: Arc<str>,
}

pub struct RelationDescriptor {
    pub name: String,
    pub primary_name: Option<String>,
    oid: Oid,
    revision: NonZeroU64,
    indexes: Vec<IndexDescriptor>,
    leaf: LeafStorage,
}

pub struct IndexDescriptor {
    pub oid: Oid,
    pub name: Vec<u8>,
    pub column: u64,
}

impl std::ops::Deref for Relation {
    type Target = RelationDescriptor;
    fn deref(&self) -> &Self::Target {
        &self.descriptor
    }
}

impl Table {
    pub fn into_descriptor(self) -> Result<Relation> {
        let base = self.write_target();
        i64::try_from(self.revision.get())?;
        let codec = RowCodec::new(self.schema, self.varchar_collation)
            .map_err(|_| Error::InvalidCatalog)?;
        let mut indexes = Vec::with_capacity(self.indexes.len());
        let mut targets = Vec::with_capacity(self.indexes.len());
        for index in self.indexes {
            if !codec.columns().iter().any(|c| c.id == index.column) {
                return Err(Error::InvalidCatalog);
            }
            indexes.push(IndexDescriptor {
                oid: index.oid,
                name: index.name,
                column: index.column,
            });
            targets.push(IndexTarget {
                tablet: index.tablet,
                column: index.column,
                unique: index.unique,
                encoding: index.encoding,
            });
        }
        Ok(Relation {
            schema_name: "".into(),
            descriptor: Arc::new(RelationDescriptor {
                oid: self.oid,
                revision: self.revision,
                name: self.name,
                primary_name: self.primary_name,
                indexes,
                leaf: LeafStorage {
                    base,
                    codec,
                    indexes: targets,
                },
            }),
        })
    }
}

impl Relation {
    pub fn in_schema(mut self, schema: &str) -> Self {
        if self.schema_name.as_ref() != schema {
            self.schema_name = schema.into();
        }
        self
    }

    pub fn oid(&self) -> Oid {
        self.oid
    }
    pub fn version(&self) -> RelationVersion {
        RelationVersion {
            oid: self.oid,
            revision: self.revision,
        }
    }
    pub fn indexes(&self) -> &[IndexDescriptor] {
        &self.indexes
    }
    pub fn leaf(&self) -> &LeafStorage {
        &self.leaf
    }
    pub fn codec(&self) -> &RowCodec {
        &self.leaf.codec
    }

    pub fn index_target(&self, id: Oid) -> Result<&IndexTarget> {
        let slot = self
            .indexes
            .iter()
            .position(|i| i.oid == id)
            .ok_or(Error::InvalidCatalog)?;
        Ok(&self.leaf.indexes[slot])
    }

    pub fn index_for_tablet(&self, tablet: TabletId) -> Option<&IndexDescriptor> {
        let slot = self.leaf.indexes.iter().position(|i| i.tablet == tablet)?;
        self.indexes.get(slot)
    }

    pub fn metadata(&self) -> catalog_types::Table {
        catalog_types::Table {
            schema: self.schema_name.as_bytes().to_vec(),
            id: self.oid,
            version: self.revision,
            has_triggers: false,
            columns: self
                .codec()
                .columns()
                .iter()
                .filter(|c| c.visibility != catalog_types::ColumnVisibility::Hidden)
                .cloned()
                .collect(),
        }
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        const ARC: usize = 2 * size_of::<usize>();
        ARC + size_of::<RelationDescriptor>()
            + ARC
            + self.schema_name.len()
            + self.name.capacity()
            + self.primary_name.as_ref().map_or(0, String::capacity)
            + self.indexes.capacity() * size_of::<IndexDescriptor>()
            + self
                .indexes
                .iter()
                .map(|i| i.name.capacity())
                .sum::<usize>()
            + self.leaf.indexes.capacity() * size_of::<IndexTarget>()
            + self.codec().heap_bytes()
    }
}
