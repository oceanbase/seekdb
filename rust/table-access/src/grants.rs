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

//! Versioned privilege records in the committed catalog.

use std::collections::{HashMap, HashSet};

use crate::{catalog::visit_schema_history, read::copy_text};
use crate::{CatalogTable, Error, ProjectedRow, ReadStatement, Result};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Database,
    Table,
}

impl Scope {
    fn history(self) -> CatalogTable {
        match self {
            Self::Database => CatalogTable::DatabasePrivilegeHistory,
            Self::Table => CatalogTable::TablePrivilegeHistory,
        }
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct GrantKey<'a> {
    pub user: u64,
    pub database: &'a [u8],
    pub table: &'a [u8],
}

pub struct Grant {
    pub user: u64,
    pub database: Vec<u8>,
    pub table: Vec<u8>,
    pub version: i64,
    pub privileges: i64,
}

// Column order and bit positions in the schema cache's ObPrivSet representation.
const FIELDS: &[&str] = &[
    "user_id",
    "database_name",
    "schema_version",
    "is_deleted",
    "priv_alter",
    "priv_create",
    "priv_delete",
    "priv_drop",
    "priv_grant_option",
    "priv_insert",
    "priv_update",
    "priv_select",
    "priv_index",
    "priv_create_view",
    "priv_show_view",
    "priv_others",
    "table_name",
];
const PRIVILEGE_BITS: [u32; 11] = [1, 2, 4, 5, 6, 7, 8, 9, 10, 11, 12];
// Packed priv_others bit → schema privilege bit.
const TABLE_EXTRAS: &[(u32, u32)] = &[(6, 22), (9, 37)];
const DATABASE_EXTRAS: &[(u32, u32)] = &[(0, 23), (1, 30), (2, 31), (10, 38)];

pub(crate) fn all_database_privilege_extras() -> i64 {
    TABLE_EXTRAS.iter().chain(DATABASE_EXTRAS).fold(0, |mask, &(disk, _)| mask | (1 << disk))
}

fn privileges(row: &ProjectedRow<'_>, scope: Scope) -> Result<i64> {
    let mut mask = 0;
    for (column, bit) in PRIVILEGE_BITS.into_iter().enumerate() {
        if row.integer(4 + column)?.ok_or(Error::NullValue)? == 1 {
            mask |= 1 << bit;
        }
    }
    let extras = row.integer(15)?.unwrap_or_default();
    let additional = if scope == Scope::Database {
        DATABASE_EXTRAS
    } else {
        &[]
    };
    for &(disk, cache) in TABLE_EXTRAS.iter().chain(additional) {
        if extras & (1 << disk) != 0 {
            mask |= 1 << cache;
        }
    }
    Ok(mask)
}

/// None reads all grants. A key set selects only those binary names. The most recent revision
/// at the cutoff wins. Storage collation order can differ from binary cache order.
pub fn grants_at(
    statement: &ReadStatement<'_>,
    scope: Scope,
    version: i64,
    keys: Option<&HashSet<GrantKey<'_>>>,
) -> Result<Vec<Grant>> {
    if keys.is_some_and(HashSet::is_empty) {
        return Ok(Vec::new());
    }
    let prefix = keys.and_then(|keys| {
        let first = keys.iter().next()?;
        keys.iter()
            .all(|key| key.user == first.user)
            .then_some(first.user as i64)
    });
    let fields = if scope == Scope::Table {
        FIELDS
    } else {
        &FIELDS[..16]
    };
    let mut latest = HashMap::new();
    statement.scan_descending(scope.history(), prefix, fields, |row| {
        let Some(revision) = row.integer(2)? else {
            return Ok(());
        };
        if revision > version {
            return Ok(());
        }
        let id = row.integer(0)?.ok_or(Error::NullValue)?;
        let db = row.bytes(1)?.ok_or(Error::NullValue)?;
        let table = if scope == Scope::Table {
            row.bytes(16)?.ok_or(Error::NullValue)?
        } else {
            &[]
        };
        let key = GrantKey {
            user: id as u64,
            database: db,
            table,
        };
        if keys.is_some_and(|keys| !keys.contains(&key)) {
            return Ok(());
        }
        let deleted = row.integer(3)?.ok_or(Error::NullValue)? != 0;
        let mask = if deleted {
            None
        } else {
            Some(privileges(&row, scope)?)
        };
        latest.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
        let current = latest
            .entry((id, copy_text(db)?, copy_text(table)?))
            .or_insert((revision, mask));
        if revision > current.0 {
            *current = (revision, mask);
        }
        Ok(())
    })?;
    let mut grants = Vec::new();
    grants
        .try_reserve(latest.len())
        .map_err(|_| Error::OutOfMemory)?;
    for ((user, database, table), (version, privileges)) in latest {
        if let Some(privileges) = privileges {
            grants.push(Grant {
                user: user as u64,
                database,
                table,
                version,
                privileges,
            });
        }
    }
    grants.sort_unstable_by(|a, b| {
        (b.user as i64, &b.database, &b.table).cmp(&(a.user as i64, &a.database, &a.table))
    });
    Ok(grants)
}

pub struct ColumnGrant<'a> {
    pub id: u64,
    pub version: i64,
    pub user: u64,
    pub database: &'a [u8],
    pub table: &'a [u8],
    pub column: &'a [u8],
    pub privileges: i64,
}

