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

    fn record_fields(&self, oid: Oid) -> Result<codec::RecordFields> {
        let ty = self.reader.require::<TypeDefinition>(oid)?;
        if ty.typtype != "c" {
            return Err(Error::WrongObjectType);
        }
        let slots = self.reader.attributes(ty.typrelid)?.into_iter().map(|a| {
            if a.attisdropped != 0 { Ok(None) } else { a.type_ref(self.reader).map(Some) }
        }).collect::<Result<_>>()?;
        Ok(codec::RecordFields { relation: ty.typrelid, slots })
    }

    fn relation_exists(&self, oid: Oid) -> Result<bool> {
        Ok(self.reader.get::<Class>(oid)?.is_some())
    }

    fn relation_by_oid(&self, oid: Oid) -> Result<codec::Relation> {
        let class = self.reader.require::<Class>(oid)?;
        if !matches!(class.relkind.as_str(), "r" | "p" | "v") {
            return Err(Error::InvalidCatalog);
        }
        let ns = self.reader.require::<Namespace>(class.relnamespace)?;
        let mut attributes = BTreeMap::new();
        if class.relkind != "v" {
            attributes.insert(crate::descriptor::TABLE_OID_ATTRIBUTE,
                (CatalogColumnId(crate::TABLE_OID_COLUMN), sql_types::postgres::Oid::OID.sql_type()));
        }
        for a in self.reader.attributes(oid)? {
            if a.attisdropped != 0 {
                continue;
            }
            let number = i16::try_from(a.attnum)?;
            let id = CatalogColumnId(
                if class.relkind == "v" {
                    a.attnum
                } else {
                    a._id
                }
                .try_into()?,
            );
            let ty = if class.relkind != "v" && oid.0 >= crate::FIRST {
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

    fn user_procedure(&self, oid: Oid) -> Result<bool> {
        Ok(self.reader.require::<Proc>(oid)?.user_defined())
    }

    fn sql_function(&self, oid: Oid) -> Result<std::sync::Arc<query::SqlFunction>> {
        self.load_function(self.reader.require::<Proc>(oid)?)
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

impl Resolver<'_, '_> {
    pub fn generation_expression(&self, owner: crate::Oid, bytes: &[u8]) -> crate::Result<query::Expr> {
        let (values, _) = codec::decode_expressions(owner, bytes, self)
            .map_err(|_| crate::Error::InvalidCatalog)?;
        let [expr] = values.try_into().map_err(|_| crate::Error::InvalidCatalog)?;
        Ok(expr)
    }
}
