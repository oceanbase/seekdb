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

//! Exercise the internal catalog representation before a SQL view exists.
use super::{database, query, Config, Instance, Session};
use crate::catalog::{Parameters, Snapshot};
use ::query::{codec, ColumnRef, Expr, Function, Query};
use ::sql_types::postgres::builtins::procedure;
use catalog::Oid;
use parser::{parse, ParseMode, SqlMode, StackBounds};
use std::sync::Arc;
use values::ScalarValue;

fn store(instance: &Instance, sql: &[u8]) -> Result<Vec<u8>, codec::Error<catalog::Error>> {
    let db = database(instance.main.engine());
    let snapshot = instance.main.engine().snapshot(None).unwrap();
    let path = [String::from("public")];
    let resolver = db
        .resolver(&snapshot)
        .with_search_path(catalog::SearchPath::new(&path, "root"));
    let lookup = Snapshot::new(
        |name: &catalog_types::TableName<'_>| {
            let table = db
                .find_table(&snapshot, std::str::from_utf8(name.name).unwrap())?
                .ok_or(catalog::Error::TableNotFound)?;
            Ok(catalog_types::RelationLookup::Table(
                table.into_descriptor()?.metadata(),
            ))
        },
        Parameters::Simple,
        resolver,
    );
    let parsed = parse(
        sql,
        SqlMode { postgres: true, ansi_quotes: true, ..SqlMode::default() },
        ParseMode::Sql,
        StackBounds {
            low: 0,
            high: usize::MAX,
        },
    )
    .unwrap();
    let context = crate::CompileSettings::default().binding(b"public", false);
    let tree = binding::bind_native_read(parsed.root(), sql, context, &lookup)
        .unwrap()
        .unwrap();
    codec::encode(tree, &resolver)
}

fn load(instance: &Instance, bytes: &[u8]) -> Result<Query<'static>, codec::Error<catalog::Error>> {
    let db = database(instance.main.engine());
    let snapshot = instance.main.engine().snapshot(None).unwrap();
    codec::decode(bytes, &db.resolver(&snapshot))
}

#[test]
fn stored_select_parameters_are_scoped_to_the_routine_signature() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    query(&mut session, "CREATE TABLE rf_codec(v int)").unwrap();
    let bytes = store(&instance, b"SELECT v, 1 AS n FROM rf_codec").unwrap();
    let db = database(instance.main.engine());
    let snapshot = instance.main.engine().snapshot(None).unwrap();
    let resolver = db.resolver(&snapshot);
    let (tree, refs) = codec::decode_definition(&bytes, &resolver).unwrap();
    let table = tree.relations[0].named_table().unwrap();
    assert_eq!(refs.relations[&table.id], [1].into());
    assert_eq!(
        codec::encode_routine_query(tree, &[], &resolver)
            .unwrap()
            .as_str()
            .as_bytes(),
        bytes
    );

    let args = [Oid::INT4.sql_type()];
    let mut tree = codec::decode(&bytes, &resolver).unwrap();
    tree.projection[1].expression = Expr::Parameter(::query::BoundParameter::Prepare {
        index: 0,
        sql_type: Some(args[0].clone()),
    });
    let stored = codec::encode_routine_query(tree, &args, &resolver).unwrap();
    assert_eq!(stored.references(), &refs);
    let stored = stored.as_str();
    assert!(stored.starts_with("Q8\n"));
    let (tree, dependencies) = codec::decode_routine_query(stored, &args, &resolver).unwrap();
    assert_eq!(dependencies, refs);
    assert!(matches!(
        codec::encode_definition(tree, &resolver),
        Err(codec::Error::Unsupported)
    ));
    assert!(matches!(
        codec::decode_definition(stored.as_bytes(), &resolver),
        Err(codec::Error::Unsupported)
    ));
    for wrong in [&[][..], &[Oid::INT8.sql_type()]] {
        assert!(matches!(
            codec::decode_routine_query(stored, wrong, &resolver),
            Err(codec::Error::Unsupported)
        ));
        let (tree, _) = codec::decode_routine_query(stored, &args, &resolver).unwrap();
        assert!(matches!(
            codec::encode_routine_query(tree, wrong, &resolver),
            Err(codec::Error::Unsupported)
        ));
    }
    assert!(matches!(
        codec::decode_routine_query("Q7\n{}", &args, &resolver),
        Err(codec::Error::UnknownFormat)
    ));
    assert!(matches!(
        codec::decode_routine_query("Q8\n{", &args, &resolver),
        Err(codec::Error::InvalidEncoding(_))
    ));
}

