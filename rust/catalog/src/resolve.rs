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
use ::sql_types::postgres::routines::{routine, CallName, Coercion, Routine};
use ::sql_types::postgres::{comparison_function, Comparison, Procedure, SESSION_PROCEDURES};

/// Built-ins live in pg_catalog in each database. Hold the reader only for
/// binding. Compiled statements never own a snapshot or a cache reference.
#[derive(Clone, Copy)]
pub struct Resolver<'s, 'p> {
    reader: Reader<'s>,
    path: SearchPath<'p>,
}

mod declaration;
mod definition;
mod namespace;
pub use namespace::{ResolvedRelation, SearchPath};

const PG_CATALOG: Oid = Oid(11);

impl<'a> DatabaseCatalog<'a> {
    pub fn with_cache(self, cache: &'a Cache) -> Self {
        Self {
            cache: Some(cache),
            ..self
        }
    }

    pub fn resolver<'s>(self, snapshot: &'s dyn View) -> Resolver<'s, 'static>
    where
        'a: 's,
    {
        let reader = match self.cache {
            Some(cache) => cache.reader(self, snapshot),
            None => self.local(snapshot),
        };
        reader.resolver()
    }
}

impl<'s> Reader<'s> {
    pub(crate) fn resolver(self) -> Resolver<'s, 'static> {
        Resolver {
            reader: self,
            path: SearchPath::empty(),
        }
    }
}

impl Resolver<'_, '_> {
    pub fn cast(self, from: Oid, to: Oid) -> Result<Option<Coercion>> {
        if !from.is_builtin() || !to.is_builtin() {
            return Err(Error::InvalidCatalog);
        }
        let key = pair(from, to.into());
        let Some(row) = self.reader.lookup::<Cast>(Oid(2661), &key)? else {
            return Ok(None);
        };
        // Several casts share a conversion function through binary-compatible
        // arguments. Validate the complete edge before dispatch.
        let declaration = ::sql_types::postgres::routines::CASTS
            .iter()
            .find(|cast| cast.oid == row.oid)
            .ok_or(Error::InvalidCatalog)?;
        if declaration.source != from
            || declaration.target != to
            || declaration.function != row.castfunc
            || row.castmethod
                != if row.castfunc == Oid::INVALID {
                    "b"
                } else {
                    "f"
                }
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(Some(match row.castcontext.as_str() {
            "i" => Coercion::Implicit,
            "a" => Coercion::Assignment,
            "e" => Coercion::Explicit,
            _ => return Err(Error::InvalidCatalog),
        }))
    }

    pub fn type_preference(self, ty: Oid) -> Result<(u8, bool)> {
        let row = self.type_definition(ty)?.ok_or(Error::InvalidCatalog)?;
        let [category] = *row.typcategory.as_bytes() else {
            return Err(Error::InvalidCatalog);
        };
        Ok((category, row.typispreferred != 0))
    }

