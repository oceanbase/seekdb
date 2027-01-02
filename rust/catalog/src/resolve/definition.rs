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

//! Restore analyzed references by OID in the caller's database snapshot.
use super::*;
use ::sql_types::postgres::routines::Cast as ResolvedCast;
use query::{codec, CatalogColumnId, ProcedureRef};
use sql_types::SqlType;
use std::{collections::BTreeMap, num::NonZeroU64};

impl<'s, 'p> Resolver<'s, 'p> {
    pub(crate) fn projecting_record(self, oid: Oid, fields: &'s codec::RecordFields) -> Self {
        Self { projected: Some((oid, fields)), ..self }
    }
}

impl codec::Catalog for Resolver<'_, '_> {
    type Error = Error;

    fn record_assignment(&self, from: &SqlType, to: &SqlType) -> Result<bool> {
        let (Some(source), Some(target)) = (from.builtin(), to.builtin()) else {
            return Ok(false);
        };
        Ok(source == target || self.cast(source, target)?.is_some_and(|c| c.sql_function().is_none() && c.context <= Coercion::Assignment))
    }

    fn record_array_oid(&self, element: Oid) -> Result<Option<Oid>> {
        self.array_type_oid(element)
    }

    fn enum_type(&self, oid: Oid) -> Result<sql_types::SqlType> {
        self.resolve_type(oid, -1, Oid::INVALID)
    }

    fn domain_type(&self, oid: Oid) -> Result<Option<sql_types::SqlType>> {
        (*self).domain_type(oid)
    }

    fn record_fields(&self, oid: Oid) -> Result<codec::RecordFields> {
        if let Some((target, fields)) = self.projected {
            if target == oid {
                return Ok(fields.clone());
            }
        }
        let ty = self.reader.require::<TypeDefinition>(oid)?;
        if ty.typtype != "c" {
            return Err(Error::WrongObjectType);
        }
        let slots = self.reader.attributes(ty.typrelid)?.into_iter().map(|a| {
            if a.attisdropped != 0 { Ok(None) } else { a.type_ref(self.reader).map(Some) }
        }).collect::<Result<_>>()?;
        Ok(codec::RecordFields { relation: ty.typrelid, slots })
    }

    fn grouping_constraint(&self, table: Oid, keys: &[i16]) -> Result<Option<Oid>> {
        for constraint in self.reader.constraints(table)? {
            if constraint.contype == "p" && constraint.condeferrable == 0
                && crate::foreign_key::numbers(&constraint.conkey)?.iter()
                    .all(|&column| keys.iter().any(|&key| i64::from(key) == column))
            {
                return Ok(Some(constraint.oid));
            }
        }
        Ok(None)
    }

    fn relation_exists(&self, oid: Oid) -> Result<bool> {
        Ok(self.reader.get::<Class>(oid)?.is_some())
    }

    fn relation_by_oid(&self, oid: Oid) -> Result<codec::Relation> {
        let class = self.reader.require::<Class>(oid)?;
        let stored = match class.relkind.as_str() {
            "r" | "p" | "f" => true,
            "v" | "S" => false,
            _ => return Err(Error::InvalidCatalog),
        };
        let ns = self.reader.require::<Namespace>(class.relnamespace)?;
        let mut attributes = BTreeMap::new();
        if stored {
            if oid >= Oid(crate::FIRST) && self.reader.family_has_rowid(&class)? {
                attributes.insert(crate::ROWID_ATTRIBUTE,
                    (CatalogColumnId(crate::ROWID_COLUMN), sql_types::postgres::Oid::INT8.sql_type()));
            }
            attributes.insert(crate::XMIN_COLUMN as i16,
                (CatalogColumnId(crate::XMIN_COLUMN), sql_types::postgres::Oid::XID.sql_type()));
            attributes.insert(crate::descriptor::TABLE_OID_ATTRIBUTE,
                (CatalogColumnId(crate::TABLE_OID_COLUMN), sql_types::postgres::Oid::OID.sql_type()));
        }
        for a in self.reader.attributes(oid)? {
            if a.attisdropped != 0 {
                continue;
            }
            let number = i16::try_from(a.attnum)?;
            let id = CatalogColumnId(
                if stored { a._id } else { a.attnum }
                .try_into()?,
            );
            let ty = if stored && oid.0 >= crate::FIRST {
                a.column(self.reader)?.definition.sql_type.ok_or(Error::InvalidCatalog)?
            } else {
                a.type_ref(self.reader)?
            };
            if number <= 0 || attributes.insert(number, (id, ty)).is_some() {
                return Err(Error::InvalidCatalog);
            }
        }
        Ok(codec::Relation {
            row_type: class.reltype,
            schema: ns.nspname.into_bytes(),
            name: class.relname.into_bytes(),
            version: NonZeroU64::new(class._revision.try_into()?).ok_or(Error::InvalidCatalog)?,
            attributes,
        })
    }