#[test]
fn stored_columns_follow_identity_across_renames_but_never_rebind_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config =
        Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main.clone(), config, || false, 1);
    let mut run = |sql: &str| query(&mut session, sql).unwrap();
    run("CREATE TABLE src (k INT PRIMARY KEY, gone INT, val INT)");
    run("ALTER TABLE src DROP COLUMN gone");
    let bytes = store(
        &instance,
        b"SELECT a.val, a.val + 1 AS result FROM src a WHERE a.k > 0",
    )
    .unwrap();
    let before = load(&instance, &bytes).unwrap();
    let old = before.relations[0].named_table().unwrap();
    run("ALTER TABLE src RENAME COLUMN val TO cost");
    run("ALTER TABLE src RENAME TO changed");
    run("CREATE TABLE src (k INT PRIMARY KEY, val INT)");
    let mut restored = load(&instance, &bytes).unwrap();
    let table = restored.relations[0].named_table().unwrap();
    assert_eq!(old.id, table.id);
    assert_ne!(old.version, table.version);
    assert_eq!(table.name, b"changed");
    assert_eq!(restored.relations[0].visible_name(), b"a");
    assert_eq!(restored.projection[0].display_name.as_ref(), b"val");
    assert_eq!(restored.projection[1].display_name.as_ref(), b"result");
    let Expr::Column(ColumnRef::Column(col)) = &restored.projection[0].expression else {
        panic!()
    };
    let Expr::Column(ColumnRef::Column(original)) = &before.projection[0].expression else {
        panic!()
    };
    let original = original.catalog_id().unwrap();
    assert_eq!(col.catalog_id().unwrap(), original);
    let Expr::Call {
        function: Function::Procedure(p),
        ..
    } = restored.projection[1].expression
    else {
        panic!()
    };
    assert!(p.operator.is_some());
    let db = database(instance.main.engine());
    let snap = instance.main.engine().snapshot(None).unwrap();
    assert!(matches!(
        codec::encode(before, &db.resolver(&snap)),
        Err(codec::Error::InvalidDefinition)
    ));
    assert_eq!(
        codec::encode(load(&instance, &bytes).unwrap(), &db.resolver(&snap)).unwrap(),
        bytes
    );
    drop(snap);
    rewrite::query(&mut restored);
    assert!(optimizer::optimize(restored).is_ok());
    run("ALTER TABLE changed DROP COLUMN cost");
    run("ALTER TABLE changed ADD COLUMN cost INT");
    assert!(matches!(
        load(&instance, &bytes),
        Err(codec::Error::InvalidDefinition)
    ));
}

#[test]
fn stored_comparisons_keep_both_identities_and_revalidate_the_snapshot() {
    use ::query::{ComparisonOperator, Predicate};

    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config = Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    query(&mut session, "CREATE TABLE t(id bigint PRIMARY KEY)").unwrap();
    let bytes = store(&instance, b"SELECT id FROM t WHERE id=2").unwrap();
    let mut query_tree = load(&instance, &bytes).unwrap();
    rewrite::query(&mut query_tree);
    let [Predicate::Compare { operator: ComparisonOperator::Catalog(procedure), .. }] =
        query_tree.filter.as_slice() else { panic!("missing comparison") };
    assert_eq!((procedure.oid, procedure.operator), (procedure::INT84EQ, Some(Oid(416))));

    let encoded = std::str::from_utf8(&bytes).unwrap();
    let original = format!("[{},416]", procedure::INT84EQ);
    for invalid in [
        // Wrong input types, a direct call, and a non-comparison operator.
        format!("[{},98]", procedure::TEXTEQ),
        format!("[{},null]", procedure::INT84EQ),
        format!("[{},688]", procedure::INT84PL),
    ] {
        let definition = encoded.replace(&original, &invalid);
        assert_ne!(encoded, definition);
        assert!(matches!(
            load(&instance, definition.as_bytes()),
            Err(codec::Error::InvalidDefinition)
        ), "{invalid}");
    }

    // Each syntax below used to store just an enum. Replacing int4eq must
    // invalidate all of them, even when the operator row itself keeps its OID.
    let definitions = [
        "SELECT 1=2", "SELECT NULLIF(1,2)", "SELECT 1 IN (2,3)",
        "SELECT CASE 2 WHEN 0::bigint THEN 1 WHEN 2 THEN 3 END",
        "SELECT id FROM t WHERE 1=2", "SELECT id FROM t WHERE 1 IN (2)",
    ].map(|source| store(&instance, source.as_bytes()).unwrap());
    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let tx = session.active.as_ref().unwrap();
    let snapshot = engine.catalog_snapshot(tx).unwrap();
    let transaction = engine.catalog_transaction(tx);
    let db = database(engine);
    db.edit(&transaction, &snapshot)
        .replace_operator_procedure_for_test(Oid(96), procedure::INT4LT).unwrap();
    let changed = engine.catalog_snapshot(tx).unwrap();
    let resolver = db.resolver(&changed);
    assert!(codec::decode(&bytes, &resolver).is_ok());
    for definition in &definitions {
        assert!(matches!(codec::decode(definition, &resolver),
            Err(codec::Error::Catalog(catalog::Error::InvalidCatalog))));
    }
    query(&mut session, "ROLLBACK").unwrap();
    for definition in &definitions {
        load(&instance, definition).unwrap();
    }
}

#[test]
fn simple_case_keeps_comparison_casts_local_to_each_arm() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    // A float8 comparison may round the selector. The int8 comparison must
    // still see the original value, regardless of the order of the arms.
    for sql in [
        "SELECT CASE 9007199254740993 WHEN 0::float8 THEN 1 WHEN 9007199254740992 THEN 2 ELSE 3 END",
        "SELECT CASE 9007199254740993 WHEN 9007199254740992 THEN 2 WHEN 0::float8 THEN 1 ELSE 3 END",
    ] {
        assert_eq!(query(&mut session, sql).unwrap(), [vec![ScalarValue::integer(3)]]);
        let bytes = store(&instance, sql.as_bytes()).unwrap();
        let mut restored = load(&instance, &bytes).unwrap();
        let Expr::Case(case) = &mut restored.projection[0].expression else { panic!() };
        assert_eq!(case.comparisons.len(), 2);
        case.comparisons.pop();
        let db = database(instance.main.engine());
        let snapshot = instance.main.engine().snapshot(None).unwrap();
        assert!(matches!(
            codec::encode(restored, &db.resolver(&snapshot)),
            Err(codec::Error::InvalidDefinition)
        ));
    }
}

