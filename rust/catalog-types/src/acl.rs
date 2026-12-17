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

/// How [`aclupdate`] combines a new item with an existing item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AclModeChg {
    Add,
    Del,
    Eql,
}

/// Whether a revoke cascades to dependent grants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AclDropBehavior {
    Restrict,
    Cascade,
}

/// Compute the privilege and grant-option bits held by `role` on an object.
///
/// `has_privs` answers "does the current role hold the privileges of this
/// OID?". Keeping the role-membership closure outside this pure function lets
/// the catalog layer supply `RoleSet::has_privs_of`.
pub fn aclmask(
    acl: &Acl,
    role: Oid,
    owner: Oid,
    mask: AclMode,
    has_privs: &dyn Fn(Oid) -> bool,
) -> AclMode {
    if mask == 0 {
        return 0;
    }
    let mut result = 0;
    // The owner implicitly holds every grant option.
    if (mask & OPTION_MASK) != 0 && has_privs(owner) {
        result = mask & OPTION_MASK;
        if result == mask {
            return result;
        }
    }
    // Privileges granted directly to the role or to PUBLIC.
    for item in acl.iter() {
        if item.grantee == ACL_ID_PUBLIC || item.grantee == role {
            result |= item.rights & mask;
            if result == mask {
                return result;
            }
        }
    }
    // Privileges inherited through role memberships.
    let mut remaining = mask & !result;
    for item in acl.iter() {
        if item.grantee == ACL_ID_PUBLIC || item.grantee == role {
            continue;
        }
        if (item.rights & remaining) != 0 && has_privs(item.grantee) {
            result |= item.rights & mask;
            if result == mask {
                return result;
            }
            remaining = mask & !result;
        }
    }
    result
}

/// The hard-wired default ACL for a new object, before `pg_default_acl`.
pub fn acldefault(objtype: ObjectType, owner: Oid) -> Acl {
    let (world, owner_rights) = match objtype {
        ObjectType::Column => (ACL_NO_RIGHTS, ACL_NO_RIGHTS),
        ObjectType::Table | ObjectType::Sequence => (ACL_NO_RIGHTS, objtype.all_rights()),
        ObjectType::Database => (ACL_CREATE_TEMP | ACL_CONNECT, ACL_ALL_RIGHTS_DATABASE),
        ObjectType::Function => (ACL_EXECUTE, ACL_ALL_RIGHTS_FUNCTION),
        ObjectType::Language => (ACL_USAGE, ACL_ALL_RIGHTS_LANGUAGE),
        ObjectType::LargeObject => (ACL_NO_RIGHTS, ACL_ALL_RIGHTS_LARGEOBJECT),
        ObjectType::Schema => (ACL_NO_RIGHTS, ACL_ALL_RIGHTS_SCHEMA),
        ObjectType::Tablespace => (ACL_NO_RIGHTS, ACL_ALL_RIGHTS_TABLESPACE),
        ObjectType::Fdw => (ACL_NO_RIGHTS, ACL_ALL_RIGHTS_FDW),
        ObjectType::ForeignServer => (ACL_NO_RIGHTS, ACL_ALL_RIGHTS_FOREIGN_SERVER),
        ObjectType::Domain | ObjectType::Type => (ACL_USAGE, ACL_ALL_RIGHTS_TYPE),
        ObjectType::ParameterAcl => (ACL_NO_RIGHTS, ACL_ALL_RIGHTS_PARAMETER_ACL),
    };
    let mut acl = Acl::empty();
    if world != ACL_NO_RIGHTS {
        acl.push(AclItem::new(ACL_ID_PUBLIC, owner, world, 0));
    }
    if owner_rights != ACL_NO_RIGHTS {
        acl.push(AclItem::new(owner, owner, owner_rights, 0));
    }
    acl.sort();
    acl
}

/// Why [`aclupdate`] refused a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AclError {
    /// A revoked grant option was already passed on to other roles.
    /// PostgreSQL reports `dependent_objects_still_exist` and hints at
    /// `CASCADE`.
    DependentPrivileges,
}

