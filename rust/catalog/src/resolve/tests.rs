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

use super::*;
use ::sql_types::postgres::{
    builtins::{procedure, CASTS, PROCEDURES},
    routines::routine,
};

#[test]
fn missing_operator_procedure_fails_even_when_its_kernel_is_registered() -> error::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let engine = races::store(dir.path());
    let cluster = ClusterCatalog;
    let view = engine.snapshot(None)?;
    let db = cluster.database(&view, DEFAULT_DATABASE)?;
    let tx = engine.begin(engine::Isolation::ReadCommitted, false)?;
    let writer = Writer {
        read: db.local(&view),
        tx: &engine.catalog_transaction(&tx),
    };

    // Only the test writer can remove this protected row. The operator
    // still supplies a registered OID, but the visible procedure is gone.
    let function = writer.read.require::<Proc>(procedure::INT4EQ)?;
    writer.remove(&function)?;
    let changed = engine.catalog_snapshot(&tx)?;
    assert!(db.local(&changed).get::<Proc>(function.oid)?.is_none());
    for types in [[Some(Oid::INT4); 2], [None; 2]] {
        assert!(matches!(
            db.resolver(&changed)
                .candidates(CallName::Operator("="), &types),
            Err(Error::InvalidCatalog)
        ));
    }
    engine.commit(&tx)?;
    // The same damage must prevent the server from accepting connections.
    assert!(matches!(
        cluster.validate_storage_references(&engine),
        Err(Error::InvalidCatalog)
    ));
    Ok(())
}

#[test]
fn operator_and_stored_call_use_the_visible_procedure_signature() -> error::Result<()> {
    use query::{codec::Catalog, ProcedureRef};

    let dir = tempfile::tempdir().unwrap();
    let engine = races::store(dir.path());
    let cache = Cache::default();
    let view = engine.snapshot(None)?;
    let db = ClusterCatalog
        .database(&view, DEFAULT_DATABASE)?
        .with_cache(&cache);
    let inputs = [Some(Oid::INT4); 2];
    let plus = CallName::Operator("+");
    let direct = CallName::Function("int4pl");
    let original = db.resolver(&view);
    let stored = |oid| ProcedureRef::try_from((oid, Some(Oid(551)))).unwrap();
    assert_eq!(original.candidates(plus, &inputs)?[0].oid, procedure::INT4PL);
    original.resolve_procedure(stored(procedure::INT4PL))?;

    let tx = engine.begin(engine::Isolation::ReadCommitted, false)?;
    let writer = Writer {
        read: db.local(&view),
        tx: &engine.catalog_transaction(&tx),
    };
    let addition = writer.read.require::<Operator>(Oid(551))?;
    let subtraction = writer.read.require::<Proc>(procedure::INT4MI)?;
    // Same input and result types. Only the operator points to a new function.
    let redirected = Operator {
        oprcode: subtraction.oid,
        ..addition.clone()
    };
    writer.change(Some(&addition), Some(&redirected))?;
    let remapped = engine.catalog_snapshot(&tx)?;
    let local = db.resolver(&remapped);
    let selected = local.candidates(plus, &inputs)?;
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].operator, Some(addition.oid));
    assert_eq!(selected[0].oid, subtraction.oid);
    assert_eq!(local.candidates(direct, &inputs)?[0].oid, procedure::INT4PL);
    assert!(matches!(
        local.resolve_procedure(stored(procedure::INT4PL)),
        Err(Error::InvalidCatalog)
    ));
    assert_eq!(
        local.resolve_procedure(stored(subtraction.oid))?,
        selected[0]
    );

    // A valid code from a different routine category still invalidates the
    // signature, even when all input and output types match.
    let wrong_kind = Proc {
        prokind: ProcedureKind::Window,
        ..subtraction.clone()
    };
    writer.change(Some(&subtraction), Some(&wrong_kind))?;
    let changed = engine.catalog_snapshot(&tx)?;
    let invalid = db.resolver(&changed);
    assert!(matches!(
        invalid.candidates(plus, &inputs),
        Err(Error::InvalidCatalog)
    ));
    assert!(matches!(
        invalid.resolve_procedure(stored(subtraction.oid)),
        Err(Error::InvalidCatalog)
    ));

    // Malformed invocation attributes cannot be repaired by a static OID match.
    let mut previous = wrong_kind;
    for changed in [
        Proc { proisstrict: 0, ..subtraction.clone() },
        Proc { provolatile: ::sql_types::postgres::routines::Volatility::Stable, ..subtraction.clone() },
    ] {
        writer.change(Some(&previous), Some(&changed))?;
        let current = engine.catalog_snapshot(&tx)?;
        let invalid = db.resolver(&current);
        assert!(matches!(invalid.candidates(plus, &inputs), Err(Error::InvalidCatalog)));
        assert!(matches!(
            invalid.resolve_procedure(stored(subtraction.oid)),
            Err(Error::InvalidCatalog)
        ));
        previous = changed;
    }

    // A valid Rust implementation cannot override a mismatched pg_proc signature.
    let damaged = Proc {
        prorettype: Oid::INT8,
        ..subtraction.clone()
    };
    writer.change(Some(&previous), Some(&damaged))?;
    let changed = engine.catalog_snapshot(&tx)?;
    let invalid = db.resolver(&changed);
    for name in [plus, CallName::Function("int4mi")] {
        assert!(matches!(
            invalid.candidates(name, &inputs),
            Err(Error::InvalidCatalog)
        ));
    }
    assert!(matches!(
        invalid.resolve_procedure(stored(subtraction.oid)),
        Err(Error::InvalidCatalog)
    ));
    original.resolve_procedure(stored(procedure::INT4PL))?;
    engine.abort(&tx)?;
    Ok(())
}

