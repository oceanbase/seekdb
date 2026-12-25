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

use super::{query, Config, Instance, ScalarValue, Session};
use crate::session::Reply;
use std::sync::Arc;

fn session(dir: &std::path::Path, reopen: bool) -> Session {
    let instance = if reopen { Instance::open_existing(dir) } else { Instance::open(dir) }.unwrap();
    let config = Config::open(&dir.join("etc/test.conf"), Default::default()).unwrap();
    Session::new(instance.main, Arc::new(config), || false, 1)
}

fn run(s: &mut Session, sql: &str) {
    query(s, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn affected(s: &mut Session, sql: &str, tag: &str, count: u64) {
    let reply = s.query(sql.as_bytes(), None, false, |_, _, _| Ok(())).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    let Reply::Command(name, Some(n)) = reply else { panic!("{sql}") };
    assert_eq!((name, n), (tag, count), "{sql}");
}

fn ids(s: &mut Session, table: &str, expected: &[i32]) {
    let rows = query(s, &format!("SELECT id FROM {table} ORDER BY id")).unwrap();
    assert_eq!(rows, expected.iter().map(|&n| vec![ScalarValue::integer(n)]).collect::<Vec<_>>(), "{table}");
}

#[test]
fn also_projects_new_fields_and_keeps_the_input_count() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE orders(id INT PRIMARY KEY, amount INT DEFAULT 12)");
    run(&mut s, "CREATE TABLE logs(id INT PRIMARY KEY)");
    run(&mut s, "CREATE TABLE amounts(id INT PRIMARY KEY)");
    run(&mut s, "CREATE RULE log_insert AS ON INSERT TO orders DO ALSO INSERT INTO logs VALUES (NEW.id)");
    run(&mut s, "CREATE RULE log_amount AS ON INSERT TO orders DO INSERT INTO amounts SELECT NEW.amount");
    affected(&mut s, "INSERT INTO orders VALUES (1, 20), (2, DEFAULT)", "INSERT", 2);
    ids(&mut s, "orders", &[1, 2]);
    ids(&mut s, "logs", &[1, 2]);
    ids(&mut s, "amounts", &[12, 20]);
    run(&mut s, "DROP RULE log_amount ON orders");
    affected(&mut s, "INSERT INTO orders (id) SELECT 3", "INSERT", 1);
    ids(&mut s, "logs", &[1, 2, 3]);
    ids(&mut s, "amounts", &[12, 20]);
}

#[test]
fn nothing_suppresses_only_matching_commands_and_preserves_parameter_types() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE t(id INT PRIMARY KEY)");
    run(&mut s, "CREATE RULE skip AS ON INSERT TO t DO INSTEAD NOTHING");
    affected(&mut s, "INSERT INTO t VALUES (1)", "INSERT", 0);
    ids(&mut s, "t", &[]);
    let sql = b"INSERT INTO t VALUES ($1)";
    let metadata = s.describe_prepared(sql, &[]).unwrap().unwrap();
    assert_eq!(metadata.parameters.len(), 1);
    assert!(metadata.parameters[0].is_some());
    run(&mut s, "DROP RULE skip ON t");
    run(&mut s, "INSERT INTO t VALUES (1)");
    run(&mut s, "CREATE RULE no_change AS ON UPDATE TO t DO INSTEAD NOTHING");
    run(&mut s, "CREATE RULE no_delete AS ON DELETE TO t DO INSTEAD NOTHING");
    affected(&mut s, "UPDATE t SET id = 2 WHERE id = 1", "UPDATE", 0);
    affected(&mut s, "DELETE FROM t", "DELETE", 0);
    ids(&mut s, "t", &[1]);
}

#[test]
fn merge_rejects_all_write_events_before_lowering_to_insert() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY)");
    run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY)");
    run(&mut s, "INSERT INTO src VALUES (1)");
    let merge = "MERGE INTO dst t USING src s ON t.id=s.id WHEN NOT MATCHED THEN INSERT VALUES (s.id)";
    for event in ["INSERT", "UPDATE", "DELETE"] {
        run(&mut s, &format!("CREATE RULE stop AS ON {event} TO dst DO INSTEAD NOTHING"));
        let err = query(&mut s, merge).unwrap_err();
        assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::FEATURE_NOT_SUPPORTED);
        run(&mut s, "DROP RULE stop ON dst");
    }
    ids(&mut s, "dst", &[]);
    affected(&mut s, merge, "MERGE", 1);
    ids(&mut s, "dst", &[1]);
}

#[test]
fn rule_products_are_recursive_and_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    for table in ["a", "b", "c"] {
        run(&mut s, &format!("CREATE TABLE {table}(id INT PRIMARY KEY)"));
    }
    run(&mut s, "INSERT INTO c VALUES (2)");
    run(&mut s, "CREATE RULE ab AS ON INSERT TO a DO ALSO INSERT INTO b SELECT NEW.*");
    run(&mut s, "CREATE RULE bc AS ON INSERT TO b DO ALSO INSERT INTO c VALUES (NEW.*)");
    let err = query(&mut s, "INSERT INTO a VALUES (1), (2)").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::UNIQUE_VIOLATION);
    ids(&mut s, "a", &[]);
    ids(&mut s, "b", &[]);
    ids(&mut s, "c", &[2]);
    run(&mut s, "CREATE RULE ca AS ON INSERT TO c DO INSTEAD INSERT INTO a SELECT NEW.*");
    let err = query(&mut s, "INSERT INTO a VALUES (3)").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::INVALID_OBJECT_DEFINITION);
    ids(&mut s, "a", &[]);
    run(&mut s, "DROP RULE ca ON c");
    affected(&mut s, "INSERT INTO a VALUES (4)", "INSERT", 1);
    ids(&mut s, "b", &[4]);
    ids(&mut s, "c", &[2, 4]);
}

