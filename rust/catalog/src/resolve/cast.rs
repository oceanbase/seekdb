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
    pub fn cast(self, from: Oid, to: Oid) -> Result<Option<ResolvedCast>> {
        if !from.is_builtin() || !to.is_builtin() {
            return Err(Error::InvalidCatalog);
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
            })
        };
        match (row.castmethod, row.castfunc) {
            (CastMethod::Binary, Oid::INVALID) if registered() => {}
            (CastMethod::Function, function) if function != Oid::INVALID => {
                let procedure = self.procedure_by_oid(function)?;
                if procedure.kind != ProcedureKind::Function
                    || procedure.implementation.is_none()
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
}
