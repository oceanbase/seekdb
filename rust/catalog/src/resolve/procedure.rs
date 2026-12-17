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

//! Resolve pg_proc entries for direct calls, regproc, and dependent catalog objects.

use super::*;
use ::sql_types::postgres::{
    builtins::{procedure, ProcedureSignature},
    routines::{
        aggregate_support, is_special_procedure, routine, SessionProcedure, SESSION_PROCEDURES,
    },
};

impl Resolver<'_, '_> {
    pub(super) fn function_candidates(
        self,
        name: &str,
        args: &[Option<Oid>],
    ) -> Result<Vec<Routine>> {
        if let Some(known) = args.iter().copied().collect::<Option<Vec<_>>>() {
            if let Some(row) = self
                .reader
                .procedure_by_signature(name, &known, PG_CATALOG)?
            {
                if is_special_procedure(row.oid) {
                    return Ok(Vec::new());
                }
                return Ok(vec![self.validate_procedure(row)?]);
            }
        }
        self.reader
            .procedures_named(name)?
            .into_iter()
            .filter(|row| {
                (row.pronargs == args.len() as i64
                    || (row.provariadic != Oid::INVALID && row.pronargs < args.len() as i64))
                    && !is_special_procedure(row.oid)
            })
            .map(|row| self.validate_procedure(row))
            .collect()
    }

    /// regproc has only a name, so every overload counts, including session functions.
    pub fn procedure_oids(self, name: &str) -> Result<Vec<Oid>> {
        Ok(self
            .reader
            .procedures_named(name)?
            .into_iter()
            .filter(|p| p.pronamespace == PG_CATALOG)
            .map(|p| p.oid)
            .collect())
    }

    pub fn session_procedure(
        self,
        name: &str,
        arity: usize,
    ) -> Result<Option<&'static SessionProcedure>> {
        // Unresolved literals and parameters use the supported argument
        // signatures. Only the catalog maps a SQL name to a procedure OID.
        for candidate in SESSION_PROCEDURES
            .iter()
            .filter(|p| p.signature.args.len() == arity)
        {
            let Some(row) =
                self.reader
                    .procedure_by_signature(name, candidate.signature.args, PG_CATALOG)?
            else {
                continue;
            };
            if routine(row.oid).is_some() {
                return Ok(None);
            }
            let implementation = SESSION_PROCEDURES
                .iter()
                .find(|p| p.signature.oid == row.oid)
                .ok_or(Error::InvalidCatalog)?;
            if implementation.signature.args != candidate.signature.args {
                return Err(Error::InvalidCatalog);
            }
            self.check_signature(&row, implementation.signature)?;
            return Ok(Some(implementation));
        }
        Ok(None)
    }

    fn check_signature(self, row: &Proc, signature: &ProcedureSignature) -> Result<()> {
        let ProcedureSignature {
            args,
            result,
            kind,
            variadic,
            ..
        } = *signature;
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

    fn validate_procedure(self, row: Proc) -> Result<Routine> {
        let function = routine(row.oid).ok_or(Error::InvalidCatalog)?;
        self.check_signature(
            &row,
            procedure::signature(row.oid).ok_or(Error::InvalidCatalog)?,
        )?;
        Ok(function)
    }

    /// Always validate the visible declaration, even for a known implementation OID.
    pub(super) fn procedure_by_oid(self, oid: Oid) -> Result<Routine> {
        self.validate_procedure(self.reader.require::<Proc>(oid)?)
    }

    pub(super) fn aggregate_support_signature(self, oid: Oid) -> Result<(&'static [Oid], Oid)> {
        // Internal transition functions have signatures but no scalar kernel.
        if aggregate_support(oid).is_some() {
            let support = procedure::signature(oid).ok_or(Error::InvalidCatalog)?;
            let row = self.reader.require::<Proc>(oid)?;
            self.check_signature(&row, support)?;
            return Ok((support.args, support.result));
        }
        let function = self.procedure_by_oid(oid)?;
        if function.kind != ProcedureKind::Function
            || function.implementation.is_none()
            || function.variadic != Oid::INVALID
        {
            return Err(Error::InvalidCatalog);
        }
        Ok((function.args, function.result))
    }
}