#[test]
fn instead_survives_rename_restart_and_cascade() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = session(dir.path(), false);
        run(&mut s, "CREATE TABLE t(id INT PRIMARY KEY)");
        run(&mut s, "CREATE TABLE dest(id INT PRIMARY KEY)");
        run(&mut s, "CREATE RULE redirect AS ON INSERT TO t DO INSTEAD INSERT INTO dest SELECT NEW.*");
        run(&mut s, "ALTER TABLE dest RENAME TO sink");
        assert!(query(&mut s, "DROP TABLE sink").is_err());
    }
    let mut s = session(dir.path(), true);
    affected(&mut s, "INSERT INTO t VALUES (5)", "INSERT", 1);
    ids(&mut s, "t", &[]);
    ids(&mut s, "sink", &[5]);
    run(&mut s, "DROP TABLE sink CASCADE");
    affected(&mut s, "INSERT INTO t VALUES (6)", "INSERT", 1);
    ids(&mut s, "t", &[6]);
}

#[test]
fn view_depth_limit_does_not_affect_the_next_statement() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE v0(id INT PRIMARY KEY)");
    run(&mut s, "INSERT INTO v0 VALUES (7)");
    for i in 1..=32 {
        run(&mut s, &format!("CREATE VIEW v{i} AS SELECT id FROM v{}", i - 1));
    }
    let err = query(&mut s, "SELECT id FROM v32").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED);
    ids(&mut s, "v1", &[7]);
}

#[test]
fn existing_view_write_rules_still_route_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE t(id INT PRIMARY KEY)");
    run(&mut s, "CREATE TABLE sink(id INT PRIMARY KEY)");
    run(&mut s, "CREATE VIEW v AS SELECT id FROM t");
    run(&mut s, "CREATE RULE redirect AS ON INSERT TO v DO INSTEAD INSERT INTO sink SELECT NEW.*");
    run(&mut s, "INSERT INTO v VALUES (7)");
    ids(&mut s, "t", &[]);
    ids(&mut s, "sink", &[7]);
    run(&mut s, "CREATE RULE audit AS ON UPDATE TO v DO ALSO INSERT INTO sink VALUES (NEW.*)");
    run(&mut s, "INSERT INTO t VALUES (1)");
    run(&mut s, "UPDATE v SET id=2 WHERE id=1");
    ids(&mut s, "sink", &[2, 7]);
}

#[test]
fn instead_view_binds_new_against_the_view_before_expanding_targets() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE t(id INT PRIMARY KEY, amount INT)");
    run(&mut s, "CREATE VIEW v AS SELECT id, amount FROM t");
    run(&mut s, "CREATE TABLE amounts(id INT PRIMARY KEY)");
    run(&mut s, "CREATE TABLE ids(id INT PRIMARY KEY)");
    run(&mut s, "CREATE RULE route_amount AS ON INSERT TO v DO INSTEAD INSERT INTO amounts SELECT NEW.amount");
    run(&mut s, "CREATE RULE route_id AS ON INSERT TO v DO INSTEAD INSERT INTO ids SELECT NEW.id");
    affected(&mut s, "INSERT INTO v(amount, id) VALUES (18, 8)", "INSERT", 1);
    ids(&mut s, "t", &[]);
    ids(&mut s, "amounts", &[18]);
    ids(&mut s, "ids", &[8]);
    run(&mut s, "CREATE RULE protect AS ON DELETE TO v DO INSTEAD NOTHING");
    run(&mut s, "INSERT INTO t VALUES (9, 19)");
    affected(&mut s, "DELETE FROM v", "DELETE", 0);
    ids(&mut s, "t", &[9]);
}

#[test]
fn named_target_columns_and_parameters_survive_projection() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT)");
    run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY, n INT, extra INT DEFAULT 42)");
    run(&mut s, "CREATE RULE send AS ON INSERT TO src DO INSTEAD INSERT INTO dst(n, id) VALUES (NEW.id, NEW.n)");
    run(&mut s, "ALTER TABLE src RENAME COLUMN n TO value_col");
    run(&mut s, "ALTER TABLE dst RENAME COLUMN n TO old_id");
    let sql = b"INSERT INTO src VALUES ($1, $2)";
    let metadata = s.describe_prepared(sql, &[]).unwrap().unwrap();
    let values = [ScalarValue::integer(11), ScalarValue::integer(12)];
    let reply = s.query(sql, Some((&metadata, &values)), false, |_, _, _| Ok(())).unwrap();
    assert!(matches!(reply, Reply::Command("INSERT", Some(1))));
    ids(&mut s, "src", &[]);
    let rows = query(&mut s, "SELECT id, old_id, extra FROM dst").unwrap();
    assert_eq!(rows, vec![vec![ScalarValue::integer(12), ScalarValue::integer(11), ScalarValue::integer(42)]]);
}

#[test]
fn also_runs_with_instead_nothing_without_stealing_the_tag() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE t(id INT PRIMARY KEY)");
    run(&mut s, "CREATE TABLE sink(id INT PRIMARY KEY)");
    run(&mut s, "CREATE RULE keep_log AS ON INSERT TO t DO ALSO INSERT INTO sink SELECT NEW.*");
    run(&mut s, "CREATE RULE no_insert AS ON INSERT TO t DO INSTEAD NOTHING");
    affected(&mut s, "INSERT INTO t VALUES (4)", "INSERT", 0);
    ids(&mut s, "sink", &[4]);
    ids(&mut s, "t", &[]);
}