impl std::fmt::Display for AclError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DependentPrivileges => write!(f, "dependent privileges exist"),
        }
    }
}

impl std::error::Error for AclError {}

/// Add, remove, or replace one item in an ACL, as PostgreSQL's `aclupdate`
/// does.
///
/// Revoking a grant option abandons whatever the grantee granted through
/// it. Under [`AclDropBehavior::Restrict`] that is [`AclError::DependentPrivileges`];
/// under [`AclDropBehavior::Cascade`] the downstream privileges are revoked
/// too. `has_privs` answers "does the grantee hold the privileges of this
/// OID?", so options it still holds through a membership are not abandoned.
pub fn aclupdate(
    old: &Acl,
    item: AclItem,
    modechg: AclModeChg,
    owner: Oid,
    behavior: AclDropBehavior,
    has_privs: &dyn Fn(Oid) -> bool,
) -> Result<Acl, AclError> {
    let mut new = old.clone();
    let existing = new
        .0
        .iter_mut()
        .find(|candidate| candidate.grantee == item.grantee && candidate.grantor == item.grantor);
    let old_goptions;
    let new_goptions;
    match (modechg, existing) {
        (AclModeChg::Add, Some(existing)) => {
            old_goptions = existing.grant_options();
            existing.rights |= item.rights;
            new_goptions = existing.grant_options();
        }
        (AclModeChg::Add, None) => {
            old_goptions = 0;
            new_goptions = item.grant_options();
            new.push(item);
        }
        (AclModeChg::Del, Some(existing)) => {
            old_goptions = existing.grant_options();
            existing.rights &= !item.rights;
            new_goptions = existing.grant_options();
            if existing.is_empty() {
                new.0.retain(|candidate| {
                    !(candidate.grantee == item.grantee && candidate.grantor == item.grantor)
                });
            }
        }
        (AclModeChg::Del, None) => {
            old_goptions = 0;
            new_goptions = 0;
        }
        (AclModeChg::Eql, Some(existing)) => {
            old_goptions = existing.grant_options();
            existing.rights = item.rights;
            new_goptions = existing.grant_options();
        }
        (AclModeChg::Eql, None) => {
            old_goptions = 0;
            new_goptions = item.grant_options();
            new.push(item);
        }
    }
    if (old_goptions & !new_goptions) != 0 {
        recursive_revoke(
            &mut new,
            item.grantee,
            old_goptions & !new_goptions,
            owner,
            behavior,
            has_privs,
        )?;
    }
    new.sort();
    Ok(new)
}

/// Remove the privileges `grantee` granted through the grant options in
/// `revoke_privs`, which it is losing. Mirrors PostgreSQL's
/// `recursive_revoke`.
fn recursive_revoke(
    acl: &mut Acl,
    grantee: Oid,
    revoke_privs: AclMode,
    owner: Oid,
    behavior: AclDropBehavior,
    has_privs: &dyn Fn(Oid) -> bool,
) -> Result<(), AclError> {
    // The owner can never truly lose grant options.
    if grantee == owner {
        return Ok(());
    }
    // Options the grantee still holds through another grantor or a
    // membership are not abandoned.
    let still_has = aclmask(acl, grantee, owner, revoke_privs << 32, has_privs) >> 32;
    let revoke_privs = revoke_privs & !still_has;
    if revoke_privs == 0 {
        return Ok(());
    }
    while let Some(index) = acl.0.iter().position(|candidate| {
        candidate.grantor == grantee && (candidate.privileges() & revoke_privs) != 0
    }) {
        if behavior == AclDropBehavior::Restrict {
            return Err(AclError::DependentPrivileges);
        }
        let downstream = acl.0[index];
        let change = AclItem::new(downstream.grantee, grantee, revoke_privs, revoke_privs);
        *acl = aclupdate(acl, change, AclModeChg::Del, owner, behavior, has_privs)?;
    }
    Ok(())
}

/// Concatenate two ACLs and sort the result.
pub fn aclconcat(left: &Acl, right: &Acl) -> Acl {
    let mut acl = left.clone();
    acl.0.extend(right.0.iter().copied());
    acl.sort();
    acl
}

