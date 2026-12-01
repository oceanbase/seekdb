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

use crate::table_copy::TableName;
use sql_parser::{DropIndexSyntax, Node};

pub struct DropIndexFacts {
    pub table: TableName,
    pub foreign_key_index: Option<Box<[u8]>>,
    pub has_replacement: bool,
}

pub trait DropIndexCatalog {
    type Error;
    fn drop_index_facts(
        &mut self,
        syntax: DropIndexSyntax<'_>,
    ) -> Result<DropIndexFacts, Self::Error>;
}

pub struct DropIndex {
    pub table: TableName,
    pub index: Box<[u8]>,
}

pub enum BindError<E> {
    Catalog(E),
    NeededForForeignKey(Box<[u8]>),
}

impl DropIndex {
    pub fn bind<C: DropIndexCatalog>(
        statement: &Node,
        catalog: &mut C,
    ) -> Result<Option<Self>, BindError<C::Error>> {
        let Some(syntax) = statement.drop_index() else {
            return Ok(None);
        };
        let index: Box<[u8]> = syntax.index.as_text().into();
        let facts = catalog
            .drop_index_facts(syntax)
            .map_err(BindError::Catalog)?;
        if let Some(name) = facts.foreign_key_index.filter(|_| !facts.has_replacement) {
            return Err(BindError::NeededForForeignKey(name));
        }
        Ok(Some(Self {
            table: facts.table,
            index,
        }))
    }
}