#[test]
fn caller_needs_source_access_but_rule_owner_authorizes_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE ROLE app_writer");
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY)");
    run(&mut s, "CREATE TABLE audit_log(id INT PRIMARY KEY)");
    run(&mut s, "CREATE RULE log_src AS ON INSERT TO src DO ALSO INSERT INTO audit_log SELECT NEW.*");
    run(&mut s, "SET ROLE app_writer");
    let err = query(&mut s, "INSERT INTO src VALUES (1)").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::INSUFFICIENT_PRIVILEGE);
    run(&mut s, "RESET ROLE");
    run(&mut s, "GRANT INSERT ON src TO app_writer");
    run(&mut s, "SET ROLE app_writer");
    let err = query(&mut s, "INSERT INTO audit_log VALUES (2)").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::INSUFFICIENT_PRIVILEGE);
    run(&mut s, "INSERT INTO src VALUES (3)");
    run(&mut s, "RESET ROLE");
    ids(&mut s, "audit_log", &[3]);
}

#[test]
fn cascade_on_a_new_reference_preserves_other_rules_and_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = session(dir.path(), false);
        run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT, m INT)");
        run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY)");
        run(&mut s, "CREATE RULE copy_n AS ON INSERT TO src DO ALSO INSERT INTO dst SELECT NEW.n");
        run(&mut s, "CREATE RULE copy_m AS ON INSERT TO src DO ALSO INSERT INTO dst SELECT NEW.m");
        run(&mut s, "ALTER TABLE src DROP COLUMN n CASCADE");
        run(&mut s, "INSERT INTO src VALUES (1, 5)");
        ids(&mut s, "dst", &[5]);
        run(&mut s, "ALTER TABLE src DROP COLUMN m CASCADE");
    }
    let mut s = session(dir.path(), true);
    run(&mut s, "INSERT INTO src VALUES (2)");
    ids(&mut s, "src", &[1, 2]);
    ids(&mut s, "dst", &[5]);
}

#[test]
fn rule_expressions_survive_rename_reopen_and_column_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = session(dir.path(), false);
        run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT DEFAULT 10)");
        run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY, n INT)");
        run(&mut s, "CREATE RULE send AS ON INSERT TO src WHERE NEW.n > 1 DO ALSO INSERT INTO dst VALUES (NEW.id + 1, NEW.n * 2)");
        run(&mut s, "ALTER TABLE src RENAME COLUMN n TO value_col");
        run(&mut s, "ALTER TABLE dst RENAME COLUMN n TO doubled");
    }
    let mut s = session(dir.path(), true);
    run(&mut s, "INSERT INTO src VALUES (1, DEFAULT), (2, 1), (3, 7)");
    assert_eq!(query(&mut s, "SELECT id, doubled FROM dst ORDER BY id").unwrap(),
        vec![vec![ScalarValue::integer(2), ScalarValue::integer(20)], vec![ScalarValue::integer(4), ScalarValue::integer(14)]]);
    assert!(query(&mut s, "ALTER TABLE src DROP COLUMN value_col").is_err());
    run(&mut s, "ALTER TABLE src DROP COLUMN value_col CASCADE");
    run(&mut s, "INSERT INTO src VALUES (5)");
    ids(&mut s, "dst", &[2, 4]);
}

#[test]
fn conditional_instead_preserves_false_and_unknown_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT)");
    run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY)");
    run(&mut s, "CREATE RULE route AS ON INSERT TO src WHERE NEW.n > 0 DO INSTEAD INSERT INTO dst SELECT NEW.id");
    affected(&mut s, "INSERT INTO src VALUES (1, NULL), (2, 1), (3, -1)", "INSERT", 2);
    ids(&mut s, "src", &[1, 3]);
    ids(&mut s, "dst", &[2]);
    run(&mut s, "CREATE RULE protect AS ON DELETE TO src WHERE OLD.n < 0 DO INSTEAD NOTHING");
    affected(&mut s, "DELETE FROM src", "DELETE", 1);
    ids(&mut s, "src", &[3]);
}

#[test]
fn update_and_delete_read_matching_rows_and_distinguish_old_from_new() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT)");
    run(&mut s, "CREATE TABLE history(id INT PRIMARY KEY)");
    run(&mut s, "INSERT INTO src VALUES (1, 10), (2, 20), (3, 30)");
    run(&mut s, "CREATE RULE log_change AS ON UPDATE TO src WHERE NEW.n > OLD.n DO ALSO INSERT INTO history VALUES (OLD.n + NEW.n + NEW.id)");
    affected(&mut s, "UPDATE src SET n = n + 2 WHERE id < 3", "UPDATE", 2);
    ids(&mut s, "history", &[23, 44]);
    run(&mut s, "CREATE RULE log_drop AS ON DELETE TO src DO ALSO INSERT INTO history VALUES (OLD.n)");
    affected(&mut s, "DELETE FROM src WHERE id = 2", "DELETE", 1);
    ids(&mut s, "history", &[22, 23, 44]);
}

