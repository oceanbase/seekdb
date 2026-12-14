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

//! Relation identities, bound values and the logical FROM tree.
//! The binder supplies predicates after resolving their column and operand types.

use ::types::ColumnDesc;
use catalog_metadata::ColumnWidth;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelationId(pub usize);

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SourceId(pub usize);

#[derive(Clone, PartialEq)]
pub struct BoundLiteral {
    pub bytes: Box<[u8]>,
    pub return_type: ::types::LogicalType,
    pub form: LiteralForm,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LiteralForm {
    Double,
    Text,
    Hex,
    Decimal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogColumnId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputOrdinal(pub usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnIdentity {
    Catalog(CatalogColumnId),
    Output(OutputOrdinal),
}

#[derive(Clone, PartialEq)]
pub struct ColumnRef {
    pub relation: RelationId,
    pub identity: ColumnIdentity,
    pub column_type: ::types::ColumnDesc,
    pub width: catalog_metadata::ColumnWidth,
    pub generated: bool,
}

impl ColumnRef {
    pub fn catalog_id(&self) -> Option<CatalogColumnId> {
        match self.identity {
            ColumnIdentity::Catalog(id) => Some(id),
            ColumnIdentity::Output(_) => None,
        }
    }
}

#[derive(Clone, PartialEq)]
pub enum BoundColumnRef {
    Column(ColumnRef),
    Coalesced {
        index: usize,
        column_type: ::types::ColumnDesc,
        width: catalog_metadata::ColumnWidth,
    },
}

impl BoundColumnRef {
    pub fn descriptor(&self) -> &::types::ColumnDesc {
        match self {
            Self::Column(column) => &column.column_type,
            Self::Coalesced { column_type, .. } => column_type,
        }
    }

    pub(crate) fn width(&self) -> catalog_metadata::ColumnWidth {
        match self {
            Self::Column(column) => column.width,
            Self::Coalesced { width, .. } => *width,
        }
    }

    pub fn extend_null(&mut self) {
        match self {
            Self::Column(column) => column.column_type.nullable = true,
            Self::Coalesced { column_type, .. } => column_type.nullable = true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Straight,
    Left,
    Right,
    Full,
}

pub struct Sources<Predicate> {
    pub nodes: Vec<(SourceId, Source<Predicate>)>,
    pub roots: Vec<SourceId>,
}

impl<P> Sources<P> {
    pub fn get(&self, id: SourceId) -> Option<&Source<P>> {
        self.nodes
            .iter()
            .find(|(key, _)| *key == id)
            .map(|(_, node)| node)
    }

    pub fn root_id(&self) -> Option<SourceId> {
        let [id] = self.roots.as_slice() else {
            return None;
        };
        Some(*id)
    }

    pub fn single_root(&self) -> Option<&Source<P>> {
        self.get(self.root_id()?)
    }
}

pub enum Source<Predicate> {
    Table(RelationId),
    Join {
        kind: JoinKind,
        left: SourceId,
        right: SourceId,
        conditions: Vec<Predicate>,
        keys: Vec<JoinKey>,
    },
}

pub struct JoinKey {
    pub name: Vec<u8>,
    pub coalesced: Option<CoalescedColumn>,
}

pub struct CoalescedColumn {
    pub index: usize,
    pub left: BoundColumnRef,
    pub right: BoundColumnRef,
    pub column_type: ColumnDesc,
    pub width: ColumnWidth,
}

impl CoalescedColumn {
    pub fn value(&self) -> BoundColumnRef {
        BoundColumnRef::Coalesced {
            index: self.index,
            column_type: self.column_type.clone(),
            width: self.width,
        }
    }
}

mod bound_query;
pub use bound_query::*;

mod expression;
pub use expression::*;

pub use ::types::query::FulltextMode;

/// One fulltext predicate satisfied by a chosen index.
pub struct FulltextMatch {
    pub column: ColumnRef,
    pub search: Box<[u8]>,
}

mod predicate_rules;
pub use predicate_rules::same_comparison_type;

mod write;
pub use write::{Assignment, AssignmentValue, BoundWrite};