/// Merge `right` into `left` with additive semantics.
///
/// Adding never abandons privileges, so unlike [`aclupdate`] this cannot
/// fail; `owner` is kept for signature parity with PostgreSQL.
pub fn aclmerge(left: &Acl, right: &Acl, _owner: Oid) -> Acl {
    let mut acl = left.clone();
    for item in right.iter() {
        match acl.0.iter_mut().find(|candidate| {
            candidate.grantee == item.grantee && candidate.grantor == item.grantor
        }) {
            Some(existing) => existing.rights |= item.rights,
            None => acl.0.push(*item),
        }
    }
    acl.sort();
    acl
}

/// Compare two ACLs after normalizing their item order.
pub fn aclequal(left: &Acl, right: &Acl) -> bool {
    let mut left = left.clone();
    let mut right = right.clone();
    left.sort();
    right.sort();
    left == right
}

/// Every non-PUBLIC role mentioned as a grantee or grantor.
pub fn aclmembers(acl: &Acl) -> Vec<Oid> {
    let mut roles: Vec<Oid> = acl
        .iter()
        .flat_map(|item| [item.grantee, item.grantor])
        .filter(|oid| *oid != ACL_ID_PUBLIC)
        .collect();
    roles.sort();
    roles.dedup();
    roles
}

/// Privilege code characters in PostgreSQL's `ACL_ALL_RIGHTS_STR` order.
const ACL_ALL_RIGHTS_PAIRS: &[(AclMode, char)] = &[
    (ACL_INSERT, 'a'),
    (ACL_SELECT, 'r'),
    (ACL_UPDATE, 'w'),
    (ACL_DELETE, 'd'),
    (ACL_TRUNCATE, 'D'),
    (ACL_REFERENCES, 'x'),
    (ACL_TRIGGER, 't'),
    (ACL_EXECUTE, 'X'),
    (ACL_USAGE, 'U'),
    (ACL_CREATE, 'C'),
    (ACL_CREATE_TEMP, 'T'),
    (ACL_CONNECT, 'c'),
    (ACL_SET, 's'),
    (ACL_ALTER_SYSTEM, 'A'),
    (ACL_MAINTAIN, 'm'),
];

/// Render one item as `grantee=privs/grantor`.
///
/// An empty grantee is PUBLIC. A `*` follows a privilege character when the
/// item also holds the grant option for that privilege.
pub fn aclitem_out(item: &AclItem, role_name: &dyn Fn(Oid) -> String) -> String {
    let grantee = if item.grantee == ACL_ID_PUBLIC {
        String::new()
    } else {
        quote_identifier(&role_name(item.grantee))
    };
    let mut privileges = String::new();
    for (bit, code) in ACL_ALL_RIGHTS_PAIRS {
        if item.privileges() & bit != 0 {
            privileges.push(*code);
            if item.grant_options() & bit != 0 {
                privileges.push('*');
            }
        }
    }
    format!(
        "{grantee}={privileges}/{}",
        quote_identifier(&role_name(item.grantor))
    )
}

/// Parse one `grantee=privs/grantor` item.
pub fn aclitem_in(text: &str, role_oid: &dyn Fn(&str) -> Option<Oid>) -> Option<AclItem> {
    let (grantee, rest) = text.split_once('=')?;
    let (privileges, grantor) = rest.split_once('/')?;
    let grantee = if grantee.is_empty() {
        ACL_ID_PUBLIC
    } else {
        role_oid(&unquote_identifier(grantee)?)?
    };
    let grantor = role_oid(&unquote_identifier(grantor)?)?;
    let mut rights = 0u64;
    let mut codes = privileges.chars().peekable();
    while let Some(code) = codes.next() {
        let bit = ACL_ALL_RIGHTS_PAIRS
            .iter()
            .find(|(_, candidate)| *candidate == code)
            .map(|(bit, _)| *bit)?;
        let grant_option = codes.peek() == Some(&'*');
        if grant_option {
            codes.next();
        }
        // `r*` means the privilege and its grant option.
        rights |= bit;
        if grant_option {
            rights |= bit << 32;
        }
    }
    Some(AclItem {
        grantee,
        grantor,
        rights,
    })
}