#[test]
fn multiple_actions_bind_target_columns_and_roll_back_together() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    for t in ["src", "dst", "other", "audit"] {
        run(&mut s, &format!("CREATE TABLE {t}(id INT PRIMARY KEY, n INT)"));
    }
    run(&mut s, "INSERT INTO dst VALUES (1, 10), (2, 20)");
    run(&mut s, "INSERT INTO other VALUES (1, 0), (2, 0)");
    run(&mut s, "CREATE RULE sync AS ON INSERT TO src DO ALSO (UPDATE dst SET n = n + NEW.n WHERE id = NEW.id; DELETE FROM other WHERE id = NEW.id; INSERT INTO audit VALUES (NEW.id, NEW.n);)");
    run(&mut s, "INSERT INTO audit VALUES (2, 999)");
    assert!(query(&mut s, "INSERT INTO src VALUES (2, 5)").is_err());
    ids(&mut s, "src", &[]);
    ids(&mut s, "other", &[1, 2]);
    run(&mut s, "INSERT INTO src VALUES (1, 7)");
    ids(&mut s, "other", &[2]);
    ids(&mut s, "audit", &[1, 2]);
    assert_eq!(query(&mut s, "SELECT n FROM dst ORDER BY id").unwrap(),
        vec![vec![ScalarValue::integer(17)], vec![ScalarValue::integer(20)]]);
}

#[test]
fn invalid_references_are_rejected_at_definition_time() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY)");
    run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY)");
    for (event, expr) in [("INSERT","OLD.id"), ("DELETE","NEW.id"), ("UPDATE","NEW.missing"), ("INSERT", "id")] {
        let sql = format!("CREATE RULE r AS ON {event} TO src DO ALSO INSERT INTO dst VALUES ({expr})");
        assert!(query(&mut s, &sql).is_err(), "{sql}");
    }
    assert!(query(&mut s, "CREATE RULE r AS ON INSERT TO src WHERE NEW.id DO INSTEAD NOTHING").is_err());
    run(&mut s, "INSERT INTO src VALUES (1)");
    ids(&mut s, "dst", &[]);
}

#[test]
fn view_instead_actions_write_back_to_the_base_without_false_recursion() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE base(id INT PRIMARY KEY, n INT)");
    run(&mut s, "CREATE TABLE audit(id INT PRIMARY KEY)");
    run(&mut s, "CREATE VIEW v AS SELECT n, id FROM base WHERE n > 0");
    run(&mut s, "CREATE RULE trace AS ON UPDATE TO base DO ALSO INSERT INTO audit VALUES (NEW.n)");
    run(&mut s, "CREATE RULE redirect AS ON UPDATE TO v DO INSTEAD UPDATE base SET n = NEW.n + 1 WHERE id = OLD.id");
    run(&mut s, "CREATE RULE remove_row AS ON DELETE TO v DO INSTEAD DELETE FROM base WHERE id = OLD.id");
    run(&mut s, "INSERT INTO base VALUES (1, 1), (2, -2)");
    affected(&mut s, "UPDATE v SET n = n + 5", "UPDATE", 1);
    ids(&mut s, "audit", &[7]);
    affected(&mut s, "DELETE FROM v", "DELETE", 1);
    ids(&mut s, "base", &[2]);
}

#[test]
fn qualified_update_routes_only_selected_rows_and_roundtrips_the_rule() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT)");
    run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY)");
    run(&mut s, "CREATE RULE redirect AS ON UPDATE TO src WHERE NEW.n > 10 DO INSTEAD (INSERT INTO dst VALUES (OLD.id); INSERT INTO dst VALUES (NEW.n + 10))");
    run(&mut s, "ALTER TABLE src RENAME COLUMN n TO amount");
    let rows = query(&mut s, "SELECT pg_get_ruledef(oid, true) FROM pg_rewrite WHERE rulename = 'redirect'").unwrap();
    let sql = std::str::from_utf8(rows[0][0].as_bytes().unwrap().unwrap()).unwrap();
    assert!(sql.contains("new.amount") && sql.contains("old.id") && sql.contains("WHERE"), "{sql}");
    run(&mut s, "DROP RULE redirect ON src");
    run(&mut s, sql);
    run(&mut s, "INSERT INTO src VALUES (1, 1), (2, 10), (3, 12)");
    affected(&mut s, "UPDATE src SET amount = amount + 1 WHERE id < 3", "UPDATE", 1);
    ids(&mut s, "dst", &[2, 21]);
    assert_eq!(query(&mut s, "SELECT amount FROM src ORDER BY id").unwrap(),
        vec![vec![ScalarValue::integer(2)], vec![ScalarValue::integer(10)], vec![ScalarValue::integer(12)]]);
}

#[test]
fn independent_action_runs_once_for_an_insert_select() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    for table in ["input", "src", "audit", "copied"] {
        run(&mut s, &format!("CREATE TABLE {table}(id INT PRIMARY KEY)"));
    }
    run(&mut s, "INSERT INTO input VALUES (1), (2)");
    run(&mut s, "CREATE RULE route AS ON INSERT TO src DO ALSO (INSERT INTO audit VALUES (42); INSERT INTO copied VALUES (NEW.id * 5))");
    affected(&mut s, "INSERT INTO src SELECT id FROM input", "INSERT", 2);
    ids(&mut s, "src", &[1, 2]);
    ids(&mut s, "audit", &[42]);
    ids(&mut s, "copied", &[5, 10]);
}

#[test]
fn prepared_update_observes_new_values_and_preserves_unnamed_parameter_slots() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT)");
    run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY, n INT)");
    run(&mut s, "INSERT INTO src VALUES (1, 2), (2, 4)");
    run(&mut s, "INSERT INTO dst VALUES (1, 9), (2, 7)");
    run(&mut s, "CREATE RULE sync AS ON UPDATE TO src WHERE NEW.n > OLD.n DO ALSO UPDATE dst SET n = n + NEW.n WHERE id = OLD.id");
    let sql = b"UPDATE src SET n = n + $1 WHERE id = $2";
    let metadata = s.describe_prepared(sql, &[]).unwrap().unwrap();
    let params = [ScalarValue::integer(3), ScalarValue::integer(2)];
    let reply = s.query(sql, Some((&metadata, &params)), false, |_, _, _| Ok(())).unwrap();
    assert!(matches!(reply, Reply::Command("UPDATE", Some(1))));
    assert_eq!(query(&mut s, "SELECT n FROM dst ORDER BY id").unwrap(),
        vec![vec![ScalarValue::integer(9)], vec![ScalarValue::integer(14)]]);
}

