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

//! A named record is stored as canonical text. B-tree order is the first
//! unequal field in descriptor order, with NULL after any non-NULL field.
use super::*;
use sql_types::SqlType;

#[derive(Clone)]
pub(crate) struct RecordOrder {
    pub(super) ty: SqlType,
    fields: std::sync::Arc<[Oid]>,
}

impl RecordOrder {
    pub(crate) fn load(reader: Reader<'_>, oid: Oid) -> Result<Self> {
        let fields = reader
            .resolver()
            .composite_fields(oid)?
            .into_iter()
            .map(|(_, ty)| match ty.base_type().builtin() {
                Some(
                    t @ (Oid::INT2
                    | Oid::INT4
                    | Oid::INT8
                    | Oid::BYTEA
                    | Oid::NUMERIC
                    | Oid::BOOL
                    | Oid::TEXT
                    | Oid::VARCHAR),
                ) => Ok(t),
                _ => Err(Error::UnsupportedConstraint),
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            ty: SqlType::composite(oid).ok_or(Error::InvalidCatalog)?,
            fields: fields.into(),
        })
    }

    pub(super) fn compare(&self, a: &[u8], b: &[u8]) -> Result<Ordering> {
        let parse = |value| values::record::parse(value).map_err(|_| Error::InvalidCatalog);
        let (a, b) = (parse(a)?, parse(b)?);
        if a.len() != self.fields.len() || b.len() != self.fields.len() {
            return Err(Error::InvalidCatalog);
        }
        let integer = |bytes: &[u8]| {
            std::str::from_utf8(bytes)
                .ok()
                .and_then(|s| s.parse::<i64>().ok())
                .ok_or(Error::InvalidCatalog)
        };
        for ((left, right), ty) in a.iter().zip(&b).zip(self.fields.iter()) {
            let order = match (left, right) {
                (Some(x), Some(y))
                    if matches!(*ty, Oid::INT2 | Oid::INT4 | Oid::INT8) =>
                {
                    integer(x)?.cmp(&integer(y)?)
                }
                (Some(x), Some(y)) if *ty == Oid::NUMERIC => {
                    let number = |bytes: &[u8]| values::Decimal::from_sql_text(bytes)
                        .map_err(|_| Error::InvalidCatalog);
                    number(x)?.compare(&number(y)?)
                }
                // Record output uses lowercase hex with a fixed prefix for
                // bytea, so lexicographic order matches unsigned byte order.
                (Some(x), Some(y)) => x.cmp(y),
                _ => left.is_none().cmp(&right.is_none()),
            };
            if order != Ordering::Equal {
                return Ok(order);
            }
        }
        Ok(Ordering::Equal)
    }
}
