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
use binding::state::{Binder, StatementCatalog};
use ::query::{codec, ColumnRef, Expr, Function, Query};
use parser::{parse, ParseMode, SqlMode, StackBounds};
use std::sync::Arc;

fn store(instance: &Instance, sql: &[u8]) -> Result<Vec<u8>, codec::Error<catalog::Error>> {
    let db = database(instance.main.engine());
    let snapshot = instance.main.engine().snapshot(None).unwrap();
    let path = [String::from("public")];
    let resolver = db
        .resolver(&snapshot)
        .with_search_path(catalog::SearchPath::new(&path, "root"));
    struct Sources<'a>(Binder<'a>, catalog::Resolver<'a, 'a>);
    impl StatementCatalog for Sources<'_> {
        fn binder(&self) -> &Binder<'_> { &self.0 }

        fn lookup_source(&self, name: &catalog_types::TableName<'_>) -> error::Result<catalog_types::RelationLookup> {
            let relation = self.1.relation(catalog::TableName {
                schema: std::str::from_utf8(name.schema).unwrap(),
                table: std::str::from_utf8(name.name).unwrap(),
            })?.ok_or(catalog::Error::TableNotFound)?;
            Ok(catalog_types::RelationLookup::Table(relation.scan_definition()?.columns))
        }
    }
    let lookup = Sources(Binder::simple(resolver), resolver);
    let parsed = parse(
        sql,
        SqlMode::default(),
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
    assert!(encoded.starts_with("Q4\n"));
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
    for old in [b"Q1\n{}", b"Q2\n{}", b"Q3\n{}"] {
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
    let bytes = store(
        &instance,
        b"SELECT current_schema(), current_setting('application_name')",
    )
    .unwrap();
    let tree = load(&instance, &bytes).unwrap();
    for (entry, oid, arity) in [
        (&tree.projection[0], 1402, 0),
        (&tree.projection[1], 2077, 1),
    ] {
        let Expr::Call {
            function: Function::Procedure(p),
            operands,
            ..
        } = &entry.expression
        else {
            panic!("stored session function lost its identity");
        };
        assert_eq!((p.oid.0, operands.len()), (oid, arity));
    }
    assert_eq!(codec::encode(tree, &resolver).unwrap(), bytes);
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
