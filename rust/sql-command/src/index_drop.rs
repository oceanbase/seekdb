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

pub(crate) struct DropRequest {
    pub index_id: u64,
    pub unique: bool,
    pub internal: bool,
    pub unavailable: bool,
    pub scheduled: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DropAdmission {
    ReferencedUnique,
    ReferencedIndex,
    Building,
    Scheduled,
    Immediate,
}

pub(crate) fn admit_drop(
    request: DropRequest,
    mut referenced_keys: impl Iterator<Item = u64>,
) -> DropAdmission {
    if referenced_keys.any(|id| id == request.index_id) {
        if request.unique {
            DropAdmission::ReferencedUnique
        } else {
            DropAdmission::ReferencedIndex
        }
    } else if request.unavailable && !request.internal {
        DropAdmission::Building
    } else if request.scheduled {
        DropAdmission::Scheduled
    } else {
        DropAdmission::Immediate
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST: DropRequest = DropRequest {
        index_id: 500008,
        unique: false,
        internal: false,
        unavailable: true,
        scheduled: true,
    };

    #[test]
    fn checks_foreign_key_reference_before_build_state() {
        assert_eq!(
            admit_drop(REQUEST, [500010, 500008].into_iter()),
            DropAdmission::ReferencedIndex
        );
        let unique = DropRequest {
            unique: true,
            ..REQUEST
        };
        assert_eq!(
            admit_drop(unique, [500008].into_iter()),
            DropAdmission::ReferencedUnique
        );
        assert_eq!(
            admit_drop(REQUEST, [500010].into_iter()),
            DropAdmission::Building
        );
    }

    #[test]
    fn allows_internal_cleanup_and_selects_the_requested_execution() {
        let internal = DropRequest {
            internal: true,
            ..REQUEST
        };
        assert_eq!(
            admit_drop(internal, [].into_iter()),
            DropAdmission::Scheduled
        );
        let immediate = DropRequest {
            unavailable: false,
            scheduled: false,
            ..REQUEST
        };
        assert_eq!(
            admit_drop(immediate, [].into_iter()),
            DropAdmission::Immediate
        );
    }
}