#[test]
fn between_resolves_each_bound_against_the_original_subject() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    // Only the lower comparison may round the subject to float8.
    for (sql, expected) in [
        ("SELECT 9007199254740993 BETWEEN 0::float8 AND 9007199254740992", false),
        ("SELECT 9007199254740993 NOT BETWEEN 0::float8 AND 9007199254740992", true),
        ("SELECT 1 BETWEEN 1 AND 2.5", true),
        ("SELECT 1 NOT BETWEEN 1 AND 2.5", false),
    ] {
        assert_eq!(query(&mut session, sql).unwrap(), [vec![ScalarValue::boolean(expected)]], "{sql}");
        let bytes = store(&instance, sql.as_bytes()).unwrap();
        load(&instance, &bytes).unwrap();
    }
}

#[test]
fn not_between_uses_both_strict_operators_in_the_visible_catalog() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    query(&mut session, "CREATE TABLE t(id INT PRIMARY KEY)").unwrap();
    query(&mut session, "INSERT INTO t VALUES(0),(1),(2),(3)").unwrap();
    let sql = "SELECT id FROM t WHERE id NOT BETWEEN 1 AND 2 ORDER BY id";
    let bytes = store(&instance, sql.as_bytes()).unwrap();
    let outside = [vec![ScalarValue::integer(0)], vec![ScalarValue::integer(3)]];
    assert_eq!(query(&mut session, sql).unwrap(), outside);

    // Replace each strict operator by equality in isolation. Neither branch
    // of the disjunction may constrain the primary key scan by itself.
    let engine = instance.main.engine();
    let database = database(engine);
    for (operator, expected) in [(Oid(97), [1, 3]), (Oid(521), [0, 2])] {
        query(&mut session, "BEGIN").unwrap();
        let transaction = session.active.as_ref().unwrap();
        let snapshot = engine.catalog_snapshot(transaction).unwrap();
        database.edit(&engine.catalog_transaction(transaction), &snapshot)
            .replace_operator_procedure_for_test(operator, procedure::INT4EQ).unwrap();
        let changed = engine.catalog_snapshot(transaction).unwrap();
        assert!(matches!(
            codec::decode(&bytes, &database.resolver(&changed)),
            Err(codec::Error::Catalog(catalog::Error::InvalidCatalog))
        ));
        assert_eq!(query(&mut session, sql).unwrap(), expected.map(|id| vec![ScalarValue::integer(id)]));
        query(&mut session, "ROLLBACK").unwrap();
        load(&instance, &bytes).unwrap();
        assert_eq!(query(&mut session, sql).unwrap(), outside);
    }
}

fn check_procedure_rename(name: &str, oid: Oid, sql: &str, expected: &[Vec<ScalarValue>]) {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    query(&mut session, "CREATE TABLE items(id INT PRIMARY KEY)").unwrap();
    query(&mut session, "INSERT INTO items VALUES(3),(4)").unwrap();
    assert_eq!(query(&mut session, sql).unwrap(), expected);
    let stored = store(&instance, sql.as_bytes()).unwrap();

    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let db = database(engine);
    let tx = session.active.as_ref().unwrap();
    let snapshot = engine.catalog_snapshot(tx).unwrap();
    let transaction = engine.catalog_transaction(tx);
    let edit = db.edit(&transaction, &snapshot);
    // Move every overload so that implicit casts cannot select a different
    // sum overload under the old name.
    let procedures = db.resolver(&snapshot).procedure_oids(None, name).unwrap();
    assert!(procedures.contains(&oid));
    for procedure in procedures {
        edit.rename_procedure_for_test(procedure, "renamed_call").unwrap();
    }
    let changed = engine.catalog_snapshot(tx).unwrap();
    codec::decode(&stored, &db.resolver(&changed)).unwrap();
    let renamed = sql.replace(name, "renamed_call");
    assert_eq!(query(&mut session, &renamed).unwrap(), expected);

    // The procedure OID still has its original built-in name. A new view
    // must use the name from this call in the current catalog snapshot.
    query(&mut session, &format!("CREATE VIEW named_call AS {renamed}")).unwrap();
    let snapshot = engine.catalog_snapshot(session.active.as_ref().unwrap()).unwrap();
    let view = db.resolver(&snapshot).relation("named_call".into()).unwrap().unwrap();
    let tree = view.view_query().unwrap();
    assert_eq!(tree.projection[0].display_name.as_ref(), b"renamed_call");

    assert!(query(&mut session, sql).is_err());
    query(&mut session, "ROLLBACK").unwrap();
    assert_eq!(query(&mut session, sql).unwrap(), expected);
    assert!(query(&mut session, &renamed).is_err());
}

#[test]
fn renamed_aggregate_uses_its_catalog_kind() {
    check_procedure_rename(
        "count", procedure::COUNT_STAR, "SELECT pg_catalog.count(*) FROM items",
        &[vec![ScalarValue::bigint(2)]],
    );
    check_procedure_rename(
        "sum", procedure::SUM_INT4, "SELECT sum(id) FROM items", &[vec![ScalarValue::bigint(7)]],
    );
}