    /// Probe the unique signature first. Only an unresolved call needs
    /// the name prefix of the index, under the same catalog snapshot.
    pub fn candidates(self, name: CallName<'_>, args: &[Option<Oid>]) -> Result<Vec<Routine>> {
        // Zero in pg_operator.oprleft denotes a unary operator. An invalid
        // argument OID must never select it for a binary expression.
        if args.iter().flatten().any(|oid| !oid.is_builtin()) {
            return Err(Error::InvalidCatalog);
        }
        match name {
            CallName::Function(name) => {
                if let Some(known) = args.iter().copied().collect::<Option<Vec<_>>>() {
                    let key = procedure_key(name, &argument_vector(&known), PG_CATALOG);
                    if let Some(row) = self.reader.lookup::<Proc>(Oid(2691), &key)? {
                        if SESSION_PROCEDURES.iter().any(|p| p.oid == row.oid) {
                            return Ok(Vec::new());
                        }
                        return Ok(vec![function_row(row)?]);
                    }
                }
                self.reader
                    .named::<Proc>(Oid(2691), name)?
                    .into_iter()
                    .filter(|row| {
                        row.pronargs == args.len() as i64
                            && !SESSION_PROCEDURES.iter().any(|p| p.oid == row.oid)
                    })
                    .map(function_row)
                    .collect()
            }
            CallName::Operator(symbol) => {
                if let &[Some(r)] = args {
                    let key = operator_key(symbol, Oid::INVALID, r, PG_CATALOG);
                    if let Some(row) = self.reader.lookup::<Operator>(Oid(2689), &key)? {
                        return Ok(vec![operator_row(row)?]);
                    }
                }
                if let &[l, r] = args {
                    if let (Some(l), Some(r)) = (l.or(r), r.or(l)) {
                        let key = operator_key(symbol, l, r, PG_CATALOG);
                        if let Some(row) = self.reader.lookup::<Operator>(Oid(2689), &key)? {
                            return Ok(vec![operator_row(row)?]);
                        }
                    }
                }
                self.reader
                    .named::<Operator>(Oid(2689), symbol)?
                    .into_iter()
                    .filter(|row| (row.oprleft == Oid::INVALID) == (args.len() == 1))
                    .map(operator_row)
                    .collect()
            }
        }
    }

    /// regproc has only a name, so every overload counts, including session functions.
    pub fn procedure_oids(self, name: &str) -> Result<Vec<Oid>> {
        Ok(self
            .reader
            .named::<Proc>(Oid(2691), name)?
            .into_iter()
            .filter(|p| p.pronamespace == PG_CATALOG)
            .map(|p| p.oid)
            .collect())
    }

    pub fn session_procedure(self, name: &str, arity: usize) -> Result<Option<&'static Procedure>> {
        // Unresolved literals and parameters use the supported argument
        // signatures. Only the catalog maps a SQL name to a procedure OID.
        for signature in SESSION_PROCEDURES.iter().filter(|p| p.args.len() == arity) {
            let args = argument_vector(signature.args);
            let key = procedure_key(name, &args, PG_CATALOG);
            let Some(row) = self.reader.lookup::<Proc>(Oid(2691), &key)? else {
                continue;
            };
            if routine(row.oid).is_some() {
                return Ok(None);
            }
            let implementation = SESSION_PROCEDURES
                .iter()
                .find(|p| p.oid == row.oid)
                .ok_or(Error::InvalidCatalog)?;
            if implementation.args != signature.args
                || row.pronargs != arity as i64
                || row.prorettype != implementation.result
            {
                return Err(Error::InvalidCatalog);
            }
            return Ok(Some(implementation));
        }
        Ok(None)
    }

    pub fn comparison(self, op: Comparison, operands: [Oid; 2]) -> Result<Comparison> {
        let [left, right] = operands;
        let key = operator_key(op.symbol(), left, right, PG_CATALOG);
        let row = self
            .reader
            .lookup::<Operator>(Oid(2689), &key)?
            .ok_or(Error::InvalidCatalog)?;
        // Bootstrap and startup verify pg_proc against the same registry.
        // The operator already supplies the OID needed for built-in dispatch.
        let (input, operation) = comparison_function(row.oprcode).ok_or(Error::InvalidCatalog)?;
        if input != operands
            || row.oprleft != left
            || row.oprright != right
            || row.oprnamespace != PG_CATALOG
            || row.oprname != op.symbol()
            || row.oprresult != Oid::BOOL
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(operation)
    }
}

fn function_row(row: Proc) -> Result<Routine> {
    let p = routine(row.oid).ok_or(Error::InvalidCatalog)?;
    if row.prorettype != p.result
        || row.proargtypes != argument_vector(p.args)
        || row.pronargs != p.args.len() as i64
        || row.pronamespace != PG_CATALOG
    {
        return Err(Error::InvalidCatalog);
    }
    Ok(p)
}

