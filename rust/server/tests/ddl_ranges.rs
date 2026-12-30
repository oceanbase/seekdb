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
}