#[test]
fn exact_signatures_outweigh_any_before_selecting_the_function_kind() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    query(&mut session, "CREATE TABLE items(id INT PRIMARY KEY)").unwrap();
    query(&mut session, "INSERT INTO items VALUES (3), (4)").unwrap();
    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let tx = session.active.as_ref().unwrap();
    let snapshot = engine.catalog_snapshot(tx).unwrap();
    let transaction = engine.catalog_transaction(tx);
    let edit = database(engine).edit(&transaction, &snapshot);
    // Keep collation(any) visible alongside scalar, aggregate and window overloads.
    for oid in [procedure::UPPER, procedure::SUM_INT4, procedure::ROW_NUMBER] {
        edit.rename_procedure_for_test(oid, "collation").unwrap();
    }
    let expected = ScalarValue::from_bytes(&Oid::TEXT.sql_type(), b"ABC").unwrap();
    assert_eq!(query(&mut session, "SELECT collation('abc'::text)").unwrap(), [vec![expected]]);
    let binary = ScalarValue::from_bytes(&Oid::TEXT.sql_type(), b"binary").unwrap();
    assert_eq!(query(&mut session, "SELECT collation(true)").unwrap(), [vec![binary]]);
    assert_eq!(query(&mut session, "SELECT collation(id) FROM items").unwrap(),
               [vec![ScalarValue::bigint(7)]]);
    assert_eq!(query(&mut session, "SELECT collation() OVER (ORDER BY id) FROM items").unwrap(),
               [vec![ScalarValue::bigint(1)], vec![ScalarValue::bigint(2)]]);
    query(&mut session, "ROLLBACK").unwrap();
}

#[test]
fn renamed_window_uses_its_catalog_kind() {
    check_procedure_rename(
        "row_number", procedure::ROW_NUMBER, "SELECT row_number() OVER (ORDER BY id) FROM items",
        &[vec![ScalarValue::bigint(1)], vec![ScalarValue::bigint(2)]],
    );
}

#[test]
fn renamed_scalar_uses_its_catalog_kind() {
    let expected = ScalarValue::from_bytes(&Oid::TEXT.sql_type(), b"ABC").unwrap();
    check_procedure_rename(
        "upper", procedure::UPPER, "SELECT pg_catalog.upper('abc')", &[vec![expected.clone()]],
    );
    check_procedure_rename(
        "concat", procedure::CONCAT, "SELECT concat('A', NULL, 'B', 'C')", &[vec![expected]],
    );
}

#[test]
fn character_metadata_calls_retain_the_visible_procedure_identity() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let engine = instance.main.engine();
    let db = database(engine);
    let snapshot = engine.snapshot(None).unwrap();
    let resolver = db.resolver(&snapshot);
    let stored = store(&instance, br#"SELECT pg_catalog.charset('a'), "collation"(NULL)"#).unwrap();
    let restored = load(&instance, &stored).unwrap();
    let calls = [("charset", "utf8mb4"), ("collation", "C")];
    assert_eq!(restored.projection.len(), calls.len());
    for (column, (name, label)) in restored.projection.iter().zip(calls) {
        let Expr::Call { function: Function::Procedure(procedure), .. } = &column.expression else {
            panic!("expected a catalog call for {name}");
        };
        assert_eq!(resolver.procedure_oids(None, name).unwrap(), [procedure.oid]);
        assert_eq!(procedure.operator, None);

        let expected = ScalarValue::from_bytes(&Oid::TEXT.sql_type(), label.as_bytes()).unwrap();
        check_procedure_rename(name, procedure.oid, &format!("SELECT {name}('abc')"), &[vec![expected]]);
    }
}

#[test]
fn aggregate_transition_and_initial_state_follow_the_visible_catalog() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Arc::new(Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main.clone(), config, || false, 1);
    query(&mut session, "CREATE TABLE items(id INT PRIMARY KEY, g INT)").unwrap();
    query(&mut session, "INSERT INTO items VALUES(1,1),(2,1),(3,2)").unwrap();
    let grouped = "SELECT g,count(*) FROM items GROUP BY g ORDER BY g";
    let expected = |first, second| [
        vec![ScalarValue::integer(1), ScalarValue::bigint(first)],
        vec![ScalarValue::integer(2), ScalarValue::bigint(second)],
    ];
    query(&mut session, &format!("CREATE VIEW item_counts AS {grouped}")).unwrap();
    assert_eq!(query(&mut session, grouped).unwrap(), expected(2, 1));

    let engine = instance.main.engine();
    let database = database(engine);
    let restore = |snapshot: &engine::Snapshot| {
        database
            .resolver(snapshot)
            .relation("item_counts".into())
            .unwrap()
            .unwrap()
            .view_query()
    };
    query(&mut session, "BEGIN").unwrap();
    let replace = |session: &Session, transition, initial| {
        let transaction = session.active.as_ref().unwrap();
        let snapshot = engine.catalog_snapshot(transaction).unwrap();
        database.edit(&engine.catalog_transaction(transaction), &snapshot)
            .replace_aggregate_transition_for_test(procedure::COUNT_STAR, transition, initial).unwrap();
    };
    replace(&session, procedure::INT8INC, Some("10"));
    assert_eq!(query(&mut session, grouped).unwrap(), expected(12, 11));
    // The stored view identifies count(*). The new transition must be
    // resolved by OID even after its original name has disappeared.
    let tx = session.active.as_ref().unwrap();
    let snapshot = engine.catalog_snapshot(tx).unwrap();
    database.edit(&engine.catalog_transaction(tx), &snapshot)
        .rename_procedure_for_test(procedure::INT8DEC, "renamed_transition").unwrap();
    replace(&session, procedure::INT8DEC, Some("10"));
    let changed = engine.catalog_snapshot(tx).unwrap();
    assert_eq!(
        database.resolver(&changed).procedure_oids(None, "renamed_transition").unwrap(),
        [procedure::INT8DEC]
    );
    let restored = restore(&changed).unwrap();
    let Expr::Aggregate(call) = &restored.projection[1].expression else {
        panic!("expected count(*)")
    };
    assert_eq!(call.function.oid, procedure::COUNT_STAR);
    assert_eq!(query(&mut session, grouped).unwrap(), expected(8, 9));
    assert_eq!(query(&mut session, "SELECT count(*) FROM items WHERE id=0").unwrap(),
               [vec![ScalarValue::bigint(10)]]);
    // Reject an invalid int8 seed or a transition that needs an extra argument.
    for (transition, seed) in [
        (procedure::INT8INC, None),
        (procedure::INT8INC, Some("")),
        (procedure::INT8INC, Some("9223372036854775808")),
        (procedure::INT4_SUM, Some("10")),
    ] {
        replace(&session, transition, seed);
        let snapshot = engine.catalog_snapshot(session.active.as_ref().unwrap()).unwrap();
        assert!(matches!(restore(&snapshot), Err(catalog::Error::InvalidCatalog)));
    }
    assert!(query(&mut session, grouped).is_err());
    query(&mut session, "ROLLBACK").unwrap();
    assert_eq!(query(&mut session, grouped).unwrap(), expected(2, 1));
    restore(&engine.snapshot(None).unwrap()).unwrap();
}

