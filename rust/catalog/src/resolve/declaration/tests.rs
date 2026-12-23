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

use sql_types::Oid;
use super::*;
use ::sql_types::IntegerWidth;
use catalog_types::column_history::{ColumnDefinition, ColumnKind};
use engine::Isolation;
use query::codec::Catalog;

#[test]
fn catalog_resolution_validates_modifiers_and_visible_collations() -> error::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let engine = races::store(dir.path());
    let view = engine.snapshot(None)?;
    let cache = Cache::default();
    let db = ClusterCatalog
        .database(&view, DEFAULT_DATABASE)?
        .with_cache(&cache);
    let resolver = db.resolver(&view);
    let varchar = resolver.type_oid(None, "varchar")?.unwrap();
    let default = resolver.collation_oid(None, "default")?.unwrap();
    let c = resolver.collation_oid(Some("pg_catalog"), "C")?.unwrap();
    assert_eq!((default, c), (Oid(100), Oid(950)));
    assert_eq!(resolver.collation_oid(Some("public"), "C")?, None);
    let source = resolver.resolve_type(varchar, 24, default)?;
    let explicit = resolver.with_collation(&source, c)?;
    assert_eq!(
        (source.max_chars(), source.collation_oid()),
        (Some(20), default)
    );
    assert_eq!((explicit.typmod(), explicit.collation_oid()), (24, c));
    let empty = SqlType::varchar(0, charset::TextCollation::C);
    let changed = resolver.with_collation(&empty, default)?;
    assert_eq!(
        (changed.max_chars(), changed.collation_oid()),
        (Some(0), default)
    );
    let tiny = ColumnKind::Text(::sql_types::LobSize::Tiny, charset::TextCollation::C)
        .declared_type(255)
        .unwrap();
    let collated = resolver.with_collation(&tiny, c)?;
    assert_eq!(
        (collated.lob_size().unwrap(), collated.collation_oid()),
        (::sql_types::LobSize::Tiny, c)
    );
    let unspecified = resolver.resolve_type(varchar, 24, Oid::INVALID)?;
    assert_eq!(unspecified.collation_oid(), Oid::INVALID);
    assert_eq!(
        resolver.resolve_type(Oid::NUMERIC, 589830, Oid::INVALID)?,
        SqlType::numeric(9, 2).unwrap()
    );
    for (oid, typmod, collation) in [
        (Oid::INVALID, -1, Oid::INVALID),
        (Oid(999999), -1, Oid::INVALID),
        (Oid::INT4, 24, Oid::INVALID),
        (Oid::INT4, -1, c),
        (Oid::NUMERIC, 589830 + 2048, Oid::INVALID),
        (varchar, 4, default),
        (varchar, 24, Oid(999999)),
    ] {
        assert!(matches!(
            resolver.resolve_type(oid, typmod, collation),
            Err(Error::InvalidCatalog)
        ));
    }

    // A provider change in this transaction must not inherit the kernel
    // that was valid for this OID on the original snapshot.
    let tx = engine.begin(Isolation::ReadCommitted, false)?;
    let changes = engine.catalog_transaction(&tx);
    let writer = Writer {
        read: db.local(&view),
        tx: &changes,
    };
    let old = writer.read.require::<Collation>(c)?;
    let changed = Collation {
        collprovider: "i".into(),
        ..old.clone()
    };
    writer.change(Some(&old), Some(&changed))?;
    let local = engine.catalog_snapshot(&tx)?;
    assert!(db.resolver(&local).with_collation(&source, c).is_err());
    assert!(db.resolver(&local).collation_oid(None, "C").is_err());
    assert_eq!(resolver.with_collation(&source, c)?, explicit);
    engine.abort(&tx)?;
    Ok(())
}