#[test]
fn procedure_lookups_share_a_snapshot_but_distinguish_callable_entries() -> error::Result<()> {
    use query::codec::Catalog;

    let directory = tempfile::tempdir()?;
    let engine = races::store(directory.path());
    let cache = Cache::default();
    let view = engine.snapshot(None)?;
    let database = ClusterCatalog
        .database(&view, DEFAULT_DATABASE)?
        .with_cache(&cache);
    let original = database.resolver(&view);

    // regproc sees every overload, including entries that are not scalar calls.
    for (name, argument, oid) in [
        ("current_setting", Oid::TEXT, procedure::CURRENT_SETTING),
        ("int8inc", Oid::INT8, procedure::INT8INC),
    ] {
        assert!(original.procedure_oids(None, name)?.contains(&oid));
        for input in [Some(argument), None] {
            let candidates = original.candidates(CallName::Function(name), &[input])?;
            assert_eq!(candidates.as_slice(), routine(oid).as_slice());
        }
    }

    let inputs = [Some(Oid::TEXT), Some(Oid::INT4)];
    let name = CallName::Function("substr");
    let [selected] = original.candidates(name, &inputs)?[..] else {
        panic!("expected one overload")
    };
    assert_eq!(selected.oid, procedure::SUBSTR_TEXT_INT4);
    let transaction = engine.begin(engine::Isolation::ReadCommitted, false)?;
    let writer = Writer {
        read: database.local(&view),
        tx: &engine.catalog_transaction(&transaction),
    };
    let entry = writer.read.require::<Proc>(selected.oid)?;
    let renamed = Proc {
        proname: "slice_text".into(),
        ..entry.clone()
    };
    writer.change(Some(&entry), Some(&renamed))?;
    let changed = engine.catalog_snapshot(&transaction)?;
    let current = database.resolver(&changed);

    assert_eq!(current.procedure_oids(None, "substr")?, [procedure::SUBSTR_TEXT_INT4_INT4]);
    assert_eq!(current.procedure_oids(None, "slice_text")?, [selected.oid]);
    for arguments in [inputs, [None, None]] {
        assert!(current.candidates(name, &arguments)?.is_empty());
        assert_eq!(
            current.candidates(CallName::Function("slice_text"), &arguments)?,
            [selected]
        );
        assert_eq!(original.candidates(name, &arguments)?, [selected]);
    }
    assert_eq!(current.resolve_procedure(selected.into())?, selected);
    engine.abort(&transaction)?;
    let after = engine.snapshot(None)?;
    let restored = database.resolver(&after);
    assert!(restored.procedure_oids(None, "slice_text")?.is_empty());
    assert_eq!(restored.candidates(name, &inputs)?, [selected]);
    Ok(())
}