/// Render an ACL array as `{item,item}`.
pub fn acl_out(acl: &Acl, role_name: &dyn Fn(Oid) -> String) -> String {
    let items: Vec<String> = acl
        .iter()
        .map(|item| aclitem_out(item, role_name))
        .collect();
    format!("{{{}}}", items.join(","))
}

/// Parse an ACL array in `{item,item}` form.
pub fn acl_in(text: &str, role_oid: &dyn Fn(&str) -> Option<Oid>) -> Option<Acl> {
    let inner = text.trim().strip_prefix('{')?.strip_suffix('}')?;
    if inner.trim().is_empty() {
        return Some(Acl::empty());
    }
    let mut acl = Acl::empty();
    for item in inner.split(',') {
        acl.push(aclitem_in(item.trim(), role_oid)?);
    }
    acl.sort();
    Some(acl)
}

fn quote_identifier(name: &str) -> String {
    let simple = !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if simple {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

fn unquote_identifier(text: &str) -> Option<String> {
    match text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        Some(inner) => Some(inner.replace("\"\"", "\"")),
        None => Some(text.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_memberships(_: Oid) -> bool {
        false
    }

    fn role(oid: u32) -> Oid {
        Oid(oid)
    }

    fn name(oid: Oid) -> String {
        match oid.0 {
            0 => String::new(),
            10 => "root".into(),
            20 => "alice".into(),
            30 => "bob".into(),
            40 => "odd role".into(),
            _ => format!("role{}", oid.0),
        }
    }

    fn oid(name: &str) -> Option<Oid> {
        match name {
            "" => Some(ACL_ID_PUBLIC),
            "root" => Some(role(10)),
            "alice" => Some(role(20)),
            "bob" => Some(role(30)),
            "odd role" => Some(role(40)),
            _ => None,
        }
    }

    #[test]
    fn privilege_bits_match_postgres() {
        assert_eq!(ACL_INSERT, 1 << 0);
        assert_eq!(ACL_SELECT, 1 << 1);
        assert_eq!(ACL_UPDATE, 1 << 2);
        assert_eq!(ACL_DELETE, 1 << 3);
        assert_eq!(ACL_TRUNCATE, 1 << 4);
        assert_eq!(ACL_REFERENCES, 1 << 5);
        assert_eq!(ACL_TRIGGER, 1 << 6);
        assert_eq!(ACL_EXECUTE, 1 << 7);
        assert_eq!(ACL_USAGE, 1 << 8);
        assert_eq!(ACL_CREATE, 1 << 9);
        assert_eq!(ACL_CREATE_TEMP, 1 << 10);
        assert_eq!(ACL_CONNECT, 1 << 11);
        assert_eq!(ACL_SET, 1 << 12);
        assert_eq!(ACL_ALTER_SYSTEM, 1 << 13);
        assert_eq!(ACL_MAINTAIN, 1 << 14);
        assert_eq!(ACL_ALL_RIGHTS_RELATION & ACL_EXECUTE, 0);
        assert_eq!(
            ACL_ALL_RIGHTS_DATABASE,
            ACL_CREATE | ACL_CREATE_TEMP | ACL_CONNECT
        );
        assert_eq!(ACL_ALL_RIGHTS_SCHEMA, ACL_USAGE | ACL_CREATE);
        assert_eq!(
            ACL_ALL_RIGHTS_COLUMN,
            ACL_INSERT | ACL_SELECT | ACL_UPDATE | ACL_REFERENCES
        );
    }

    #[test]
    fn acl_item_separates_privileges_from_grant_options() {
        let item = AclItem::new(role(20), role(10), ACL_SELECT | ACL_INSERT, ACL_SELECT);
        assert_eq!(item.privileges(), ACL_SELECT | ACL_INSERT);
        assert_eq!(item.grant_options(), ACL_SELECT);
        assert_eq!(item.with_privileges(ACL_UPDATE).privileges(), ACL_UPDATE);
        assert_eq!(
            item.with_grant_options(ACL_INSERT).grant_options(),
            ACL_INSERT
        );
        assert!(!item.is_empty());
        assert!(AclItem::new(role(20), role(10), 0, 0).is_empty());
    }

    #[test]
    fn acl_default_table_gives_owner_everything_and_public_nothing() {
        let acl = acldefault(ObjectType::Table, role(10));
        assert_eq!(
            acl,
            Acl::from_iter([AclItem::new(role(10), role(10), ACL_ALL_RIGHTS_RELATION, 0)])
        );
    }

    #[test]
    fn acl_default_database_grants_public_connect_and_temp() {
        let acl = acldefault(ObjectType::Database, role(10));
        assert_eq!(
            acl,
            Acl::from_iter([
                AclItem::new(ACL_ID_PUBLIC, role(10), ACL_CREATE_TEMP | ACL_CONNECT, 0),
                AclItem::new(role(10), role(10), ACL_ALL_RIGHTS_DATABASE, 0),
            ])
        );
    }

    #[test]
    fn acl_default_function_grants_public_execute() {
        let acl = acldefault(ObjectType::Function, role(10));
        assert_eq!(
            acl,
            Acl::from_iter([
                AclItem::new(ACL_ID_PUBLIC, role(10), ACL_EXECUTE, 0),
                AclItem::new(role(10), role(10), ACL_ALL_RIGHTS_FUNCTION, 0),
            ])
        );
    }

    #[test]
    fn acl_default_column_is_empty() {
        assert_eq!(acldefault(ObjectType::Column, role(10)), Acl::empty());
    }

    #[test]
    fn acl_mask_combines_public_direct_and_inherited_grants() {
        let acl = Acl::from_iter([
            AclItem::new(ACL_ID_PUBLIC, role(10), ACL_SELECT, 0),
            AclItem::new(role(20), role(10), ACL_INSERT, ACL_INSERT),
            AclItem::new(role(30), role(10), ACL_UPDATE, 0),
        ]);
        let direct = aclmask(&acl, role(20), role(10), ACL_SELECT | ACL_INSERT, &|oid| {
            oid == role(20)
        });
        assert_eq!(direct, ACL_SELECT | ACL_INSERT);
        let inherited = aclmask(&acl, role(20), role(10), ACL_UPDATE, &|oid| {
            oid == role(20) || oid == role(30)
        });
        assert_eq!(inherited, ACL_UPDATE);
        let denied = aclmask(&acl, role(20), role(10), ACL_DELETE, &|oid| oid == role(20));
        assert_eq!(denied, 0);
    }

    #[test]
    fn acl_mask_owner_implicitly_holds_every_grant_option() {
        let acl = Acl::from_iter([AclItem::new(role(20), role(10), ACL_SELECT, 0)]);
        let mask = ACL_SELECT << 32;
        assert_eq!(
            aclmask(&acl, role(10), role(10), mask, &|oid| oid == role(10)),
            mask
        );
        assert_eq!(
            aclmask(&acl, role(20), role(10), mask, &|oid| oid == role(20)),
            0
        );
    }

    #[test]
    fn acl_update_add_del_and_eql() {
        let mut acl = Acl::from_iter([AclItem::new(role(20), role(10), ACL_SELECT, 0)]);
        acl = aclupdate(
            &acl,
            AclItem::new(role(20), role(10), ACL_INSERT, ACL_INSERT),
            AclModeChg::Add,
            role(10),
            AclDropBehavior::Restrict,
            &no_memberships,
        )
        .unwrap();
        assert_eq!(
            acl,
            Acl::from_iter([AclItem::new(
                role(20),
                role(10),
                ACL_SELECT | ACL_INSERT,
                ACL_INSERT
            )])
        );
        acl = aclupdate(
            &acl,
            AclItem::new(role(20), role(10), ACL_INSERT, ACL_INSERT),
            AclModeChg::Del,
            role(10),
            AclDropBehavior::Restrict,
            &no_memberships,
        )
        .unwrap();
        assert_eq!(
            acl,
            Acl::from_iter([AclItem::new(role(20), role(10), ACL_SELECT, 0)])
        );
        acl = aclupdate(
            &acl,
            AclItem::new(role(20), role(10), ACL_UPDATE, 0),
            AclModeChg::Eql,
            role(10),
            AclDropBehavior::Restrict,
            &no_memberships,
        )
        .unwrap();
        assert_eq!(
            acl,
            Acl::from_iter([AclItem::new(role(20), role(10), ACL_UPDATE, 0)])
        );
    }

    #[test]
    fn acl_update_removes_an_item_that_becomes_empty() {
        let acl = Acl::from_iter([AclItem::new(role(20), role(10), ACL_SELECT, 0)]);
        let acl = aclupdate(
            &acl,
            AclItem::new(role(20), role(10), ACL_SELECT, 0),
            AclModeChg::Del,
            role(10),
            AclDropBehavior::Restrict,
            &no_memberships,
        )
        .unwrap();
        assert_eq!(acl, Acl::empty());
    }

    /// root granted SELECT with option to alice, who passed it to bob.
    fn passed_on() -> Acl {
        Acl::from_iter([
            AclItem::new(role(10), role(10), ACL_ALL_RIGHTS_RELATION, 0),
            AclItem::new(role(20), role(10), ACL_SELECT, ACL_SELECT),
            AclItem::new(role(30), role(20), ACL_SELECT, 0),
        ])
    }

    #[test]
    fn revoke_restricted_refuses_to_abandon_passed_on_privileges() {
        let error = aclupdate(
            &passed_on(),
            AclItem::new(role(20), role(10), ACL_SELECT, ACL_SELECT),
            AclModeChg::Del,
            role(10),
            AclDropBehavior::Restrict,
            &no_memberships,
        )
        .unwrap_err();
        assert_eq!(error, AclError::DependentPrivileges);
    }

    #[test]
    fn revoke_cascaded_drops_passed_on_privileges() {
        let acl = aclupdate(
            &passed_on(),
            AclItem::new(role(20), role(10), ACL_SELECT, ACL_SELECT),
            AclModeChg::Del,
            role(10),
            AclDropBehavior::Cascade,
            &no_memberships,
        )
        .unwrap();
        assert_eq!(
            acl,
            Acl::from_iter([AclItem::new(role(10), role(10), ACL_ALL_RIGHTS_RELATION, 0)])
        );
    }

    #[test]
    fn revoke_cascaded_keeps_what_the_grantee_still_holds_via_membership() {
        // alice is also a member of carol, who holds the same option, so
        // revoking root's grant does not abandon bob's privilege.
        let memberships = |oid: Oid| oid == role(20) || oid == role(40);
        let mut acl = passed_on();
        acl.push(AclItem::new(role(40), role(10), ACL_SELECT, ACL_SELECT));
        let acl = aclupdate(
            &acl,
            AclItem::new(role(20), role(10), ACL_SELECT, ACL_SELECT),
            AclModeChg::Del,
            role(10),
            AclDropBehavior::Cascade,
            &memberships,
        )
        .unwrap();
        assert_eq!(
            acl,
            Acl::from_iter([
                AclItem::new(role(10), role(10), ACL_ALL_RIGHTS_RELATION, 0),
                AclItem::new(role(30), role(20), ACL_SELECT, 0),
                AclItem::new(role(40), role(10), ACL_SELECT, ACL_SELECT),
            ])
        );
    }

    #[test]
    fn revoking_from_the_owner_never_cascades() {
        let acl = aclupdate(
            &passed_on(),
            AclItem::new(role(10), role(10), ACL_ALL_RIGHTS_RELATION, 0),
            AclModeChg::Del,
            role(10),
            AclDropBehavior::Restrict,
            &no_memberships,
        )
        .unwrap();
        assert_eq!(
            acl,
            Acl::from_iter([
                AclItem::new(role(20), role(10), ACL_SELECT, ACL_SELECT),
                AclItem::new(role(30), role(20), ACL_SELECT, 0),
            ])
        );
    }

    #[test]
    fn revoking_only_the_privilege_never_cascades() {
        // Without the option bit nothing was abandoned, so RESTRICT is fine.
        let acl = aclupdate(
            &passed_on(),
            AclItem::new(role(20), role(10), ACL_SELECT, 0),
            AclModeChg::Del,
            role(10),
            AclDropBehavior::Restrict,
            &no_memberships,
        )
        .unwrap();
        assert_eq!(
            acl,
            Acl::from_iter([
                AclItem::new(role(10), role(10), ACL_ALL_RIGHTS_RELATION, 0),
                AclItem::new(role(20), role(10), 0, ACL_SELECT),
                AclItem::new(role(30), role(20), ACL_SELECT, 0),
            ])
        );
    }

    #[test]
    fn acl_item_text_round_trip() {
        let item = AclItem::new(role(20), role(10), ACL_SELECT | ACL_INSERT, ACL_SELECT);
        assert_eq!(aclitem_out(&item, &name), "alice=ar*/root");
        assert_eq!(aclitem_in("alice=ar*/root", &oid), Some(item));
        assert_eq!(
            aclitem_out(&AclItem::new(ACL_ID_PUBLIC, role(10), ACL_SELECT, 0), &name),
            "=r/root"
        );
        assert_eq!(
            aclitem_in("=r/root", &oid),
            Some(AclItem::new(ACL_ID_PUBLIC, role(10), ACL_SELECT, 0))
        );
    }

    #[test]
    fn acl_array_text_round_trip() {
        let acl = Acl::from_iter([
            AclItem::new(ACL_ID_PUBLIC, role(10), ACL_SELECT, 0),
            AclItem::new(role(20), role(10), ACL_SELECT | ACL_INSERT, ACL_SELECT),
            AclItem::new(role(40), role(10), ACL_UPDATE, 0),
        ]);
        let text = acl_out(&acl, &name);
        assert_eq!(text, "{=r/root,alice=ar*/root,\"odd role\"=w/root}");
        assert_eq!(acl_in(&text, &oid), Some(acl));
        assert_eq!(acl_in("{}", &oid), Some(Acl::empty()));
    }

    #[test]
    fn acl_text_rejects_unknown_roles_and_privileges() {
        assert!(aclitem_in("alice=q/root", &oid).is_none());
        assert!(aclitem_in("missing=r/root", &oid).is_none());
        assert!(acl_in("{alice=r/root}", &oid).is_some());
    }

    #[test]
    fn acl_binary_round_trip() {
        let acl = Acl::from_iter([
            AclItem::new(ACL_ID_PUBLIC, role(10), ACL_SELECT, 0),
            AclItem::new(role(20), role(10), ACL_SELECT | ACL_INSERT, ACL_SELECT),
        ]);
        let bytes = acl.encode();
        assert_eq!(Acl::decode(&bytes), Some(acl));
        assert_eq!(Acl::decode(&bytes[..bytes.len() - 1]), None);
        assert_eq!(Acl::decode(&[]), None);
    }

    #[test]
    fn acl_members_excludes_public_and_dedups() {
        let acl = Acl::from_iter([
            AclItem::new(ACL_ID_PUBLIC, role(10), ACL_SELECT, 0),
            AclItem::new(role(20), role(10), ACL_INSERT, 0),
            AclItem::new(role(20), role(30), ACL_UPDATE, 0),
        ]);
        assert_eq!(aclmembers(&acl), [role(10), role(20), role(30)]);
    }

    #[test]
    fn acl_concat_and_merge() {
        let left = Acl::from_iter([AclItem::new(role(20), role(10), ACL_SELECT, 0)]);
        let right = Acl::from_iter([AclItem::new(role(20), role(10), ACL_INSERT, 0)]);
        assert_eq!(
            aclconcat(&left, &right),
            Acl::from_iter([
                AclItem::new(role(20), role(10), ACL_INSERT, 0),
                AclItem::new(role(20), role(10), ACL_SELECT, 0),
            ])
        );
        assert_eq!(
            aclmerge(&left, &right, role(10)),
            Acl::from_iter([AclItem::new(role(20), role(10), ACL_SELECT | ACL_INSERT, 0)])
        );
        assert!(aclequal(
            &left,
            &Acl::from_iter([AclItem::new(role(20), role(10), ACL_SELECT, 0)])
        ));
    }
}
