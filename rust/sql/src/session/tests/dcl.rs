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

//! PostgreSQL data control language through the session.

use super::{query, Config, Instance, Session};
use catalog_types::acl::{acl_out, Acl};
use catalog_types::Oid;
use sql_error::{Diagnostic, SqlState};
use std::sync::Arc;
use values::ScalarValue;

const ROOT: Oid = Oid(10);

fn open() -> (tempfile::TempDir, Session) {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config =
        Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let session = Session::new(instance.main, config, || false, 1);
    (dir, session)
}

fn tag(session: &mut Session, sql: &str) -> &'static str {
    let reply = session
        .query(sql.as_bytes(), None, false, |_, _| Ok(()))
        .unwrap_or_else(|error| panic!("{sql}: {}", crate::into_diagnostic(error).unwrap()));
    match reply {
        crate::Reply::Command(tag, _) => tag,
        crate::Reply::DeallocateAll => "DEALLOCATE ALL",
        crate::Reply::Rows => panic!("{sql}: unexpected rows"),
    }
}

fn error(session: &mut Session, sql: &str) -> Diagnostic {
    let error = match query(session, sql) {
        Ok(_) => panic!("{sql}: expected an error"),
        Err(error) => error,
    };
    crate::into_diagnostic(error)
        .ok()
        .unwrap_or_else(|| panic!("{sql}: transport failure"))
}

fn text(value: &ScalarValue) -> String {
    match value.as_bytes() {
        Ok(bytes) => String::from_utf8(bytes.unwrap_or(&[]).to_vec()).unwrap(),
        Err(_) => value
            .as_i64()
            .unwrap_or_else(|error| panic!("{error:?}"))
            .map(|value| value.to_string())
            .unwrap_or_default(),
    }
}

fn integer(value: &ScalarValue) -> i64 {
    value
        .as_i64()
        .unwrap_or_else(|error| panic!("{error:?}"))
        .expect("non-null integer")
}

/// Every row of a statement whose columns are all text.
fn texts(session: &mut Session, sql: &str) -> Vec<Vec<String>> {
    query(session, sql)
        .unwrap_or_else(|error| panic!("{sql}: {}", crate::into_diagnostic(error).unwrap()))
        .into_iter()
        .map(|row| row.iter().map(text).collect())
        .collect()
}

fn one(session: &mut Session, sql: &str) -> String {
    let rows = texts(session, sql);
    assert_eq!(rows.len(), 1, "{sql}: {rows:?}");
    assert_eq!(rows[0].len(), 1, "{sql}: {rows:?}");
    rows[0][0].clone()
}

/// The single row of a statement, as raw values.
fn row(session: &mut Session, sql: &str) -> Vec<ScalarValue> {
    let rows = query(session, sql)
        .unwrap_or_else(|error| panic!("{sql}: {}", crate::into_diagnostic(error).unwrap()));
    assert_eq!(rows.len(), 1, "{sql}");
    rows.into_iter().next().unwrap()
}

fn oid(session: &mut Session, name: &str) -> Oid {
    Oid(query(
        session,
        &format!("SELECT oid FROM pg_authid WHERE rolname = '{name}'"),
    )
    .unwrap()[0][0]
        .as_i64()
        .unwrap()
        .expect("role OID") as u32)
}

/// The `aclitem[]` value of a one-row query, decoded.
fn acl(session: &mut Session, sql: &str) -> Option<Acl> {
    let rows = query(session, sql)
        .unwrap_or_else(|error| panic!("{sql}: {}", crate::into_diagnostic(error).unwrap()));
    assert_eq!(rows.len(), 1, "{sql}: {rows:?}");
    rows[0][0]
        .as_bytes()
        .unwrap()
        .map(|bytes| Acl::decode(bytes).unwrap())
}

fn render(acl: &Option<Acl>, names: &dyn Fn(Oid) -> String) -> Option<String> {
    acl.as_ref().map(|acl| acl_out(acl, names))
}