    fn operator_procedure(&self, oid: Oid) -> Result<Oid> {
        Ok(self.reader.require::<Operator>(oid)?.oprcode)
    }

    fn ordered_aggregate_kernel(&self, oid: Oid) -> Result<Option<Oid>> {
        (*self).ordered_aggregate_kernel(oid)
    }

    fn aggregate_candidate(&self, oid: Oid) -> Result<query::Candidate> {
        let proc = self.reader.require::<Proc>(oid)?;
        if proc.prokind != sql_types::postgres::routines::ProcedureKind::Aggregate {
            return Err(Error::WrongObjectType);
        }
        self.candidate(proc)
    }

    fn user_procedure(&self, oid: Oid) -> Result<bool> {
        Ok(self.reader.require::<Proc>(oid)?.user_defined())
    }

    fn sql_function(&self, oid: Oid) -> Result<std::sync::Arc<query::SqlFunction>> {
        self.load_function(self.reader.require::<Proc>(oid)?)
    }

    fn check_collation(&self, source: &SqlType, target: &SqlType) -> Result<()> {
        // COLLATE changes only the collation. Resolve the stored OID in
        // this snapshot and keep the input type and bounds intact.
        if self.with_collation(source, target.collation_oid())? != *target {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }

    fn check_cast(&self, cast: ResolvedCast) -> Result<()> {
        if self.cast(cast.source, cast.target)? != Some(cast) {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }

    fn resolve_procedure(&self, procedure: ProcedureRef) -> Result<Routine> {
        let function = match procedure.operator {
            Some(operator) => self.operator_by_oid(operator)?,
            // Extension wrappers store a typed call to a kernel without a pg_proc row.
            None if sql_types::postgres::builtins::procedure::is_extension_kernel(procedure.oid) => {
                sql_types::postgres::routines::routine(procedure.oid).ok_or(Error::InvalidCatalog)?
            }
            None => self.procedure_by_oid(procedure.oid)?,
        };
        let identity = ProcedureRef { variadic_array: false, at_local: false, ..procedure };
        if ProcedureRef::from(function) != identity || !function.executable
            || (procedure.variadic_array && (function.variadic == Oid::INVALID || procedure.operator.is_some())) {
            return Err(Error::InvalidCatalog);
        }
        if function.kind == ProcedureKind::Aggregate {
            self.aggregate_definition(function)?;
        }
        Ok(function)
    }
}

impl Resolver<'_, '_> {
    // Bind the definition codec to this snapshot here so DDL and SQL
    // callers share the same tree traversal.
    pub fn encode_query(&self, tree: query::Query<'_>) -> std::result::Result<Vec<u8>, codec::Error<Error>> {
        codec::encode(tree, self)
    }

    pub fn encode_atomic_select(
        &self, tree: query::Query<'_>, slots: Vec<usize>, args: &[SqlType],
    ) -> std::result::Result<query::AtomicSelect, codec::Error<Error>> {
        codec::encode_atomic_select(tree, slots, args, self)
    }

    pub fn encode_default(&self, value: query::Expr) -> std::result::Result<Vec<u8>, codec::Error<Error>> {
        codec::encode_default(value, self)
    }

    pub fn decode_default(&self, bytes: &[u8]) -> Result<query::Expr> {
        codec::decode_default(bytes, self).map_err(|_| Error::InvalidCatalog)
    }

    pub fn encode_generation_expression(
        &self, owner: Oid, value: query::Expr,
    ) -> std::result::Result<Vec<u8>, codec::Error<Error>> {
        codec::encode_expressions(owner, vec![value], self).map(|(bytes, _)| bytes)
    }

    pub fn generation_expression(&self, owner: crate::Oid, bytes: &[u8]) -> crate::Result<query::Expr> {
        let (values, _) = codec::decode_expressions(owner, bytes, self)
            .map_err(|_| crate::Error::InvalidCatalog)?;
        let [expr] = values.try_into().map_err(|_| crate::Error::InvalidCatalog)?;
        Ok(expr)
    }
}