// On-disk all_priv bit order mapped to the ObPrivSet protocol.
fn expand_mask(packed: i64, positions: &[u32]) -> i64 {
    positions.iter().enumerate().fold(0, |mask, (disk, &bit)| {
        mask | (((packed >> disk) & 1) << bit)
    })
}

pub fn visit_column_grants(
    statement: &ReadStatement<'_>,
    version: i64,
    ids: Option<&[u64]>,
    mut consume: impl FnMut(ColumnGrant<'_>) -> Result<()>,
) -> Result<()> {
    let fields = [
        "priv_id",
        "schema_version",
        "is_deleted",
        "user_id",
        "database_name",
        "table_name",
        "column_name",
        "all_priv",
    ];
    visit_schema_history(
        statement,
        CatalogTable::ColumnPrivilegeHistory,
        &fields,
        version,
        ids,
        |id, version, row, newest| {
            let grant = ColumnGrant {
                id,
                version,
                user: row.integer(3)?.ok_or(Error::NullValue)? as u64,
                database: row.bytes(4)?.ok_or(Error::NullValue)?,
                table: row.bytes(5)?.ok_or(Error::NullValue)?,
                column: row.bytes(6)?.ok_or(Error::NullValue)?,
                privileges: expand_mask(row.integer(7)?.ok_or(Error::NullValue)?, &[9, 7, 8, 22]),
            };
            if newest {
                consume(grant)?;
            }
            Ok(())
        },
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NamedScope {
    Routine,
    MysqlObject,
}

#[derive(Clone, Copy)]
pub struct NamedGrantKey<'a> {
    pub user: u64,
    pub kind: i64,
    pub database: &'a [u8],
    pub name: &'a [u8],
}

pub fn visit_named_grants(
    statement: &ReadStatement<'_>,
    scope: NamedScope,
    version: i64,
    keys: Option<&[NamedGrantKey<'_>]>,
    mut consume: impl FnMut(NamedGrantKey<'_>, i64, i64) -> Result<()>,
) -> Result<()> {
    let (table, fields, bits): (_, &[&str], &[u32]) = match scope {
        NamedScope::Routine => (
            CatalogTable::RoutinePrivilegeHistory,
            &[
                "user_id",
                "routine_type",
                "schema_version",
                "is_deleted",
                "routine_name",
                "all_priv",
                "database_name",
            ],
            &[23, 30, 6],
        ),
        NamedScope::MysqlObject => (
            CatalogTable::MysqlObjectPrivilegeHistory,
            &[
                "user_id",
                "obj_type",
                "schema_version",
                "is_deleted",
                "obj_name",
                "all_priv",
            ],
            &[24, 25, 6],
        ),
    };
    let mut previous = None;
    let mut scan = |prefix| {
        statement.scan_descending(table, prefix, fields, |row| {
            let revision = row.integer(2)?.ok_or(Error::NullValue)?;
            if revision > version {
                return Ok(());
            }
            let user = row.integer(0)?.ok_or(Error::NullValue)?;
            let kind = row.integer(1)?.ok_or(Error::NullValue)?;
            let name = row.bytes(4)?.ok_or(Error::NullValue)?;
            let database = if scope == NamedScope::Routine {
                row.bytes(6)?.ok_or(Error::NullValue)?
            } else {
                &[]
            };
            if let Some(keys) = keys {
                let mut requested = false;
                for key in keys {
                    if key.user == user as u64 && key.kind == kind && key.database == database {
                        let matches = match scope {
                            NamedScope::Routine => key.name == name,
                            NamedScope::MysqlObject => row.text_equals(4, key.name)?,
                        };
                        if matches {
                            requested = true;
                            break;
                        }
                    }
                }
                if !requested {
                    return Ok(());
                }
            }
            let deleted = row.integer(3)?.ok_or(Error::NullValue)? != 0;
            let mask = if deleted {
                None
            } else {
                let packed = row.integer(5)?;
                let packed = match scope {
                    NamedScope::Routine => packed.ok_or(Error::NullValue)?,
                    NamedScope::MysqlObject => packed.unwrap_or_default(),
                };
                Some(expand_mask(packed, bits))
            };
            let key = (user, kind, database, name);
            if previous
                .as_ref()
                .is_some_and(|(u, k, db, n): &(i64, i64, Vec<u8>, Vec<u8>)| {
                    (*u, *k, db.as_slice(), n.as_slice()) == key
                })
            {
                return Ok(());
            }
            previous = Some((user, kind, copy_text(database)?, copy_text(name)?));
            if let Some(mask) = mask {
                consume(
                    NamedGrantKey {
                        user: user as u64,
                        kind,
                        database,
                        name,
                    },
                    revision,
                    mask,
                )?;
            }
            Ok(())
        })
    };
    if let Some(keys) = keys {
        let mut users: Vec<_> = keys.iter().map(|key| key.user as i64).collect();
        users.sort_unstable();
        users.dedup();
        for user in users.into_iter().rev() {
            scan(Some(user))?;
        }
        Ok(())
    } else {
        scan(None)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ObjectGrantKey {
    pub object: u64,
    pub kind: u64,
    pub column: u64,
    pub grantor: u64,
    pub grantee: u64,
}

struct NumericHistory<'a, Key> {
    table: CatalogTable,
    fields: &'a [&'a str],
    decode: fn(&ProjectedRow<'_>) -> Result<Key>,
    leading: fn(Key) -> u64,
}

impl<Key: Copy + Eq> NumericHistory<'_, Key> {
    fn visit(
        &self,
        statement: &ReadStatement<'_>,
        version: i64,
        keys: Option<&[Key]>,
        max_privilege: u64,
        mut consume: impl FnMut(Key, i64, [i64; 3]) -> Result<()>,
    ) -> Result<()> {
        let mut previous = None;
        let mut pending: Option<(Key, i64, [i64; 3])> = None;
        let mut scan = |prefix| {
            statement.scan_descending(self.table, prefix, self.fields, |row| {
                let revision = row.integer(1)?.ok_or(Error::NullValue)?;
                if revision > version {
                    return Ok(());
                }
                let key = (self.decode)(&row)?;
                if keys.is_some_and(|keys| !keys.contains(&key)) {
                    return Ok(());
                }
                let privilege = row.integer(0)?.ok_or(Error::NullValue)? as u64;
                let deleted = row.integer(2)?.ok_or(Error::NullValue)? != 0;
                let option = row.integer(3)?;
                let system = self.table == CatalogTable::SystemPrivilegeHistory;
                // System rows always contain the option, including revocations.
                if system && option.is_none() {
                    return Err(Error::NullValue);
                }
                if previous.replace((key, privilege)) == Some((key, privilege)) || deleted {
                    return Ok(());
                }
                let option = option.ok_or(Error::NullValue)?;
                let (group, mask) =
                    numeric_privilege_mask(system, privilege, option, max_privilege)?;
                if pending.as_ref().is_some_and(|group| group.0 != key) {
                    let (key, revision, masks) = pending.take().ok_or(Error::Unexpected)?;
                    consume(key, revision, masks)?;
                }
                let (_, _, masks) = pending.get_or_insert((key, revision, [0; 3]));
                masks[group] |= mask;
                Ok(())
            })
        };
        if let Some(keys) = keys {
            // The catalog is ordered by the leading signed ID; scan each prefix once per batch.
            let mut prefixes = Vec::new();
            prefixes
                .try_reserve(keys.len())
                .map_err(|_| Error::OutOfMemory)?;
            prefixes.extend(keys.iter().map(|&key| (self.leading)(key) as i64));
            prefixes.sort_unstable();
            prefixes.dedup();
            for prefix in prefixes.into_iter().rev() {
                scan(Some(prefix))?;
            }
        } else {
            scan(None)?;
        }
        if let Some((key, revision, masks)) = pending {
            consume(key, revision, masks)?;
        }
        Ok(())
    }
}

// Packs the cache representation. The privilege enum bounds come from the cache consumer.
fn numeric_privilege_mask(
    system: bool,
    privilege: u64,
    option: i64,
    max_privilege: u64,
) -> Result<(usize, i64)> {
    if (system && (privilege == 0 || privilege >= max_privilege))
        || (!system && privilege > max_privilege)
        || !(0..=1).contains(&option)
    {
        return Err(Error::Unexpected);
    }
    let offset = privilege.saturating_sub(1);
    let group = (offset / 30) as usize;
    if group >= 3 || (!system && group != 0) {
        return Err(Error::Unexpected);
    }
    Ok((group, (1 | (option << 1)) << ((offset % 30) * 2)))
}

pub fn visit_system_grants(
    statement: &ReadStatement<'_>,
    version: i64,
    keys: Option<&[u64]>,
    max_privilege: u64,
    consume: impl FnMut(u64, i64, [i64; 3]) -> Result<()>,
) -> Result<()> {
    NumericHistory {
        table: CatalogTable::SystemPrivilegeHistory,
        fields: &[
            "priv_id",
            "schema_version",
            "is_deleted",
            "priv_option",
            "grantee_id",
        ],
        decode: |row| Ok(row.integer(4)?.ok_or(Error::NullValue)? as u64),
        leading: |grantee| grantee,
    }
    .visit(statement, version, keys, max_privilege, consume)
}

pub fn visit_object_grants(
    statement: &ReadStatement<'_>,
    version: i64,
    keys: Option<&[ObjectGrantKey]>,
    max_privilege: u64,
    mut consume: impl FnMut(ObjectGrantKey, i64, i64) -> Result<()>,
) -> Result<()> {
    NumericHistory {
        table: CatalogTable::ObjectPrivilegeHistory,
        fields: &[
            "priv_id",
            "schema_version",
            "is_deleted",
            "priv_option",
            "obj_id",
            "objtype",
            "col_id",
            "grantor_id",
            "grantee_id",
        ],
        decode: |row| {
            Ok(ObjectGrantKey {
                object: row.integer(4)?.ok_or(Error::NullValue)? as u64,
                kind: row.integer(5)?.ok_or(Error::NullValue)? as u64,
                column: row.integer(6)?.ok_or(Error::NullValue)? as u64,
                grantor: row.integer(7)?.ok_or(Error::NullValue)? as u64,
                grantee: row.integer(8)?.ok_or(Error::NullValue)? as u64,
            })
        },
        leading: |key: ObjectGrantKey| key.object,
    }
    .visit(
        statement,
        version,
        keys,
        max_privilege,
        |key, rev, masks| consume(key, rev, masks[0]),
    )
}
