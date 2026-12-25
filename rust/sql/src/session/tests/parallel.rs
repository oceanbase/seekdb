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
use sql_error::SqlState;
use std::collections::HashSet;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread;
use values::ScalarValue;

#[test]
fn parallel_debug_dispatches_only_one_copy_and_forwards_errors_and_notices() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let leader = thread::current().id();
    let workers = Arc::new(Mutex::new(HashSet::new()));
    let seen = workers.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let signal = cancel.clone();
    let mut session = Session::new(
        instance.main,
        Arc::new(config),
        move || {
            let id = thread::current().id();
            if id == leader {
                return false;
            }
            seen.lock().unwrap().insert(id);
            signal.load(Ordering::SeqCst)
        },
        1,
    );
    let count = || std::mem::take(&mut *workers.lock().unwrap()).len();

    for (name, safety) in [
        ("safe_fn", "safe"),
        ("restricted_fn", "restricted"),
        ("unsafe_fn", "unsafe"),
    ] {
        query(&mut session, &format!("CREATE FUNCTION {name}(n int) RETURNS int LANGUAGE plpgsql PARALLEL {safety} AS $$ BEGIN RAISE NOTICE 'called'; RETURN 9 / n; END $$")).unwrap();
    }
    query(&mut session, "SET debug_parallel_query = on").unwrap();
    let text = query(
        &mut session,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT safe_fn(3)",
    )
    .unwrap();
    assert_eq!(count(), 0);
    assert_eq!(session.drain_notices().count(), 0);
    let text = text
        .iter()
        .map(|row| std::str::from_utf8(row[0].as_bytes().unwrap().unwrap()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(text[0], "Gather");
    assert!(text.iter().any(|line| line.trim() == "Workers Planned: 1"));
    assert!(!text.iter().any(|line| line.contains("Workers Launched")));

    let json = query(
        &mut session,
        "EXPLAIN (ANALYZE, FORMAT JSON, COSTS OFF, TIMING OFF) SELECT safe_fn(3)",
    )
    .unwrap();
    assert_eq!(count(), 1);
    assert_eq!(session.drain_notices().count(), 1);
    let json: serde_json::Value =
        serde_json::from_slice(json[0][0].as_bytes().unwrap().unwrap()).unwrap();
    let plan = &json[0]["Plan"];
    assert_eq!(plan["Node Type"], "Gather");
    assert_eq!(plan["Workers Planned"], 1);
    assert_eq!(plan["Workers Launched"], 1);
    assert_eq!(plan["Single Copy"], true);
    let input = &plan["Plans"][0];
    assert_eq!(input["Parent Relationship"], "Outer");
    for node in [plan, input] {
        assert_eq!(node["Actual Rows"].as_f64(), Some(1.0));
        assert_eq!(node["Actual Loops"], 1);
    }

    assert_eq!(
        query(&mut session, "SELECT safe_fn(3)").unwrap(),
        [vec![ScalarValue::bigint(3)]]
    );
    assert_eq!(count(), 1);
    let notes = session.drain_notices().collect::<Vec<_>>();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].message, "called");
    assert!(notes[0]
        .context
        .as_deref()
        .unwrap()
        .ends_with("parallel worker"));

    let error = crate::into_diagnostic(query(&mut session, "SELECT safe_fn(0)").unwrap_err()).unwrap();
    assert_eq!(count(), 1);
    assert_eq!(error.state, SqlState::DIVISION_BY_ZERO);
    assert!(error.context.as_deref().unwrap().ends_with("parallel worker"));
    assert_eq!(session.drain_notices().count(), 1);

    for sql in [
        "SELECT restricted_fn(1)",
        "SELECT unsafe_fn(1)",
        "SELECT safe_fn(1), restricted_fn(1)",
        "SELECT safe_fn(1) FROM (VALUES (1), (2)) AS v(n)",
        "SET max_parallel_workers_per_gather = 0",
        "SELECT safe_fn(1)",
        "RESET max_parallel_workers_per_gather",
        "RESET debug_parallel_query",
        "SELECT safe_fn(1)",
    ] {
        query(&mut session, sql).unwrap();
        assert_eq!(count(), 0, "{sql}");
    }
    query(&mut session, "SET debug_parallel_query = on").unwrap();
    cancel.store(true, Ordering::SeqCst);
    let error =
        crate::into_diagnostic(query(&mut session, "SELECT safe_fn(1)").unwrap_err()).unwrap();
    assert_eq!(error.state, SqlState::QUERY_CANCELED);
    assert_eq!(count(), 1);
    cancel.store(false, Ordering::SeqCst);
    assert_eq!(
        query(&mut session, "SELECT safe_fn(1)").unwrap(),
        [vec![ScalarValue::bigint(9)]]
    );
    assert_eq!(count(), 1);
    query(&mut session, "SET max_parallel_workers = 0").unwrap();
    let json = query(
        &mut session,
        "EXPLAIN (ANALYZE, FORMAT JSON, COSTS OFF, TIMING OFF) SELECT safe_fn(3)",
    )
    .unwrap();
    let json: serde_json::Value =
        serde_json::from_slice(json[0][0].as_bytes().unwrap().unwrap()).unwrap();
    assert_eq!(json[0]["Plan"]["Workers Planned"], 1);
    assert_eq!(json[0]["Plan"]["Workers Launched"], 0);
    assert_eq!(count(), 0);
}

