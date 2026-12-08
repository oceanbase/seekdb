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

use sql_types::column::ColumnType;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelationId(pub usize);

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SourceId(pub usize);

#[derive(Clone, PartialEq)]
pub struct BoundLiteral {
    pub bytes: Box<[u8]>,
    pub ty: ColumnType,
    pub form: LiteralForm,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LiteralForm {
    Double,
    Text,
    Hex,
    Decimal,
}

#[derive(Clone, Copy, PartialEq)]
pub struct ColumnRef {
    pub relation: RelationId,
    /// Catalog column identifier for a base table, output ordinal for a derived table.
    pub id: u64,
    pub ty: ColumnType,
    pub generated: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ValueRef {
    Column(ColumnRef),
    Coalesced { index: usize, ty: ColumnType },
}

impl ValueRef {
    pub fn ty(self) -> ColumnType {
        match self {
            Self::Column(column) => column.ty,
            Self::Coalesced { ty, .. } => ty,
        }
    }

    pub fn extend_null(&mut self) {
        match self {
            Self::Column(column) => column.ty.nullable = true,
            Self::Coalesced { ty, .. } => ty.nullable = true,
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
    pub left: ValueRef,
    pub right: ValueRef,
    pub ty: ColumnType,
}

impl CoalescedColumn {
    pub fn value(&self) -> ValueRef {
        ValueRef::Coalesced {
            index: self.index,
            ty: self.ty,
        }
    }
}

mod expression;
pub use expression::*;

/// An ascending approximate L2 ordering over a bound vector column.
pub struct AnnOrder {
    pub column: ColumnRef,
    pub vector: Box<[f32]>,
    pub ef_search: Option<u32>,
}

/// Bound relational input for native read planning, independent of the binder.
pub struct FulltextMatch {
    pub column: ColumnRef,
    pub search: Box<[u8]>,
}

/// Bound relational input for native read planning, independent of the binder.
pub struct LogicalQuery<'sql> {
    pub sources: Sources<Predicate>,
    pub filter: Vec<Predicate>,
    pub projection: Vec<OutputColumn<'sql>>,
    pub limit: Option<BoundLimit>,
    pub ann: Option<AnnOrder>,
    pub fulltext: Option<FulltextMatch>,
}

mod predicate_rules;
pub use predicate_rules::same_comparison_type;

mod write;
pub use write::{Assignment, AssignmentValue, LogicalWrite};