#[test]
fn stored_aggregate_and_window_calls_require_the_declared_procedure_kind() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let bytes = store(&instance, b"SELECT count(*), count(1), sum(1), sum(1::bigint)").unwrap();
    let tree = load(&instance, &bytes).unwrap();
    let expected = [
        procedure::COUNT_STAR,
        procedure::COUNT_ANY,
        procedure::SUM_INT4,
        procedure::SUM_INT8,
    ];
    assert_eq!(tree.projection.len(), expected.len());
    for (item, expected) in tree.projection.iter().zip(expected) {
        let Expr::Aggregate(call) = &item.expression else { panic!("expected aggregate") };
        assert_eq!(call.function.oid, expected);
        assert_eq!(call.function.operator, None);
    }
    let window = store(&instance, b"SELECT row_number() OVER ()").unwrap();
    let tree = load(&instance, &window).unwrap();
    let Expr::Window(call) = &tree.projection[0].expression else { panic!("expected window") };
    assert_eq!(call.function.oid, procedure::ROW_NUMBER);
    assert_eq!(call.function.operator, None);
    // count(*) also returns int8 without arguments, but is not a window procedure.
    let encoded = String::from_utf8(window).unwrap();
    let invalid = encoded.replace(
        &format!("[{},null]", procedure::ROW_NUMBER),
        &format!("[{},null]", procedure::COUNT_STAR),
    );
    assert_ne!(invalid, encoded);
    assert!(matches!(load(&instance, invalid.as_bytes()), Err(codec::Error::InvalidDefinition)));
}

#[test]
fn cast_function_is_resolved_in_the_current_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config =
        Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main.clone(), config, || false, 1);
    let sql = "SELECT '42'::text::int4";
    assert_eq!(query(&mut session, sql).unwrap(), [vec![ScalarValue::integer(42)]]);
    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let tx = session.active.as_ref().unwrap();
    let snapshot = engine.catalog_snapshot(tx).unwrap();
    let transaction = engine.catalog_transaction(tx);
    // A function-backed cast takes precedence over generic string input.
    // length(text) has the right signature and an observably different result.
    database(engine).edit(&transaction, &snapshot)
        .insert_cast_for_test(Oid::TEXT, Oid::INT4, procedure::LENGTH_TEXT).unwrap();
    assert_eq!(query(&mut session, sql).unwrap(), [vec![ScalarValue::integer(2)]]);
    query(&mut session, "ROLLBACK").unwrap();
    assert_eq!(query(&mut session, sql).unwrap(), [vec![ScalarValue::integer(42)]]);
}

#[test]
fn implicit_oid_comparisons_revalidate_the_int8_cast() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    let definitions = [
        "SELECT 2147483648 = 3::oid",
        "SELECT 3::oid = 2147483648",
        "SELECT 2147483648::oid = 3::oid",
    ].map(|sql| store(&instance, sql.as_bytes()).unwrap());
    for definition in &definitions {
        load(&instance, definition).unwrap();
    }
    let binary = store(&instance, b"SELECT 3 = 3::oid").unwrap();
    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let database = database(engine);
    let transaction = session.active.as_ref().unwrap();
    let snapshot = engine.catalog_snapshot(transaction).unwrap();
    database.edit(&engine.catalog_transaction(transaction), &snapshot)
        .restrict_cast_for_test(Oid(10037)).unwrap();
    let changed = engine.catalog_snapshot(transaction).unwrap();
    let resolver = database.resolver(&changed);
    codec::decode(&binary, &resolver).unwrap();
    for definition in &definitions {
        assert!(matches!(
            codec::decode(definition, &resolver),
            Err(codec::Error::Catalog(catalog::Error::InvalidCatalog))
        ));
    }
    query(&mut session, "ROLLBACK").unwrap();
    for definition in &definitions {
        load(&instance, definition).unwrap();
    }
}