#[test]
fn opaque_rows_have_identity_without_anonymous_record_support() -> error::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let engine = races::store(dir.path());
    let view = engine.snapshot(None)?;
    let db = ClusterCatalog.database(&view, DEFAULT_DATABASE)?;
    let resolver = db.resolver(&view);
    let oid = resolver.type_oid(None, "pg_type")?.unwrap();
    let row = resolver.type_definition(oid)?.unwrap();
    assert_eq!(row.typrelid, Oid(1247));
    let opaque = resolver.resolve_type(oid, -1, Oid::INVALID)?;
    assert_eq!(opaque.oid(), oid);
    assert!(!opaque.supports_value());
    assert_eq!(resolver.type_oid(None, "record")?, Some(Oid::RECORD));
    assert!(!resolver.resolve_type(Oid::RECORD, -1, Oid::INVALID)?.supports_value());

    // Exercise an unimplemented extension typmod, unlike the known numeric
    // encoding above. Its raw bits are meaningful only to that extension.
    let tx = engine.begin(Isolation::ReadCommitted, false)?;
    let changes = engine.catalog_transaction(&tx);
    let writer = Writer {
        read: db.local(&view),
        tx: &changes,
    };
    let id = writer.oid()?;
    writer.insert(&TypeDefinition {
        oid: id,
        typname: "custom".into(),
        // A defined base type needs a registered input/output pair. Use
        // an unresolved shell here to exercise the opaque declaration.
        typisdefined: 0,
        typnamespace: Oid(2200),
        typrelid: Oid::INVALID,
        typtype: "b".into(),
        typcategory: "U".into(),
        typcollation: Oid::DEFAULT_COLLATION,
        ..row
    })?;
    let local = engine.catalog_snapshot(&tx)?;
    let unknown = db
        .resolver(&local)
        .resolve_type(id, 0x12345678, Oid::C_COLLATION)?;
    assert!(!unknown.supports_value());
    assert_eq!(unknown.typmod(), 0x12345678);
    assert_eq!(unknown.collation_oid(), Oid::C_COLLATION);
    engine.abort(&tx)?;
    assert!(db
        .resolver(&engine.snapshot(None)?)
        .type_definition(id)?
        .is_none());
    Ok(())
}

