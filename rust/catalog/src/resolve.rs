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
use ::sql_types::postgres::routines::{aggregate_support, routine, CallName, Cast as ResolvedCast, ProcedureKind, Routine};
use ::sql_types::postgres::{Procedure, SESSION_PROCEDURES};

/// Built-ins live in pg_catalog in each database. Hold the reader only for
/// binding. Compiled statements never own a snapshot or a cache reference.
#[derive(Clone, Copy)]
pub struct Resolver<'s, 'p> {
    reader: Reader<'s>,
    path: SearchPath<'p>,
}

mod aggregate;
pub(crate) mod btree;
mod declaration;
mod definition;
mod namespace;
pub use namespace::{ResolvedRelation, SearchPath};

const PG_CATALOG: Oid = Oid(11);

/// Session commands and internal aggregate support entries are visible to
/// regproc, but cannot be bound as ordinary scalar expressions.
fn special_procedure(oid: Oid) -> bool {
    SESSION_PROCEDURES.iter().any(|p| p.oid == oid) || aggregate_support(oid).is_some()
}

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
    pub fn cast(self, from: Oid, to: Oid) -> Result<Option<ResolvedCast>> {
        if !from.is_builtin() || !to.is_builtin() {
            return Err(Error::InvalidCatalog);
        }
        let key = pair(from, to.into());
        let Some(row) = self.reader.lookup::<Cast>(Oid(2661), &key)? else {
            return Ok(None);
        };
        if row.oid == Oid::INVALID
            || row.castsource != from
            || row.casttarget != to
            || self.type_definition(from)?.is_none()
            || (to != from && self.type_definition(to)?.is_none())
        {
            return Err(Error::InvalidCatalog);
        }
        // The catalog chooses the function. Only registered binary coercions,
        // shared conversion signatures and typmod functions need special handling.
        let registered = || ::sql_types::postgres::routines::CASTS.iter().any(|cast| {
            cast.source == from && cast.target == to && cast.function == row.castfunc
        });
        match (row.castmethod, row.castfunc) {
            (CastMethod::Binary, Oid::INVALID) if registered() => {}
            (CastMethod::Function, function) if function != Oid::INVALID => {
                let procedure = self.function_row(self.reader.require::<Proc>(function)?)?;
                if procedure.kind != ProcedureKind::Function
                    || ((procedure.args != [from] || procedure.result != to || from == to)
                        && !registered())
                {
                    return Err(Error::InvalidCatalog);
                }
            }
            _ => return Err(Error::InvalidCatalog),
        }
        Ok(Some(ResolvedCast {
            oid: row.oid,
            source: from,
            target: to,
            context: row.castcontext,
            function: row.castfunc,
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
                        if special_procedure(row.oid) {
                            return Ok(Vec::new());
                        }
                        return Ok(vec![self.function_row(row)?]);
                    }
                }
                self.reader
                    .named::<Proc>(Oid(2691), name)?
                    .into_iter()
                    .filter(|row| {
                        (row.pronargs == args.len() as i64
                            || (row.provariadic != Oid::INVALID && row.pronargs < args.len() as i64))
                            && !special_procedure(row.oid)
                    })
                    .map(|row| self.function_row(row))
                    .collect()
            }
            CallName::Operator(symbol) => {
                if let &[Some(r)] = args {
                    let key = operator_key(symbol, Oid::INVALID, r, PG_CATALOG);
                    if let Some(row) = self.reader.lookup::<Operator>(Oid(2689), &key)? {
                        return Ok(vec![self.operator_row(row)?]);
                    }
                }
                if let &[l, r] = args {
                    if let (Some(l), Some(r)) = (l.or(r), r.or(l)) {
                        let key = operator_key(symbol, l, r, PG_CATALOG);
                        if let Some(row) = self.reader.lookup::<Operator>(Oid(2689), &key)? {
                            return Ok(vec![self.operator_row(row)?]);
                        }
                    }
                }
                self.reader
                    .named::<Operator>(Oid(2689), symbol)?
                    .into_iter()
                    .filter(|row| (row.oprleft == Oid::INVALID) == (args.len() == 1))
                    .map(|row| self.operator_row(row))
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
            if implementation.args != signature.args {
                return Err(Error::InvalidCatalog);
            }
            self.check_signature(
                &row,
                implementation.args,
                implementation.result,
                ProcedureKind::Function,
                Oid::INVALID,
            )?;
            return Ok(Some(implementation));
        }
        Ok(None)
    }

    fn check_signature(
        self,
        row: &Proc,
        args: &[Oid],
        result: Oid,
        kind: ProcedureKind,
        variadic: Oid,
    ) -> Result<()> {
        if row.prokind != kind
            || row.provariadic != variadic
            || row.prorettype != result
            || row.proargtypes != argument_vector(args)
            || row.pronargs != args.len() as i64
            || row.pronamespace != PG_CATALOG
        {
            return Err(Error::InvalidCatalog);
        }
        // Type references must resolve in this snapshot, even on an exact
        // signature hit where overload resolution never probes pg_type.
        for (index, &oid) in args.iter().chain([&result]).enumerate() {
            if !args[..index].contains(&oid) && self.type_definition(oid)?.is_none() {
                return Err(Error::InvalidCatalog);
            }
        }
        Ok(())
    }

    fn function_row(self, row: Proc) -> Result<Routine> {
        let function = routine(row.oid).ok_or(Error::InvalidCatalog)?;
        self.check_signature(&row, function.args, function.result, function.kind, function.variadic)?;
        Ok(Routine { kind: row.prokind, variadic: row.provariadic, ..function })
    }

    fn operator_row(self, row: Operator) -> Result<Routine> {
        // An installed kernel is not proof of a visible pg_proc declaration.
        // Share this lookup with stored calls, including unary operators.
        let function = self.function_row(self.reader.require::<Proc>(row.oprcode)?)?;
        let (left, right) = match *function.args {
            [right] => (Oid::INVALID, right),
            [left, right] => (left, right),
            _ => return Err(Error::InvalidCatalog),
        };
        if function.kind != ProcedureKind::Function
            || row.oid == Oid::INVALID
            || row.oprleft != left
            || row.oprright != right
            || row.oprresult != function.result
            || row.oprnamespace != PG_CATALOG
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(Routine {
            operator: Some(row.oid),
            ..function
        })
    }
}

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
    let function = writer.read.require::<Proc>(Oid(65))?;
    writer.remove(&function)?;
    let changed = engine.catalog_snapshot(&tx)?;
    assert!(db.local(&changed).get::<Proc>(function.oid)?.is_none());
    for types in [[Some(Oid::INT4); 2], [None; 2]] {
        assert!(matches!(
            db.resolver(&changed).candidates(CallName::Operator("="), &types),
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
    let db = ClusterCatalog.database(&view, DEFAULT_DATABASE)?.with_cache(&cache);
    let inputs = [Some(Oid::INT4); 2];
    let plus = CallName::Operator("+");
    let direct = CallName::Function("int4pl");
    let original = db.resolver(&view);
    let stored = |oid| ProcedureRef::try_from((oid, Some(Oid(551)))).unwrap();
    assert_eq!(original.candidates(plus, &inputs)?[0].oid, Oid(177));
    original.check_procedure(stored(Oid(177)))?;

    let tx = engine.begin(engine::Isolation::ReadCommitted, false)?;
    let writer = Writer {
        read: db.local(&view),
        tx: &engine.catalog_transaction(&tx),
    };
    let addition = writer.read.require::<Operator>(Oid(551))?;
    let subtraction = writer.read.require::<Proc>(Oid(181))?;
    // Same input and result types. Only the operator points to a new function.
    let redirected = Operator { oprcode: subtraction.oid, ..addition.clone() };
    writer.change(Some(&addition), Some(&redirected))?;
    let remapped = engine.catalog_snapshot(&tx)?;
    let local = db.resolver(&remapped);
    let selected = local.candidates(plus, &inputs)?;
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].operator, Some(addition.oid));
    assert_eq!(selected[0].oid, subtraction.oid);
    assert_eq!(local.candidates(direct, &inputs)?[0].oid, Oid(177));
    assert!(matches!(local.check_procedure(stored(Oid(177))), Err(Error::InvalidCatalog)));
    local.check_procedure(stored(subtraction.oid))?;

    // A valid code from a different routine category still invalidates the
    // signature, even when all input and output types match.
    let wrong_kind = Proc { prokind: ProcedureKind::Window, ..subtraction.clone() };
    assert!(matches!(local.function_row(wrong_kind), Err(Error::InvalidCatalog)));

    // A valid Rust implementation cannot override a mismatched pg_proc signature.
    let damaged = Proc { prorettype: Oid::INT8, ..subtraction.clone() };
    writer.change(Some(&subtraction), Some(&damaged))?;
    let changed = engine.catalog_snapshot(&tx)?;
    let invalid = db.resolver(&changed);
    for name in [plus, CallName::Function("int4mi")] {
        assert!(matches!(invalid.candidates(name, &inputs), Err(Error::InvalidCatalog)));
    }
    assert!(matches!(invalid.check_procedure(stored(subtraction.oid)), Err(Error::InvalidCatalog)));
    original.check_procedure(stored(Oid(177)))?;
    engine.abort(&tx)?;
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
    for &cast in ::sql_types::postgres::routines::CASTS {
        assert_eq!(resolver.cast(cast.source, cast.target)?, Some(cast));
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
    for function in ::sql_types::postgres::routines::FUNCTIONS {
        let inputs: Vec<_> = function.args.iter().copied().map(Some).collect();
        let name = CallName::Function(function.name);
        assert_eq!(resolver.candidates(name, &inputs)?, [*function]);
    }
    for operator in db.local(&view).all::<Operator>()? {
        let function = routine(operator.oprcode).unwrap();
        let inputs: Vec<_> = function.args.iter().copied().map(Some).collect();
        let name = CallName::Operator(&operator.oprname);
        let selected = Routine { operator: Some(operator.oid), ..function };
        assert_eq!(resolver.candidates(name, &inputs)?, [selected]);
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
    let concat = writer.read.require::<Operator>(Oid(654))?;
    writer.remove(&concat)?;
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
    assert!(matches!(local.cast(Oid::INT4, Oid::OID), Err(Error::InvalidCatalog)));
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
    // A visible pg_proc row also requires visible input and result types.
    for (name, inputs) in [
        (CallName::Function("int4eq"), &[Some(Oid::INT4); 2][..]),
        (CallName::Function("int4"), &[Some(Oid::INT8)][..]),
        (CallName::Operator("<"), &[Some(Oid::INT4); 2][..]),
        (CallName::Operator(">"), &[Some(Oid::INT4); 2][..]),
    ] {
        assert!(matches!(local.candidates(name, inputs), Err(Error::InvalidCatalog)));
        assert_eq!(resolver.candidates(name, inputs)?.len(), 1);
    }
    let concat = CallName::Operator("||");
    assert!(local.candidates(concat, &[Some(Oid::TEXT); 2])?.is_empty());
    assert_eq!(resolver.candidates(concat, &[Some(Oid::TEXT); 2])?.len(), 1);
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
