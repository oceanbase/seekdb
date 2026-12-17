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

//! PostgreSQL-compatible access-control list values.
//!
//! An ACL is an array of [`AclItem`]. Each item records a grantee, a grantor,
//! and a 64-bit rights value: the low 32 bits are privileges and the high 32
//! bits are grant options. A null ACL is represented by `Option::None` at the
//! storage boundary and means "use [`acldefault`]".

use sql_types::postgres::Oid;

/// A bitmask of privilege bits and grant-option bits.
pub type AclMode = u64;

pub const ACL_NO_RIGHTS: AclMode = 0;
pub const ACL_INSERT: AclMode = 1 << 0;
pub const ACL_SELECT: AclMode = 1 << 1;
pub const ACL_UPDATE: AclMode = 1 << 2;
pub const ACL_DELETE: AclMode = 1 << 3;
pub const ACL_TRUNCATE: AclMode = 1 << 4;
pub const ACL_REFERENCES: AclMode = 1 << 5;
pub const ACL_TRIGGER: AclMode = 1 << 6;
pub const ACL_EXECUTE: AclMode = 1 << 7;
pub const ACL_USAGE: AclMode = 1 << 8;
pub const ACL_CREATE: AclMode = 1 << 9;
pub const ACL_CREATE_TEMP: AclMode = 1 << 10;
pub const ACL_CONNECT: AclMode = 1 << 11;
pub const ACL_SET: AclMode = 1 << 12;
pub const ACL_ALTER_SYSTEM: AclMode = 1 << 13;
pub const ACL_MAINTAIN: AclMode = 1 << 14;

pub const ACL_ALL_RIGHTS_COLUMN: AclMode = ACL_INSERT | ACL_SELECT | ACL_UPDATE | ACL_REFERENCES;
pub const ACL_ALL_RIGHTS_RELATION: AclMode = ACL_INSERT
    | ACL_SELECT
    | ACL_UPDATE
    | ACL_DELETE
    | ACL_TRUNCATE
    | ACL_REFERENCES
    | ACL_TRIGGER
    | ACL_MAINTAIN;
pub const ACL_ALL_RIGHTS_SEQUENCE: AclMode = ACL_USAGE | ACL_SELECT | ACL_UPDATE;
pub const ACL_ALL_RIGHTS_DATABASE: AclMode = ACL_CREATE | ACL_CREATE_TEMP | ACL_CONNECT;
pub const ACL_ALL_RIGHTS_FDW: AclMode = ACL_USAGE;
pub const ACL_ALL_RIGHTS_FOREIGN_SERVER: AclMode = ACL_USAGE;
pub const ACL_ALL_RIGHTS_FUNCTION: AclMode = ACL_EXECUTE;
pub const ACL_ALL_RIGHTS_LANGUAGE: AclMode = ACL_USAGE;
pub const ACL_ALL_RIGHTS_LARGEOBJECT: AclMode = ACL_SELECT | ACL_UPDATE;
pub const ACL_ALL_RIGHTS_PARAMETER_ACL: AclMode = ACL_SET | ACL_ALTER_SYSTEM;
pub const ACL_ALL_RIGHTS_SCHEMA: AclMode = ACL_USAGE | ACL_CREATE;
pub const ACL_ALL_RIGHTS_TABLESPACE: AclMode = ACL_CREATE;
pub const ACL_ALL_RIGHTS_TYPE: AclMode = ACL_USAGE;

/// PostgreSQL uses OID 0 for the pseudo-role PUBLIC.
pub const ACL_ID_PUBLIC: Oid = Oid(0);

const PRIVILEGE_MASK: AclMode = 0xFFFF_FFFF;
const OPTION_MASK: AclMode = PRIVILEGE_MASK << 32;

mod item;
mod mask;
mod text;
mod update;

pub use item::{Acl, AclItem, ObjectType};
pub use mask::{acldefault, aclmask};
pub use text::{acl_in, acl_out, aclitem_in, aclitem_out};
pub use update::{
    AclDropBehavior, AclError, AclModeChg, aclconcat, aclequal, aclmembers, aclmerge, aclupdate,
};

#[cfg(test)]
mod tests;
