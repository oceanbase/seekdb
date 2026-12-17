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
    routines::{aggregate_support, routine},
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
                if aggregate_support(row.oid).is_some() {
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
                    && aggregate_support(row.oid).is_none()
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

    /// Read names from the caller's snapshot, including overloads and support
    /// functions which are not callable directly in a SQL expression.
    pub fn procedure_names(self) -> Result<Vec<(Oid, String)>> {
        Ok(self.reader.all::<Proc>()?.into_iter()
            .filter(|row| row.pronamespace == PG_CATALOG)
            .map(|row| (row.oid, row.proname))
            .collect())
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