fn operator_row(row: Operator) -> Result<Routine> {
    let p = routine(row.oprcode).ok_or(Error::InvalidCatalog)?;
    let (l, r) = match *p.args {
        [r] => (Oid::INVALID, r),
        [l, r] => (l, r),
        _ => return Err(Error::InvalidCatalog),
    };
    if row.oprleft != l
        || row.oprright != r
        || row.oprresult != p.result
        || row.oprnamespace != PG_CATALOG
    {
        return Err(Error::InvalidCatalog);
    }
    Ok(Routine {
        operator: Some(row.oid),
        ..p
    })
}

#[test]
fn comparison_uses_the_registered_function_after_operator_lookup() -> error::Result<()> {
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
    // still supplies a registered procedure OID even on a cold lookup.
    let function = writer.read.require::<Proc>(Oid(65))?;
    writer.remove(&function)?;
    let changed = engine.catalog_snapshot(&tx)?;
    assert!(db.local(&changed).get::<Proc>(function.oid)?.is_none());
    assert_eq!(
        db.resolver(&changed)
            .comparison(Comparison::Eq, [Oid::INT4; 2])?,
        Comparison::Eq
    );
    engine.commit(&tx)?;
    // The same damage must prevent the server from accepting connections.
    assert!(matches!(
        cluster.validate_storage_references(&engine),
        Err(Error::InvalidCatalog)
    ));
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
    assert_eq!(resolver.builtin_type("record")?, None);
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
    for entry in SESSION_PROCEDURES {
        let proc = resolver
            .session_procedure(entry.name, entry.args.len())?
            .unwrap();
        assert_eq!(proc.oid, entry.oid);
        let arity = entry.args.len() + 1;
        let expected = SESSION_PROCEDURES
            .iter()
            .find(|other| other.name == entry.name && other.args.len() == arity);
        assert_eq!(
            resolver
                .session_procedure(entry.name, arity)?
                .map(|p| p.oid),
            expected.map(|p| p.oid)
        );
    }
    for entry in ::sql_types::postgres::OPERATORS {
        assert_eq!(
            resolver.comparison(entry.operation, entry.operands)?,
            entry.operation
        );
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
        oprcode: Oid(470),
        ..gt.clone()
    }; // int8gt
    writer.change(Some(&gt), Some(&wrong_type))?;
    let op = writer.read.require::<Operator>(Oid(96))?;
    writer.remove(&op)?;
    let proc = writer.read.require::<Proc>(Oid(2077))?;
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
    assert!(local.resolve_type(ty.oid, -1, Oid::INVALID).is_err());
    let attributes = TableName { schema: "pg_catalog", table: "pg_attribute" };
    // atttypmod itself is int4. Opening a system relation uses the same
    // visible definition as a direct lookup, including the missing row.
    assert!(local.relation(attributes)?.unwrap().open().is_err());
    resolver.relation(attributes)?.unwrap().open()?;
    assert!(local.session_procedure("current_setting", 1)?.is_none());
    assert_eq!(
        local.session_procedure("renamed", 1)?.unwrap().oid,
        proc.oid
    );
    for operator in [Comparison::Eq, Comparison::Lt, Comparison::Gt] {
        assert!(matches!(
            local.comparison(operator, [Oid::INT4; 2]),
            Err(Error::InvalidCatalog)
        ));
        assert_eq!(resolver.comparison(operator, [Oid::INT4; 2])?, operator);
    }
    engine.abort(&tx)?;
    let after = engine.snapshot(None)?;
    let resolver = db.resolver(&after);
    assert_eq!(resolver.builtin_type("int4")?, Some(Oid::INT4));
    assert!(resolver.session_procedure("renamed", 1)?.is_none());
    assert_eq!(
        resolver
            .session_procedure("current_setting", 1)?
            .unwrap()
            .oid,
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
    assert!(published.session_procedure("current_setting", 1)?.is_none());
    assert_eq!(
        published.session_procedure("renamed", 1)?.unwrap().oid,
        proc.oid
    );
    assert!(resolver.session_procedure("renamed", 1)?.is_none());
    assert_eq!(
        resolver
            .session_procedure("current_setting", 1)?
            .unwrap()
            .oid,
        proc.oid
    );
    Ok(())
}
