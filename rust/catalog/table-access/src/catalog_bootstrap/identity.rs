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

//! Initial namespaces and account written in the runtime bootstrap transaction.

use crate::FieldValue::{Bytes, Integer, TimestampMicros};
use crate::catalog::{DdlOperation, JournalLayout, timestamp_micros};
use crate::tables::live_table_version;
use crate::{CatalogTable, Error, FieldValue, ReadStatement, Result, Statement};

const ADMINISTRATOR: i64 = 200001;
const ADMINISTRATOR_NAME: &[u8] = b"root";
const ADD_DATABASE: i64 = 202;
const CREATE_USER: i64 = 402;
const GRANT_DATABASE: i64 = 502;

struct InitialDatabase {
    id: i64,
    name: &'static str,
    comment: &'static [u8],
    read_only: bool,
}

const DATABASES: [InitialDatabase; 6] = [
    InitialDatabase {
        id: 201001,
        name: "oceanbase",
        comment: b"system database",
        read_only: false,
    },
    InitialDatabase {
        id: 201004,
        name: "__recyclebin",
        comment: b"recyclebin schema",
        read_only: true,
    },
    InitialDatabase {
        id: 201005,
        name: "__public",
        comment: b"public schema",
        read_only: true,
    },
    InitialDatabase {
        id: 201003,
        name: "mysql",
        comment: b"MySql schema",
        read_only: false,
    },
    InitialDatabase {
        id: 201002,
        name: "information_schema",
        comment: b"information_schema",
        read_only: false,
    },
    InitialDatabase {
        id: 500001,
        name: "test",
        comment: b"test schema",
        read_only: false,
    },
];

pub(crate) const DATABASE_REVISION_COUNT: usize = 2 * DATABASES.len();

pub(crate) const fn initial_database_id_floor() -> u64 {
    let mut highest = 0;
    let mut slot = 0;
    while slot < DATABASES.len() {
        let id = DATABASES[slot].id as u64;
        if id > highest {
            highest = id;
        }
        slot += 1;
    }
    highest
}

struct IdentityLayout {
    current: (CatalogTable, i64),
    index: (CatalogTable, i64),
    history: (CatalogTable, i64),
}

impl IdentityLayout {
    fn read(
        reader: &ReadStatement<'_>,
        current: CatalogTable,
        index: CatalogTable,
        history: CatalogTable,
    ) -> Result<Self> {
        Ok(Self {
            current: (current, live_table_version(reader, current)?),
            index: (index, live_table_version(reader, index)?),
            history: (history, live_table_version(reader, history)?),
        })
    }

