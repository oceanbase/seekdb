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

use super::{database, query, Config, Instance, Session};
use crate::system_view::text;
use sql_types::{
    postgres::builtins::{procedure, OPERATORS},
    Oid,
};
use std::sync::Arc;
use values::ScalarValue;

#[test]
fn simple_case_reuses_the_selector_and_stops_at_the_first_match() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    let mut run = |sql| query(&mut session, sql).unwrap();

    assert_eq!(
        run("SELECT CASE 1 WHEN 1 THEN 2 ELSE 3 END"),
        [vec![ScalarValue::integer(2)]]
    );
    assert_eq!(
        run(
            "SELECT CASE 1 WHEN NULL THEN 1/0 WHEN 1 THEN 4 WHEN 1/0 THEN 1 ELSE 1/0 END,
                    CASE NULL::int4 WHEN NULL THEN 1 END,
                    CASE 'abc' WHEN 'abc' THEN 5 END"
        ),
        [vec![
            ScalarValue::integer(4),
            ScalarValue::NULL,
            ScalarValue::integer(5)
        ]]
    );
    assert_eq!(
        run("SELECT CASE set_config('application_name', current_setting('application_name') || 'x', false)
                    WHEN 'no' THEN 1/0 WHEN 'x' THEN 1 ELSE 1/0 END"),
        [vec![ScalarValue::integer(1)]]
    );
    assert_eq!(
        run("SELECT current_setting('application_name')"),
        [vec![text("x")]]
    );
    let error = query(
        &mut session,
        "SELECT CASE NULL::int4 WHEN 1/0 THEN 1 ELSE 2 END",
    )
    .unwrap_err();
    assert_eq!(
        crate::into_diagnostic(error).unwrap().state,
        sql_error::SqlState::DIVISION_BY_ZERO
    );
}

#[test]
fn simple_case_infers_one_selector_type_across_multiple_when_arms() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    let sql = b"SELECT CASE $1 WHEN 1 THEN 10 WHEN 2::int8 THEN 20 ELSE 30 END";
    let error = session.describe_prepared(sql, &[]).err().unwrap();
    assert_eq!(
        crate::into_diagnostic(error).unwrap().state,
        sql_error::SqlState::UNDEFINED_FUNCTION
    );
    let inferred = session
        .describe_prepared(
            b"SELECT CASE $1 WHEN 'one' THEN 1 WHEN 'two' THEN 2 END",
            &[],
        )
        .unwrap();
    assert_eq!(inferred.parameters, [Some(Oid::TEXT.sql_type())]);
    let prepared = session
        .describe_prepared(sql, &[Some(Oid::INT4.sql_type())])
        .unwrap();
    assert_eq!(prepared.parameters, [Some(Oid::INT4.sql_type())]);
    for (input, expected) in [(1, 10), (2, 20), (3, 30)] {
        let mut rows = Vec::new();
        let parameters = [ScalarValue::integer(input)];
        session
            .query(sql, Some((&prepared, &parameters)), false, |_, batch, _| {
                rows.extend(batch);
                Ok(())
            })
            .unwrap();
        assert_eq!(rows, [vec![ScalarValue::integer(expected)]]);
    }
}

#[test]
fn simple_case_resolves_cross_type_equality_per_when_arm() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    let sql = "SELECT CASE 2 WHEN 3::int8 THEN 1 WHEN 2 THEN 2 ELSE 3 END";
    assert_eq!(
        query(&mut session, sql).unwrap(),
        [vec![ScalarValue::integer(2)]]
    );
    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let transaction = session.active.as_ref().unwrap();
    let operator = OPERATORS
        .iter()
        .find(|operator| operator.procedure.oid == procedure::INT48EQ)
        .unwrap();
    database(engine)
        .edit(
            &engine.catalog_transaction(transaction),
            &engine.catalog_snapshot(transaction).unwrap(),
        )
        .replace_operator_procedure_for_test(operator.oid, procedure::INT48LT)
        .unwrap();
    assert_eq!(
        query(&mut session, sql).unwrap(),
        [vec![ScalarValue::integer(1)]]
    );
    query(&mut session, "ROLLBACK").unwrap();
    assert_eq!(
        query(&mut session, sql).unwrap(),
        [vec![ScalarValue::integer(2)]]
    );
}

fn test_session() -> (tempfile::TempDir, Session) {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let session = Session::new(instance.main, Arc::new(config), || false, 1);
    (directory, session)
}

