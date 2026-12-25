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

//! Resolve pg_cast and check conversion procedures in the same snapshot.

use super::*;
use ::sql_types::postgres::{builtins::CASTS, routines::Cast as ResolvedCast};

impl Resolver<'_, '_> {
    /// An implicit binary cast changes the declaration without converting the datum.
    /// Only the source can shed domain constraints without a runtime check.
    pub fn binary_coercible(self, from: Oid, to: Oid) -> Result<bool> {
        use ::sql_types::postgres::routines::{CastMethod, Coercion};
        if from == to { return Ok(true); }
        let source = if from.is_builtin() {
            from
        } else {
            self.domain_type(from)?.map_or(from, |ty| ty.base_type().oid())
        };
        Ok(source == to || self.cast(source, to)?.is_some_and(|cast|
            cast.context == Coercion::Implicit && cast.method == CastMethod::Binary))
    }

    pub fn cast_oid(self, from: Oid, to: Oid) -> Result<Option<Oid>> {
        Ok(self.reader.cast_by_types(from, to)?.map(|row| row.oid))
    }

    pub(crate) fn cast_label(self, oid: Oid) -> Result<String> {
        let cast = self.reader.require::<Cast>(oid)?;
        Ok(format!("cast from {} to {}", self.format_type(cast.castsource, None)?,
            self.format_type(cast.casttarget, None)?))
    }

    pub fn cast_function(self, oid: Oid) -> Result<std::sync::Arc<query::SqlFunction>> {
        self.load_function(self.reader.require::<Proc>(oid)?)
    }

    pub fn cast(self, from: Oid, to: Oid) -> Result<Option<ResolvedCast>> {
        for oid in [from, to] {
            if !oid.is_builtin() && self.type_definition(oid)?.is_none() {
                return Err(Error::InvalidCatalog);
            }
        }
        let Some(row) = self.reader.cast_by_types(from, to)? else {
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
        let registered = || {
            CASTS.iter().any(|cast| {
                cast.source == from && cast.target == to && cast.function == row.castfunc
                    && CastMethod::builtin(cast) == row.castmethod
            })
        };
        match (row.castmethod, row.castfunc) {
            (CastMethod::Binary, Oid::INVALID) if row.oid >= Oid(FIRST) && row.compatible_binary(self.reader)? => {}
            (CastMethod::InputOutput, Oid::INVALID) if row.oid >= Oid(FIRST) && row.compatible_io(self.reader)? => {}
            (CastMethod::Binary | CastMethod::InputOutput, Oid::INVALID) if registered() => {}
            (CastMethod::Function, function) if function >= Oid(FIRST) && row.oid >= Oid(FIRST) => {
                row.validate_function(self.reader, &self.reader.require::<Proc>(function)?)
                    .map_err(|_| Error::InvalidCatalog)?;
            }
            (CastMethod::Function, function) if function != Oid::INVALID => {
                let procedure = self.procedure_by_oid(function)?;
                if procedure.kind != ProcedureKind::Function
                    || !procedure.executable
                    || ((procedure.args != [from] || procedure.result != to || from == to)
                        && !registered())
                {
                    return Err(Error::InvalidCatalog);
                }
            }
            _ => return Err(Error::InvalidCatalog),
        }
        use ::sql_types::postgres::routines::CastMethod as Method;
        Ok(Some(ResolvedCast {
            method: match row.castmethod {
                CastMethod::Binary => Method::Binary,
                CastMethod::InputOutput => Method::InputOutput,
                CastMethod::Function => Method::Function,
            },
            oid: row.oid,
            source: from,
            target: to,
            context: row.castcontext,
            function: row.castfunc,
        }))
    }
}