#[test]
fn enum_positions_follow_pg_enum_across_snapshots_and_databases() -> error::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let engine = races::store(dir.path());
    let cluster = ClusterCatalog;
    let cache = Cache::default();
    let tx = engine.begin(Isolation::ReadCommitted, false)?;
    let changes = engine.catalog_transaction(&tx);
    cluster
        .edit(&changes, &engine.snapshot(None)?)
        .stage_create_database(Oid(10), "peer")?;
    engine.commit(&tx)?;
    let view = engine.snapshot(None)?;
    let db = cluster
        .database(&view, DEFAULT_DATABASE)?
        .with_cache(&cache);
    let peer = cluster.database(&view, "peer")?.with_cache(&cache);
    let tx = engine.begin(Isolation::ReadCommitted, false)?;
    let changes = engine.catalog_transaction(&tx);
    let oid =
        db.edit(&changes, &view)
            .register_enum("public", "state", &[("queued", 1.), ("done", 2.)])?;
    let other = peer
        .edit(&changes, &view)
        .register_enum("public", "state", &[("other", 1.)])?;
    assert_eq!(oid, other);
    assert_eq!(db.resolver(&view).type_oid(Some("public"), "state")?, None);
    engine.commit(&tx)?;
    let original = engine.snapshot(None)?;
    let before = db.resolver(&original);
    assert_eq!(before.type_oid(Some("public"), "state")?, Some(oid));
    let old = before.resolve_type(oid, -1, Oid::INVALID)?;
    let reused = before.resolve_type(oid, -1, Oid::INVALID)?;
    assert!(std::ptr::eq(
        old.enum_members().unwrap(),
        reused.enum_members().unwrap()
    ));
    let done = old.enum_members().unwrap().oid("done").unwrap();
    assert_eq!(old.enum_members().unwrap().rank(done), Some(1));
    assert!(before.resolve_type(oid, 2, Oid::INVALID).is_err());
    assert!(before
        .resolve_type(oid, -1, Oid::DEFAULT_COLLATION)
        .is_err());

    // Exercise a change to pg_enum alone, without rewriting pg_type.
    for commit in [false, true] {
        let tx = engine.begin(Isolation::ReadCommitted, false)?;
        let changes = engine.catalog_transaction(&tx);
        let writer = Writer {
            read: db.local(&original),
            tx: &changes,
        };
        let running = writer.oid()?;
        assert!(running > done);
        writer.insert(&EnumMember {
            oid: running,
            _created: 3,
            enumtypid: oid,
            enumsortorder: 1.5.into(),
            enumlabel: "running".into(),
        })?;
        let changed = engine.catalog_snapshot(&tx)?;
        let local = db.resolver(&changed).resolve_type(oid, -1, Oid::INVALID)?;
        let members = local.enum_members().unwrap();
        assert_eq!(members.rank(running), Some(1));
        assert_eq!(members.rank(done), Some(2));
        assert_eq!(members.order_key(done), old.enum_members().unwrap().order_key(done));
        assert!(members.order_key(running).unwrap() < members.order_key(done).unwrap());
        if commit {
            engine.commit(&tx)?;
        } else {
            engine.abort(&tx)?;
        }
        let now = engine.snapshot(None)?;
        let published = db.resolver(&now).resolve_type(oid, -1, Oid::INVALID)?;
        assert_eq!(
            published.enum_members().unwrap().oid("running"),
            commit.then_some(running)
        );
        assert_eq!(before.resolve_type(oid, -1, Oid::INVALID)?, old);
        let other = peer.resolver(&now).resolve_type(oid, -1, Oid::INVALID)?;
        assert_eq!(other.enum_members().unwrap().label(done), None);
        assert!(other.enum_members().unwrap().oid("other").is_some());
    }
    // The order index key stays fixed for a rename. Its cached member table
    // still has to be invalidated, including for already-existing labels.
    let view = engine.snapshot(None)?;
    let resolver = db.resolver(&view);
    let current = resolver.resolve_type(oid, -1, Oid::INVALID)?;
    let tx = engine.begin(Isolation::ReadCommitted, false)?;
    let changes = engine.catalog_transaction(&tx);
    let writer = Writer {
        read: db.local(&view),
        tx: &changes,
    };
    let row = writer.read.require::<EnumMember>(done)?;
    let rename = EnumMember {
        enumlabel: "finished".into(),
        ..row.clone()
    };
    writer.change(Some(&row), Some(&rename))?;
    engine.commit(&tx)?;
    let now = engine.snapshot(None)?;
    let fresh = db.resolver(&now).resolve_type(oid, -1, Oid::INVALID)?;
    assert_eq!(fresh.enum_members().unwrap().label(done), Some("finished"));
    assert_eq!(fresh.enum_members().unwrap().order_key(done), old.enum_members().unwrap().order_key(done));
    assert_eq!(current.enum_members().unwrap().label(done), Some("done"));
    assert_eq!(resolver.resolve_type(oid, -1, Oid::INVALID)?, current);
    cluster.validate_storage_references(&engine)?;
    let relation = db
        .resolver(&now)
        .relation(TableName {
            schema: "pg_catalog",
            table: "pg_enum",
        })?
        .unwrap()
        .open()?;
    let read = engine.read(relation.leaf()?.base.tablet, &now, None)?;
    let sort_order_type = &relation.codec().layout().column(2).unwrap().sql_type;
    let mut rows = row_store::scan(relation.codec(), &read, None, None)?;
    let mut orders = Vec::new();
    while let Some(row) = rows.advance()? {
        let order = row.values()[2].view(sort_order_type).unwrap();
        orders.push(order.to_double().unwrap());
    }
    assert_eq!(orders, [1.0, 2.0, 1.5]);
    Ok(())
}

#[test]
fn enum_registration_and_schema_drop_preserve_catalog_integrity() -> error::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let engine = races::store(dir.path());
    let cluster = ClusterCatalog;
    let view = engine.snapshot(None)?;
    let db = cluster.database(&view, DEFAULT_DATABASE)?;
    let tx = engine.begin(Isolation::ReadCommitted, false)?;
    let changes = engine.catalog_transaction(&tx);
    db.edit(&changes, &view).create_schema("orders", false)?;
    let created = engine.catalog_snapshot(&tx)?;
    let edit = db.edit(&changes, &created);
    for members in [
        [("a", 1.), ("a", 2.)],
        [("a", 0.), ("b", -0.)],
        [("a", 1.), ("b", f32::NAN)],
    ] {
        assert!(matches!(
            edit.register_enum("orders", "state", &members),
            Err(Error::InvalidEnumDefinition)
        ));
    }
    let id = edit.register_enum(
        "orders",
        "state",
        &[("last", 1.), ("first", -2.), ("middle", -1.)],
    )?;
    engine.commit(&tx)?;
    cluster.validate_storage_references(&engine)?;
    let view = engine.snapshot(None)?;
    let path = ["orders".into()];
    let resolver = db
        .resolver(&view)
        .with_search_path(SearchPath::new(&path, "root"));
    assert_eq!(resolver.type_oid(None, "state")?, Some(id));
    let state = resolver.resolve_type(id, -1, Oid::INVALID)?;
    let members = state.enum_members().unwrap();
    assert_eq!(members.rank(members.oid("first").unwrap()), Some(0));

    let tx = engine.begin(Isolation::ReadCommitted, false)?;
    let changes = engine.catalog_transaction(&tx);
    let edit = db.edit(&changes, &view);
    let root = edit.lock_schema_for_drop("orders")?;
    assert!(matches!(
        edit.dependency_closure(&[root], DropBehavior::Restrict),
        Err(Error::DependentObjects)
    ));
    edit.dependency_closure(&[root], DropBehavior::Cascade)?
        .apply()?;
    engine.commit(&tx)?;
    let now = engine.snapshot(None)?;
    assert!(db.resolver(&now).type_definition(id)?.is_none());
    assert!(db.local(&now).all::<EnumMember>()?.is_empty());
    assert_eq!(resolver.resolve_type(id, -1, Oid::INVALID)?, state);
    cluster.validate_storage_references(&engine)?;
    Ok(())
}

