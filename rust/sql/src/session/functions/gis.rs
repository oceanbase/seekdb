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

//! The first bundled GIS package uses SRID 0 and ISO WKB in bytea.
use super::{FunctionError, Oid, RefCell, ScalarValue};
use gis_runtime::{Constructor, Execution, Geometry};
use sql_types::postgres::builtins::procedure;

fn execution_error(error: gis_runtime::Error) -> FunctionError {
    use gis_runtime::{CallError, Trap};
    if matches!(error.downcast_ref::<Trap>(), Some(Trap::OutOfFuel))
        || matches!(
            error.downcast_ref::<CallError>(),
            Some(CallError::BatchTooLarge)
        )
    {
        FunctionError::ProgramLimit
    } else if matches!(
        error.downcast_ref::<CallError>(),
        Some(CallError::InvalidArguments)
    ) {
        FunctionError::InvalidText
    } else {
        FunctionError::InvalidProgram
    }
}

fn geometry(srid: &ScalarValue, value: &ScalarValue) -> Result<Geometry, FunctionError> {
    let wkb = value.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
    if !matches!(wkb.len(), 21 | 29 | 93) {
        return Err(FunctionError::InvalidText);
    }
    let srid = srid
        .as_i64()?
        .and_then(|n| u32::try_from(n).ok())
        .ok_or(FunctionError::InvalidText)?;
    Ok(Geometry {
        srid,
        wkb: wkb.to_vec(),
    })
}

pub(super) fn invoke(
    slot: &RefCell<Option<Execution>>,
    oid: Oid,
    args: &[ScalarValue],
) -> Result<ScalarValue, FunctionError> {
    let mut execution = slot
        .try_borrow_mut()
        .map_err(|_| FunctionError::InvalidProgram)?;
    if execution.is_none() {
        *execution = Some(
            gis_runtime::bundled()
                .and_then(|module| module.start())
                .map_err(|_| FunctionError::InvalidProgram)?,
        );
    }
    let guest = execution.as_mut().ok_or(FunctionError::InvalidProgram)?;
    let result = evaluate(guest, oid, args);
    if result.is_err() {
        *execution = None;
    }
    result
}

fn evaluate(
    guest: &mut Execution,
    oid: Oid,
    args: &[ScalarValue],
) -> Result<ScalarValue, FunctionError> {
    let constructor = match oid {
        procedure::ST_POINT => Constructor::Point,
        procedure::ST_MAKEPOINT => Constructor::MakePoint,
        procedure::ST_MAKEPOINT_Z => Constructor::MakePointZ,
        procedure::ST_MAKEENVELOPE => Constructor::Envelope,
        procedure::ST_INTERSECTS => {
            let [a_srid, a, b_srid, b] = args else {
                return Err(FunctionError::InvalidProgram);
            };
            let hit = guest
                .intersects(&geometry(a_srid, a)?, &geometry(b_srid, b)?)
                .map_err(execution_error)?;
            return Ok(ScalarValue::boolean(hit));
        }
        _ => return Err(FunctionError::InvalidProgram),
    };
    let values = args
        .iter()
        .map(ScalarValue::as_float)
        .collect::<Result<Vec<_>, _>>()?;
    let columns: Vec<_> = values.chunks(1).collect();
    let mut out = guest
        .construct(constructor, &columns)
        .map_err(execution_error)?;
    let geometry = out.pop().flatten().ok_or(FunctionError::InvalidProgram)?;
    Ok(ScalarValue::binary(geometry.wkb.into()))
}
