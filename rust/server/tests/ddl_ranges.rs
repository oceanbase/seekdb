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

use sql::{LanguageRegistry, RowDirectory, Session};
use sql_error::SqlState;
use std::sync::Arc;
use values::Truth;
use variables::instance::Config;

#[test]
fn ddl_ranges_keep_the_definition_zone_across_writes() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::open(&dir.path().join("server.conf"), Default::default()).unwrap();
    let kv = kv::KVStore::open(dir.path().join("kv")).unwrap();
    let store = RowDirectory::open(&dir.path().join("rows"), true)
        .unwrap()
        .start(
            kv_api::Store::new(kv),
            LanguageRegistry::new(None, &[]).unwrap(),
        )
        .unwrap();
    store.initialize().unwrap();
    let mut session = Session::new(store, Arc::new(config), || false, 1);
    session.start(None).unwrap();
    let mut run = |statement: &str| {
        let mut rows = Vec::new();
        session
            .query(statement.as_bytes(), None, false, |_, batch, _| {
                rows.extend(batch);
                Ok(())
            })
            .map_err(|e| sql::into_diagnostic(e).unwrap().state)?;
        Ok::<_, SqlState>(rows)
    };

    run("SET TIME ZONE 'Asia/Shanghai'").unwrap();
    run("CREATE TABLE visits (
         id int, ts timestamptz CHECK (ts <@ '[2024-01-01,2024-01-02)'::tstzrange),
         early boolean GENERATED ALWAYS AS
           (ts <@ '[2024-01-01 00:00,2024-01-01 01:00)'::tstzrange) STORED)")
    .unwrap();
    run("CREATE UNIQUE INDEX early_visit ON visits(id)
         WHERE ts <@ '[2024-01-01 00:00,2024-01-01 01:00)'::tstzrange")
    .unwrap();
    run("SET TIME ZONE 'UTC'").unwrap();
    run("INSERT INTO visits VALUES (1, '2023-12-31 16:30+00'), (1, '2023-12-31 17:00+00')")
        .unwrap();
    assert_eq!(
        run("UPDATE visits SET ts = '2023-12-31 16:45+00' WHERE NOT early").unwrap_err(),
        SqlState::UNIQUE_VIOLATION
    );
    assert_eq!(
        run("INSERT INTO visits VALUES (2, '2024-01-01 16:00+00')").unwrap_err(),
        SqlState::CHECK_VIOLATION
    );
    let rows = run("SELECT early FROM visits ORDER BY ts").unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0].truth().unwrap(), Truth::True);
    assert_eq!(rows[1][0].truth().unwrap(), Truth::False);

    // Reuse the partial index across equivalent local and UTC spellings.
    let skipped = run("INSERT INTO visits VALUES (1, '2023-12-31 16:40+00')
        ON CONFLICT (id) WHERE ts <@ '[2023-12-31 16:00,2023-12-31 17:00)'::tstzrange
        DO NOTHING RETURNING id")
    .unwrap();
    assert!(skipped.is_empty());
    let updated = run("INSERT INTO visits VALUES (1, '2023-12-31 16:50+00')
        ON CONFLICT (id) WHERE ts <@ '[2024-01-01 00:00+08,2024-01-01 01:00+08)'::tstzrange
        DO UPDATE SET id = 2 RETURNING id")
    .unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0][0].as_i64().unwrap(), Some(2));

    run("CREATE TABLE days (d date, n int)").unwrap();
    run("CREATE UNIQUE INDEX day_offset ON days ((d - DATE '2024-01-01'))").unwrap();
    run("INSERT INTO days VALUES ('2024-01-02', 1)").unwrap();
    let skipped = run("INSERT INTO days VALUES ('2024-01-02', 2)
        ON CONFLICT ((d - DATE '2024-01-01')) DO NOTHING RETURNING n")
    .unwrap();
    assert!(skipped.is_empty());
    run("INSERT INTO days VALUES ('2024-01-02', 3)
        ON CONFLICT ((d - DATE '2024-01-01')) DO UPDATE SET n = days.n + excluded.n")
    .unwrap();
    let rows = run("SELECT n FROM days").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].as_i64().unwrap(), Some(4));

    run("SET TIME ZONE 'Asia/Shanghai'").unwrap();
    run("CREATE TYPE visit_span AS RANGE (subtype = timestamptz, multirange_type_name = visit_spans)").unwrap();
    run("PREPARE visit_start AS SELECT lower('[2024-01-01 08:00,)'::visit_span)
         = '2024-01-01 00:00+00'::timestamptz").unwrap();
    run("PREPARE adjust AS INSERT INTO days VALUES ('2024-01-02', 5)
         ON CONFLICT ((d - DATE '2024-01-01'))
         DO UPDATE SET n = (SELECT CASE WHEN TIMESTAMPTZ '2024-01-01 08:00'
             = TIMESTAMPTZ '2024-01-01 00:00+00' THEN 5 ELSE 6 END)
         WHERE EXISTS (SELECT 1 WHERE TIMESTAMPTZ '2024-01-01 08:00'
             = TIMESTAMPTZ '2024-01-01 00:00+00') RETURNING n").unwrap();
    run("SET TIME ZONE 'UTC'").unwrap();
    let rows = run("EXECUTE adjust").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].as_i64().unwrap(), Some(5));
    let rows = run("EXECUTE visit_start").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].truth().unwrap(), Truth::True);

    run("SET TIME ZONE 'Asia/Shanghai'").unwrap();
    run("CREATE TABLE booked (r visit_span)").unwrap();
    run("INSERT INTO booked VALUES ('[2024-01-01 08:00,2024-01-01 09:00)')").unwrap();
    let rows = run("SELECT r::text, lower(r) = lower(visit_spans(r)) FROM booked").unwrap();
    assert_eq!(rows[0][1].truth().unwrap(), Truth::True);
    let text = std::str::from_utf8(rows[0][0].as_bytes().unwrap().unwrap()).unwrap();
    run(&format!("INSERT INTO booked VALUES ('{text}')")).unwrap();
    let rows = run("SELECT lower(r) = TIMESTAMPTZ '2024-01-01 00:00+00' FROM booked").unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row[0].truth().unwrap() == Truth::True));

    run("SET DateStyle = 'ISO, DMY'").unwrap();
    run("PREPARE add_slot AS INSERT INTO booked VALUES
         ('[20/02/2024 08:00,21/02/2024 09:00)'::visit_span) RETURNING lower(r)").unwrap();
    run("SET DateStyle = 'ISO, MDY'").unwrap();
    run("SET TIME ZONE 'UTC'").unwrap();
    let inserted = run("EXECUTE add_slot").unwrap();
    let expected = run("SELECT TIMESTAMPTZ '2024-02-20 00:00+00'").unwrap();
    assert_eq!(inserted[0][0].as_i64().unwrap(), expected[0][0].as_i64().unwrap());
}