#[test]
fn create_alter_and_drop_role_manage_attributes() {
    let (_dir, mut session) = open();
    assert_eq!(
        tag(
            &mut session,
            "CREATE ROLE Alice LOGIN PASSWORD 'secret' VALID UNTIL '2030-01-01'"
        ),
        "CREATE ROLE"
    );
    let alice = row(
        &mut session,
        "SELECT rolcanlogin, rolname, rolvaliduntil FROM pg_authid WHERE rolname = 'alice'",
    );
    assert_eq!(
        (integer(&alice[0]), text(&alice[1]), text(&alice[2])),
        (1, "alice".into(), "2030-01-01".into())
    );
    let verifier = one(
        &mut session,
        "SELECT rolpassword FROM pg_authid WHERE rolname = 'alice'",
    );
    assert!(catalog::scram::parse(&verifier).is_some(), "{verifier}");
    assert_eq!(tag(&mut session, "CREATE USER bob"), "CREATE ROLE");
    let bob = row(
        &mut session,
        "SELECT rolcanlogin, rolinherit, rolconnlimit FROM pg_authid WHERE rolname = 'bob'",
    );
    assert_eq!(
        (integer(&bob[0]), integer(&bob[1]), integer(&bob[2])),
        (1, 1, -1)
    );
    assert_eq!(
        tag(&mut session, "ALTER ROLE bob RENAME TO robert"),
        "ALTER ROLE"
    );
    assert_eq!(
        tag(
            &mut session,
            "ALTER USER robert PASSWORD NULL NOLOGIN CONNECTION LIMIT 3"
        ),
        "ALTER ROLE"
    );
    let robert = row(
        &mut session,
        "SELECT rolcanlogin, rolconnlimit, rolname FROM pg_authid WHERE rolname = 'robert'",
    );
    assert_eq!(
        (integer(&robert[0]), integer(&robert[1]), text(&robert[2])),
        (0, 3, "robert".into())
    );
    assert_eq!(
        one(
            &mut session,
            "SELECT rolpassword IS NULL FROM pg_authid WHERE rolname = 'robert'"
        ),
        "1"
    );
    assert_eq!(
        one(
            &mut session,
            "SELECT rolcanlogin FROM pg_authid WHERE rolname = 'robert'"
        ),
        "0"
    );
    assert_eq!(tag(&mut session, "DROP ROLE alice, robert"), "DROP ROLE");
    assert_eq!(tag(&mut session, "DROP ROLE IF EXISTS alice"), "DROP ROLE");
    assert_eq!(one(&mut session, "SELECT count(*) FROM pg_authid"), "1");

    assert_eq!(
        error(&mut session, "CREATE ROLE root").state,
        SqlState::DUPLICATE_OBJECT
    );
    assert_eq!(
        error(&mut session, "ALTER ROLE root RENAME TO root").state,
        SqlState::DUPLICATE_OBJECT
    );
    assert_eq!(
        tag(&mut session, "ALTER ROLE root RENAME TO boss"),
        "ALTER ROLE"
    );
    assert_eq!(
        tag(&mut session, "ALTER ROLE boss RENAME TO root"),
        "ALTER ROLE"
    );
    let missing = error(&mut session, "DROP ROLE nobody");
    assert_eq!(
        (missing.state, missing.message.as_str()),
        (SqlState::UNDEFINED_OBJECT, "role does not exist")
    );
    let current = error(&mut session, "DROP ROLE root");
    assert_eq!(
        (current.state, current.message.as_str()),
        (
            SqlState::INVALID_GRANT_OPERATION,
            "current user cannot be dropped"
        )
    );
    assert_eq!(
        error(&mut session, "ALTER ROLE root").state,
        SqlState::SYNTAX_ERROR
    );
    assert_eq!(
        error(&mut session, "ALTER ROLE root IN ROLE nobody").state,
        SqlState::SYNTAX_ERROR
    );
    assert_eq!(
        error(&mut session, "CREATE ROLE x SUPERUSER NOSUPERUSER").state,
        SqlState::SYNTAX_ERROR
    );
}

