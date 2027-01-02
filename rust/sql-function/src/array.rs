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

//! Shared array storage, construction, subscripting and comparison.

mod constructor;
mod membership;
pub use constructor::{Constructor, PartialArray};
pub use membership::{array_contains, ArrayMembership};

use crate::{builtins::cast::text, FunctionError as Error};
use sql_types::{postgres::Array, Oid, SqlType};
use values::ScalarValue;

/// Store the element in its internal representation, including enum OIDs.
pub fn storage_text(value: &ScalarValue, element: Oid) -> Result<String, Error> {
    value.check_record_output()?;
    values::array::storage_text(value, element).map_err(Error::from)
}

/// Array elements are already in storage format. A stored timestamptz is
/// UTC and must never be interpreted as a local timestamp a second time.
pub fn stored_element(value: &str, element: Oid) -> Result<ScalarValue, Error> {
    if matches!(element, Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ) {
        return values::array::calendar_value(value, element)
            .map(ScalarValue::bigint)
            .ok_or(Error::InvalidText);
    }
    if let Some(number) = values::array::signed_value(value, element) {
        return Ok(number);
    }
    if element == Oid::CHAR {
        return Ok(ScalarValue::binary(
            [sql_types::postgres::parse_char(value.as_bytes())].into(),
        ));
    }
    if element.is_reg_type() {
        return value
            .parse::<u32>()
            .map(|id| ScalarValue::bigint(id.into()))
            .map_err(|_| Error::InvalidText);
    }
    crate::conversion::postgres_input(value.to_owned(), element, -1)
}

/// Bind storage rules once. Enum members are stored as OIDs, records as text.
pub enum ArrayReader {
    Builtin(Oid),
    Enum(SqlType),
    Record,
}

impl ArrayReader {
    pub fn bind(ty: &SqlType) -> Self {
        let base = ty.base_type();
        if let Some(element) = base.enum_element() {
            Self::Enum(element.base_type().clone())
        } else if let Some(storage) = base.domain_array_storage() {
            // Arrays of domains also carry a named element OID.
            Self::Builtin(storage)
        } else if base.record_element().is_some() {
            Self::Record
        } else {
            Self::Builtin(base.oid())
        }
    }

    fn decode(&self, item: Option<String>) -> Result<ScalarValue, Error> {
        let Some(raw) = item else {
            return Ok(ScalarValue::NULL);
        };
        match self {
            Self::Enum(ty) => Ok(ScalarValue::named_enum(
                ty,
                Oid(raw.parse().map_err(|_| Error::InvalidText)?),
            )?),
            Self::Record | Self::Builtin(Oid::TEXT_ARRAY) => Ok(text(raw)),
            Self::Builtin(oid) => {
                stored_element(&raw, oid.array_element().ok_or(Error::InvalidProgram)?)
            }
        }
    }

    /// Quantifiers visit values in storage order irrespective of dimensions.
    /// Decode only the elements visited before a short circuit.
    pub fn elements(
        &self,
        value: &ScalarValue,
    ) -> Result<Option<impl Iterator<Item = Result<ScalarValue, Error>> + '_>, Error> {
        let Some(bytes) = value.as_bytes()? else {
            return Ok(None);
        };
        let array = parse(bytes, Oid::TEXT_ARRAY)?;
        Ok(Some(
            array.elements.into_iter().map(|item| self.decode(item)),
        ))
    }

    pub fn get(&self, value: &ScalarValue, key: &ScalarValue) -> Result<ScalarValue, Error> {
        let Some(bytes) = value.as_bytes()? else {
            return Ok(ScalarValue::NULL);
        };
        let storage = match self {
            Self::Builtin(oid) => *oid,
            Self::Enum(_) | Self::Record => Oid::TEXT_ARRAY,
        };
        let mut array = parse(bytes, storage)?;
        if array.dimensions.len() != 1 {
            return Ok(ScalarValue::NULL);
        }
        let item = key
            .as_i64()?
            .and_then(|index| index.checked_sub(i64::from(array.lower())))
            .and_then(|n| usize::try_from(n).ok())
            .and_then(|i| array.elements.get_mut(i))
            .and_then(Option::take);
        self.decode(item)
    }
}

fn parse(bytes: &[u8], storage: Oid) -> Result<Array, Error> {
    let literal = charset::decode_utf8(bytes).map_err(|_| Error::InvalidText)?;
    Array::parse(literal, storage).ok_or(Error::InvalidText)
}