#[test]
fn regtype_membership_revalidates_the_implicit_oid_cast() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
    let mut session = Session::new(instance.main.clone(), Arc::new(config), || false, 1);
    let sql = "SELECT pg_typeof(1) IN ('int8','int4'), 'int4'::regtype NOT IN ('int8','text')";
    assert_eq!(query(&mut session, sql).unwrap(), [vec![ScalarValue::boolean(true); 2]]);
    let definition = store(&instance, sql.as_bytes()).unwrap();
    load(&instance, &definition).unwrap();

    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let database = database(engine);
    let transaction = session.active.as_ref().unwrap();
    let snapshot = engine.catalog_snapshot(transaction).unwrap();
    let cast = ::sql_types::postgres::builtins::CASTS.iter()
        .find(|cast| cast.source == Oid::REGTYPE && cast.target == Oid::OID).unwrap();
    database.edit(&engine.catalog_transaction(transaction), &snapshot)
        .restrict_cast_for_test(cast.oid).unwrap();
    let changed = engine.catalog_snapshot(transaction).unwrap();
    assert!(matches!(
        codec::decode(&definition, &database.resolver(&changed)),
        Err(codec::Error::Catalog(catalog::Error::InvalidCatalog))
    ));
    query(&mut session, "ROLLBACK").unwrap();
    load(&instance, &definition).unwrap();
}

#[test]
fn stored_casts_check_identity_signatures_and_typmod_functions() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let bytes = store(&instance, b"SELECT 1::bigint, 1::oid, 1::numeric(6,2)").unwrap();
    let tree = load(&instance, &bytes).unwrap();
    let cast = |expression: &Expr| match expression {
        Expr::Call { function: Function::CatalogCast { cast, .. }, .. } => *cast,
        _ => panic!("missing catalog cast"),
    };
    let integer = cast(&tree.projection[0].expression);
    assert_eq!((integer.oid, integer.function), (Oid(10010), procedure::INT8_FROM_INT4));
    let binary = cast(&tree.projection[1].expression);
    assert_eq!((binary.oid, binary.function), (Oid(10039), Oid::INVALID));
    let numeric = &tree.projection[2].expression;
    assert_eq!(cast(numeric).function, procedure::NUMERIC_TYPMOD);
    let Expr::Call { operands, .. } = numeric else { panic!() };
    assert_eq!(cast(&operands[0]).function, procedure::NUMERIC_FROM_INT4);

    let encoded = String::from_utf8(bytes).unwrap();
    for (field, old, new) in [
        ("oid", Oid(10010), Oid(10011)),
        ("function", procedure::INT8_FROM_INT4, procedure::INT4_FROM_INT8),
        ("function", Oid::INVALID, procedure::INT8_FROM_INT4),
        ("function", procedure::NUMERIC_TYPMOD, procedure::VARCHAR_TYPMOD),
    ] {
        let damaged = encoded.replace(&format!(r#""{field}":{old}"#), &format!(r#""{field}":{new}"#));
        assert_ne!(damaged, encoded);
        assert!(matches!(
            load(&instance, damaged.as_bytes()),
            Err(codec::Error::Catalog(catalog::Error::InvalidCatalog))
        ));
    }
}

#[test]
fn stored_calls_validate_decimal_declarations_before_planning() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let bytes = store(&instance, b"SELECT 1::numeric(6,2)").unwrap();
    let restored = load(&instance, &bytes).unwrap();
    assert_eq!(
        restored.projection[0]
            .expression
            .return_type()
            .decimal_parts(),
        Some((6, 2))
    );
    let encoded = String::from_utf8(bytes).unwrap();
    assert!(encoded.starts_with("Q8\n"));
    let numeric = r#"{"oid":1700,"typmod":393222,"collation":0}"#;
    for invalid in [
        // Precision zero with scale two.
        r#"{"oid":1700,"typmod":6,"collation":0}"#,
        // A former type tag must not become valid by updating only the header.
        r#"{"DateTime":{"precision":3}}"#,
        r#""U64""#,
    ] {
        let damaged = encoded.replace(numeric, invalid);
        assert_ne!(encoded, damaged);
        assert!(
            matches!(
                load(&instance, damaged.as_bytes()),
                Err(codec::Error::InvalidEncoding(_))
            ),
            "{invalid}"
        );
    }
    for old in [b"Q1\n{}", b"Q2\n{}", b"Q3\n{}", b"Q4\n{}", b"Q5\n{}", b"Q6\n{}", b"Q7\n{}"] {
        assert!(matches!(
            load(&instance, old),
            Err(codec::Error::UnknownFormat)
        ));
    }
}

