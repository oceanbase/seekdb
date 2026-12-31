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

use super::{oid_arg, Calls, Diagnostic, ScalarValue, SqlState};
use catalog::partition::Datum;

impl Calls<'_> {
    pub(super) fn hash_partition(
        &self,
        id: &ScalarValue,
        modulus: &ScalarValue,
        remainder: &ScalarValue,
        keys: &[ScalarValue],
        variadic: bool,
    ) -> error::Result<ScalarValue> {
        if id.is_null() || modulus.is_null() || remainder.is_null() {
            return Ok(ScalarValue::boolean(false));
        }
        let invalid = |msg| Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, msg);
        let integer = |v: &ScalarValue| v.as_i64().ok().flatten().ok_or_else(sql_error::invalid_row);
        let modulus = integer(modulus)?;
        let remainder = integer(remainder)?;
        if modulus <= 0 {
            return Err(invalid("modulus for hash partition must be an integer value greater than zero").into());
        }
        if remainder < 0 {
            return Err(invalid("remainder for hash partition must be an integer value greater than or equal to zero").into());
        }
        if remainder >= modulus {
            return Err(invalid("remainder for hash partition must be less than modulus").into());
        }
        let id = oid_arg(id)?;
        let resolver = self.access.session_resolver()?;
        let (name, map) = resolver.hash_partition(id)?.ok_or_else(|| {
            Diagnostic::error(SqlState::UNDEFINED_TABLE, format!("could not open relation with OID {}", id.0))
        })?;
        let map = map.ok_or_else(|| Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
            format!(r#""{name}" is not a hash partitioned table"#)))?;
        let count = keys.len() / 2;
        if count != map.types().len() {
            return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, format!(
                "number of partitioning columns ({}) does not match number of partition keys provided ({count})",
                map.types().len())).into());
        }
        let mut data = Vec::with_capacity(count);
        for (i, pair) in keys.chunks_exact(2).enumerate() {
            let actual = oid_arg(&pair[0])?;
            let expected = map.types()[i];
            if actual != expected && (variadic || !resolver.binary_coercible(actual, expected)?) {
                let quote = if variadic { "\"" } else { "" };
                let want = resolver.format_type(expected, None)?;
                let got = resolver.format_type(actual, None)?;
                return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE, format!(
                    "column {} of the partition key has type {quote}{want}{quote}, but supplied value is of type {quote}{got}{quote}", i+1)).into());
            }
            data.push(Datum::from_value(&pair[1])?);
        }
        Ok(ScalarValue::boolean(map.hash_matches(&data, modulus as u32, remainder as u32)?))
    }
}
