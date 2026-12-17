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

//! Privilege masks and the hard-wired defaults.

use super::*;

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
