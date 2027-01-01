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

//! Snapshot-scoped SQL name and OID resolution. The storage reader owns
//! index selection. Each catalog module validates its own declarations.

use super::*;
use ::sql_types::postgres::{
    identifier,
    routines::{CallName, Coercion, ProcedureKind, Routine, Volatility},
    DateStyle,
};

/// Session-specific formatting for typed SQL constants in views and plans.
pub trait ILiteralOutput {
    fn zone_at(&self, unix_seconds: i64) -> Option<(i32, String)>;
    fn interval_style(&self) -> &str;
    fn literal_output(&self, ty: Oid, typmod: i32, input: &str) -> Option<String>;
}

/// Built-ins live in pg_catalog in each database. Compiled statements
/// never own a snapshot or a cache reference.
#[derive(Clone, Copy)]
pub struct Resolver<'s, 'p> {
    reader: Reader<'s>,
    path: SearchPath<'p>,
    date_style: DateStyle,
    literal_output: Option<&'s dyn ILiteralOutput>,
    // Used only while checking stored programs against a proposed ALTER.
    projected: Option<(Oid, &'s query::codec::RecordFields)>,
}

/// Resolution result for a named unique or primary key constraint on a partitioned table.
pub enum PartitionConstraint {
    Immediate {
        columns: Vec<u64>,
        tablets: Vec<storage_row::TabletId>,
        nulls_not_distinct: bool,
    },
    Deferred,
}

mod aggregate;
mod cast;
mod collation;
mod declaration;
mod definition;
mod deparse;
mod describe;
mod metadata;
mod toast;
mod namespace;
mod operator;
mod partition_def;
mod procedure;
mod routine;
mod selectivity;
pub use routine::{BlockFunction, ProcedureCandidate};

pub use namespace::{ResolvedRelation, ScanDefinition, ScanSource, SearchPath};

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
        self.reader(snapshot).resolver()
    }
}

impl<'s> Reader<'s> {
    pub(crate) fn resolver(self) -> Resolver<'s, 'static> {
        Resolver {
            reader: self,
            path: SearchPath::empty(),
            date_style: DateStyle::Iso,
            literal_output: None,
            projected: None,
        }
    }
}

impl Resolver<'_, '_> {
    /// Probe the unique signature first. Only an unresolved call needs
    /// the name prefix of the index, under the same catalog snapshot.
    pub fn candidates(self, name: CallName<'_>, args: &[Option<Oid>]) -> Result<Vec<Routine>> {
        for &oid in args.iter().flatten() {
            if !oid.is_builtin() && self.type_definition(oid)?.is_none() {
                return Err(Error::InvalidCatalog);
            }
        }
        match name {
            CallName::Function(name) => self.builtin_candidates(name, args),
            CallName::Operator(symbol) => self.operator_candidates(symbol, args),
        }
    }
}

impl Resolver<'_, '_> {
    /// SET CONSTRAINTS addresses all matching tables in the first visible
    /// namespace. Constraint names are only unique within a relation.
    pub fn named_constraints(self, name: TableName<'_>) -> Result<Vec<(Oid, bool)>> {
        let matches = self.reader.named::<Constraint>(Oid(2664), name.table)?;
        let schema = (!name.schema.is_empty()).then_some(name.schema);
        let namespace = self.find_in_path(schema, |ns| {
            Ok(matches.iter().any(|c| c.connamespace == ns).then_some(ns))
        })?;
        Ok(matches.into_iter().filter(|c| Some(c.connamespace) == namespace)
            .map(|c| (c.oid, c.condeferrable != 0)).collect())
    }

    pub fn has_index(&self, oid: Oid) -> Result<bool> {
        Ok(self.reader.get::<IndexEntry>(oid)?.is_some())
    }

    pub fn index_recheck_trigger(
        self, relation: Oid, index: Oid, replica: bool,
    ) -> Result<Option<(Oid, String)>> {
        let mut key = self.reader.children::<Constraint>(Oid(2665), relation)?.into_iter()
            .find(|c| c.conindid == index && matches!(c.contype.as_str(), "u" | "p" | "x"))
            .ok_or(Error::InvalidCatalog)?;
        let trigger = self.reader.children::<Trigger>(Oid(2699), key.oid)?.into_iter()
            .find(|t| t.tgfoid == Trigger::UNIQUE_RECHECK).ok_or(Error::InvalidCatalog)?;
        let mode = sql_types::postgres::TriggerMode::from_code(&trigger.tgenabled)
            .ok_or(Error::InvalidCatalog)?;
        if !mode.enabled(replica) { return Ok(None); }
        while key.conparentid != Oid::INVALID {
            key = self.reader.require::<Constraint>(key.conparentid)?;
        }
        Ok(Some((key.oid, trigger.tgname)))
    }

    /// ON CONSTRAINT names a constraint owned by the target relation. A
    /// standalone unique index is eligible for column inference only.
    pub fn unique_constraint_index(self, oid: Oid, name: &[u8]) -> Result<Oid> {
        let constraint = self.reader.children::<Constraint>(Oid(2665), oid)?.into_iter()
            .find(|c| c.conname.as_bytes() == name).ok_or(Error::ConstraintNotFound)?;
        if !matches!(constraint.contype.as_str(), "p" | "u" | "x") {
            return Err(Error::WrongObjectType.into());
        }
        Ok(constraint.conindid)
    }

    /// A single equality key is unique only for an immediately enforced
    /// constraint. Logical partition roots have no physical primary slot.
    pub fn unique_attribute(self, oid: Oid, column: &[u8]) -> Result<bool> {
        let constraints = self.reader.children::<Constraint>(Oid(2665), oid)?;
        let mut keys = constraints.iter().filter(|c| matches!(c.contype.as_str(), "p" | "u")
            && c.condeferrable == 0 && c.convalidated != 0 && c.conenforced != 0).peekable();
        if keys.peek().is_none() { return Ok(false); }
        let fields = self.reader.attributes(oid)?;
        let Some(field) = fields.iter().find(|a| a.attname.as_bytes() == column) else { return Ok(false) };
        let single = format!("{{{}}}", field.attnum);
        Ok(keys.any(|c| c.conkey == single))
    }

    pub fn validated_checks(self, oid: Oid) -> Result<Vec<query::Expr>> {
        self.reader.children::<Constraint>(Oid(2665), oid)?.into_iter()
            .filter(|c| c.contype == "c" && c.convalidated != 0 && c.conenforced != 0)
            .map(|c| self.reader.check_expression(&c).map(|(expr, _)| expr))
            .collect()
    }

    pub(crate) fn checks(self, oid: Oid) -> Result<Vec<(String, query::Expr)>> {
        // PostgreSQL reports the first failed CHECK in constraint name order.
        let mut checks = self.reader.children::<Constraint>(Oid(2665), oid)?;
        checks.retain(|row| row.contype == "c" && row.conenforced != 0);
        checks.sort_unstable_by(|a, b| a.conname.cmp(&b.conname));
        checks.into_iter()
            .map(|row| {
                let (expr, _) = self.reader.check_expression(&row)?;
                Ok((row.conname, expr))
            })
            .collect()
    }
}
