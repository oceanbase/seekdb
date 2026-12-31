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

//! Physical row and index layouts shared by relation descriptors and row operations.

use storage_row::TabletId;
pub use storage_row::RowKey;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IndexEncoding {
    Signed,
    Tuple,
    JsonbPath,
    JsonbOps,
    Trigram,
    IntArray,
    TextPrefix,
    ExclusionOps(sql_types::postgres::ExclusionOps),
    ScalarHash,
    BigEndianPrefix,
    NamePrefix,
    PackedColumn,
    PackedOid,
}

impl IndexEncoding {
    pub fn jsonb_class(&self) -> Option<json::postgres::gin::Class> {
        use json::postgres::gin::Class;
        match self {
            Self::JsonbOps => Some(Class::Ops),
            Self::JsonbPath => Some(Class::Path),
            _ => None,
        }
    }

    pub fn inverted(self) -> bool {
        matches!(self, Self::JsonbOps | Self::JsonbPath | Self::Trigram | Self::IntArray)
    }
}

/// The base write and every maintained index for a single physical leaf.
pub struct LeafStorage {
    pub base: storage_row::WriteTarget,
    /// Only valid indexes may answer reads or serve as conflict arbiters.
    pub indexes: Vec<IndexTarget>,
    /// Catalog-owned indexes under construction or left by a failed build.
    pub write_only: Vec<IndexTarget>,
    pub codec: RowCodec,
}

pub struct IndexTarget {
    pub predicate: Option<RowExpression>,
    pub parts: Vec<KeyPart>,
    pub tablet: TabletId,
    pub column: u64,
    pub encoding: IndexEncoding,
    pub unique: bool,
    pub nulls_not_distinct: bool,
}

mod trigram;
pub use trigram::like_trigram;
mod keys;
pub use keys::{decode_signed, key, scalar_hash, append as append_key, CoveringKey, equality_key, integer_array, not_distinct_key, KeyFormat, KeyOrder, KeyPart, RecordKey, UniqueProbe};
mod expression;
pub use expression::{RowCall, RowExpression, RowTransform};
mod codec;
mod toast;

pub use codec::{decode_default, set_missing_value, row_key, RowCodec};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("unsupported row operation")]
    Unsupported,
    #[error("column does not exist")]
    UnknownColumn,
    #[error("row type of datum tuple was altered after the datum's creation")]
    DatumVersionMismatch,
    #[error("invalid row value")]
    InvalidRow,
    #[error("numeric value out of range")]
    NumericOverflow,
    #[error("row exceeds the storage size limit")]
    RowTooLarge,
    #[error("null value in non-nullable column")]
    NotNull { slot: usize },
    #[error("duplicate key")]
    DuplicateKey { tablet: TabletId },
    #[error("conflicting exclusion key")]
    ExclusionConflict { tablet: TabletId, attempted: Vec<String>, existing: Vec<String> },
    #[error("row storage failed: {0}")]
    Engine(error::Error),
}

impl From<values::Error> for Error {
    fn from(error: values::Error) -> Self {
        match error {
            values::Error::DatumVersionMismatch => Self::DatumVersionMismatch,
            _ => Self::InvalidRow,
        }
    }
}