#[test]
fn role_membership_grant_revoke_and_cascade() {
    let (_dir, mut session) = open();
    for role in ["reader", "alice", "bob", "carol"] {
        tag(&mut session, &format!("CREATE ROLE {role}"));
    }
    let (reader, alice, bob, carol) = (
        oid(&mut session, "reader"),
        oid(&mut session, "alice"),
        oid(&mut session, "bob"),
        oid(&mut session, "carol"),
    );
    let memberships = |session: &mut Session| {
        query(
            session,
            "SELECT roleid, member, grantor, admin_option, inherit_option, set_option FROM pg_auth_members ORDER BY member, grantor",
        )
        .unwrap()
        .into_iter()
        .map(|row| row.iter().map(integer).collect::<Vec<_>>())
        .collect::<Vec<_>>()
    };
    assert_eq!(
        tag(&mut session, "GRANT reader TO alice WITH ADMIN OPTION"),
        "GRANT ROLE"
    );
    assert_eq!(tag(&mut session, "SET ROLE alice"), "SET");
    assert_eq!(tag(&mut session, "GRANT reader TO bob"), "GRANT ROLE");
    // Revoking a membership that was never granted only warns in PostgreSQL.
    assert_eq!(tag(&mut session, "REVOKE reader FROM carol"), "REVOKE ROLE");
    assert_eq!(tag(&mut session, "RESET ROLE"), "RESET");
    // alice holds the admin option from root; bob's grant is recorded under alice.
    assert_eq!(
        memberships(&mut session),
        [
            [reader.0 as i64, alice.0 as i64, ROOT.0 as i64, 1, 1, 1],
            [reader.0 as i64, bob.0 as i64, alice.0 as i64, 0, 1, 1],
        ]
    );
    // Revoking alice's membership with CASCADE takes bob's onward grant along.
    assert_eq!(
        tag(&mut session, "REVOKE reader FROM alice CASCADE"),
        "REVOKE ROLE"
    );
    assert!(memberships(&mut session).is_empty());
    assert_eq!(
        tag(&mut session, "GRANT reader TO carol WITH ADMIN OPTION"),
        "GRANT ROLE"
    );
    assert_eq!(
        tag(&mut session, "REVOKE ADMIN OPTION FOR reader FROM carol"),
        "REVOKE ROLE"
    );
    assert_eq!(
        memberships(&mut session),
        [[reader.0 as i64, carol.0 as i64, ROOT.0 as i64, 0, 1, 1]]
    );
    assert_eq!(
        error(&mut session, "GRANT reader TO nobody").state,
        SqlState::UNDEFINED_OBJECT
    );
    assert_eq!(
        error(&mut session, "GRANT nobody TO carol").state,
        SqlState::UNDEFINED_OBJECT
    );
    assert_eq!(tag(&mut session, "DROP ROLE carol"), "DROP ROLE");
    assert!(memberships(&mut session).is_empty());
}