#[test]
fn restored_columns_keep_storage_limits_and_dropped_history() -> error::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let engine = races::store(dir.path());
    let cluster = ClusterCatalog;
    let view = engine.snapshot(None)?;
    let db = cluster.database(&view, DEFAULT_DATABASE)?;
    let mut schema = VersionedColumns::initial(vec![
        ColumnDefinition::for_create(
            16,
            b"id".to_vec(),
            ColumnKind::Signed(IntegerWidth::I16),
            6,
            1,
            false,
        ),
        ColumnDefinition::for_create(
            17,
            b"label".to_vec(),
            ColumnKind::Varchar(charset::TextCollation::C),
            20,
            0,
            true,
        ),
        ColumnDefinition::for_create(18, b"raw".to_vec(), ColumnKind::Varbinary, 10, 0, true),
        ColumnDefinition::for_create(
            19,
            b"note".to_vec(),
            ColumnKind::Text(::sql_types::LobSize::Tiny, charset::TextCollation::C),
            255,
            0,
            true,
        ),
    ]);
    let label = Oid::VARCHAR
        .declared(20)
        .unwrap()
        .with_collation_oid(Oid::C_COLLATION)
        .unwrap();
    schema.columns[1].definition.sql_type = Some(label.clone());
    let tx = engine.begin(Isolation::ReadCommitted, false)?;
    let changes = engine.catalog_transaction(&tx);
    let edit = db.edit(&changes, &view);
    let relations = edit.new_relations(1)?;
    let roots = relations.iter().map(|r| r.tablet()).collect::<Vec<_>>();
    engine.stage_roots(&tx, &roots)?;
    let layout = row_store::RowCodec::physical_layout(&schema).unwrap();
    engine.stage_layout(&tx, roots[0], Some(&layout))?;
    edit.stage_create_table("items".into(), (&schema).into(), &relations)?;
    engine.commit(&tx)?;

    let before = engine.snapshot(None)?;
    let relation = db
        .resolver(&before)
        .relation("items".into())?
        .unwrap()
        .open()?;
    let columns = relation.codec().columns();
    assert_eq!(columns[0].column_type.sql_type, Oid::INT2.sql_type());
    assert_eq!(columns[1].column_type.sql_type, label);
    let raw = &columns[2].column_type.sql_type;
    let note = &columns[3].column_type.sql_type;
    assert_eq!((raw.oid(), raw.binary_width()), (Oid::BYTEA, Some(10)));
    assert_eq!(note.oid(), Oid::TEXT);
    assert_eq!(note.lob_size(), Some(::sql_types::LobSize::Tiny));
    assert_eq!(note.collation_oid(), Oid::DEFAULT_COLLATION);
    let restored = db.resolver(&before).relation_by_oid(relation.oid())?;
    for (i, column) in columns.iter().enumerate() {
        assert_eq!(
            restored.attributes[&(i as i16 + 1)].1,
            column.column_type.sql_type
        );
    }

    let tx = engine.begin(Isolation::ReadCommitted, false)?;
    let changes = engine.catalog_transaction(&tx);
    let edit = db.edit(&changes, &before);
    let mut table = edit.table("items".into())?;
    schema.generation = 1;
    schema.columns[1].lifetime.dropped = Some(1);
    table.revise(&schema)?;
    engine.stage_tablet_write_revision(&tx, roots[0], table.table().revision)?;
    let layout = row_store::RowCodec::physical_layout(&schema).unwrap();
    engine.stage_layout(&tx, roots[0], Some(&layout))?;
    edit.stage_table(table, TableChange::Columns { not_null: &[], primary_name: None, primary_include: &[] })?;
    engine.commit(&tx)?;
    let after = engine.snapshot(None)?;
    let table = db.find_table(&after, "items")?.unwrap();
    let history = &table.schema().columns[1];
    assert_eq!(history.lifetime.dropped, Some(1));
    assert_eq!(history.definition.sql_type.as_ref(), Some(&label));
    let attrs = db.local(&after).attributes(table.oid)?;
    assert_eq!(attrs[1].atttypid, Oid::INVALID);
    let live = db.resolver(&after).relation_by_oid(table.oid)?;
    assert!(!live.attributes.contains_key(&2));
    assert_eq!(live.attributes[&3].1.binary_width(), Some(10));
    cluster.validate_storage_references(&engine)?;
    Ok(())
}