    fn insert<const N: usize, const H: usize>(
        &self,
        statement: &mut Statement<'_>,
        revision: i64,
        fields: [(&str, FieldValue<'_>); N],
        index_key: [(&str, FieldValue<'_>); 2],
    ) -> Result<()> {
        const { assert!(H == N + 2) };
        let mut history = [("is_deleted", Integer(0)); H];
        history[..N].copy_from_slice(&fields);
        history[N] = ("schema_version", Integer(revision));
        statement.insert_tuple(self.current.0, self.current.1, fields)?;
        statement.insert_tuple(self.index.0, self.index.1, index_key)?;
        statement.insert_tuple(self.history.0, self.history.1, history)
    }
}

pub(crate) fn seed_databases(
    statement: &mut Statement<'_>,
    collation: i64,
    revisions: &[i64],
) -> Result<()> {
    if collation <= 0
        || revisions.len() != DATABASE_REVISION_COUNT
        || revisions[0] <= 0
        || revisions.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err(Error::InvalidArgument);
    }

    let reader = statement.reader();
    let databases = IdentityLayout::read(
        &reader,
        CatalogTable::Databases,
        CatalogTable::DatabasesByName,
        CatalogTable::DatabaseHistory,
    )?;
    let grants = IdentityLayout::read(
        &reader,
        CatalogTable::DatabasePrivileges,
        CatalogTable::DatabasePrivilegesByName,
        CatalogTable::DatabasePrivilegeHistory,
    )?;
    let journal = JournalLayout::read(&reader)?;

    // These revisions share the caller's runtime bootstrap transaction. The
    // database and its grant are published in pairs before the initial user.
    for (database, pair) in DATABASES.iter().zip(revisions.chunks_exact(2)) {
        let now = TimestampMicros(timestamp_micros()?);
        let name = ("database_name", Bytes(database.name.as_bytes()));
        let id = ("database_id", Integer(database.id));
        databases.insert::<8, 10>(
            statement,
            pair[0],
            [
                id,
                name,
                ("collation_type", Integer(collation)),
                ("comment", Bytes(database.comment)),
                ("read_only", Integer(i64::from(database.read_only))),
                ("in_recyclebin", Integer(0)),
                ("gmt_create", now),
                ("gmt_modified", now),
            ],
            [name, id],
        )?;
        journal.append_in(
            statement,
            DdlOperation {
                version: pair[0],
                kind: ADD_DATABASE,
                database: database.id,
                ..Default::default()
            },
        )?;

        let now = TimestampMicros(timestamp_micros()?);
        let user = ("user_id", Integer(ADMINISTRATOR));
        grants.insert::<16, 18>(
            statement,
            pair[1],
            [
                user,
                name,
                ("gmt_create", now),
                ("gmt_modified", now),
                ("priv_alter", Integer(1)),
                ("priv_create", Integer(1)),
                ("priv_delete", Integer(1)),
                ("priv_drop", Integer(1)),
                ("priv_grant_option", Integer(0)),
                ("priv_insert", Integer(1)),
                ("priv_update", Integer(1)),
                ("priv_select", Integer(1)),
                ("priv_index", Integer(1)),
                ("priv_create_view", Integer(1)),
                ("priv_show_view", Integer(1)),
                (
                    "priv_others",
                    Integer(crate::grants::all_database_privilege_extras()),
                ),
            ],
            [name, user],
        )?;
        let sql = format!("GRANT ALL PRIVILEGES ON `{}`.* TO `root`", database.name);
        journal.append_in(
            statement,
            DdlOperation {
                version: pair[1],
                kind: GRANT_DATABASE,
                user: ADMINISTRATOR,
                database_name: database.name.as_bytes(),
                sql: sql.as_bytes(),
                ..Default::default()
            },
        )?;
    }
    Ok(())
}

pub(crate) fn seed_administrator(statement: &mut Statement<'_>, revision: i64) -> Result<()> {
    if revision <= 0 {
        return Err(Error::InvalidArgument);
    }
    let reader = statement.reader();
    let users = IdentityLayout::read(
        &reader,
        CatalogTable::Users,
        CatalogTable::UsersByName,
        CatalogTable::UserHistory,
    )?;
    let journal = JournalLayout::read(&reader)?;
    let now = TimestampMicros(timestamp_micros()?);
    let id = ("user_id", Integer(ADMINISTRATOR));
    let name = ("user_name", Bytes(ADMINISTRATOR_NAME));
    const ALL_ADMINISTRATOR_EXTRAS: i64 = (1 << 15) - 1;
    users.insert::<36, 38>(
        statement,
        revision,
        [
            id,
            name,
            ("gmt_create", now),
            ("gmt_modified", now),
            ("host", Bytes(b"%")),
            ("passwd", Bytes(b"")),
            ("info", Bytes(b"system administrator")),
            ("priv_alter", Integer(1)),
            ("priv_create", Integer(1)),
            ("priv_delete", Integer(1)),
            ("priv_drop", Integer(1)),
            ("priv_grant_option", Integer(1)),
            ("priv_insert", Integer(1)),
            ("priv_update", Integer(1)),
            ("priv_select", Integer(1)),
            ("priv_index", Integer(1)),
            ("priv_create_view", Integer(1)),
            ("priv_show_view", Integer(1)),
            ("priv_show_db", Integer(1)),
            ("priv_create_user", Integer(1)),
            ("priv_super", Integer(1)),
            ("is_locked", Integer(0)),
            ("priv_process", Integer(1)),
            ("ssl_type", Integer(0)),
            ("ssl_cipher", Bytes(b"")),
            ("x509_issuer", Bytes(b"")),
            ("x509_subject", Bytes(b"")),
            ("type", Integer(0)),
            ("password_last_changed", now),
            ("priv_file", Integer(1)),
            ("priv_alter_system", Integer(1)),
            ("max_connections", Integer(0)),
            ("max_user_connections", Integer(0)),
            ("priv_repl_slave", Integer(1)),
            ("priv_repl_client", Integer(1)),
            ("priv_others", Integer(ALL_ADMINISTRATOR_EXTRAS)),
        ],
        [name, id],
    )?;
    journal.append_in(
        statement,
        DdlOperation {
            version: revision,
            kind: CREATE_USER,
            user: ADMINISTRATOR,
            sql: b"CREATE USER if not exists `root` IDENTIFIED BY PASSWORD ''",
            ..Default::default()
        },
    )
}