#[test]
fn escape_literals_are_validated_before_case_binding() {
    use sql_error::SqlState;
    let (_directory, mut session) = test_session();
    let sql = "SELECT E'\\xC3\\xA9', E'\\uD834\\uDD1E', E'\\v', E'a'\n'\\n', E'\\xC3'--ok\n'\\xA9', \
               'x'--ok\n'y', U&'\\0061\\+01D11E', U&'!0061\\' UESCAPE E'!', U&'\\D834'\n'\\DD1E', \
               $tag$a;$$b$tag$, /* outer /* inner */ outer */ 1--2";
    assert_eq!(
        query(&mut session, sql).unwrap(),
        [vec![
            text("é"),
            text("𝄞"),
            text("\u{b}"),
            text("a\n"),
            text("é"),
            text("xy"),
            text("a𝄞"),
            text("a\\"),
            text("𝄞"),
            text("a;$$b"),
            ScalarValue::integer(1),
        ]]
    );
    assert_eq!(
        query(
            &mut session,
            "SELECT int4 E'42', varchar(5) E'a\\nb', double precision E'1.5', boolean E'true', \
             text U&'\\0061', int4 U&'!0034!0032' UESCAPE '!', \
             (DATE E'2026-03-15')::text, (DATE '2026-'\n'03-15')::text, \
             N'abc', char 'abc', nchar(3) 'ab', national char varying(5) 'abc', \
             U&\"!0041\" UESCAPE '!' FROM (SELECT 7 AS \"A\") t",
        )
        .unwrap(),
        [vec![
            ScalarValue::integer(42),
            text("a\nb"),
            ScalarValue::double(1.5),
            ScalarValue::boolean(true),
            text("a"),
            ScalarValue::integer(42),
            text("2026-03-15"),
            text("2026-03-15"),
            text("abc"),
            text("abc"),
            text("ab "),
            text("abc"),
            ScalarValue::integer(7),
        ]]
    );
    let err = session
        .describe_prepared(b"SET standard_conforming_strings = off", &[])
        .and_then(|_| query(&mut session, "SET standard_conforming_strings = off"))
        .err()
        .unwrap();
    assert_eq!(
        crate::into_diagnostic(err).unwrap().state,
        SqlState::FEATURE_NOT_SUPPORTED
    );
    for (bad, state) in [
        ("SELECT E'\\uD834'\n'\\uDD1E'", SqlState::SYNTAX_ERROR),
        ("SELECT E'a' 'b'", SqlState::SYNTAX_ERROR),
        ("SELECT 'a' 'b'", SqlState::SYNTAX_ERROR),
        ("SELECT upper('a' 'b')", SqlState::SYNTAX_ERROR),
        ("SELECT upper(E'a' 'b')", SqlState::SYNTAX_ERROR),
        ("SELECT 'a' /*\n*/ 'b'", SqlState::SYNTAX_ERROR),
        ("SELECT E'abc\\'", SqlState::SYNTAX_ERROR),
        ("SELECT N'abc", SqlState::SYNTAX_ERROR),
        ("SELECT U&'abc", SqlState::SYNTAX_ERROR),
        ("SELECT U&\"abc", SqlState::SYNTAX_ERROR),
        ("SELECT $tag$abc", SqlState::SYNTAX_ERROR),
        ("SELECT 1 /* a /* b */", SqlState::SYNTAX_ERROR),
        ("SELECT \"\"", SqlState::SYNTAX_ERROR),
        ("SELECT 1 AS \"\"", SqlState::SYNTAX_ERROR),
        ("SELECT 1 AS U&\"\"", SqlState::SYNTAX_ERROR),
        ("SELECT `a`", SqlState::SYNTAX_ERROR),
        ("SELECT 123abc", SqlState::SYNTAX_ERROR),
        ("SELECT e 'abc'", SqlState::UNDEFINED_OBJECT),
        ("SELECT n 'abc'", SqlState::UNDEFINED_OBJECT),
        ("SELECT _utf8'abc'", SqlState::UNDEFINED_OBJECT),
        ("SELECT _utf8 'abc'", SqlState::UNDEFINED_OBJECT),
        ("SELECT _binary 'abc'", SqlState::UNDEFINED_OBJECT),
        ("SELECT int4E'42'", SqlState::UNDEFINED_OBJECT),
        ("SELECT DATE \"2026-03-15\"", SqlState::UNDEFINED_COLUMN),
        ("SELECT CASE WHEN false THEN U&'\\12' END", SqlState::SYNTAX_ERROR),
        ("SELECT CASE WHEN false THEN U&'\\D800' END", SqlState::SYNTAX_ERROR),
        ("SELECT CASE WHEN false THEN U&'\\0000' END", SqlState::SYNTAX_ERROR),
        ("SELECT CASE WHEN false THEN U&'a' UESCAPE '+' END", SqlState::SYNTAX_ERROR),
    ] {
        let err = session.describe_prepared(bad.as_bytes(), &[]).err().unwrap();
        assert_eq!(crate::into_diagnostic(err).unwrap().state, state, "{bad}");
    }
    for bad_utf8 in [
        &b"SELECT 1 -- \xff\n+ 2"[..],
        b"SELECT 1 /* \xff */ + 2",
        b"SELECT \"\xff\"",
        b"SELECT '\xff'",
        b"SELECT $$\xff$$",
        b"SELECT 1\0 ",
        b"SELECT 1\0\0",
    ] {
        let err = session.describe_prepared(bad_utf8, &[]).err().unwrap();
        assert_eq!(
            crate::into_diagnostic(err).unwrap().state,
            SqlState::CHARACTER_NOT_IN_REPERTOIRE
        );
    }
    let date_meta = session.describe_prepared(b"SELECT DATE E'2026-03-15'", &[]).unwrap();
    assert_eq!(date_meta.columns[0].name, b"date");
    query(&mut session, "SET DateStyle = 'SQL', 'DMY'").unwrap();
    query(&mut session, "SET DateStyle TO ISO").unwrap();
    assert_eq!(
        query(
            &mut session,
            "SELECT (DATE '06/05/2024')::text, (DATE E'06/05/2024')::text, \
             (TIMESTAMP '06/05/2024 01:02:03.123')::text, \
             (TIMESTAMP(3) '06/05/2024 01:02:03.123')::text, \
             (TIMESTAMP(3) '06/05/2024 23:59:59.9999')::text, \
             (TIMESTAMP(3) E'2024-12-31 23:59:59.9999')::text",
        )
        .unwrap(),
        [vec![
            text("2024-05-06"),
            text("2024-05-06"),
            text("2024-05-06 01:02:03.123"),
            text("2024-05-06 01:02:03.123"),
            text("2024-05-07 00:00:00"),
            text("2025-01-01 00:00:00"),
        ]]
    );
    query(&mut session, "RESET DateStyle").unwrap();
    assert_eq!(
        query(&mut session, "SELECT (DATE '06/05/2024')::text, (TIMESTAMP(3) '06/05/2024 01:02:03.123')::text").unwrap(),
        [vec![text("2024-06-05"), text("2024-06-05 01:02:03.123")]]
    );
    for (invalid_typed, expected_state) in [
        ("SELECT DATE '2024-02-30'", SqlState::DATETIME_FIELD_OVERFLOW),
        ("SELECT DATE '13/05/2024'", SqlState::DATETIME_FIELD_OVERFLOW),
        ("SELECT DATE 'not-a-date'", SqlState::INVALID_DATETIME_FORMAT),
        ("SELECT CASE WHEN false THEN int4 E'abc' ELSE 1 END", SqlState::INVALID_TEXT_REPRESENTATION),
        ("SELECT CASE WHEN false THEN int2 '99999' ELSE 1 END", SqlState::NUMERIC_VALUE_OUT_OF_RANGE),
        ("SELECT CASE WHEN false THEN numeric(3,1) 'abc' ELSE 1.0 END", SqlState::INVALID_TEXT_REPRESENTATION),
        ("SELECT CASE WHEN false THEN TIMESTAMP(3) '2024-02-30 01:02:03' END", SqlState::DATETIME_FIELD_OVERFLOW),
        ("SELECT CASE WHEN false THEN TIMESTAMP(3) 'not-a-timestamp' END", SqlState::INVALID_DATETIME_FORMAT),
    ] {
        let prep_err = session.describe_prepared(invalid_typed.as_bytes(), &[]).err().unwrap();
        assert_eq!(
            crate::into_diagnostic(prep_err).unwrap().state,
            expected_state,
            "describe_prepared: {invalid_typed}"
        );
        let exec_err = query(&mut session, invalid_typed).err().unwrap();
        assert_eq!(
            crate::into_diagnostic(exec_err).unwrap().state,
            expected_state,
            "query: {invalid_typed}"
        );
    }
    assert_eq!(
        query(&mut session, "SELECT CASE WHEN false THEN numeric(3,1) '999.9' ELSE 1.0 END").unwrap()[0][0]
            .as_decimal()
            .unwrap()
            .unwrap()
            .to_sql_text(),
        "1.0"
    );
    assert_eq!(
        query(&mut session, "SELECT CASE WHEN false THEN 'abc'::text::int4 ELSE 1 END").unwrap(),
        [vec![ScalarValue::integer(1)]]
    );
    let regclass_missing = query(&mut session, "SELECT '2'::text::regclass").err().unwrap();
    assert_eq!(
        crate::into_diagnostic(regclass_missing).unwrap().state,
        SqlState::UNDEFINED_TABLE
    );
    query(&mut session, "CREATE TABLE \"2\"(a int)").unwrap();
    assert_eq!(
        query(&mut session, "SELECT ('2'::text::regclass)::text").unwrap(),
        [vec![text("\"2\"")]]
    );
    query(&mut session, "DROP TABLE \"2\"").unwrap();
    for (escape, state) in [
        (r"\xFF", SqlState::CHARACTER_NOT_IN_REPERTOIRE),
        (r"\000", SqlState::CHARACTER_NOT_IN_REPERTOIRE),
        (r"\u12", SqlState::INVALID_ESCAPE_SEQUENCE),
        (r"\uD834\u12", SqlState::INVALID_ESCAPE_SEQUENCE),
        (r"\uD834\u0041", SqlState::SYNTAX_ERROR),
        (r"\uD800", SqlState::SYNTAX_ERROR),
        (r"\u0000", SqlState::SYNTAX_ERROR),
        (r"\U00110000", SqlState::SYNTAX_ERROR),
    ] {
        let sql = format!("SELECT CASE WHEN false THEN E'{escape}' END");
        let err = session.describe_prepared(sql.as_bytes(), &[]).err().unwrap();
        assert_eq!(crate::into_diagnostic(err).unwrap().state, state, "{sql}");
    }
}