#[test]
fn multirow_rule_expands_each_image_and_roundtrips_all_rows() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = session(dir.path(), false);
        run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT)");
        run(&mut s, "CREATE TABLE audit(k INT, n INT, tag INT, id INT DEFAULT 7)");
        run(&mut s, "INSERT INTO src VALUES (1, 5), (2, 8)");
        run(&mut s, "CREATE RULE log_changes AS ON UPDATE TO src DO ALSO
            INSERT INTO audit VALUES (OLD.*, 1, DEFAULT), (NEW.*, 2, DEFAULT)");
    }
    let mut s = session(dir.path(), true);
    affected(&mut s, "UPDATE src SET n = n + 10 WHERE id = 1", "UPDATE", 1);
    let rows = query(&mut s, "SELECT pg_get_ruledef(oid, true) FROM pg_rewrite WHERE rulename = 'log_changes'").unwrap();
    let sql = std::str::from_utf8(rows[0][0].as_bytes().unwrap().unwrap()).unwrap();
    run(&mut s, "DROP RULE log_changes ON src");
    run(&mut s, sql);
    affected(&mut s, "UPDATE src SET n = n + 10 WHERE id = 2", "UPDATE", 1);
    let actual = query(&mut s, "SELECT k, n, tag, id FROM audit ORDER BY k, tag").unwrap();
    let expected = [[1, 5, 1, 7], [1, 15, 2, 7], [2, 8, 1, 7], [2, 18, 2, 7]]
        .map(|row| row.map(ScalarValue::integer).to_vec());
    assert_eq!(actual, expected);
}

#[test]
fn rule_actions_use_the_same_target_aliases_and_defaults_as_direct_writes() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT)");
    for table in ["direct", "dst"] {
        run(&mut s, &format!("CREATE TABLE {table}(id INT PRIMARY KEY DEFAULT 10, n INT DEFAULT 12)"));
        run(&mut s, &format!("INSERT INTO {table} VALUES (1, 3), (2, 4), (3, 5)"));
    }
    run(&mut s, "UPDATE direct AS d SET n = d.n + 4 WHERE d.id = 1");
    run(&mut s, "DELETE FROM direct AS d WHERE d.id = 2");
    run(&mut s, "INSERT INTO direct DEFAULT VALUES");
    run(&mut s, "CREATE RULE sync AS ON INSERT TO src DO ALSO (
        UPDATE dst AS d SET n = d.n + NEW.n WHERE d.id = NEW.id;
        DELETE FROM dst AS d WHERE d.id = NEW.id + 1;
        INSERT INTO dst DEFAULT VALUES)");
    run(&mut s, "INSERT INTO src VALUES (1, 4)");
    ids(&mut s, "dst", &[1, 3, 10]);
    assert_eq!(query(&mut s, "SELECT id, n FROM dst ORDER BY id").unwrap(),
               query(&mut s, "SELECT id, n FROM direct ORDER BY id").unwrap());
}

#[test]
fn event_images_are_qualified_read_only_and_local_to_each_rule() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT)");
    run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY, n INT)");
    for action in [
        "UPDATE dst SET NEW.n = 5",
        "UPDATE dst SET n = 5, n = NEW.n",
        "UPDATE dst SET n = OLD.n",
        "INSERT INTO dst VALUES (NEW.*), (OLD.*)",
        "INSERT INTO dst VALUES (NEW.*), (5)",
        "INSERT INTO dst SELECT NEW.* WHERE OLD.id > 0",
        "INSERT INTO dst SELECT NEW.* WHERE 1",
        "INSERT INTO dst SELECT NEW.* WHERE NEW.n = 1 LIMIT 1",
        "INSERT INTO dst SELECT NEW.* FROM src",
    ] {
        let sql = format!("CREATE RULE r AS ON INSERT TO src DO ALSO {action}");
        assert!(query(&mut s, &sql).is_err(), "{sql}");
    }
    run(&mut s, "CREATE RULE r AS ON INSERT TO src WHERE NEW.n IS NULL DO ALSO
        INSERT INTO dst SELECT NEW.id, 8 AS n");
    assert!(query(&mut s, "INSERT INTO dst VALUES (NEW.id, 1)").is_err());
    run(&mut s, "INSERT INTO src VALUES (1, NULL), (2, 2)");
    ids(&mut s, "dst", &[1]);
}

#[test]
fn subscripted_rule_assignments_keep_their_order_after_deparsing() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT)");
    run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY, a INT[])");
    run(&mut s, "INSERT INTO dst VALUES (1, ARRAY[0, 0]), (2, ARRAY[0, 0])");
    run(&mut s, "UPDATE dst SET a[1] = 7, a[2] = 8 WHERE id = 1");
    run(&mut s, "CREATE RULE edit AS ON INSERT TO src DO ALSO
        UPDATE dst SET a[1] = NEW.n, a[NEW.id] = NEW.n + 1 WHERE id = NEW.id");
    let rows = query(&mut s, "SELECT pg_get_ruledef(oid, true) FROM pg_rewrite WHERE rulename = 'edit'").unwrap();
    let sql = std::str::from_utf8(rows[0][0].as_bytes().unwrap().unwrap()).unwrap();
    run(&mut s, "DROP RULE edit ON src");
    run(&mut s, sql);
    run(&mut s, "INSERT INTO src VALUES (2, 7)");
    let rows = query(&mut s, "SELECT a FROM dst ORDER BY id").unwrap();
    assert_eq!(rows[0], rows[1]);
}

