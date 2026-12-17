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

//! Adding, revoking and merging items, including PostgreSQL's recursive revoke.

use super::*;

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
