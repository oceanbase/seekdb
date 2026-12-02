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

use crate::ddl_parallelism::ParallelHint;
use sql_parser::{CreateIndexSyntax, IndexColumnSyntax, IndexKind, Node, TableIndexSource, TableIndexSyntax};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IndexFlavor {
    Normal,
    Unique,
    Spatial,
    Fulltext,
    Vector,
    Multivalue,
    UniqueMultivalue,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IndexPlacement {
    Default,
    Local,
    Global,
}

pub struct IndexTable {
    pub database: Box<[u8]>,
    pub table: Box<[u8]>,
    pub partitioned: bool,
}

impl IndexPlacement {
    fn from_explicit_global(global: Option<bool>) -> Self {
        match global {
            Some(true) => Self::Global,
            Some(false) => Self::Local,
            None => Self::Default,
        }
    }

    fn is_global(self, has_partition: bool) -> bool {
        match self {
            Self::Default => has_partition,
            Self::Local => false,
            Self::Global => true,
        }
    }
}

pub enum GlobalIndexError {
    Fulltext,
    Multivalue,
    Vector,
    SpatialOnPartitionedTable,
}

#[derive(Clone, Copy)]
pub enum IndexStorage {
    NormalLocal,
    NormalGlobal,
    UniqueLocal,
    UniqueGlobal,
    HeapPrimary,
    SpatialLocal,
    SpatialGlobal,
    FulltextLocal,
    VectorLocal,
    MultivalueLocal,
    UniqueMultivalueLocal,
}

impl IndexStorage {
    fn bind(
        flavor: IndexFlavor,
        global: bool,
        table_partitioned: bool,
        heap_primary: bool,
    ) -> Result<Self, GlobalIndexError> {
        use IndexFlavor as Flavor;
        match (flavor, global) {
            (Flavor::Normal, false) => Ok(Self::NormalLocal),
            (Flavor::Normal, true) => Ok(Self::NormalGlobal),
            (Flavor::Unique, _) if heap_primary => Ok(Self::HeapPrimary),
            (Flavor::Unique, false) => Ok(Self::UniqueLocal),
            (Flavor::Unique, true) => Ok(Self::UniqueGlobal),
            (Flavor::Spatial, false) => Ok(Self::SpatialLocal),
            (Flavor::Spatial, true) if table_partitioned => Err(GlobalIndexError::SpatialOnPartitionedTable),
            (Flavor::Spatial, true) => Ok(Self::SpatialGlobal),
            (Flavor::Fulltext, false) => Ok(Self::FulltextLocal),
            (Flavor::Fulltext, true) => Err(GlobalIndexError::Fulltext),
            (Flavor::Vector, false) => Ok(Self::VectorLocal),
            (Flavor::Vector, true) => Err(GlobalIndexError::Vector),
            (Flavor::Multivalue, false) => Ok(Self::MultivalueLocal),
            (Flavor::UniqueMultivalue, false) => Ok(Self::UniqueMultivalueLocal),
            (Flavor::Multivalue | Flavor::UniqueMultivalue, true) => Err(GlobalIndexError::Multivalue),
        }
    }

    pub fn needs_inline_global_schema(self) -> bool {
        matches!(self, Self::NormalGlobal | Self::UniqueGlobal)
    }
}

pub enum InlinePrimaryKey {
    None,
    Table,
    Column {
        heap_organized: bool,
        has_heap_primary: bool,
    },
}

pub fn bind_inline_index(
    flavor: IndexFlavor,
    global: bool,
    table_partitioned: bool,
    primary: InlinePrimaryKey,
) -> Result<IndexStorage, GlobalIndexError> {
    let heap_primary = matches!(
        primary,
        InlinePrimaryKey::Table
            | InlinePrimaryKey::Column {
                heap_organized: true,
                has_heap_primary: false,
            }
    );
    IndexStorage::bind(flavor, global, table_partitioned, heap_primary)
}

pub struct TableIndexPlacement {
    pub global: bool,
    pub specified: bool,
    pub local_with_partition: bool,
}

impl TableIndexPlacement {
    pub const DEFAULT: Self = Self { global: false, specified: false, local_with_partition: false };

    fn bind(syntax: &TableIndexSyntax<'_>) -> Self {
        let placement = IndexPlacement::from_explicit_global(syntax.explicit_global());
        let has_partition = syntax.partition.is_some();
        Self {
            global: placement.is_global(has_partition),
            // An inline partition clause implies GLOBAL and records a specified scope.
            specified: placement != IndexPlacement::Default || has_partition,
            local_with_partition: placement == IndexPlacement::Local && has_partition,
        }
    }
}

pub struct IndexLayout {
    pub storage: IndexStorage,
    pub global: bool,
    pub explicit_placement: bool,
}

pub enum IndexDefinitionError<E> {
    Semantic(E),
    QualifiedName,
    MultipleVectorColumns,
    GlobalFulltext,
    GlobalMultivalue,
    GlobalVector,
    GlobalSpatialOnPartitionedTable,
}

pub trait IndexDefinitionService {
    type Error;

    fn target(&mut self) -> Result<IndexTable, Self::Error>;
    fn qualifier_matches(&mut self, qualifier: &[u8]) -> Result<bool, Self::Error>;
    fn name(&mut self, name: &[u8]) -> Result<(), Self::Error>;
    fn columns_and_options(&mut self) -> Result<IndexFlavor, Self::Error>;
    fn build(&mut self, layout: IndexLayout, inherit_block_size: bool, hint: ParallelHint)
        -> Result<(), Self::Error>;
}

pub struct CreateIndexCommand {
    pub target: IndexTable,
    pub if_not_exists: bool,
}

pub fn bind_create_index<S: IndexDefinitionService>(
    service: &mut S,
    syntax: &CreateIndexSyntax<'_>,
) -> Result<CreateIndexCommand, IndexDefinitionError<S::Error>> {
    use IndexDefinitionError::*;

    let target = service.target().map_err(Semantic)?;
    if let Some(qualifier) = syntax.name.database {
        if !service
            .qualifier_matches(qualifier.as_text())
            .map_err(Semantic)?
        {
            return Err(QualifiedName);
        }
    }
    service
        .name(syntax.name.table.as_text())
        .map_err(Semantic)?;
    if syntax.kind == IndexKind::Vector && syntax.columns().len() > 1 {
        return Err(MultipleVectorColumns);
    }

    let flavor = service.columns_and_options().map_err(Semantic)?;
    let placement = IndexPlacement::from_explicit_global(syntax.explicit_global());
    let global = placement.is_global(syntax.partition.is_some());
    let storage = IndexStorage::bind(flavor, global, target.partitioned, false)
        .map_err(|error| match error {
            GlobalIndexError::Fulltext => GlobalFulltext,
            GlobalIndexError::Multivalue => GlobalMultivalue,
            GlobalIndexError::Vector => GlobalVector,
            GlobalIndexError::SpatialOnPartitionedTable => GlobalSpatialOnPartitionedTable,
        })?;
    let layout = IndexLayout {
        storage,
        global,
        explicit_placement: placement != IndexPlacement::Default,
    };
    service
        .build(layout, !syntax.has_block_size(), ParallelHint::bind(syntax.hints))
        .map_err(Semantic)?;
    Ok(CreateIndexCommand {
        target,
        if_not_exists: syntax.if_not_exists,
    })
}

pub enum TableIndexError {
    InvalidSource,
    TooManyColumns,
    MultipleVectorColumns,
}

pub enum TableIndex<'a> {
    Explicit {
        syntax: TableIndexSyntax<'a>,
        columns: Vec<IndexColumnSyntax<'a>>,
        placement: TableIndexPlacement,
    },
    PrimaryKey(&'a [Node]),
    Column { name: &'a [u8], primary: bool },
}

impl<'a> TableIndex<'a> {
    pub fn bind(node: &'a Node, max_columns: usize) -> Result<Self, TableIndexError> {
        match node.table_index_source().ok_or(TableIndexError::InvalidSource)? {
            TableIndexSource::Explicit(syntax) => {
                let columns = syntax.columns();
                if columns.len() > max_columns {
                    return Err(TableIndexError::TooManyColumns);
                }
                if syntax.kind == IndexKind::Vector && columns.len() > 1 {
                    return Err(TableIndexError::MultipleVectorColumns);
                }
                let columns = columns.collect();
                let placement = TableIndexPlacement::bind(&syntax);
                Ok(Self::Explicit { syntax, columns, placement })
            }
            TableIndexSource::PrimaryKey(columns) => Ok(Self::PrimaryKey(columns)),
            TableIndexSource::Column { name, primary } => {
                Ok(Self::Column { name: name.as_text(), primary })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_primary_uses_heap_storage_only_before_an_existing_heap_primary() {
        let first = InlinePrimaryKey::Column { heap_organized: true, has_heap_primary: false };
        let following = InlinePrimaryKey::Column { heap_organized: true, has_heap_primary: true };
        assert!(matches!(
            bind_inline_index(IndexFlavor::Unique, false, false, first),
            Ok(IndexStorage::HeapPrimary)
        ));
        assert!(matches!(
            bind_inline_index(IndexFlavor::Unique, false, false, following),
            Ok(IndexStorage::UniqueLocal)
        ));
    }

    #[test]
    fn spatial_global_requires_an_unpartitioned_table() {
        assert!(matches!(
            IndexStorage::bind(IndexFlavor::Spatial, false, true, false),
            Ok(IndexStorage::SpatialLocal)
        ));
        assert!(matches!(
            IndexStorage::bind(IndexFlavor::Spatial, true, false, false),
            Ok(IndexStorage::SpatialGlobal)
        ));
        assert!(matches!(
            IndexStorage::bind(IndexFlavor::Spatial, true, true, false),
            Err(GlobalIndexError::SpatialOnPartitionedTable)
        ));
    }
}