#[test]
fn stored_calls_outlive_sql_buffers_and_reject_damaged_input() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let bytes = store(&instance, &b"SELECT abs(-1) AS n".to_vec()).unwrap();
    let tree = load(&instance, &bytes).unwrap();
    assert_eq!(tree.projection[0].display_name.as_ref(), b"n");
    let Expr::Call {
        function: Function::Procedure(p),
        ..
    } = tree.projection[0].expression
    else {
        panic!()
    };
    assert!(p.operator.is_none());
    let db = database(instance.main.engine());
    let snapshot = instance.main.engine().snapshot(None).unwrap();
    let resolver = db.resolver(&snapshot);
    let mut invalid = load(&instance, &bytes).unwrap();
    invalid.sources.roots.push(::query::SourceId(99));
    assert!(matches!(
        codec::encode(invalid, &resolver),
        Err(codec::Error::InvalidDefinition)
    ));
    let mut deep = tree;
    let expr = &mut deep.projection[0].expression;
    let p_result = expr.return_type().clone();
    for _ in 0..130 {
        *expr = Expr::Call {
            sql: None,
            function: Function::Procedure(p),
            operands: Box::new([std::mem::replace(expr, Expr::Null)]),
            return_type: p_result.clone(),
            nullable: false,
        };
    }
    assert!(matches!(
        codec::encode(deep, &resolver),
        Err(codec::Error::InvalidEncoding(_))
    ));
    assert!(matches!(
        load(&instance, b"unknown"),
        Err(codec::Error::UnknownFormat)
    ));
    assert!(matches!(
        load(&instance, &bytes[..bytes.len() - 1]),
        Err(codec::Error::InvalidEncoding(_))
    ));
}

#[test]
fn stored_view_preserves_function_oids_after_restart() {
    let directory = tempfile::tempdir().unwrap();
    {
        let instance = Instance::open(directory.path()).unwrap();
        let config = Config::open(&directory.path().join("etc/test.conf"), Default::default()).unwrap();
        let mut session = Session::new(instance.main, Arc::new(config), || false, 1);
        query(
            &mut session,
            "CREATE VIEW session_values AS SELECT current_schema() AS active_schema,
                pg_typeof(1) AS value_type, concat(65::regproc) AS label",
        ).unwrap();
    }
    let instance = Instance::open_existing(directory.path()).unwrap();
    let engine = instance.main.engine();
    let snapshot = engine.snapshot(None).unwrap();
    let catalog = database(engine);
    let view = catalog.resolver(&snapshot).relation("session_values".into()).unwrap().unwrap();
    let tree = view.view_query().unwrap();
    let expected = [procedure::CURRENT_SCHEMA, procedure::PG_TYPEOF, procedure::CONCAT];
    assert_eq!(tree.projection.len(), expected.len());
    for (column, expected) in tree.projection.iter().zip(expected) {
        let Expr::Call { function: Function::Procedure(function), .. } = &column.expression else {
            panic!("missing procedure identity");
        };
        assert_eq!(function.oid, expected);
    }
}

#[test]
fn stored_scopes_preserve_distinct_slots_for_one_relation() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config =
        Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main.clone(), config, || false, 1);
    query(
        &mut session,
        "CREATE TABLE src (k INT PRIMARY KEY, val INT)",
    )
    .unwrap();
    let bytes = store(
        &instance,
        b"SELECT a.val,b.val FROM src a JOIN src b ON a.k=b.k",
    )
    .unwrap();
    let tree = load(&instance, &bytes).unwrap();
    assert_eq!(
        tree.relations[0].named_table().unwrap().id,
        tree.relations[1].named_table().unwrap().id
    );
    for (i, target) in tree.projection.iter().enumerate() {
        assert_eq!(target.source_relation(), Some(::query::RelationIndex(i)));
    }
    for sql in [
        "SELECT a.val FROM (SELECT val FROM src) a",
        "WITH x AS (SELECT val FROM src) SELECT val FROM x",
        "SELECT k FROM src UNION ALL SELECT val FROM src",
        "SELECT a.k FROM src a WHERE EXISTS (SELECT 1 FROM src b WHERE b.val=a.k)",
    ] {
        let bytes = store(&instance, sql.as_bytes()).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let tree = load(&instance, &bytes).unwrap();
        assert_eq!(tree.projection.len(), 1);
        assert!(tree.projection[0].sql_type.is_some(), "{sql}");
    }
}

#[test]
fn view_lookup_keeps_the_snapshot_and_invalidates_reused_names() {
    // pgtest can see rule rows but cannot call the typed, cached loader.
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config =
        Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main.clone(), config, || false, 1);
    let mut run = |sql: &str| query(&mut session, sql).unwrap();
    run("CREATE TABLE src(id INT PRIMARY KEY, v INT)");
    run("CREATE VIEW readings AS SELECT v AS original FROM src");
    let cache = catalog::Cache::default();
    let db = database(instance.main.engine()).with_cache(&cache);
    let snapshot = instance.main.engine().snapshot(None).unwrap();
    let read = |snap: &engine::Snapshot| {
        db.resolver(snap)
            .relation("readings".into())
            .unwrap()
            .map(|relation| relation.view_query().unwrap())
    };
    let initial = read(&snapshot).unwrap();
    let id = initial.relations[0].named_table().unwrap().id;
    assert_eq!(initial.projection[0].display_name.as_ref(), b"original");
    assert_eq!(read(&snapshot).unwrap().relations[0].visible_name(), b"src");
    run("ALTER TABLE src RENAME TO changed");
    let now = instance.main.engine().snapshot(None).unwrap();
    let restored = read(&now).unwrap();
    assert_eq!(restored.relations[0].named_table().unwrap().id, id);
    assert_eq!(restored.relations[0].visible_name(), b"changed");
    run("DROP VIEW readings");
    assert!(read(&instance.main.engine().snapshot(None).unwrap()).is_none());
    run("CREATE VIEW readings AS SELECT 42 AS replacement");
    let current = instance.main.engine().snapshot(None).unwrap();
    assert_eq!(
        read(&current).unwrap().projection[0].display_name.as_ref(),
        b"replacement"
    );
    assert_eq!(read(&snapshot).unwrap().relations[0].visible_name(), b"src");
    assert!(read(&current).unwrap().relations.is_empty());
}

