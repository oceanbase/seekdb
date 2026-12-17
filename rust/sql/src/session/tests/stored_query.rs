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
        Some(resolver),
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
    use ::query::{ComparisonOperator, Predicate, ProcedureRef};
    use catalog::Oid;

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
    assert_eq!(*procedure, ProcedureRef { oid: Oid(474), operator: Some(Oid(416)) });

    let encoded = std::str::from_utf8(&bytes).unwrap();
    for invalid in [
        "[67,98]",    // texteq does not accept bigint and integer.
        "[474,null]", // A direct int84eq call has no operator identity.
        "[1274,688]", // int84pl accepts the operands but is not a comparison.
    ] {
        let definition = encoded.replace("[474,416]", invalid);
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
        "SELECT id FROM t WHERE 1=2", "SELECT id FROM t WHERE 1 IN (2)",
    ].map(|source| store(&instance, source.as_bytes()).unwrap());
    query(&mut session, "BEGIN").unwrap();
    let engine = instance.main.engine();
    let tx = session.active.as_ref().unwrap();
    let snapshot = engine.catalog_snapshot(tx).unwrap();
    let transaction = engine.catalog_transaction(tx);
    let db = database(engine);
    db.edit(&transaction, &snapshot)
        .replace_operator_procedure_for_test(Oid(96), Oid(66)).unwrap();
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

fn check_procedure_rename(name: &str, oid: u32, sql: &str, expected: &[Vec<ScalarValue>]) {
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
    let procedures = db.resolver(&snapshot).procedure_oids(name).unwrap();
    assert!(procedures.contains(&catalog::Oid(oid)));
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
    check_procedure_rename("count", 2803, "SELECT pg_catalog.count(*) FROM items", &[vec![ScalarValue::bigint(2)]]);
    check_procedure_rename("sum", 2108, "SELECT sum(id) FROM items", &[vec![ScalarValue::bigint(7)]]);
}

#[test]
fn exact_signatures_outweigh_any_before_selecting_the_function_kind() {
    use catalog::Oid;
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
    for oid in [871, 2108, 3100] {
        edit.rename_procedure_for_test(Oid(oid), "collation").unwrap();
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
        "row_number", 3100, "SELECT row_number() OVER (ORDER BY id) FROM items",
        &[vec![ScalarValue::bigint(1)], vec![ScalarValue::bigint(2)]],
    );
}

#[test]
fn renamed_scalar_uses_its_catalog_kind() {
    let expected = ScalarValue::from_bytes(&catalog::Oid::TEXT.sql_type(), b"ABC").unwrap();
    check_procedure_rename("upper", 871, "SELECT pg_catalog.upper('abc')", &[vec![expected.clone()]]);
    check_procedure_rename("concat", 3058, "SELECT concat('A', NULL, 'B', 'C')", &[vec![expected]]);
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
        assert_eq!(resolver.procedure_oids(name).unwrap(), [procedure.oid]);
        assert_eq!(procedure.operator, None);

        let expected = ScalarValue::from_bytes(&catalog::Oid::TEXT.sql_type(), label.as_bytes()).unwrap();
        check_procedure_rename(name, procedure.oid.0, &format!("SELECT {name}('abc')"), &[vec![expected]]);
    }
}

#[test]
fn aggregate_transition_and_initial_state_follow_the_visible_catalog() {
    use catalog::Oid;
    use values::ScalarValue;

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
    let stored = store(&instance, grouped.as_bytes()).unwrap();
    assert_eq!(query(&mut session, grouped).unwrap(), expected(2, 1));

    let engine = instance.main.engine();
    let database = database(engine);
    query(&mut session, "BEGIN").unwrap();
    let replace = |session: &Session, transition, initial| {
        let transaction = session.active.as_ref().unwrap();
        let snapshot = engine.catalog_snapshot(transaction).unwrap();
        database.edit(&engine.catalog_transaction(transaction), &snapshot)
            .replace_aggregate_transition_for_test(Oid(2803), Oid(transition), initial).unwrap();
    };
    // Same pg_proc aggregate OID, same SQL. Only pg_aggregate changes.
    replace(&session, 1219, Some("10"));
    assert_eq!(query(&mut session, grouped).unwrap(), expected(12, 11));
    replace(&session, 3546, Some("10")); // int8dec instead of int8inc
    assert_eq!(query(&mut session, grouped).unwrap(), expected(8, 9));
    assert_eq!(query(&mut session, "SELECT count(*) FROM items WHERE id=0").unwrap(),
               [vec![ScalarValue::bigint(10)]]);
    // Reject an invalid int8 seed or a transition that needs an extra argument.
    for (transition, seed) in [(1219, None), (1219, Some("")), (1219, Some("9223372036854775808")),
                               (1841, Some("10"))] {
        replace(&session, transition, seed);
        let snapshot = engine.catalog_snapshot(session.active.as_ref().unwrap()).unwrap();
        assert!(matches!(codec::decode(&stored, &database.resolver(&snapshot)),
            Err(codec::Error::Catalog(catalog::Error::InvalidCatalog))));
    }
    assert!(query(&mut session, grouped).is_err());
    query(&mut session, "ROLLBACK").unwrap();
    assert_eq!(query(&mut session, grouped).unwrap(), expected(2, 1));
    load(&instance, &stored).unwrap();
}