#[test]
fn resolve_registered_signatures_and_transactional_catalog_changes() -> error::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let engine = races::store(dir.path());
    let cache = Cache::default();
    let view = engine.snapshot(None)?;
    let db = ClusterCatalog
        .database(&view, DEFAULT_DATABASE)?
        .with_cache(&cache);
    let resolver = db.resolver(&view);
    for &ty in Oid::BUILTINS {
        assert_eq!(resolver.builtin_type(ty.name())?, Some(ty));
    }
    assert_eq!(resolver.builtin_type("record")?, Some(Oid::RECORD));
    for oid in [Oid::INVALID, Oid(999999)] {
        assert!(matches!(
            resolver.candidates(CallName::Operator("-"), &[Some(oid), Some(Oid::INT4)]),
            Err(Error::InvalidCatalog)
        ));
        assert!(matches!(
            resolver.cast(Oid::INT4, oid),
            Err(Error::InvalidCatalog)
        ));
    }
    for &cast in CASTS {
        assert_eq!(resolver.cast(cast.source, cast.target)?, Some(cast));
    }
    for entry in PROCEDURES {
        let inputs: Vec<_> = entry.args.iter().copied().map(Some).collect();
        let actual = resolver.candidates(CallName::Function(entry.name), &inputs)?;
        assert_eq!(actual.as_slice(), routine(entry.oid).as_slice(), "{}", entry.name);
        if let [selected] = actual.as_slice() {
            // Some kernels still await implementation even when their types
            // have value codecs. Record-returning functions expose OUT fields.
            if selected.executable {
                assert!(entry.result.supports_value() || entry.result == Oid::RECORD, "{entry:?}");
                assert!(entry.args.iter().all(|argument| argument.supports_value()), "{entry:?}");
            }
        }
    }
    for operator in db.local(&view).all::<Operator>()? {
        let function = routine(operator.oprcode).unwrap();
        let inputs: Vec<_> = function.args.iter().copied().map(Some).collect();
        let name = CallName::Operator(&operator.oprname);
        let selected = Routine {
            operator: Some(operator.oid),
            ..function
        };
        assert_eq!(resolver.candidates(name, &inputs)?, [selected]);
        if !function.executable {
            use query::{codec::Catalog, ProcedureRef};
            let reference = ProcedureRef::from(selected);
            assert!(matches!(resolver.resolve_procedure(reference), Err(Error::InvalidCatalog)));
            assert!(ProcedureRef::try_from((function.oid, selected.operator)).is_err());
        }
    }

    // SQL cannot edit these protected relations. Exercise the same primary
    // and secondary index writes used by DDL inside an aborting transaction.
    let tx = engine.begin(engine::Isolation::ReadCommitted, false)?;
    let writer = Writer {
        read: db.local(&view),
        tx: &engine.catalog_transaction(&tx),
    };
    let ty = writer.read.require::<TypeDefinition>(Oid::INT4)?;
    writer.remove(&ty)?;
    // A real function OID with a different input type must not bind.
    let gt = writer.read.require::<Operator>(Oid(521))?;
    let wrong_type = Operator {
        oprcode: procedure::INT8GT,
        ..gt.clone()
    }; // int8gt
    writer.change(Some(&gt), Some(&wrong_type))?;
    let concat = writer.read.require::<Operator>(Oid(654))?;
    writer.remove(&concat)?;
    let proc = writer.read.require::<Proc>(procedure::CURRENT_SETTING)?;
    let renamed = Proc {
        proname: "renamed".into(),
        ..proc.clone()
    };
    writer.change(Some(&proc), Some(&renamed))?;
    let lt = writer.read.require::<Operator>(Oid(97))?;
    let unknown = Operator {
        oprcode: Oid::INVALID,
        ..lt.clone()
    };
    writer.change(Some(&lt), Some(&unknown))?;
    let changed = engine.catalog_snapshot(&tx)?;
    let local = db.resolver(&changed);
    assert_eq!(local.builtin_type("int4")?, None);
    assert!(matches!(
        local.cast(Oid::INT4, Oid::OID),
        Err(Error::InvalidCatalog)
    ));
    assert!(local.resolve_type(ty.oid, -1, Oid::INVALID).is_err());
    let attributes = TableName {
        schema: "pg_catalog",
        table: "pg_attribute",
    };
    // atttypmod itself is int4. Opening a system relation uses the same
    // visible definition as a direct lookup, including the missing row.
    assert!(local.relation(attributes)?.unwrap().open().is_err());
    resolver.relation(attributes)?.unwrap().open()?;
    assert!(local.candidates(CallName::Function("current_setting"), &[Some(Oid::TEXT)])?.is_empty());
    assert_eq!(
        local.candidates(CallName::Function("renamed"), &[Some(Oid::TEXT)])?[0].oid,
        proc.oid
    );
    // A visible pg_proc row also requires visible input and result types.
    for (name, inputs) in [
        (CallName::Function("int4eq"), &[Some(Oid::INT4); 2][..]),
        (CallName::Function("int4"), &[Some(Oid::INT8)][..]),
        (CallName::Operator("<"), &[Some(Oid::INT4); 2][..]),
        (CallName::Operator(">"), &[Some(Oid::INT4); 2][..]),
    ] {
        assert!(matches!(
            local.candidates(name, inputs),
            Err(Error::InvalidCatalog)
        ));
        assert_eq!(resolver.candidates(name, inputs)?.len(), 1);
    }
    let concat = CallName::Operator("||");
    // Polymorphic array and text concatenation overloads are still visible.
    assert!(local.candidates(concat, &[Some(Oid::TEXT); 2])?.iter()
        .all(|candidate| candidate.operator != Some(Oid(654))));
    assert_eq!(resolver.candidates(concat, &[Some(Oid::TEXT); 2])?.len(), 1);
    engine.abort(&tx)?;
    let after = engine.snapshot(None)?;
    let resolver = db.resolver(&after);
    assert_eq!(resolver.builtin_type("int4")?, Some(Oid::INT4));
    assert!(resolver.candidates(CallName::Function("renamed"), &[Some(Oid::TEXT)])?.is_empty());
    assert_eq!(
        resolver.candidates(CallName::Function("current_setting"), &[Some(Oid::TEXT)])?[0].oid,
        proc.oid
    );

    // Both the positive old key and negative new key are now warm.
    // Committing the rename must invalidate both, preserving the old view.
    let tx = engine.begin(engine::Isolation::ReadCommitted, false)?;
    Writer {
        read: db.local(&after),
        tx: &engine.catalog_transaction(&tx),
    }
    .change(Some(&proc), Some(&renamed))?;
    engine.commit(&tx)?;
    let current = engine.snapshot(None)?;
    let published = db.resolver(&current);
    assert!(published.candidates(CallName::Function("current_setting"), &[Some(Oid::TEXT)])?.is_empty());
    assert_eq!(
        published.candidates(CallName::Function("renamed"), &[Some(Oid::TEXT)])?[0].oid,
        proc.oid
    );
    assert!(resolver.candidates(CallName::Function("renamed"), &[Some(Oid::TEXT)])?.is_empty());
    assert_eq!(
        resolver.candidates(CallName::Function("current_setting"), &[Some(Oid::TEXT)])?[0].oid,
        proc.oid
    );
    Ok(())
}

