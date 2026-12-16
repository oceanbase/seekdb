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

//! Catalog relation metadata and historical record interpretation.

pub mod acl;
pub mod change;
pub mod column_history;
pub mod grants;
pub mod integer_defaults;
pub mod native_table;
pub mod revision;

mod column_width;
pub use column_width::{integer_display_precision, ColumnWidth};
pub use sql_types::ColumnDesc;
pub use charset::TextCollation;
use std::num::NonZeroU64;

pub use acl::{
    acl_in, acl_out, aclconcat, acldefault, aclequal, aclitem_in, aclitem_out, aclmask, aclmembers,
    aclmerge, aclupdate, Acl, AclDropBehavior, AclError, AclItem, AclMode, AclModeChg, ObjectType,
    ACL_ALL_RIGHTS_COLUMN, ACL_ALL_RIGHTS_DATABASE, ACL_ALL_RIGHTS_FDW,
    ACL_ALL_RIGHTS_FOREIGN_SERVER, ACL_ALL_RIGHTS_FUNCTION, ACL_ALL_RIGHTS_LANGUAGE,
    ACL_ALL_RIGHTS_LARGEOBJECT, ACL_ALL_RIGHTS_PARAMETER_ACL, ACL_ALL_RIGHTS_RELATION,
    ACL_ALL_RIGHTS_SCHEMA, ACL_ALL_RIGHTS_SEQUENCE, ACL_ALL_RIGHTS_TABLESPACE, ACL_ALL_RIGHTS_TYPE,
    ACL_ALTER_SYSTEM, ACL_CONNECT, ACL_CREATE, ACL_CREATE_TEMP, ACL_DELETE, ACL_EXECUTE,
    ACL_ID_PUBLIC, ACL_INSERT, ACL_MAINTAIN, ACL_NO_RIGHTS, ACL_REFERENCES, ACL_SELECT, ACL_SET,
    ACL_TRIGGER, ACL_TRUNCATE, ACL_UPDATE, ACL_USAGE,
};
pub use sql_types::postgres::Oid;

#[derive(Clone, Copy)]
pub struct TableName<'a> {
    pub schema_explicit: bool,
    pub schema: &'a [u8],
    pub name: &'a [u8],
}

pub enum RelationLookup {
    Table(Table),
    View(View),
    Missing,
    Unsupported,
}

#[derive(Clone)]
pub struct Table {
    pub schema: Vec<u8>,
    pub id: Oid,
    pub version: NonZeroU64,
    pub has_triggers: bool,
    pub columns: Vec<Column>,
}

pub struct AnnIndex {
    pub id: Oid,
    pub version: NonZeroU64,
    pub name: Vec<u8>,
    pub column: u64,
    pub dimension: u16,
}

pub struct FulltextIndex {
    pub id: Oid,
    pub version: NonZeroU64,
    pub name: Vec<u8>,
    pub column: u64,
}

pub struct View {
    pub id: Oid,
    pub version: NonZeroU64,
    pub definition: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ColumnVisibility {
    Visible,
    Invisible,
    Hidden,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Column {
    pub id: u64,
    pub name: Vec<u8>,
    pub visibility: ColumnVisibility,
    pub not_null_for_read: bool,
    pub auto_increment: bool,
    pub generated: bool,
    pub column_type: ColumnDesc,
    pub width: ColumnWidth,
}

pub fn name_matches(sensitive: bool, name: &[u8], other: &[u8]) -> bool {
    if sensitive {
        name == other
    } else {
        name.eq_ignore_ascii_case(other)
    }
}

#[cfg(test)]
mod identifier_tests {
    use super::name_matches;

    #[test]
    fn insensitive_names_fold_only_ascii() {
        assert!(name_matches(false, b"Items", b"items"));
        assert!(!name_matches(true, b"Items", b"items"));
        for (left, right) in [("É", "é"), ("e", "é"), ("ß", "SS"), ("a", "a ")] {
            assert!(!name_matches(false, left.as_bytes(), right.as_bytes()));
        }
    }
}