#[test]
fn stored_aggregate_and_window_calls_require_the_declared_procedure_kind() {
    use catalog::Oid;

    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let bytes = store(&instance, b"SELECT count(*), count(1), sum(1), sum(1::bigint)").unwrap();
    let tree = load(&instance, &bytes).unwrap();
    for (item, expected) in tree.projection.iter().zip([2803, 2147, 2108, 2107]) {
        let Expr::Aggregate(call) = &item.expression else { panic!("expected aggregate") };
        assert_eq!(call.function.oid, Oid(expected));
        assert_eq!(call.function.operator, None);
    }
    let window = store(&instance, b"SELECT row_number() OVER ()").unwrap();
    let tree = load(&instance, &window).unwrap();
    let Expr::Window(call) = &tree.projection[0].expression else { panic!("expected window") };
    assert_eq!(call.function.oid, Oid(3100));
    assert_eq!(call.function.operator, None);
    // count(*) also returns int8 without arguments, but is not a window procedure.
    let invalid = String::from_utf8(window).unwrap().replace("3100", "2803");
    assert!(matches!(load(&instance, invalid.as_bytes()), Err(codec::Error::InvalidDefinition)));
}

#[test]
fn cast_function_is_resolved_in_the_current_transaction() {
    use catalog::Oid;
    use values::ScalarValue;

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
        .insert_cast_for_test(Oid::TEXT, Oid::INT4, Oid(1317)).unwrap();
    assert_eq!(query(&mut session, sql).unwrap(), [vec![ScalarValue::integer(2)]]);
    query(&mut session, "ROLLBACK").unwrap();
    assert_eq!(query(&mut session, sql).unwrap(), [vec![ScalarValue::integer(42)]]);
}

#[test]
fn stored_casts_check_identity_signatures_and_typmod_functions() {
    use catalog::Oid;

    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::open(dir.path()).unwrap();
    let bytes = store(&instance, b"SELECT 1::bigint, 1::oid, 1::numeric(6,2)").unwrap();
    let tree = load(&instance, &bytes).unwrap();
    let cast = |expression: &Expr| match expression {
        Expr::Call { function: Function::CatalogCast(cast), .. } => *cast,
        _ => panic!("missing catalog cast"),
    };
    let integer = cast(&tree.projection[0].expression);
    assert_eq!((integer.oid, integer.function), (Oid(10010), Oid(481)));
    let binary = cast(&tree.projection[1].expression);
    assert_eq!((binary.oid, binary.function), (Oid(10039), Oid::INVALID));
    let numeric = &tree.projection[2].expression;
    assert_eq!(cast(numeric).function, Oid(1703));
    let Expr::Call { operands, .. } = numeric else { panic!() };
    assert_eq!(cast(&operands[0]).function, Oid(1740));

    let encoded = String::from_utf8(bytes).unwrap();
    for (old, new) in [
        (r#""oid":10010"#, r#""oid":10011"#),
        (r#""function":481"#, r#""function":480"#),
        (r#""function":0"#, r#""function":481"#),
        (r#""function":1703"#, r#""function":669"#),
    ] {
        let damaged = encoded.replace(old, new);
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
    assert!(encoded.starts_with("Q6\n"));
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
    for old in [b"Q1\n{}", b"Q2\n{}", b"Q3\n{}", b"Q4\n{}", b"Q5\n{}"] {
        assert!(matches!(
            load(&instance, old),
            Err(codec::Error::UnknownFormat)
        ));
    }
}

#[test]
fn stored_calls_outlive_sql_buffers_and_reject_damaged_or_session_specific_input() {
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
    for _ in 0..130 {
        *expr = Expr::Negate(Box::new(std::mem::replace(expr, Expr::Null)));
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
    assert!(matches!(
        store(&instance, b"SELECT current_schema()"),
        Err(codec::Error::Unsupported)
    ));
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
