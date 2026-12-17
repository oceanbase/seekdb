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
