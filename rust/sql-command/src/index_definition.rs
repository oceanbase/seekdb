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

use sql_parser::{CreateIndexSyntax, IndexKind};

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

pub struct IndexOptions {
    pub flavor: IndexFlavor,
    pub placement: IndexPlacement,
}

pub struct IndexLayout {
    pub flavor: IndexFlavor,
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
    fn columns_and_options(&mut self) -> Result<IndexOptions, Self::Error>;
    fn build(&mut self, layout: IndexLayout, inherit_block_size: bool) -> Result<(), Self::Error>;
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

    let options = service.columns_and_options().map_err(Semantic)?;
    let global = match options.placement {
        IndexPlacement::Default => syntax.partition.is_some(),
        IndexPlacement::Global => true,
        IndexPlacement::Local => false,
    };
    if global {
        match options.flavor {
            IndexFlavor::Fulltext => return Err(GlobalFulltext),
            IndexFlavor::Multivalue | IndexFlavor::UniqueMultivalue => {
                return Err(GlobalMultivalue)
            }
            IndexFlavor::Vector => return Err(GlobalVector),
            IndexFlavor::Spatial if target.partitioned => {
                return Err(GlobalSpatialOnPartitionedTable);
            }
            _ => {}
        }
    }
    let layout = IndexLayout {
        flavor: options.flavor,
        global,
        explicit_placement: options.placement != IndexPlacement::Default,
    };
    service
        .build(layout, !syntax.has_block_size())
        .map_err(Semantic)?;
    Ok(CreateIndexCommand {
        target,
        if_not_exists: syntax.if_not_exists,
    })
}
