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
use query::{codec, CatalogColumnId, ProcedureRef};
use std::{collections::BTreeMap, num::NonZeroU64};

impl codec::Catalog for Resolver<'_, '_> {
    type Error = Error;

    fn relation_by_oid(&self, oid: Oid) -> Result<codec::Relation> {
        let class = self.reader.require::<Class>(oid)?;
        if class.relkind != "r" {
            return Err(Error::InvalidCatalog);
        }
        let ns = self.reader.require::<Namespace>(class.relnamespace)?;
        let mut attributes = BTreeMap::new();
        for a in self.reader.table_attributes(&class)? {
            let ty = a.declaration(*self)?;
            if a.attisdropped != 0 {
                continue;
            }
            let number = i16::try_from(a.attnum)?;
            let id = CatalogColumnId(a._id.try_into()?);
            attributes.insert(number, (id, ty));
        }
        Ok(codec::Relation {
            schema: ns.nspname.into_bytes(),
            name: class.relname.into_bytes(),
            version: NonZeroU64::new(class._revision.try_into()?).ok_or(Error::InvalidCatalog)?,
            attributes,
        })
    }

    fn check_cast(&self, cast: ResolvedCast) -> Result<()> {
        if self.cast(cast.source, cast.target)? != Some(cast) {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }

    fn check_procedure(&self, procedure: ProcedureRef) -> Result<()> {
        if let Some(operator) = procedure.operator {
            let routine = self.operator_row(self.reader.require::<Operator>(operator)?)?;
            if routine.oid != procedure.oid {
                return Err(Error::InvalidCatalog);
            }
        } else {
            let row = self.reader.require::<Proc>(procedure.oid)?;
            if row.prokind == ProcedureKind::Aggregate {
                self.aggregate_row(row)?;
            } else {
                self.function_row(row)?;
            }
        }
        Ok(())
    }
}
