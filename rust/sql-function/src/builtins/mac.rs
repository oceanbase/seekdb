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

use crate::{FunctionCall, FunctionError};
use sql_types::postgres::builtins::procedure::*;
use values::ScalarValue;

pub(crate) fn mac_operation(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let bytes = |i| call.value(i)?.as_bytes()?.ok_or(FunctionError::TypeMismatch);
    let mut address = bytes(0)?.to_vec();
    let oid = call.info.description.function_oid;
    match oid {
        MACADDR_CMP | MACADDR8_CMP => {
            return Ok(ScalarValue::bigint(address.as_slice().cmp(bytes(1)?) as i64));
        }
        MACADDR_TRUNC | MACADDR8_TRUNC => address[3..].fill(0),
        MACADDR8_SET7BIT => address[0] |= 2,
        MACADDR_NOT | MACADDR8_NOT => address.iter_mut().for_each(|v| *v = !*v),
        MACADDR_AND | MACADDR8_AND | MACADDR_OR | MACADDR8_OR => {
            for (a, b) in address.iter_mut().zip(bytes(1)?) {
                if matches!(oid, MACADDR_AND | MACADDR8_AND) {
                    *a &= b;
                } else {
                    *a |= b;
                }
            }
        }
        _ => return Err(FunctionError::InvalidProgram),
    }
    Ok(ScalarValue::binary(address.into()))
}