#[test]
fn unique_probes_require_every_key_but_no_included_columns() -> error::Result<()> {
    use catalog_types::column_history::{ColumnDefinition, ColumnKind};

    let dir = tempfile::tempdir().unwrap();
    let engine = races::store(dir.path());
    let snapshot = engine.snapshot(None)?;
    let db = ClusterCatalog.database(&snapshot, DEFAULT_DATABASE)?;
    let cache = Cache::default();
    for (table, oid, unique_column) in [("pg_proc", Oid(2691), false), ("pg_namespace", Oid(2684), true)] {
        let relation = cache.open(db, &snapshot, TableName { schema: "pg_catalog", table })?.unwrap();
        assert!(relation.index_target(oid)?.unique);
        assert_eq!(relation.indexes().iter().find(|i| i.oid == oid).unwrap().unique_column, unique_column);
    }

    let tx = engine.begin(engine::Isolation::ReadCommitted, false)?;
    let changes = engine.catalog_transaction(&tx);
    let edit = db.edit(&changes, &snapshot);
    let roots = edit.new_relations(3)?;
    engine.stage_roots(&tx, &roots.iter().map(|root| root.tablet()).collect::<Vec<_>>())?;
    let int = ColumnKind::Signed(sql_types::IntegerWidth::I32);
    let schema = VersionedColumns::initial(vec![
        ColumnDefinition::for_create(16, b"id".to_vec(), int, 4, 1, false),
        ColumnDefinition::for_create(17, b"code".to_vec(), int, 4, 0, false),
        ColumnDefinition::for_create(18, b"extra".to_vec(), int, 4, 0, false),
    ]);
    let layout = row_store::RowCodec::physical_layout(&schema)?;
    engine.stage_layout(&tx, roots[0].tablet(), Some(&layout))?;
    let covering = InlineIndex {
        columns: vec![b"code".to_vec()], include: vec![b"extra".to_vec()],
        name: b"covering".to_vec(), unique: true, primary: false,
        only: false, generated: false, nulls_not_distinct: false,
    };
    let composite = InlineIndex {
        columns: vec![b"code".to_vec(), b"extra".to_vec()], include: vec![],
        name: b"composite".to_vec(), ..covering.clone()
    };
    let name = TableName { schema: "public", table: "items" };
    edit.stage_create_table(name, TableDefinition {
        indexes: &[covering, composite], ..(&schema).into()
    }, &roots)?;
    engine.commit(&tx)?;
    let relation = cache.open(db, &engine.snapshot(None)?, name)?.unwrap();
    assert_eq!(relation.indexes().len(), 2);
    for index in relation.indexes() {
        assert!(relation.index_target(index.oid)?.unique);
        assert_eq!(index.unique_column, index.name == b"covering");
    }
    Ok(())
}
