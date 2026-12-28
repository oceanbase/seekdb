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

use ::sql_types::ColumnDesc;
use catalog_types::ColumnWidth;

/// Position in a query scope. Each side of a self-join has its own slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RelationIndex(pub usize);

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourceId(pub usize);

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Literal {
    pub bytes: Box<[u8]>,
    pub return_type: ::sql_types::SqlType,
    pub form: LiteralForm,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LiteralForm {
    Temporal,
    Double,
    Text,
    Hex,
    Decimal,
    Bit,
    /// Member identity survives renames and sort position changes.
    EnumMember(::sql_types::Oid),
    EnumArray,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogColumnId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OutputOrdinal(pub usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ColumnIdentity {
    #[serde(skip)]
    Catalog(CatalogColumnId),
    /// Only the catalog codec uses this variant. Planner inputs use Catalog.
    Attribute(i16),
    /// An old view may still mention a changed function result attribute
    /// if the normal dependency checks were bypassed.
    #[serde(skip)]
    Stale { number: i16, current: Option<::sql_types::postgres::Oid> },
    Output(OutputOrdinal),
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Var {
    pub relation: RelationIndex,
    pub identity: ColumnIdentity,
    pub column_type: ::sql_types::ColumnDesc,
    pub width: catalog_types::ColumnWidth,
    pub generated: bool,
}

impl Var {
    pub fn catalog_id(&self) -> Option<CatalogColumnId> {
        match self.identity {
            ColumnIdentity::Catalog(id) => Some(id),
            ColumnIdentity::Attribute(_) | ColumnIdentity::Stale { .. } | ColumnIdentity::Output(_) => None,
        }
    }
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ColumnRef {
    Column(Var),
    Coalesced {
        index: usize,
        column_type: ::sql_types::ColumnDesc,
        width: catalog_types::ColumnWidth,
    },
}

impl ColumnRef {
    pub fn descriptor(&self) -> &::sql_types::ColumnDesc {
        match self {
            Self::Column(column) => &column.column_type,
            Self::Coalesced { column_type, .. } => column_type,
        }
    }

    pub fn width(&self) -> catalog_types::ColumnWidth {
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

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum JoinKind {
    Inner,
    Straight,
    Left,
    Right,
    Full,
    Anti,
}

/// Constraints on matching partition routes for an equality join.
/// A bounded interval is valid only for a single integer routing key.
#[derive(Clone, Copy)]
pub struct PartitionJoinBounds {
    pub preserve: [bool; 2],
    pub interval: Option<(i64, i64)>,
}

#[derive(serde::Serialize, serde::Deserialize)]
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

    /// Visit ranges on a null-extending side of an outer join. A range
    /// can be visited more than once across nested joins.
    pub fn visit_null_extended(&self, mut mark: impl FnMut(usize)) {
        use JoinKind::{Full, Left, Right};
        let mut pending = Vec::new();
        for (_, source) in &self.nodes {
            if let Source::Join { left, right, kind, .. } = source {
                if matches!(kind, Right | Full) { pending.push(*left); }
                if matches!(kind, Left | Full) { pending.push(*right); }
            }
        }
        while let Some(id) = pending.pop() {
            match self.get(id) {
                Some(Source::Table(table)) => mark(table.0),
                Some(Source::Join { left, right, .. }) => pending.extend([*left, *right]),
                None => {}
            }
        }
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

#[derive(serde::Serialize, serde::Deserialize)]
pub enum Source<Predicate> {
    Table(RelationIndex),
    Join {
        kind: JoinKind,
        left: SourceId,
        right: SourceId,
        conditions: Vec<Predicate>,
        keys: Vec<JoinKey>,
        #[serde(default)]
        using_alias: Option<Vec<u8>>,
    },
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct JoinKey {
    pub name: Vec<u8>,
    pub coalesced: Option<CoalescedColumn>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct CoalescedColumn {
    pub index: usize,
    pub left: ColumnRef,
    pub right: ColumnRef,
    pub column_type: ColumnDesc,
    pub width: ColumnWidth,
}

impl CoalescedColumn {
    pub fn value(&self) -> ColumnRef {
        ColumnRef::Coalesced {
            index: self.index,
            column_type: self.column_type.clone(),
            width: self.width,
        }
    }
}

mod key;
pub use key::{key_comparison, signed_key_pair};
pub mod codec;
pub mod permutation;
mod access;
mod select;
pub use select::*;
mod statement;
pub use statement::{BoundMerge, BoundStatement, QueryBlock};

mod sql_type;
pub use sql_type::common as common_result_type;

mod function;
pub use function::{
    input_collation, AtomicInsert, AtomicSelect, AtomicUpdate, Candidate, ComparisonOperator,
    Function, FunctionAssertion, FunctionBody, FunctionNotice, ParallelSafety, PlOutput,
    ProcedureRef, SqlFunction, SubjectComparison,
};

mod generated;
pub use generated::{VirtualColumns, VirtualDependency};

mod expression;
mod traversal;
mod validate;
pub use expression::*;

pub use ::sql_types::query::FulltextMode;

/// One fulltext predicate satisfied by a chosen index.
pub struct FulltextMatch {
    pub column: Var,
    pub search: Box<[u8]>,
}

mod predicate_rules;
pub use predicate_rules::same_comparison_type;

mod write;
pub use write::{Assignment, AssignmentValue, BoundWrite, DeleteRows, InsertValues, UpdateRows, ViewCheckOption, ViewColumn};

/// Context shared by initial binding and ALTER revalidation.
#[derive(Clone)]
pub enum RowExpressionKind {
    Check,
    Policy,
    Filter,
    CopyWhere,
    IndexPredicate,
    Index,
    Statistics,
    Assignment(sql_types::SqlType),
    Generated { ty: sql_types::SqlType, virtual_column: bool },
    PartitionKey,
}
