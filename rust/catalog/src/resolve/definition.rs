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
use sql_types::postgres::TypeRef;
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
        for a in self.reader.attributes(oid)? {
            if a.attisdropped != 0 {
                continue;
            }
            let number = i16::try_from(a.attnum)?;
            let id = CatalogColumnId(a._id.try_into()?);
            let ty = TypeRef {
                oid: a.atttypid,
                typmod: a.atttypmod.try_into()?,
                collation: a.attcollation,
            };
            if number <= 0 || attributes.insert(number, (id, ty)).is_some() {
                return Err(Error::InvalidCatalog);
            }
        }
        Ok(codec::Relation {
            schema: ns.nspname.into_bytes(),
            name: class.relname.into_bytes(),
            version: NonZeroU64::new(class._revision.try_into()?).ok_or(Error::InvalidCatalog)?,
            attributes,
        })
    }

    fn check_procedure(&self, procedure: ProcedureRef) -> Result<()> {
        function_row(self.reader.require::<Proc>(procedure.oid)?)?;
        if let Some(op) = procedure.operator {
            let routine = operator_row(self.reader.require::<Operator>(op)?)?;
            if routine.oid != procedure.oid {
                return Err(Error::InvalidCatalog);
            }
        }
        Ok(())
    }
}