#[test]
fn reordered_primary_and_include_share_the_table_tablet() -> error::Result<()> {
    use catalog_types::change::{InlineIndex, TableDefinition};
    let dir = tempfile::tempdir().unwrap();
    let engine = races::store(dir.path());
    let view = engine.snapshot(None)?;
    let db = ClusterCatalog.database(&view, DEFAULT_DATABASE)?;
    let integer = ColumnKind::Signed(IntegerWidth::I32);
    let mut schema = VersionedColumns::initial(vec![
        catalog_types::native_table::row_id(),
        ColumnDefinition::for_create(16, b"tenant".to_vec(), integer, 11, 0, true),
        ColumnDefinition::for_create(17, b"payload".to_vec(), integer, 11, 0, true),
        ColumnDefinition::for_create(18, b"code".to_vec(),
            ColumnKind::Varchar(charset::TextCollation::C), 20, 0, true),
    ]);
    let mut indexes = vec![InlineIndex {
        timing: Default::default(),
        include: vec![b"payload".to_vec()],
        only: false,
        columns: vec![b"code".to_vec(), b"tenant".to_vec()],
        primary: true,
        name: b"identity_key".to_vec(),
        generated: false,
        unique: true,
        nulls_not_distinct: false,
    }];
    let key = crate::take_clustered_primary(&mut schema, &mut indexes)?.unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false)?;
    let changes = engine.catalog_transaction(&tx);
    let edit = db.edit(&changes, &view);
    let roots = edit.new_relations(1)?;
    let tablet = roots[0].tablet();
    engine.stage_roots(&tx, &[tablet])?;
    let layout = row_store::RowCodec::physical_layout(&schema)?;
    engine.stage_layout(&tx, tablet, Some(&layout))?;
    edit.stage_create_table("items".into(), TableDefinition {
        indexes: &indexes,
        primary_name: Some(std::str::from_utf8(&key.name)?),
        primary_include: &key.include,
        ..(&schema).into()
    }, &roots)?;
    engine.commit(&tx)?;

    let current = engine.snapshot(None)?;
    let resolve = || db.resolver(&current).relation("items".into());
    let scan = resolve()?.unwrap().scan_definition()?;
    assert_eq!(scan.row_key, [18, 16]);
    assert!(scan.primary_key.is_none());
    assert!(scan.hidden_columns.is_empty());
    let relation = resolve()?.unwrap().open()?;
    assert_eq!(relation.leaf()?.base.tablet, tablet);
    assert!(relation.indexes().is_empty());
    let mut logical = relation.logical_indexes();
    let primary = logical.next().unwrap();
    assert!(primary.primary);
    assert_eq!(primary.name, b"identity_key");
    assert_eq!(primary.column, 18);
    assert_eq!(primary.tablet, tablet);
    assert_eq!(Some(primary.oid), relation.primary_index_oid());
    assert!(logical.next().is_none());
    assert_eq!(relation.unique_key(tablet), Some(("identity_key".into(), Some(vec![2, 0]))));
    let index = db.local(&current).require::<IndexEntry>(relation.primary_index_oid().unwrap())?;
    assert_eq!(index.indkey, "3 1 2");
    assert_eq!(index.indnkeyatts, 2);
    ClusterCatalog.validate_storage_references(&engine)?;
    Ok(())
}