#[test]
fn object_grants_follow_postgres_acl_rules() {
    let (_dir, mut session) = open();
    tag(
        &mut session,
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT)",
    );
    tag(&mut session, "CREATE TABLE u (id INT)");
    tag(&mut session, "CREATE VIEW v AS SELECT id FROM t");
    tag(&mut session, "CREATE SCHEMA s");
    tag(&mut session, "CREATE TABLE s.w (id INT)");
    for role in ["alice", "bob"] {
        tag(&mut session, &format!("CREATE ROLE {role}"));
    }
    let (alice, bob) = (oid(&mut session, "alice"), oid(&mut session, "bob"));
    let names = |oid: Oid| match oid {
        oid if oid == Oid(0) => String::new(),
        oid if oid == ROOT => "root".into(),
        oid if oid == alice => "alice".into(),
        oid if oid == bob => "bob".into(),
        oid => panic!("unexpected grantee {oid:?}"),
    };
    let id_acl = |session: &mut Session| {
        render(
            &acl(
                session,
                "SELECT a.attacl FROM pg_attribute a JOIN pg_class c ON a.attrelid = c.oid WHERE c.relname = 't' AND a.attname = 'id'",
            ),
            &names,
        )
    };
    let relacl = |session: &mut Session, schema: &str, table: &str| {
        render(
            &acl(
                session,
                &match schema {
                    "public" => format!("SELECT relacl FROM pg_class WHERE relname = '{table}'"),
                    _ => format!(
                        "SELECT c.relacl FROM pg_class c JOIN pg_namespace n ON c.relnamespace = n.oid WHERE c.relname = '{table}' AND n.nspname = '{schema}'"
                    ),
                },
            ),
            &names,
        )
    };
    assert_eq!(relacl(&mut session, "public", "t"), None);

    assert_eq!(
        tag(
            &mut session,
            "GRANT SELECT (id), INSERT ON t TO alice, PUBLIC WITH GRANT OPTION"
        ),
        "GRANT"
    );
    assert_eq!(
        relacl(&mut session, "public", "t"),
        // An explicit ACL names the owner's full rights too.
        Some("{=a*/root,root=arwdDxtm/root,alice=a*/root}".into())
    );
    assert_eq!(
        id_acl(&mut session),
        Some("{=r*/root,alice=r*/root}".into())
    );
    // A plain revoke takes the privilege and the grant option together.
    assert_eq!(
        tag(&mut session, "REVOKE INSERT ON t FROM PUBLIC"),
        "REVOKE"
    );
    assert_eq!(
        relacl(&mut session, "public", "t"),
        Some("{root=arwdDxtm/root,alice=a*/root}".into())
    );
    assert_eq!(
        tag(
            &mut session,
            "REVOKE GRANT OPTION FOR INSERT ON t FROM alice"
        ),
        "REVOKE"
    );
    assert_eq!(
        relacl(&mut session, "public", "t"),
        Some("{root=arwdDxtm/root,alice=a/root}".into())
    );
    assert_eq!(
        tag(&mut session, "REVOKE ALL PRIVILEGES ON TABLE t FROM alice"),
        "REVOKE"
    );
    assert_eq!(
        relacl(&mut session, "public", "t"),
        Some("{root=arwdDxtm/root}".into())
    );
    // The column grants live on until they are revoked by column.
    assert_eq!(
        id_acl(&mut session),
        Some("{=r*/root,alice=r*/root}".into())
    );
    assert_eq!(
        tag(&mut session, "REVOKE SELECT (id) ON t FROM alice, PUBLIC"),
        "REVOKE"
    );
    assert_eq!(id_acl(&mut session), None);

    assert_eq!(
        tag(&mut session, "GRANT USAGE, CREATE ON SCHEMA s TO alice"),
        "GRANT"
    );
    assert_eq!(
        render(
            &acl(
                &mut session,
                "SELECT nspacl FROM pg_namespace WHERE nspname = 's'"
            ),
            &names
        ),
        Some("{root=UC/root,alice=UC/root}".into())
    );
    assert_eq!(
        tag(&mut session, "REVOKE ALL ON SCHEMA s FROM alice RESTRICT"),
        "REVOKE"
    );
    assert_eq!(
        render(
            &acl(
                &mut session,
                "SELECT nspacl FROM pg_namespace WHERE nspname = 's'"
            ),
            &names
        ),
        Some("{root=UC/root}".into())
    );
    assert_eq!(
        tag(&mut session, "GRANT CONNECT, TEMP ON DATABASE test TO bob"),
        "GRANT"
    );
    assert_eq!(
        render(
            &acl(
                &mut session,
                "SELECT datacl FROM pg_database WHERE datname = 'test'"
            ),
            &names
        ),
        Some("{=Tc/root,root=CTc/root,bob=Tc/root}".into())
    );
    assert_eq!(
        tag(&mut session, "REVOKE CONNECT ON DATABASE test FROM PUBLIC"),
        "REVOKE"
    );
    assert_eq!(
        render(
            &acl(
                &mut session,
                "SELECT datacl FROM pg_database WHERE datname = 'test'"
            ),
            &names
        ),
        Some("{=T/root,root=CTc/root,bob=Tc/root}".into())
    );

    // ALL TABLES IN SCHEMA expands to the tables and views the schema holds.
    assert_eq!(
        tag(
            &mut session,
            "GRANT SELECT ON ALL TABLES IN SCHEMA public TO bob"
        ),
        "GRANT"
    );
    assert_eq!(
        relacl(&mut session, "public", "t"),
        Some("{root=arwdDxtm/root,bob=r/root}".into())
    );
    for table in ["u", "v"] {
        assert_eq!(
            relacl(&mut session, "public", table),
            Some("{root=arwdDxtm/root,bob=r/root}".into()),
            "{table}"
        );
    }
    assert_eq!(relacl(&mut session, "s", "w"), None);
    assert_eq!(
        tag(
            &mut session,
            "REVOKE SELECT ON ALL TABLES IN SCHEMA public FROM bob"
        ),
        "REVOKE"
    );
    assert_eq!(
        relacl(&mut session, "public", "t"),
        Some("{root=arwdDxtm/root}".into())
    );
    for table in ["u", "v"] {
        assert_eq!(
            relacl(&mut session, "public", table),
            Some("{root=arwdDxtm/root}".into()),
            "{table}"
        );
    }

    assert_eq!(
        error(&mut session, "GRANT SELECT ON pg_class TO alice").state,
        SqlState::INSUFFICIENT_PRIVILEGE
    );
    assert_eq!(
        error(&mut session, "GRANT USAGE ON t TO alice").state,
        SqlState::INVALID_GRANT_OPERATION
    );
    assert_eq!(
        error(&mut session, "GRANT CONNECT ON SCHEMA s TO alice").state,
        SqlState::INVALID_GRANT_OPERATION
    );
    assert_eq!(
        error(&mut session, "GRANT SELECT (id) ON SCHEMA s TO alice").state,
        SqlState::INVALID_GRANT_OPERATION
    );
    assert_eq!(
        error(
            &mut session,
            "GRANT SELECT (id) ON ALL TABLES IN SCHEMA public TO alice"
        )
        .state,
        SqlState::INVALID_GRANT_OPERATION
    );
    assert_eq!(
        error(&mut session, "GRANT SELECT ON missing TO alice").state,
        SqlState::UNDEFINED_TABLE
    );
    assert_eq!(
        error(&mut session, "GRANT USAGE ON SCHEMA missing TO alice").state,
        SqlState::INVALID_SCHEMA_NAME
    );
    assert_eq!(
        error(&mut session, "GRANT CONNECT ON DATABASE missing TO alice").state,
        SqlState::INVALID_CATALOG_NAME
    );
    assert_eq!(
        error(
            &mut session,
            "GRANT SELECT ON ALL TABLES IN SCHEMA missing TO alice"
        )
        .state,
        SqlState::INVALID_SCHEMA_NAME
    );
    assert_eq!(
        error(&mut session, "GRANT SELECT ON t TO nobody").state,
        SqlState::UNDEFINED_OBJECT
    );
}