#[test]
fn parallel_pl_reads_use_the_leaders_statement_snapshot_and_transaction() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Arc::new(
        Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap(),
    );
    let leader = thread::current().id();
    let other = instance.main.clone();
    let peer_config = config.clone();
    let pending = AtomicBool::new(true);
    let mut session = Session::new(
        instance.main,
        config,
        move || {
            // Commit between taking the leader's snapshot and the function's first SELECT.
            if thread::current().id() != leader && pending.swap(false, Ordering::SeqCst) {
                let mut writer = Session::new(other.clone(), peer_config.clone(), || false, 2);
                query(&mut writer, "INSERT INTO parallel_log VALUES (2)").unwrap();
            }
            false
        },
        1,
    );

    query(&mut session, "CREATE TABLE parallel_log (n int)").unwrap();
    query(&mut session, "INSERT INTO parallel_log VALUES (1)").unwrap();
    query(&mut session, "CREATE FUNCTION read_max() RETURNS int LANGUAGE plpgsql PARALLEL SAFE AS $$ DECLARE v int; BEGIN SELECT max(n) INTO v FROM parallel_log; RETURN v; END $$").unwrap();
    query(&mut session, "SET debug_parallel_query = on").unwrap();
    let read = |session: &mut Session| query(session, "SELECT read_max()").unwrap();
    assert_eq!(read(&mut session), [vec![ScalarValue::bigint(1)]]);
    assert_eq!(read(&mut session), [vec![ScalarValue::bigint(2)]]);
    query(&mut session, "BEGIN").unwrap();
    query(&mut session, "INSERT INTO parallel_log VALUES (3)").unwrap();
    assert_eq!(read(&mut session), [vec![ScalarValue::bigint(3)]]);
    query(&mut session, "ROLLBACK").unwrap();
    assert_eq!(read(&mut session), [vec![ScalarValue::bigint(2)]]);
}

#[test]
fn maintenance_workers_share_query_capacity_and_obey_both_limits() {
    use ::ddl::MaintenanceWorkers;

    fn budget(session: &Session) -> impl MaintenanceWorkers + '_ {
        session.maintenance_budget(session.execution_settings())
    }

    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
    query(&mut session, "SET max_parallel_workers = 3").unwrap();
    query(&mut session, "SET max_parallel_maintenance_workers = 2").unwrap();
    let mut observed = Vec::new();
    budget(&session).with_workers(8, &mut |count| {
        observed.push(count);
        budget(&session).with_workers(8, &mut |remaining| observed.push(remaining));
    });
    budget(&session).with_workers(1, &mut |count| observed.push(count));
    query(&mut session, "SET max_parallel_maintenance_workers = 0").unwrap();
    budget(&session).with_workers(8, &mut |count| observed.push(count));
    query(&mut session, "RESET max_parallel_maintenance_workers").unwrap();
    budget(&session).with_workers(8, &mut |count| observed.push(count));
    query(&mut session, "SET max_parallel_workers = 0").unwrap();
    budget(&session).with_workers(8, &mut |count| observed.push(count));
    assert_eq!(observed, [2, 1, 1, 0, 2, 0]);

    // PL utility statements use the pending settings even if the caller
    // cannot launch workers. The session's own budget remains unchanged.
    let mut local = session.execution_settings().clone();
    local.assign(variables::Key::MaxParallelWorkers, Some(variables::Value::Integer(3)), true, true);
    session.maintenance_budget(&local).with_workers(8, &mut |count| assert_eq!(count, 2));
    local.assign(variables::Key::MaxParallelMaintenanceWorkers, Some(variables::Value::Integer(0)), true, true);
    session.maintenance_budget(&local).with_workers(8, &mut |count| assert_eq!(count, 0));
    budget(&session).with_workers(8, &mut |count| assert_eq!(count, 0));
}
