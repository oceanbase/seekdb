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

use super::{query, Config, Instance, Session};
use sql_spi::{Bind, Demand, Host, Invocation, Language, Returned, Validation};
use sql_types::postgres::routines::{RoutineLanguage, PLPGSQL_LANGUAGE};
use std::sync::Arc;

// Replace the handler at an existing catalog OID. Its source language has
// no blocks or declarations, and its only execution dependency is SPI.
struct Statements;

impl Language for Statements {
    fn language(&self) -> RoutineLanguage {
        RoutineLanguage::Procedural(PLPGSQL_LANGUAGE)
    }

    fn validate(&self, input: Validation<'_>) -> error::Result<()> {
        match input {
            Validation::Function { definition, .. } if definition.source.starts_with(b"value ") => {
                Ok(())
            }
            Validation::Trigger(b"skip") => Ok(()),
            _ => Err(sql_error::syntax()),
        }
    }

    fn inline(&self, host: &dyn Host, source: &[u8]) -> error::Result<()> {
        host.execute(source, Bind::Positional(&[]), Demand::Discard, false)?;
        Ok(())
    }

    fn call(&self, host: &dyn Host, input: Invocation<'_, '_>) -> error::Result<Returned> {
        match input {
            Invocation::Function(call, _) => {
                let sql = call
                    .definition
                    .source
                    .strip_prefix(b"value ")
                    .ok_or_else(sql_error::syntax)?;
                let result = host.execute(sql, Bind::Positional(&[]), Demand::First, false)?;
                Ok(Returned::Value(
                    result
                        .row
                        .and_then(|mut row| row.pop())
                        .ok_or_else(sql_error::invalid_row)?,
                ))
            }
            Invocation::Trigger(trigger) if trigger.source == b"skip" => {
                Ok(Returned::Trigger(None))
            }
            _ => Err(sql_error::unsupported()),
        }
    }
}

#[test]
fn registered_handler_owns_body_syntax_and_can_execute_sql() {
    let dir = tempfile::tempdir().unwrap();
    let languages = crate::LanguageRegistry::new(Some(&Statements), &[]).unwrap();
    let instance = Instance::with_languages(dir.path(), true, languages).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    let mut run = |sql| query(&mut session, sql).unwrap();
    run("CREATE TABLE data(n int)");
    run("DO $$INSERT INTO data VALUES (41)$$");
    run(
        "CREATE FUNCTION answer() RETURNS int LANGUAGE plpgsql AS $$value SELECT n + 1 FROM data$$",
    );
    run("CREATE FUNCTION veto() RETURNS trigger LANGUAGE plpgsql AS $$skip$$");
    run("CREATE TRIGGER reject_row BEFORE INSERT ON data FOR EACH ROW EXECUTE FUNCTION veto()");
    run("INSERT INTO data VALUES (99)");
    let rows = run("SELECT answer(), n FROM data");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].as_i64().unwrap(), Some(42));
    assert_eq!(rows[0][1].as_i64().unwrap(), Some(41));
    assert!(query(
        &mut session,
        "CREATE FUNCTION invalid() RETURNS int LANGUAGE plpgsql AS $$BEGIN RETURN 1; END$$"
    )
    .is_err());
}