#[test]
fn boolean_assignments_and_where_types_match_direct_writes() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY)");
    run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY, positive BOOL)");
    for action in ["UPDATE dst SET positive = true WHERE id", "DELETE FROM dst WHERE id"] {
        let rule = format!("CREATE RULE bad AS ON INSERT TO src DO ALSO {action}");
        for sql in [action, rule.as_str()] {
            let error = query(&mut s, sql).unwrap_err();
            assert_eq!(error.downcast_ref::<sql_error::Diagnostic>().unwrap().state,
                       sql_error::SqlState::DATATYPE_MISMATCH);
        }
    }
    run(&mut s, "INSERT INTO dst VALUES (1, 1 > 0)");
    run(&mut s, "CREATE RULE sign AS ON INSERT TO src DO ALSO INSERT INTO dst VALUES (NEW.id, NEW.id > 0)");
    run(&mut s, "INSERT INTO src VALUES (-1), (2)");
    let sql = b"DELETE FROM dst WHERE $1";
    let metadata = s.describe_prepared(sql, &[]).unwrap().unwrap();
    let values = [ScalarValue::boolean(false)];
    let reply = s.query(sql, Some((&metadata, &values)), false, |_, _, _| Ok(())).unwrap();
    assert!(matches!(reply, Reply::Command("DELETE", Some(0))));
    let rows = query(&mut s, "SELECT id FROM dst WHERE positive ORDER BY id").unwrap();
    assert_eq!(rows, vec![vec![ScalarValue::integer(1)], vec![ScalarValue::integer(2)]]);
}

#[test]
fn replace_preserves_oid_and_switches_event_and_dependencies_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let oid_query = "SELECT oid FROM pg_rewrite WHERE rulename = 'route'";
    let oid;
    {
        let mut s = session(dir.path(), false);
        run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT, m INT)");
        run(&mut s, "CREATE TABLE first_log(id INT PRIMARY KEY)");
        run(&mut s, "CREATE TABLE second_log(id INT PRIMARY KEY)");
        run(&mut s, "CREATE OR REPLACE RULE route AS ON INSERT TO src DO ALSO
            INSERT INTO first_log VALUES (NEW.n)");
        oid = query(&mut s, oid_query).unwrap();
        assert_eq!(oid.len(), 1);
        run(&mut s, "INSERT INTO src VALUES (1, 10, 20)");
        ids(&mut s, "first_log", &[10]);
        run(&mut s, "CREATE OR REPLACE RULE route AS ON DELETE TO src WHERE OLD.m > 0
            DO INSTEAD INSERT INTO second_log VALUES (OLD.m)");
        assert_eq!(query(&mut s, oid_query).unwrap(), oid);
        run(&mut s, "DROP TABLE first_log");
        run(&mut s, "ALTER TABLE src DROP COLUMN n");
        assert!(query(&mut s, "DROP TABLE second_log").is_err());
        assert!(query(&mut s, "ALTER TABLE src DROP COLUMN m").is_err());
    }
    let mut s = session(dir.path(), true);
    assert_eq!(query(&mut s, oid_query).unwrap(), oid);
    run(&mut s, "INSERT INTO src VALUES (2, -1)");
    run(&mut s, "DELETE FROM src");
    ids(&mut s, "src", &[1]);
    ids(&mut s, "second_log", &[20]);
}

