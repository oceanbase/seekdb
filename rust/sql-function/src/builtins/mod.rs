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

pub(crate) mod aggregate;
pub(crate) mod cast;
mod comparison;
pub(crate) mod numeric;
mod postgres;
mod string;
mod system;
pub(crate) use postgres::*;

pub(crate) use cast::convert;
pub(crate) use comparison::*;
pub(crate) use numeric::*;
pub(crate) use string::*;
pub(crate) use system::*;

#[allow(dead_code)] // Referenced by the optional GIS catalog entries.
pub(crate) fn gis(call: &crate::FunctionCall<'_>) -> Result<values::ScalarValue, crate::FunctionError> {
    call.context().control.check()?;
    let value = call.context().services.gis(call.info.description.function_oid, call.arguments())?;
    call.context().control.check()?;
    Ok(value)
}
