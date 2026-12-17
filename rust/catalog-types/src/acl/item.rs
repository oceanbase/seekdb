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

//! The ACL item and array values, shared by every ACL algorithm.

use super::*;

/// The object types that own an ACL in PostgreSQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ObjectType {
    Column,
    Table,
    Sequence,
    Database,
    Function,
    Language,
    LargeObject,
    Schema,
    Tablespace,
    Fdw,
    ForeignServer,
    Domain,
    Type,
    ParameterAcl,
}

impl ObjectType {
    /// Every privilege that can be granted on this object type.
    pub const fn all_rights(self) -> AclMode {
        match self {
            Self::Column => ACL_ALL_RIGHTS_COLUMN,
            Self::Table => ACL_ALL_RIGHTS_RELATION,
            Self::Sequence => ACL_ALL_RIGHTS_SEQUENCE,
            Self::Database => ACL_ALL_RIGHTS_DATABASE,
            Self::Function => ACL_ALL_RIGHTS_FUNCTION,
            Self::Language => ACL_ALL_RIGHTS_LANGUAGE,
            Self::LargeObject => ACL_ALL_RIGHTS_LARGEOBJECT,
            Self::Schema => ACL_ALL_RIGHTS_SCHEMA,
            Self::Tablespace => ACL_ALL_RIGHTS_TABLESPACE,
            Self::Fdw => ACL_ALL_RIGHTS_FDW,
            Self::ForeignServer => ACL_ALL_RIGHTS_FOREIGN_SERVER,
            Self::Domain | Self::Type => ACL_ALL_RIGHTS_TYPE,
            Self::ParameterAcl => ACL_ALL_RIGHTS_PARAMETER_ACL,
        }
    }
}

/// One ACL entry.
///
/// `rights` keeps the PostgreSQL layout: privileges in the low 32 bits and
/// grant options in the high 32 bits. The zero grantee is PUBLIC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AclItem {
    pub grantee: Oid,
    pub grantor: Oid,
    pub rights: u64,
}

impl AclItem {
    /// Build an item from separate privilege and grant-option masks.
    pub const fn new(
        grantee: Oid,
        grantor: Oid,
        privileges: AclMode,
        grant_options: AclMode,
    ) -> Self {
        Self {
            grantee,
            grantor,
            rights: (privileges & PRIVILEGE_MASK) | ((grant_options & PRIVILEGE_MASK) << 32),
        }
    }

    /// Privileges held by the grantee (the low 32 bits).
    pub const fn privileges(self) -> AclMode {
        self.rights & PRIVILEGE_MASK
    }

    /// Privileges the grantee may grant to others (the high 32 bits).
    pub const fn grant_options(self) -> AclMode {
        (self.rights >> 32) & PRIVILEGE_MASK
    }

    /// Replace the privilege bits while preserving the grant-option bits.
    pub const fn with_privileges(self, privileges: AclMode) -> Self {
        Self {
            rights: (self.rights & !PRIVILEGE_MASK) | (privileges & PRIVILEGE_MASK),
            ..self
        }
    }

    /// Replace the grant-option bits while preserving the privilege bits.
    pub const fn with_grant_options(self, grant_options: AclMode) -> Self {
        Self {
            rights: (self.rights & PRIVILEGE_MASK) | ((grant_options & PRIVILEGE_MASK) << 32),
            ..self
        }
    }

    /// True when neither privileges nor grant options remain.
    pub const fn is_empty(self) -> bool {
        self.rights == 0
    }

    /// PostgreSQL orders ACL items by grantee, then grantor, then rights.
    pub const fn key(self) -> (Oid, Oid, u64) {
        (self.grantee, self.grantor, self.rights)
    }
}

/// An `aclitem[]` value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Acl(pub Vec<AclItem>);

impl Acl {
    /// The empty ACL (`{}`), which is distinct from a null ACL.
    pub const fn empty() -> Self {
        Self(Vec::new())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, AclItem> {
        self.0.iter()
    }

    pub fn push(&mut self, item: AclItem) {
        self.0.push(item);
    }

    /// Sort by grantor, then grantee. PostgreSQL keeps this order for pg_dump.
    pub fn sort(&mut self) {
        self.0.sort_by_key(|item| item.key());
    }

    /// Encode the value in the catalog's binary field format.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(4 + self.0.len() * 16);
        bytes.extend_from_slice(&(self.0.len() as u32).to_le_bytes());
        for item in &self.0 {
            bytes.extend_from_slice(&item.grantee.0.to_le_bytes());
            bytes.extend_from_slice(&item.grantor.0.to_le_bytes());
            bytes.extend_from_slice(&item.rights.to_le_bytes());
        }
        bytes
    }

    /// Decode [`Acl::encode`]. Returns `None` on truncation or trailing bytes.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let count = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
        let mut items = Vec::with_capacity(count);
        let mut offset = 4;
        for _ in 0..count {
            let grantee = u32::from_le_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?);
            offset += 4;
            let grantor = u32::from_le_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?);
            offset += 4;
            let rights = u64::from_le_bytes(bytes.get(offset..offset + 8)?.try_into().ok()?);
            offset += 8;
            items.push(AclItem {
                grantee: Oid(grantee),
                grantor: Oid(grantor),
                rights,
            });
        }
        (offset == bytes.len()).then_some(Self(items))
    }
}

impl FromIterator<AclItem> for Acl {
    fn from_iter<I: IntoIterator<Item = AclItem>>(items: I) -> Self {
        let mut acl = Self(items.into_iter().collect());
        acl.sort();
        acl
    }
}

impl IntoIterator for Acl {
    type Item = AclItem;
    type IntoIter = std::vec::IntoIter<AclItem>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}
