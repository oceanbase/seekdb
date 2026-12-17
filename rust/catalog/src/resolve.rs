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
use sql_types::postgres::routines::{routine, CallName, CastRule, Coercion, Routine};
use sql_types::postgres::{comparison_function, Comparison, Oid};

/// Built-ins live in pg_catalog in each database. Hold the reader only for
/// binding. Compiled statements never own a snapshot or a cache reference.
#[derive(Clone, Copy)]
pub struct Resolver<'s, 'p> {
    reader: Reader<'s>,
    path: SearchPath<'p>,
    date_style: DateStyle,
    // Used only while checking stored programs against a proposed ALTER.
    projected: Option<(Oid, &'s query::codec::RecordFields)>,
}

use sql_types::postgres::DateStyle;

mod definition;
mod routine;
use sql_types::postgres::identifier;
mod declaration;
mod deparse;
mod describe;
mod metadata;
mod namespace;
mod partition_def;
pub use namespace::{ResolvedRelation, ScanDefinition, ScanSource, SearchPath};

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
            date_style: DateStyle::Iso,
            projected: None,
        }
    }
}

impl Resolver<'_, '_> {
    pub fn builtin_type(self, name: &str) -> Result<Option<Oid>> {
        let Some(row) = self
            .reader
            .lookup::<TypeDefinition>(Oid(2704), &qualified(name, PG_CATALOG))?
        else {
            return Ok(None);
        };
        let ty = Oid::as_builtin(row.oid).ok_or(Error::InvalidCatalog)?;
        if row.typtype != (if ty.pseudo() { "p" } else { "b" })
            || row.typlen != i64::from(ty.len_bytes())
            || row.typcollation != ty.sql_type().collation_oid()
            || ty.name() != name
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(Some(ty))
    }

    pub fn cast_oid(self, from: Oid, to: Oid) -> Result<Option<Oid>> {
        Ok(self.reader.cast_row(from, to)?.map(|row| row.oid))
    }

    pub(crate) fn cast_label(self, oid: Oid) -> Result<String> {
        let cast = self.reader.require::<Cast>(oid)?;
        Ok(format!("cast from {} to {}", self.format_type(cast.castsource, None)?,
            self.format_type(cast.casttarget, None)?))
    }

    pub fn cast_function(self, oid: Oid) -> Result<std::sync::Arc<query::SqlFunction>> {
        self.load_function(self.reader.require::<Proc>(oid)?)
    }

    pub fn cast(self, from: Oid, to: Oid) -> Result<Option<CastRule>> {
        let Some(row) = self.reader.cast_row(from, to)? else {
            return Ok(None);
        };
        let context = row.context()?;
        if row.oid >= Oid(FIRST) {
            if row.castmethod != "f" || row.castfunc < Oid(FIRST) || from == to {
                return Err(Error::InvalidCatalog);
            }
            return Ok(Some(CastRule { context, sql_function: Some(row.castfunc) }));
        }
        // Several casts share a conversion function through binary-compatible
        // arguments. Validate the complete edge before dispatch.
        let declaration = sql_types::postgres::routines::CASTS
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
        Ok(Some(CastRule { context, sql_function: None }))
    }

    pub fn type_preference(self, ty: Oid) -> Result<(u8, bool)> {
        let row = self.reader.require::<TypeDefinition>(ty)?;
        let [category] = *row.typcategory.as_bytes() else {
            return Err(Error::InvalidCatalog);
        };
        Ok((category, row.typispreferred != 0))
    }

    /// Probe the unique signature first. Only an unresolved call needs
    /// the name prefix of the index, under the same catalog snapshot.
    pub fn candidates(self, name: CallName<'_>, args: &[Option<Oid>]) -> Result<Vec<Routine>> {
        match name {
            CallName::Function(name) => self.function_candidates(Some("pg_catalog"), name, args)?
                .into_iter().map(|p| match p {
                    query::Candidate::Builtin(p) => Ok(p),
                    query::Candidate::Sql(_) => Err(Error::InvalidCatalog),
                }).collect(),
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

    pub fn comparison(self, op: Comparison, operands: [Oid; 2]) -> Result<Comparison> {
        let [left, right] = operands.map(std::convert::identity);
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
    if row.provolatile != p.volatility().code()
        || row.prorettype != p.result
        || row.proargtypes != argument_vector(p.args)
        || row.pronargs != p.args.len() as i64
        || row.provariadic != p.variadic().unwrap_or(Oid::INVALID)
        || row.pronargdefaults != 0 || row.proargdefaults.is_some() || row.prosqlbody.is_some()
        || row.proisstrict != i64::from(p.implementation.strict())
        || row.pronamespace != PG_CATALOG
    {
        return Err(Error::InvalidCatalog);
    }
    Ok(p)
}

fn operator_row(row: Operator) -> Result<Routine> {
    let p = routine(row.oprcode).ok_or(Error::InvalidCatalog)?;
    let (l, r) = match p.args {
        [r] => (Oid::INVALID, *r),
        [l, r] => (*l, *r),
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
    for entry in sql_types::postgres::routines::FUNCTIONS {
        let args = entry.args.iter().copied().map(Some).collect::<Vec<_>>();
        let found = resolver.candidates(CallName::Function(entry.name), &args)?;
        assert_eq!(found, [*entry]);
    }
    for entry in sql_types::postgres::OPERATORS {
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
    assert!(local
        .candidates(
            CallName::Function("current_setting"),
            &[Some(Oid::TEXT)]
        )?
        .first()
        .is_none());
    assert_eq!(
        local
            .candidates(CallName::Function("renamed"), &[Some(Oid::TEXT)])?
            .first()
            .unwrap()
            .oid,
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
    assert!(resolver
        .candidates(CallName::Function("renamed"), &[Some(Oid::TEXT)])?
        .first()
        .is_none());
    assert_eq!(
        resolver
            .candidates(
                CallName::Function("current_setting"),
                &[Some(Oid::TEXT)]
            )?
            .first()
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
    assert!(published
        .candidates(
            CallName::Function("current_setting"),
            &[Some(Oid::TEXT)]
        )?
        .first()
        .is_none());
    assert_eq!(
        published
            .candidates(CallName::Function("renamed"), &[Some(Oid::TEXT)])?
            .first()
            .unwrap()
            .oid,
        proc.oid
    );
    assert!(resolver
        .candidates(CallName::Function("renamed"), &[Some(Oid::TEXT)])?
        .first()
        .is_none());
    assert_eq!(
        resolver
            .candidates(
                CallName::Function("current_setting"),
                &[Some(Oid::TEXT)]
            )?
            .first()
            .unwrap()
            .oid,
        proc.oid
    );
    Ok(())
}

impl Resolver<'_, '_> {
    pub fn validated_checks(self, oid: Oid) -> Result<Vec<query::Expr>> {
        self.reader.children::<Constraint>(Oid(2665), oid)?.into_iter()
            .filter(|c| c.contype == "c" && c.convalidated != 0 && c.conenforced != 0)
            .map(|c| self.reader.check_expression(&c).map(|(expr, _)| expr))
            .collect()
    }

    pub(crate) fn checks(self, oid: Oid) -> Result<Vec<(String, query::Expr)>> {
        self.reader
            .children::<Constraint>(Oid(2665), oid)?
            .into_iter()
            .filter(|row| row.contype == "c" && row.conenforced != 0)
            .map(|row| {
                let (expr, _) = self.reader.check_expression(&row)?;
                Ok((row.conname, expr))
            })
            .collect()
    }
}