#[test]
fn grants_are_authorized_against_the_current_role() {
    let (_dir, mut session) = open();
    tag(
        &mut session,
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT)",
    );
    tag(&mut session, "CREATE ROLE alice LOGIN CREATEROLE");
    tag(&mut session, "CREATE ROLE bob LOGIN");
    tag(&mut session, "CREATE ROLE reader");
    tag(
        &mut session,
        "GRANT SELECT (id), UPDATE (id) ON t TO alice WITH GRANT OPTION",
    );
    tag(&mut session, "GRANT reader TO alice WITH ADMIN OPTION");
    tag(&mut session, "SET ROLE alice");

    let denied = error(&mut session, "GRANT UPDATE (name) ON t TO bob");
    assert_eq!(
        (denied.state, denied.message.as_str()),
        (
            SqlState::INSUFFICIENT_PRIVILEGE,
            "permission denied for table \"t\""
        )
    );
    // A column-level option does not reach the whole table.
    assert_eq!(
        error(&mut session, "GRANT SELECT ON t TO bob").state,
        SqlState::INSUFFICIENT_PRIVILEGE
    );
    assert_eq!(
        tag(
            &mut session,
            "GRANT SELECT (id) ON t TO bob WITH GRANT OPTION"
        ),
        "GRANT"
    );
    assert_eq!(
        tag(&mut session, "REVOKE SELECT (id) ON t FROM bob"),
        "REVOKE"
    );
    assert_eq!(tag(&mut session, "GRANT reader TO bob"), "GRANT ROLE");
    let denied = error(&mut session, "GRANT alice TO bob");
    assert_eq!(
        (denied.state, denied.message.as_str()),
        (
            SqlState::INSUFFICIENT_PRIVILEGE,
            "permission denied to grant role \"alice\""
        )
    );
    // GRANTED BY needs the admin option on the grantor.
    assert_eq!(
        error(&mut session, "GRANT reader TO bob GRANTED BY root").state,
        SqlState::INSUFFICIENT_PRIVILEGE
    );
    assert_eq!(
        tag(&mut session, "GRANT reader TO bob GRANTED BY alice"),
        "GRANT ROLE"
    );
    let denied = error(&mut session, "REVOKE reader FROM bob GRANTED BY root");
    assert_eq!(denied.state, SqlState::INSUFFICIENT_PRIVILEGE);

    // A CREATEROLE role receives the admin option on what it creates.
    assert_eq!(
        tag(&mut session, "CREATE ROLE carol IN ROLE reader"),
        "CREATE ROLE"
    );
    assert_eq!(tag(&mut session, "GRANT carol TO bob"), "GRANT ROLE");
    let denied = error(&mut session, "CREATE ROLE dave SUPERUSER");
    assert_eq!(
        (denied.state, denied.message.as_str()),
        (
            SqlState::INSUFFICIENT_PRIVILEGE,
            "must be superuser to create superusers"
        )
    );
    assert_eq!(
        tag(&mut session, "ALTER ROLE bob PASSWORD 'x'"),
        "ALTER ROLE"
    );
    let denied = error(&mut session, "ALTER ROLE bob VALID UNTIL '2030-01-01'");
    assert_eq!(
        (denied.state, denied.message.as_str()),
        (
            SqlState::INSUFFICIENT_PRIVILEGE,
            "must be superuser to set valid until"
        )
    );
    tag(&mut session, "RESET ROLE");
    tag(&mut session, "SET ROLE bob");
    let denied = error(&mut session, "ALTER ROLE alice PASSWORD 'x'");
    assert_eq!(
        (denied.state, denied.message.as_str()),
        (
            SqlState::INSUFFICIENT_PRIVILEGE,
            "permission denied to alter role"
        )
    );
    assert_eq!(
        tag(&mut session, "ALTER ROLE bob PASSWORD 'x'"),
        "ALTER ROLE"
    );
    let denied = error(&mut session, "ALTER ROLE bob LOGIN");
    assert_eq!(
        (denied.state, denied.message.as_str()),
        (
            SqlState::INSUFFICIENT_PRIVILEGE,
            "must have CREATEROLE privilege to change login status"
        )
    );
    let denied = error(&mut session, "CREATE ROLE dave");
    assert_eq!(
        (denied.state, denied.message.as_str()),
        (
            SqlState::INSUFFICIENT_PRIVILEGE,
            "permission denied to create role"
        )
    );
    let denied = error(&mut session, "GRANT reader TO carol");
    assert_eq!(
        (denied.state, denied.message.as_str()),
        (
            SqlState::INSUFFICIENT_PRIVILEGE,
            "permission denied to grant role \"reader\""
        )
    );
    let denied = error(&mut session, "DROP ROLE dave");
    assert_eq!(denied.state, SqlState::UNDEFINED_OBJECT);
    let denied = error(&mut session, "DROP ROLE carol");
    assert_eq!(
        (denied.state, denied.message.as_str()),
        (
            SqlState::INSUFFICIENT_PRIVILEGE,
            "permission denied to drop role"
        )
    );
    tag(&mut session, "SET ROLE alice");
    assert_eq!(
        tag(&mut session, "ALTER ROLE alice PASSWORD 'x'"),
        "ALTER ROLE"
    );
    assert_eq!(tag(&mut session, "ALTER ROLE carol LOGIN"), "ALTER ROLE");
    let denied = error(&mut session, "ALTER ROLE root RENAME TO boss");
    assert_eq!(
        (denied.state, denied.message.as_str()),
        (
            SqlState::INSUFFICIENT_PRIVILEGE,
            "must be superuser to alter superusers"
        )
    );
    assert_eq!(
        tag(&mut session, "ALTER ROLE carol CONNECTION LIMIT 2"),
        "ALTER ROLE"
    );
    let denied = error(&mut session, "ALTER ROLE bob RENAME TO bobby");
    assert_eq!(
        (denied.state, denied.message.as_str()),
        (
            SqlState::INSUFFICIENT_PRIVILEGE,
            "must have admin option on role \"bob\""
        )
    );
    assert_eq!(
        tag(&mut session, "ALTER ROLE carol RENAME TO caroline"),
        "ALTER ROLE"
    );
    assert_eq!(
        tag(&mut session, "ALTER ROLE caroline RENAME TO carol"),
        "ALTER ROLE"
    );
    // CREATEROLE may drop roles it did not create, as long as they are not
    // superusers.
    assert_eq!(tag(&mut session, "DROP ROLE bob"), "DROP ROLE");
    assert_eq!(
        error(&mut session, "DROP ROLE alice").state,
        SqlState::INVALID_GRANT_OPERATION
    );
    assert_eq!(
        error(&mut session, "DROP ROLE root").state,
        SqlState::INSUFFICIENT_PRIVILEGE
    );
    assert_eq!(tag(&mut session, "DROP ROLE carol"), "DROP ROLE");

    tag(&mut session, "RESET ROLE");
    // The admin option alice received as a creator is recorded under root.
    let (reader, alice) = (oid(&mut session, "reader"), oid(&mut session, "alice"));
    let memberships: Vec<Vec<i64>> = query(
        &mut session,
        "SELECT roleid, member, grantor, admin_option FROM pg_auth_members",
    )
    .unwrap()
    .into_iter()
    .map(|row| row.iter().map(integer).collect())
    .collect();
    assert_eq!(
        memberships,
        [[reader.0 as i64, alice.0 as i64, ROOT.0 as i64, 1]]
    );
}

