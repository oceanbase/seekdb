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

//! PostgreSQL `aclitem` and `aclitem[]` text format.

use super::*;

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