#[test]
fn failed_and_rolled_back_replacements_keep_the_original_rule() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY)");
    run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY)");
    run(&mut s, "CREATE RULE route AS ON INSERT TO src DO INSTEAD INSERT INTO dst VALUES (NEW.id)");
    let err = query(&mut s, "CREATE RULE route AS ON INSERT TO src DO INSTEAD NOTHING").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::DUPLICATE_OBJECT);
    assert!(query(&mut s, "CREATE OR REPLACE RULE route AS ON INSERT TO src DO INSTEAD
        INSERT INTO dst VALUES (NEW.missing)").is_err());
    run(&mut s, "INSERT INTO src VALUES (1)");
    run(&mut s, "BEGIN");
    run(&mut s, "CREATE OR REPLACE RULE route AS ON INSERT TO src DO INSTEAD NOTHING");
    run(&mut s, "INSERT INTO src VALUES (2)");
    ids(&mut s, "dst", &[1]);
    run(&mut s, "ROLLBACK");
    run(&mut s, "INSERT INTO src VALUES (3)");
    ids(&mut s, "src", &[]);
    ids(&mut s, "dst", &[1, 3]);
    assert!(query(&mut s, "DROP TABLE dst").is_err());
}

#[test]
fn drop_if_exists_only_skips_missing_objects_and_reports_the_right_name() {
    use sql_error::SqlState;
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY)");
    run(&mut s, "CREATE RULE stop AS ON INSERT TO src DO INSTEAD NOTHING");
    run(&mut s, "DROP RULE IF EXISTS stop ON src");
    assert_eq!(s.drain_notices().count(), 0);
    run(&mut s, "INSERT INTO src VALUES (1)");
    ids(&mut s, "src", &[1]);
    for (owner, label, state) in [
        ("src", r#"rule "stop" for relation "src""#, SqlState::UNDEFINED_OBJECT),
        ("absent", r#"relation "absent""#, SqlState::UNDEFINED_TABLE),
        ("no_schema.absent", r#"schema "no_schema""#, SqlState::INVALID_SCHEMA_NAME),
    ] {
        let err = query(&mut s, &format!("DROP RULE stop ON {owner}")).unwrap_err();
        assert_eq!(crate::into_diagnostic(err).unwrap().state, state);
        run(&mut s, &format!("DROP RULE IF EXISTS stop ON {owner}"));
        let notices: Vec<_> = s.drain_notices().map(|n| (n.severity, n.message)).collect();
        assert_eq!(notices, [("NOTICE", format!("{label} does not exist, skipping"))]);
    }
    run(&mut s, "CREATE ROLE visitor");
    run(&mut s, "SET ROLE visitor");
    let err = query(&mut s, "DROP RULE IF EXISTS stop ON src").unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, SqlState::INSUFFICIENT_PRIVILEGE);
}

#[test]
fn replace_cannot_overwrite_a_views_select_rule() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY)");
    run(&mut s, "INSERT INTO src VALUES (1)");
    run(&mut s, "CREATE VIEW v AS SELECT id FROM src");
    let err = query(&mut s, r#"CREATE OR REPLACE RULE "_RETURN" AS ON INSERT TO v DO INSTEAD NOTHING"#).unwrap_err();
    assert_eq!(crate::into_diagnostic(err).unwrap().state, sql_error::SqlState::INVALID_OBJECT_DEFINITION);
    assert!(query(&mut s, r#"DROP RULE IF EXISTS "_RETURN" ON v"#).is_err());
    ids(&mut s, "v", &[1]);
    run(&mut s, "CREATE OR REPLACE VIEW v AS SELECT id + 1 AS id FROM src");
    ids(&mut s, "v", &[2]);
}

#[test]
fn prepared_insert_in_another_session_tracks_replacement_and_drop() {
    let dir = tempfile::tempdir().unwrap();
    let db = Instance::open(dir.path()).unwrap();
    let config = Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut owner = Session::new(db.main.clone(), config.clone(), || false, 1);
    let mut writer = Session::new(db.main, config, || false, 2);
    run(&mut owner, "CREATE TABLE src(id INT PRIMARY KEY)");
    run(&mut owner, "CREATE TABLE dst(id INT PRIMARY KEY)");
    run(&mut owner, "CREATE OR REPLACE RULE route AS ON INSERT TO src DO INSTEAD
        INSERT INTO dst VALUES (NEW.id + 10)");
    let sql = b"INSERT INTO src VALUES ($1)";
    let metadata = writer.describe_prepared(sql, &[]).unwrap().unwrap();
    let mut insert = |id| {
        let values = [ScalarValue::integer(id)];
        writer.query(sql, Some((&metadata, &values)), false, |_, _, _| Ok(())).unwrap();
    };
    insert(1);
    run(&mut owner, "CREATE OR REPLACE RULE route AS ON INSERT TO src DO INSTEAD
        INSERT INTO dst VALUES (NEW.id + 100)");
    insert(2);
    run(&mut owner, "DROP RULE IF EXISTS route ON src");
    insert(3);
    ids(&mut owner, "dst", &[11, 102]);
    ids(&mut owner, "src", &[3]);
}

#[test]
fn nested_actions_keep_prepared_slots_and_only_return_the_original_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT)");
    run(&mut s, "CREATE TABLE stage(id INT PRIMARY KEY, n INT)");
    run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY)");
    run(&mut s, "CREATE RULE stage_row AS ON INSERT TO src DO ALSO INSERT INTO stage VALUES (NEW.id, NEW.n + 10)");
    run(&mut s, "CREATE RULE save_row AS ON INSERT TO stage DO ALSO INSERT INTO dst VALUES (NEW.n + NEW.n + NEW.id)");
    let sql = b"INSERT INTO src VALUES ($1, $2) RETURNING id, n";
    let metadata = s.describe_prepared(sql, &[]).unwrap().unwrap();
    assert_eq!(metadata.parameters.len(), 2);
    let params = [ScalarValue::integer(3), ScalarValue::integer(8)];
    let mut rows = Vec::new();
    let reply = s.query(sql, Some((&metadata, &params)), false, |_, batch, _| {
        rows.extend(batch);
        Ok(())
    }).unwrap();
    assert!(matches!(reply, Reply::Command("INSERT", Some(1))));
    assert_eq!(rows, vec![params.to_vec()]);
    ids(&mut s, "dst", &[39]);
}

#[test]
fn multidimensional_action_roundtrips_through_storage_and_ruledef() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = session(dir.path(), false);
        run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT)");
        run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY, a INT[][])");
        run(&mut s, "INSERT INTO dst VALUES (1, ARRAY[[1,2],[3,4]])");
        run(&mut s, "CREATE RULE patch AS ON INSERT TO src DO ALSO UPDATE dst SET a[NEW.id][2] = NEW.n");
    }
    let mut s = session(dir.path(), true);
    let rows = query(&mut s, "SELECT pg_get_ruledef(oid, true) FROM pg_rewrite WHERE rulename = 'patch'").unwrap();
    let sql = std::str::from_utf8(rows[0][0].as_bytes().unwrap().unwrap()).unwrap();
    run(&mut s, "DROP RULE patch ON src");
    run(&mut s, sql);
    run(&mut s, "INSERT INTO src VALUES (2, 19)");
    assert_eq!(query(&mut s, "SELECT a[1][2], a[2][2] FROM dst").unwrap(),
        vec![vec![ScalarValue::integer(2), ScalarValue::integer(19)]]);
}