#[test]
fn set_role_changes_the_current_identity() {
    let (_dir, mut session) = open();
    assert_eq!(one(&mut session, "SELECT current_user"), "root");
    assert_eq!(one(&mut session, "SELECT session_user"), "root");
    assert_eq!(one(&mut session, "SELECT current_role"), "root");
    assert_eq!(one(&mut session, "SELECT user"), "root");
    assert_eq!(
        one(&mut session, "SELECT pg_catalog.current_user()"),
        "root"
    );
    tag(&mut session, "CREATE ROLE alice LOGIN");
    tag(&mut session, "CREATE ROLE bob");
    tag(&mut session, "CREATE ROLE manager CREATEROLE");
    tag(&mut session, "GRANT alice TO manager");

    // A superuser may take any role and any session authorization.
    assert_eq!(tag(&mut session, "SET ROLE alice"), "SET");
    assert_eq!(one(&mut session, "SELECT current_user"), "alice");
    assert_eq!(one(&mut session, "SELECT session_user"), "root");
    assert_eq!(tag(&mut session, "SET ROLE bob"), "SET");
    assert_eq!(tag(&mut session, "SET ROLE none"), "SET");
    assert_eq!(one(&mut session, "SELECT current_user"), "root");
    assert_eq!(tag(&mut session, "SET SESSION AUTHORIZATION alice"), "SET");
    assert_eq!(one(&mut session, "SELECT current_user"), "alice");
    assert_eq!(one(&mut session, "SELECT session_user"), "alice");
    // The memberships of the session user decide what SET ROLE allows.
    assert_eq!(
        error(&mut session, "SET ROLE bob").state,
        SqlState::INSUFFICIENT_PRIVILEGE
    );
    assert_eq!(tag(&mut session, "RESET SESSION AUTHORIZATION"), "RESET");
    assert_eq!(one(&mut session, "SELECT current_user"), "root");
    assert_eq!(one(&mut session, "SELECT session_user"), "root");
    assert_eq!(tag(&mut session, "SET ROLE bob"), "SET");
    assert_eq!(tag(&mut session, "RESET ROLE"), "RESET");
    assert_eq!(
        error(&mut session, "SET SESSION AUTHORIZATION bob").state,
        SqlState::INVALID_AUTHORIZATION_SPECIFICATION
    );
    assert_eq!(
        error(&mut session, "SET ROLE nobody").state,
        SqlState::UNDEFINED_OBJECT
    );

    // A login as alice only reaches the roles alice holds the SET option on.
    tag(&mut session, "GRANT manager TO alice");
    session.authenticate("alice").unwrap();
    assert_eq!(one(&mut session, "SELECT current_user"), "alice");
    assert_eq!(one(&mut session, "SELECT session_user"), "alice");
    let denied = error(&mut session, "SET ROLE root");
    assert_eq!(
        (denied.state, denied.message.as_str()),
        (
            SqlState::INSUFFICIENT_PRIVILEGE,
            "permission denied to set role \"root\""
        )
    );
    assert_eq!(
        error(&mut session, "SET SESSION AUTHORIZATION root").state,
        SqlState::INSUFFICIENT_PRIVILEGE
    );
    assert_eq!(tag(&mut session, "SET ROLE alice"), "SET");
    assert_eq!(tag(&mut session, "SET ROLE manager"), "SET");
    assert_eq!(one(&mut session, "SELECT current_user"), "manager");
    assert_eq!(tag(&mut session, "RESET ROLE"), "RESET");
    assert_eq!(one(&mut session, "SELECT current_user"), "alice");

    // Role changes follow the transaction like other session state.
    tag(&mut session, "BEGIN");
    tag(&mut session, "SET ROLE manager");
    assert_eq!(one(&mut session, "SELECT current_user"), "manager");
    tag(&mut session, "ROLLBACK");
    assert_eq!(one(&mut session, "SELECT current_user"), "alice");
    tag(&mut session, "BEGIN");
    tag(&mut session, "SET LOCAL ROLE manager");
    assert_eq!(one(&mut session, "SELECT current_user"), "manager");
    tag(&mut session, "COMMIT");
    assert_eq!(one(&mut session, "SELECT current_user"), "alice");
}

