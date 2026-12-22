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

use super::{query, Arc, Config, Instance, ScalarValue, Session};

#[test]
fn gis_sql_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    let mut run = |sql: &str| query(&mut session, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    for statement in include_str!("../../../../../plugins/wasm/gis/install.sql")
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        run(statement);
    }
    let dimensions = run("SELECT length((geo.st_point(3,4)).wkb),
                length((geo.st_makepoint(3,4,5)).wkb),
                geo.st_makepoint(NULL::float8,4) IS NULL,
                (geo.st_makepoint(3,4)).srid");
    assert_eq!(
        dimensions,
        [vec![
            ScalarValue::integer(21),
            ScalarValue::integer(29),
            ScalarValue::boolean(true),
            ScalarValue::integer(0),
        ]]
    );
    run("CREATE TABLE buildings (id int PRIMARY KEY, geom geo.geometry)");
    run("INSERT INTO buildings VALUES (1,geo.st_makepoint(3,4)),
            (2,geo.st_makepoint(10,20)),(3,geo.st_makepoint(12,13)),(4,NULL)");
    let hits = run("SELECT id FROM buildings
        WHERE geo.st_intersects(geom,geo.st_makeenvelope(10,10,20,20)) ORDER BY id");
    assert_eq!(
        hits,
        [vec![ScalarValue::integer(2)], vec![ScalarValue::integer(3)]]
    );
    let results = run(
        "SELECT geo.st_intersects(geo.st_point(1,2),geo.st_point(1,2)),
        geo.st_intersects(geo.st_point(1,2),geo.st_point(2,1))",
    );
    assert_eq!(
        results,
        [vec![
            ScalarValue::boolean(true),
            ScalarValue::boolean(false)
        ]]
    );
    for statement in [
        "SELECT geo.st_intersects(ROW(4326,(geo.st_point(1,2)).wkb)::geo.geometry,geo.st_point(1,2))",
        "SELECT geo.st_point('Infinity'::float8,0)",
    ] {
        let error = query(&mut session,statement).unwrap_err();
        assert_eq!(crate::into_diagnostic(error).unwrap().state,sql_error::SqlState::INVALID_PARAMETER_VALUE);
    }
}
