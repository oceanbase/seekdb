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
//! Account authentication against a pinned catalog revision.

use table_access::{read_transaction, CatalogTable, Error, ProjectedRow, ReadStatement};

use catalog_metadata::grants;
use crate::native_catalog::{latest_catalog_rows, CatalogError, Grant, Principal};

struct AccountRevision {
    id: i64,
    version: i64,
    deleted: bool,
    locked: bool,
    is_role: bool,
    privileges: u8,
}

struct RoleRevision {
    id: i64,
    version: i64,
    deleted: bool,
    disabled: bool,
}

pub(crate) fn principal(version: i64, id: u64) -> Result<Option<Principal>, CatalogError> {
    let (accounts, roles, grants) = read_transaction(|statement| {
        let id = physical_account_id(id)?;
        let accounts = accounts(statement, id)?;
        let roles = roles(statement, id)?;
        let mut grants = Vec::new();
        read_grants(
            statement,
            id,
            CatalogTable::DatabasePrivilegeHistory,
            &mut grants,
        )?;
        read_grants(
            statement,
            id,
            CatalogTable::TablePrivilegeHistory,
            &mut grants,
        )?;
        Ok((accounts, roles, grants))
    })
    .map_err(|error| CatalogError::Engine(error.code()))?;
    if accounts
        .iter()
        .any(|account| u64::try_from(account.id) != Ok(id))
    {
        return Err(CatalogError::InvalidSnapshot);
    }
    let accounts = latest_catalog_rows(version, accounts, |row| (row.id, row.version))?;
    let Some(account) = accounts.into_values().find(|row| !row.deleted) else {
        return Ok(None);
    };
    let roles = latest_catalog_rows(version, roles, |row| (row.id, row.version))?;
    Ok(Some(Principal {
        locked: account.locked,
        is_role: account.is_role,
        privileges: account.privileges,
        roles: roles
            .into_values()
            .filter(|row| !row.deleted)
            .map(|row| row.id as u64)
            .collect(),
        grants: grants::visible(version, grants).ok_or(CatalogError::InvalidSnapshot)?,
    }))
}

pub(crate) fn active_roles_at(
    version: i64,
    user: u64,
    activate_all: bool,
) -> Result<Vec<u64>, CatalogError> {
    read_transaction(|statement| {
        let edges = roles(statement, physical_account_id(user)?)?;
        let edges = match latest_catalog_rows(version, edges, |row| (row.id, row.version)) {
            Ok(edges) => edges,
            Err(error) => return Ok(Err(error)),
        };
        let mut active = Vec::new();
        for edge in edges.into_values().filter(|edge| !edge.deleted) {
            let revisions = accounts(statement, edge.id)?;
            let visible = match latest_catalog_rows(version, revisions, |row| (row.id, row.version))
            {
                Ok(visible) => visible,
                Err(error) => return Ok(Err(error)),
            };
            if !visible
                .get(&edge.id)
                .is_some_and(|account| !account.deleted && account.is_role)
            {
                return Ok(Err(CatalogError::InvalidSnapshot));
            }
            if activate_all || !edge.disabled {
                active.push(edge.id as u64);
            }
        }
        Ok(Ok(active))
    })
    .map_err(|error| CatalogError::Engine(error.code()))?
}

fn physical_account_id(id: u64) -> table_access::Result<i64> {
    i64::try_from(id)
        .ok()
        .filter(|id| *id != 0)
        .ok_or(Error::InvalidArgument)
}

fn accounts(statement: &ReadStatement<'_>, id: i64) -> table_access::Result<Vec<AccountRevision>> {
    let mut revisions = Vec::new();
    statement.scan_integer_prefix(
        CatalogTable::UserHistory,
        id,
        &[
            "user_id",
            "schema_version",
            "is_deleted",
            "is_locked",
            "type",
            "priv_select",
            "priv_insert",
            "priv_update",
            "priv_delete",
            "priv_create",
            "priv_index",
            "priv_drop",
        ],
        |row| {
            let id = integer(&row, 0)?;
            let version = integer(&row, 1)?;
            let deleted = integer(&row, 2)? != 0;
            let (locked, is_role, privileges) = if deleted {
                (false, false, 0)
            } else {
                // The catalog stores users as type 0 and roles as type 1.
                (
                    integer(&row, 3)? != 0,
                    row.integer(4)? == Some(1),
                    privilege_bits(&row, 5)?,
                )
            };
            revisions.push(AccountRevision {
                id,
                version,
                deleted,
                locked,
                is_role,
                privileges,
            });
            Ok(())
        },
    )?;
    Ok(revisions)
}

fn roles(statement: &ReadStatement<'_>, id: i64) -> table_access::Result<Vec<RoleRevision>> {
    let mut revisions = Vec::new();
    statement.scan_integer_prefix(
        CatalogTable::RoleGranteeHistory,
        id,
        &["role_id", "schema_version", "is_deleted", "disable_flag"],
        |row| {
            let id = integer(&row, 0)?;
            let version = integer(&row, 1)?;
            let deleted = integer(&row, 2)? != 0;
            let disabled = !deleted && integer(&row, 3)? & 1 != 0;
            revisions.push(RoleRevision {
                id,
                version,
                deleted,
                disabled,
            });
            Ok(())
        },
    )?;
    Ok(revisions)
}

fn read_grants(
    statement: &ReadStatement<'_>,
    id: i64,
    source: CatalogTable,
    output: &mut Vec<(Grant, i64, bool)>,
) -> table_access::Result<()> {
    let table_level = source == CatalogTable::TablePrivilegeHistory;
    let fields = [
        "schema_version",
        "is_deleted",
        "database_name",
        "priv_select",
        "priv_insert",
        "priv_update",
        "priv_delete",
        "priv_create",
        "priv_index",
        "priv_drop",
        "table_name",
    ];
    let projection = if table_level {
        &fields[..]
    } else {
        &fields[..10]
    };
    statement.scan_integer_prefix(source, id, projection, |row| {
        let version = integer(&row, 0)?;
        let deleted = integer(&row, 1)? != 0;
        let name = |i| {
            row.bytes(i)?
                .filter(|name| !name.is_empty())
                .ok_or(Error::Unexpected)
        };
        let database = name(2)?.to_vec();
        let table = if table_level {
            name(10)?.to_vec()
        } else {
            Vec::new()
        };
        let privileges = if deleted { 0 } else { privilege_bits(&row, 3)? };
        output.push((
            Grant {
                database,
                table,
                privileges,
            },
            version,
            deleted,
        ));
        Ok(())
    })
}

fn integer(row: &ProjectedRow<'_>, index: usize) -> table_access::Result<i64> {
    row.integer(index)?.ok_or(Error::Unexpected)
}

fn privilege_bits(row: &ProjectedRow<'_>, first: usize) -> table_access::Result<u8> {
    let mut mask = 0;
    for bit in 0..7 {
        if integer(row, first + bit)? == 1 {
            mask |= 1 << bit;
        }
    }
    Ok(mask)
}