#[test]
fn quantified_comparisons_preserve_coercions_in_views_and_execution() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config =
        Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main.clone(), config, || false, 1);
    let mut run = |sql: &str| query(&mut session, sql).unwrap();
    run("CREATE TABLE t (id INT PRIMARY KEY, c CHAR(3), v VARCHAR(6))");
    run("INSERT INTO t VALUES (1,'a','a '),(2,'b','x'),(3,NULL,NULL)");
    for predicate in [
        "c = ANY(SELECT v FROM t)",
        "v IN (SELECT c FROM t)",
        "c IN (SELECT v FROM t)",
        "c <> ALL(SELECT v FROM t WHERE id=2) AND id=1",
        "id = ANY(SELECT 1.0 FROM t)",
        "id::numeric IN (SELECT id FROM t WHERE id=1)",
    ] {
        let sql = format!("SELECT id FROM t WHERE {predicate}");
        let bytes = store(&instance, sql.as_bytes()).unwrap();
        load(&instance, &bytes).unwrap();
        assert_eq!(run(&sql), [vec![values::ScalarValue::integer(1)]], "{sql}");
    }
    assert!(run("SELECT id FROM t WHERE c NOT IN (SELECT v FROM t)").is_empty());
}

#[test]
fn stored_calls_are_checked_and_rewritten_inside_conditional_branches() {
    use ::query::Predicate;
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let bytes = store(
        &instance,
        b"SELECT coalesce(NULL::bool, CASE WHEN true THEN abs(-2) IN (2) ELSE false END)",
    ).unwrap();
    let mut restored = load(&instance, &bytes).unwrap();
    fn condition<'a>(tree: &'a Query<'_>) -> &'a Predicate {
        let Expr::Coalesce { operands, .. } = &tree.projection[0].expression else { panic!() };
        let Expr::Case(case) = &operands[1] else { panic!() };
        let Expr::Predicate(predicate) = &case.arms[0][1] else { panic!() };
        predicate
    }
    assert!(matches!(condition(&restored), Predicate::Membership { .. }));
    rewrite::query(&mut restored);
    assert!(matches!(condition(&restored), Predicate::Compare { .. }));

    let encoded = String::from_utf8(bytes).unwrap();
    let invalid = encoded.replace(
        &format!("[{},null]", procedure::ABS_INT4),
        &format!("[{},null]", procedure::LOWER),
    );
    assert_ne!(encoded, invalid);
    assert!(matches!(
        load(&instance, invalid.as_bytes()),
        Err(codec::Error::InvalidDefinition)
    ));
}

#[test]
fn row_expressions_share_attribute_identity_and_reject_foreign_formats() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let config =
        Arc::new(Config::open(&dir.path().join("etc/test.conf"), Default::default()).unwrap());
    let mut session = Session::new(instance.main.clone(), config, || false, 1);
    query(&mut session, "CREATE TABLE src(a int, b int, c int)").unwrap();
    query(&mut session, "ALTER TABLE src DROP COLUMN b").unwrap();
    let bytes = store(&instance, b"SELECT a+c, c FROM src").unwrap();
    let tree = load(&instance, &bytes).unwrap();
    let id = tree.relations[0].named_table().unwrap().id;
    let values: Vec<_> = tree.projection.into_iter().map(|t| t.expression).collect();
    let db = database(instance.main.engine());
    let before = instance.main.engine().snapshot(None).unwrap();
    let (stored, columns) =
        codec::encode_expressions(id, values.clone(), &db.resolver(&before)).unwrap();
    assert_eq!(columns.relations[&id], [1, 3].into());
    query(&mut session, "ALTER TABLE src RENAME COLUMN c TO d").unwrap();
    let now = instance.main.engine().snapshot(None).unwrap();
    let resolver = db.resolver(&now);
    let (restored, refs) = codec::decode_expressions(id, &stored, &resolver).unwrap();
    assert!(restored == values);
    assert_eq!(columns, refs);
    assert!(codec::decode_expressions(id, &bytes, &resolver).is_err());
    assert!(codec::decode(&stored, &resolver).is_err());
    query(&mut session, "ALTER TABLE src DROP COLUMN d").unwrap();
    let after = instance.main.engine().snapshot(None).unwrap();
    assert!(codec::decode_expressions(id, &stored, &db.resolver(&after)).is_err());
}

#[test]
fn stored_session_calls_keep_their_overload_identity() {
    let directory = tempfile::tempdir().unwrap();
    let instance = Instance::open(directory.path()).unwrap();
    let engine = instance.main.engine();
    let snapshot = engine.snapshot(None).unwrap();
    let catalog = database(engine);
    let resolver = catalog.resolver(&snapshot);
    let bytes = store(
        &instance,
        b"SELECT current_schema(), current_setting('application_name')",
    )
    .unwrap();
    let tree = load(&instance, &bytes).unwrap();
    for (entry, oid, arity) in [
        (&tree.projection[0], procedure::CURRENT_SCHEMA, 0),
        (&tree.projection[1], procedure::CURRENT_SETTING, 1),
    ] {
        let Expr::Call {
            function: Function::Procedure(p),
            operands,
            ..
        } = &entry.expression
        else {
            panic!("stored session function lost its identity");
        };
        assert_eq!((p.oid, operands.len()), (oid, arity));
    }
    assert_eq!(codec::encode(tree, &resolver).unwrap(), bytes);
}