#[test]
fn set_role_drives_the_user_schema_in_the_search_path() {
    let (_dir, mut session) = open();
    tag(&mut session, "CREATE ROLE alice LOGIN");
    tag(&mut session, "CREATE SCHEMA alice");
    tag(&mut session, "CREATE TABLE alice.t (id INT)");
    tag(&mut session, "INSERT INTO alice.t VALUES (1)");
    assert_eq!(
        error(&mut session, "SELECT id FROM t").state,
        SqlState::UNDEFINED_TABLE
    );
    tag(&mut session, "SET ROLE alice");
    assert_eq!(one(&mut session, "SELECT id FROM t"), "1");
    tag(&mut session, "RESET ROLE");
    assert_eq!(
        error(&mut session, "SELECT id FROM t").state,
        SqlState::UNDEFINED_TABLE
    );
}

#[test]
fn default_privileges_are_recorded_for_future_objects() {
    let (_dir, mut session) = open();
    tag(&mut session, "CREATE ROLE alice");
    let alice = oid(&mut session, "alice");
    let names = |oid: Oid| match oid {
        oid if oid == Oid(0) => String::new(),
        oid if oid == ROOT => "root".into(),
        oid if oid == alice => "alice".into(),
        oid => panic!("unexpected grantee {oid:?}"),
    };
    let defaults = |session: &mut Session| {
        query(
            session,
            "SELECT defaclrole, defaclnamespace, defaclobjtype, defaclacl FROM pg_default_acl ORDER BY defaclobjtype, defaclnamespace",
        )
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                integer(&row[0]),
                integer(&row[1]),
                text(&row[2]),
                row[3]
                    .as_bytes()
                    .unwrap()
                    .map(|bytes| Acl::decode(bytes).unwrap()),
            )
        })
        .collect::<Vec<_>>()
    };
    assert_eq!(
        tag(
            &mut session,
            "ALTER DEFAULT PRIVILEGES FOR ROLE root IN SCHEMA public GRANT SELECT, INSERT ON TABLES TO alice WITH GRANT OPTION"
        ),
        "ALTER DEFAULT PRIVILEGES"
    );
    let rows = defaults(&mut session);
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (role, namespace, kind, acl) = rows.into_iter().next().unwrap();
    assert_eq!((role, namespace, kind.as_str()), (ROOT.0 as i64, 2200, "r"));
    assert_eq!(render(&acl, &names), Some("{alice=a*r*/root}".into()));
    assert_eq!(
        tag(
            &mut session,
            "ALTER DEFAULT PRIVILEGES FOR ROLE root IN SCHEMA public REVOKE INSERT ON TABLES FROM alice"
        ),
        "ALTER DEFAULT PRIVILEGES"
    );
    let rows = defaults(&mut session);
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (_, _, _, acl) = rows.into_iter().next().unwrap();
    assert_eq!(render(&acl, &names), Some("{alice=r*/root}".into()));
    assert_eq!(
        tag(
            &mut session,
            "ALTER DEFAULT PRIVILEGES GRANT USAGE ON SCHEMAS TO PUBLIC"
        ),
        "ALTER DEFAULT PRIVILEGES"
    );
    assert_eq!(
        defaults(&mut session)
            .into_iter()
            .map(|(role, namespace, kind, acl)| (role, namespace, kind, render(&acl, &names)))
            .collect::<Vec<_>>(),
        [
            (ROOT.0 as i64, 0, "n".into(), Some("{=U/root}".into())),
            (
                ROOT.0 as i64,
                2200,
                "r".into(),
                Some("{alice=r*/root}".into())
            ),
        ]
    );
    assert_eq!(
        error(
            &mut session,
            "ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT USAGE ON SCHEMAS TO alice"
        )
        .state,
        SqlState::INVALID_GRANT_OPERATION
    );
    assert_eq!(
        error(
            &mut session,
            "ALTER DEFAULT PRIVILEGES IN SCHEMA missing GRANT SELECT ON TABLES TO alice"
        )
        .state,
        SqlState::INVALID_SCHEMA_NAME
    );
    tag(&mut session, "SET ROLE alice");
    assert_eq!(
        error(
            &mut session,
            "ALTER DEFAULT PRIVILEGES FOR ROLE root GRANT SELECT ON TABLES TO alice"
        )
        .state,
        SqlState::INSUFFICIENT_PRIVILEGE
    );
    assert_eq!(
        tag(
            &mut session,
            "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC"
        ),
        "ALTER DEFAULT PRIVILEGES"
    );
}

#[test]
fn dcl_follows_the_surrounding_transaction() {
    let (_dir, mut session) = open();
    tag(&mut session, "CREATE TABLE t (id INT)");
    tag(&mut session, "CREATE ROLE alice");
    tag(&mut session, "BEGIN");
    tag(&mut session, "CREATE ROLE bob");
    tag(&mut session, "GRANT SELECT ON t TO alice");
    tag(&mut session, "ROLLBACK");
    assert_eq!(
        one(
            &mut session,
            "SELECT count(*) FROM pg_authid WHERE rolname = 'bob'"
        ),
        "0"
    );
    assert_eq!(
        one(
            &mut session,
            "SELECT relacl IS NULL FROM pg_class WHERE relname = 't'"
        ),
        "1"
    );
    // An implicit transaction commits on its own.
    tag(&mut session, "CREATE ROLE bob");
    assert_eq!(
        one(
            &mut session,
            "SELECT count(*) FROM pg_authid WHERE rolname = 'bob'"
        ),
        "1"
    );
}
