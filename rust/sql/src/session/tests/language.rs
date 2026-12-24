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

use super::{Config, Instance, Session, query};

use sql_error::SqlState;
use std::sync::Arc;

#[test]
fn language_members_follow_installation_and_ddl_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config =
        Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main, config.clone(), || false, 1);
    let oid = "SELECT oid::int FROM pg_language WHERE lanname='plpgsql'";
    let initial = query(&mut session, oid).unwrap();
    assert_eq!(initial.len(), 1);
    query(&mut session, "CREATE TABLE data(n int)").unwrap();
    query(
        &mut session,
        "DO $$ BEGIN INSERT INTO data VALUES (41); END $$",
    )
    .unwrap();
    query(
        &mut session,
        "CREATE FUNCTION answer() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 42; END $$",
    )
    .unwrap();
    query(
        &mut session,
        "CREATE FUNCTION veto() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$",
    )
    .unwrap();
    query(
        &mut session,
        "CREATE TRIGGER reject_row BEFORE INSERT ON data FOR EACH ROW EXECUTE FUNCTION veto()",
    )
    .unwrap();
    query(&mut session, "INSERT INTO data VALUES (99)").unwrap();
    let rows = query(&mut session, "SELECT answer(), n FROM data").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].as_i64().unwrap(), Some(42));
    assert_eq!(rows[0][1].as_i64().unwrap(), Some(41));
    query(
        &mut session,
        "CREATE PROCEDURE set_data(value int) LANGUAGE plpgsql AS $$ BEGIN UPDATE data SET n=value; END $$",
    )
    .unwrap();
    query(&mut session, "CALL set_data(42)").unwrap();
    assert_eq!(
        query(&mut session, "SELECT n FROM data").unwrap()[0][0]
            .as_i64()
            .unwrap(),
        Some(42)
    );
    assert!(
        query(
            &mut session,
            "CREATE FUNCTION invalid() RETURNS int LANGUAGE plpgsql AS $$bad$$"
        )
        .is_err()
    );
    assert!(query(&mut session, "SELECT plpgsql_validator(1::oid)").is_err());
    let denied = query(&mut session, "DROP EXTENSION plpgsql").unwrap_err();
    assert_eq!(
        crate::into_diagnostic(denied).unwrap().state,
        SqlState::DEPENDENT_OBJECTS_STILL_EXIST
    );
    query(&mut session, "BEGIN").unwrap();
    query(&mut session, "DROP EXTENSION plpgsql CASCADE").unwrap();
    assert!(query(&mut session, oid).unwrap().is_empty());
    query(&mut session, "ROLLBACK").unwrap();
    assert_eq!(query(&mut session, oid).unwrap(), initial);
    assert_eq!(
        query(&mut session, "SELECT answer()").unwrap()[0][0]
            .as_i64()
            .unwrap(),
        Some(42)
    );
    query(&mut session, "DROP EXTENSION plpgsql CASCADE").unwrap();
    drop(session);
    drop(instance.kv);
    let reopened = Instance::open_existing(dir.path()).unwrap();
    let mut session = Session::new(reopened.main, config, || false, 1);
    assert!(query(&mut session, oid).unwrap().is_empty());
    query(&mut session, "CREATE EXTENSION plpgsql").unwrap();
    assert_ne!(query(&mut session, oid).unwrap(), initial);
    query(&mut session, "DO $$ BEGIN NULL; END $$").unwrap();
}
