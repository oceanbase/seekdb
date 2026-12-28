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

use super::{Calls, Oid, ScalarValue, Session};
use wasm_runtime::{Runtime, Scalar, ScalarType};

fn scalar_type(oid: Oid) -> error::Result<ScalarType> {
    match oid {
        Oid::BOOL => Ok(ScalarType::Bool),
        Oid::INT4 => Ok(ScalarType::S32),
        Oid::INT8 => Ok(ScalarType::S64),
        Oid::FLOAT4 => Ok(ScalarType::F32),
        Oid::FLOAT8 => Ok(ScalarType::F64),
        Oid::TEXT | Oid::VARCHAR => Ok(ScalarType::Text),
        Oid::BYTEA => Ok(ScalarType::Bytes),
        _ => Err(sql_error::unsupported()),
    }
}

fn signature(
    args: &[sql_types::SqlType],
    result: Oid,
) -> error::Result<(Box<[ScalarType]>, ScalarType)> {
    let params = args
        .iter()
        .map(|arg| scalar_type(arg.oid()))
        .collect::<error::Result<_>>()?;
    Ok((params, scalar_type(result)?))
}

// SQL stores booleans and signed integers in the same representation.
// Use the declared parameter type even when the value would fit a narrower type.
fn argument(ty: ScalarType, value: &ScalarValue) -> Option<Scalar<&str, &[u8]>> {
    Some(match ty {
        ScalarType::Bool => Scalar::Bool(match value.as_i64().ok()?? {
            0 => false,
            1 => true,
            _ => return None,
        }),
        ScalarType::S32 => Scalar::S32(value.as_i64().ok()??.try_into().ok()?),
        ScalarType::S64 => Scalar::S64(value.as_i64().ok()??),
        ScalarType::F32 => Scalar::F32(value.as_float().ok()?? as f32),
        ScalarType::F64 => Scalar::F64(value.as_float().ok()??),
        ScalarType::Text => Scalar::Text(super::text_arg(value).ok()?),
        ScalarType::Bytes => Scalar::Bytes(value.as_bytes().ok()??),
    })
}

fn failure(reason: impl std::fmt::Display) -> error::Error {
    sql_error::Diagnostic::error(
        sql_error::SqlState::EXTERNAL_ROUTINE_EXCEPTION,
        format!("WASM: {reason}"),
    )
    .into()
}

fn read_module(path: &str) -> error::Result<Vec<u8>> {
    let name = path.strip_prefix("$libdir/").ok_or_else(|| {
        sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            "expected $libdir/module".to_owned(),
        )
    })?;
    crate::extensions::read_package_file(name, &format!("{name}.wasm"), 8 << 20)
}

impl Session {
    pub(in crate::session) fn bind_wasm(
        &self,
        module: &str,
        export: &str,
        args: &[sql_types::SqlType],
        result: Oid,
    ) -> error::Result<query::FunctionBody> {
        let (params, output) = signature(args, result)?;
        let bytes = read_module(module)?;
        self.instance
            .wasm
            .bind(&bytes, export, params, output)
            .map_err(failure)?;
        Ok(query::FunctionBody::Wasm {
            library: module.to_owned(),
            digest: Runtime::digest(&bytes),
            result,
        })
    }
}

impl Calls<'_> {
    pub(super) fn invoke_wasm(&self, oid: Oid, args: &[ScalarValue]) -> error::Result<ScalarValue> {
        use std::collections::btree_map::Entry;
        if args.iter().any(ScalarValue::is_null) {
            return Ok(ScalarValue::NULL);
        }
        let mut executions = self.wasm.borrow_mut();
        let execution = match executions.entry(oid) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let catalog::BlockFunction {
                    source: export,
                    definition: def,
                    ..
                } = self.access.resolver()?.block_function(oid)?;
                let query::FunctionBody::Wasm {
                    library,
                    digest,
                    result,
                } = &def.body
                else {
                    return Err(sql_error::invalid_row());
                };
                let bytes = read_module(library)?;
                if Runtime::digest(&bytes) != *digest {
                    return Err(failure("component changed since registration"));
                }
                let (params, output) = signature(&def.args, *result)?;
                entry.insert(
                    self.session
                        .instance
                        .wasm
                        .bind(&bytes, &export, params, output)
                        .map_err(failure)?,
                )
            }
        };
        Ok(match execution.invoke(args, argument).map_err(failure)? {
            Scalar::Bool(v) => ScalarValue::boolean(v),
            Scalar::S32(v) => ScalarValue::integer(v),
            Scalar::S64(v) => ScalarValue::bigint(v),
            Scalar::F32(v) => ScalarValue::float(v),
            Scalar::F64(v) => ScalarValue::double(v),
            Scalar::Text(v) => {
                if v.as_bytes().contains(&0) {
                    return Err(failure("text result contains a zero byte"));
                }
                crate::system_view::text(v)
            }
            Scalar::Bytes(v) => ScalarValue::binary(v.into()),
        })
    }
}