#[test]
fn nested_view_and_base_rules_see_their_own_columns_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE orders(id INT PRIMARY KEY, amount INT)");
    run(&mut s, "CREATE TABLE history(id INT PRIMARY KEY)");
    run(&mut s, "CREATE VIEW details AS SELECT amount AS total, id FROM orders");
    run(&mut s, "CREATE VIEW items AS SELECT id, total FROM details");
    run(&mut s, "CREATE RULE base_log AS ON INSERT TO orders DO ALSO INSERT INTO history SELECT NEW.id");
    run(&mut s, "CREATE RULE detail_log AS ON INSERT TO details DO ALSO INSERT INTO history SELECT NEW.total");
    run(&mut s, "INSERT INTO items VALUES (3, 40)");
    ids(&mut s, "history", &[3, 40]);
}

#[test]
fn projected_insert_filters_survive_restart_and_do_not_qualify_the_event() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = session(dir.path(), false);
        run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY, n INT)");
        run(&mut s, "CREATE TABLE dst(id INT PRIMARY KEY)");
        run(&mut s, "CREATE RULE route AS ON INSERT TO src WHERE NEW.id > 0 DO INSTEAD (
            INSERT INTO dst SELECT NEW.id WHERE NEW.n > 10;
            INSERT INTO dst SELECT NEW.id + 100 WHERE NEW.n IS NULL)");
        run(&mut s, "ALTER TABLE src RENAME COLUMN n TO total");
    }
    let mut s = session(dir.path(), true);
    let rows = query(&mut s, "SELECT pg_get_ruledef(oid, true) FROM pg_rewrite WHERE rulename = 'route'").unwrap();
    let sql = std::str::from_utf8(rows[0][0].as_bytes().unwrap().unwrap()).unwrap();
    assert!(sql.contains("new.total") && sql.matches("WHERE").count() == 3, "{sql}");
    run(&mut s, "DROP RULE route ON src");
    run(&mut s, sql);
    affected(&mut s, "INSERT INTO src VALUES (-1, 40), (1, 1), (2, 20), (3, NULL)", "INSERT", 1);
    ids(&mut s, "src", &[-1]);
    ids(&mut s, "dst", &[2, 103]);
    assert!(query(&mut s, "ALTER TABLE src DROP COLUMN total").is_err());
}

#[test]
fn projected_insert_uses_only_the_images_it_references() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY)");
    run(&mut s, "CREATE TABLE dst(id INT)");
    run(&mut s, "CREATE RULE log AS ON UPDATE TO src DO ALSO (
        INSERT INTO dst SELECT 7 WHERE true;
        INSERT INTO dst SELECT 8 WHERE false;
        INSERT INTO dst SELECT 9 WHERE OLD.id > 1;
        INSERT INTO dst SELECT NEW.* WHERE NEW.id > OLD.id)");
    affected(&mut s, "UPDATE src SET id = id + 10", "UPDATE", 0);
    ids(&mut s, "dst", &[7]);
    run(&mut s, "INSERT INTO src VALUES (1), (2), (3)");
    affected(&mut s, "UPDATE src SET id = id + 10", "UPDATE", 3);
    ids(&mut s, "dst", &[7, 7, 9, 9, 11, 12, 13]);
}

#[test]
fn only_in_a_rule_keeps_inherited_rows_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id INT PRIMARY KEY)");
    run(&mut s, "CREATE TABLE dst(id INT)");
    run(&mut s, "CREATE TABLE child() INHERITS (dst)");
    run(&mut s, "INSERT INTO dst VALUES (1), (2)");
    run(&mut s, "INSERT INTO child VALUES (1), (2)");
    run(&mut s, "CREATE RULE edit AS ON INSERT TO src DO ALSO (
        UPDATE ONLY dst SET id = id + 10 WHERE id = NEW.id;
        DELETE FROM ONLY dst WHERE id = NEW.id + 1)");
    let rows = query(&mut s, "SELECT pg_get_ruledef(oid, true) FROM pg_rewrite WHERE rulename = 'edit'").unwrap();
    let sql = std::str::from_utf8(rows[0][0].as_bytes().unwrap().unwrap()).unwrap();
    assert!(sql.contains("UPDATE ONLY") && sql.contains("DELETE FROM ONLY"), "{sql}");
    run(&mut s, "DROP RULE edit ON src");
    run(&mut s, sql);
    run(&mut s, "INSERT INTO src VALUES (1)");
    ids(&mut s, "ONLY dst", &[11]);
    ids(&mut s, "child", &[1, 2]);
}

#[test]
fn conditional_instead_counts_rows_only_when_the_original_is_suppressed() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path(), false);
    run(&mut s, "CREATE TABLE src(id int PRIMARY KEY)");
    run(&mut s, "CREATE TABLE dst(id int PRIMARY KEY)");
    run(&mut s, "CREATE RULE route AS ON INSERT TO src WHERE NEW.id>0 DO INSTEAD INSERT INTO dst VALUES (NEW.id)");
    affected(&mut s, "INSERT INTO src VALUES (1)", "INSERT", 0);
    run(&mut s, "CREATE RULE skip AS ON INSERT TO src DO INSTEAD NOTHING");
    affected(&mut s, "INSERT INTO src VALUES (2)", "INSERT", 1);
    affected(&mut s, "INSERT INTO src VALUES (-1)", "INSERT", 0);
    ids(&mut s, "src", &[]);
    ids(&mut s, "dst", &[1, 2]);
}
