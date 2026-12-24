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

//! Exercise the experimental call ABI against a real Session, including the
//! interpreter on both sides of a nested SQL call. DDL validation stays native.
use super::{query, Config, Instance, Session};
use sql_spi::{Host, Invocation, Language, Returned, Validation};
use sql_types::postgres::routines::RoutineLanguage;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, OnceLock,
};
use wasm_language::LanguageComponent;

struct Handler;
static COMPONENT: OnceLock<LanguageComponent> = OnceLock::new();
static CALLS: AtomicUsize = AtomicUsize::new(0);

impl Language for Handler {
    fn language(&self) -> RoutineLanguage {
        plpgsql::Handler.language()
    }
    fn validate(&self, input: Validation<'_>) -> error::Result<()> {
        let Validation::Function {
            types,
            definition,
            span,
            setting,
            notice,
            ..
        } = input
        else {
            return Err(sql_error::unsupported());
        };
        // Discard projections so a successful SELECT always tests the component.
        plpgsql::Handler.validate(Validation::Function {
            types,
            definition,
            span,
            setting,
            notice,
            projection: &mut None,
        })
    }
    fn inline(&self, _: &dyn Host, _: &[u8]) -> error::Result<()> {
        Err(sql_error::unsupported())
    }
    fn call(&self, host: &dyn Host, input: Invocation<'_, '_>) -> error::Result<Returned> {
        let Invocation::Function(call, None) = input else {
            return Err(sql_error::unsupported());
        };
        CALLS.fetch_add(1, Ordering::Relaxed);
        COMPONENT
            .get()
            .unwrap()
            .call(host, call)
            .map(Returned::Value)
    }
}

fn scalar(session: &mut Session, sql: &str) -> i64 {
    let result = query(session, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    result[0][0].as_i64().unwrap().unwrap()
}

#[test]
#[ignore = "requires PLPGSQL_WASM pointing to the wasm32-wasip2 release component"]
fn nested_calls_share_the_transaction_and_rollback_before_when() {
    let bytes = std::fs::read(std::env::var_os("PLPGSQL_WASM").unwrap()).unwrap();
    COMPONENT.get_or_init(|| LanguageComponent::compile(&bytes).unwrap());
    let dir = tempfile::tempdir().unwrap();
    let languages = crate::LanguageRegistry::new(Some(&Handler), &[]).unwrap();
    let instance = Instance::with_languages(dir.path(), true, languages).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let config = Arc::new(config);
    let mut observer = Session::new(instance.main.clone(), config.clone(), || false, 2);
    let mut session = Session::new(instance.main, config, || false, 1);
    for sql in [
        "CREATE TABLE audit_wasm(k int PRIMARY KEY)",
        "CREATE FUNCTION nested_write(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO audit_wasm VALUES (v); RETURN v; END $$",
        "CREATE FUNCTION guarded(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN PERFORM nested_write(v); RAISE EXCEPTION 'undo';
         EXCEPTION WHEN raise_exception THEN
           RETURN (SELECT count(*)::int FROM audit_wasm WHERE k = v);
         END $$",
        "CREATE FUNCTION keep_write(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN PERFORM nested_write(v);
           RETURN (SELECT count(*)::int FROM audit_wasm WHERE k = v);
         EXCEPTION WHEN unique_violation THEN RETURN -1; END $$",
        "CREATE FUNCTION recursive_sum(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN RETURN CASE WHEN v = 0 THEN 0 ELSE v + recursive_sum(v - 1) END; END $$",
        "CREATE FUNCTION exhaust(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN PERFORM nested_write(v); LOOP NULL; END LOOP;
         EXCEPTION WHEN others THEN RETURN -1; END $$",
        "CREATE FUNCTION trap_parent(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN PERFORM exhaust(v); RETURN 0;
         EXCEPTION WHEN others THEN RETURN -2; END $$",
        "CREATE FUNCTION two_scopes(v int) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO audit_wasm VALUES (v);
           BEGIN
             PERFORM nested_write(v+1);
             RAISE EXCEPTION 'undo inner';
           EXCEPTION WHEN raise_exception THEN NULL; END;
           RETURN (SELECT count(*)::int FROM audit_wasm);
         EXCEPTION WHEN others THEN RETURN -1; END $$",
        "BEGIN",
    ] {
        query(&mut session, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    assert_eq!(scalar(&mut session, "SELECT guarded(7)"), 0);
    assert_eq!(CALLS.load(Ordering::Relaxed), 2);
    assert_eq!(scalar(&mut session, "SELECT count(*) FROM audit_wasm"), 0);
    assert_eq!(scalar(&mut session, "SELECT keep_write(8)"), 1);
    assert_eq!(scalar(&mut session, "SELECT k FROM audit_wasm"), 8);
    assert_eq!(scalar(&mut session, "SELECT keep_write(8)"), -1);
    assert_eq!(CALLS.load(Ordering::Relaxed), 6);
    assert_eq!(scalar(&mut session, "SELECT count(*) FROM audit_wasm"), 1);
    assert_eq!(scalar(&mut observer, "SELECT count(*) FROM audit_wasm"), 0);
    query(&mut session, "ROLLBACK").unwrap();
    assert_eq!(scalar(&mut session, "SELECT count(*) FROM audit_wasm"), 0);

    assert_eq!(scalar(&mut session, "SELECT recursive_sum(4)"), 10);
    assert_eq!(CALLS.load(Ordering::Relaxed), 11);
    let trap = query(&mut session, "SELECT trap_parent(9)").unwrap_err();
    let report = crate::into_diagnostic(trap).unwrap();
    assert_eq!(
        report.state,
        sql_error::SqlState::EXTERNAL_ROUTINE_EXCEPTION,
        "{report:?}"
    );
    assert!(report.message.contains("fuel"), "{report:?}");
    assert_eq!(CALLS.load(Ordering::Relaxed), 14);
    assert_eq!(scalar(&mut session, "SELECT count(*) FROM audit_wasm"), 0);
    query(&mut session, "SET statement_timeout='2ms'").unwrap();
    let timeout = query(&mut session, "SELECT exhaust(10)").unwrap_err();
    query(&mut session, "RESET statement_timeout").unwrap();
    assert_eq!(
        crate::into_diagnostic(timeout).unwrap().state,
        sql_error::SqlState::QUERY_CANCELED
    );
    assert_eq!(scalar(&mut session, "SELECT count(*) FROM audit_wasm"), 0);
    assert_eq!(scalar(&mut session, "SELECT two_scopes(11)"), 1);
    assert_eq!(scalar(&mut observer, "SELECT k FROM audit_wasm"), 11);
}
