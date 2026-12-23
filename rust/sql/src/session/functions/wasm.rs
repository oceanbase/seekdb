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

#[cfg(feature = "wasm")]
fn failure(reason: impl std::fmt::Display) -> error::Error {
    sql_error::Diagnostic::error(
        sql_error::SqlState::EXTERNAL_ROUTINE_EXCEPTION,
        format!("WASM: {reason}"),
    )
    .into()
}

#[cfg(feature = "wasm")]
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
        #[cfg(not(feature = "wasm"))]
        {
            let _ = (module, export, args, result);
            Err(sql_error::unsupported())
        }
        #[cfg(feature = "wasm")]
        {
            if !matches!(result, Oid::FLOAT8 | Oid::BOOL)
                || args.iter().any(|arg| arg.oid() != Oid::FLOAT8)
            {
                return Err(sql_error::unsupported());
            }
            let bytes = read_module(module)?;
            self.instance
                .wasm
                .bind(&bytes, export, args.len(), result == Oid::BOOL)
                .map_err(failure)?;
            Ok(query::FunctionBody::Wasm {
                library: module.to_owned(),
                digest: wasm_runtime::Runtime::digest(&bytes),
                result,
            })
        }
    }
}

impl Calls<'_> {
    pub(super) fn invoke_wasm(&self, oid: Oid, args: &[ScalarValue]) -> error::Result<ScalarValue> {
        #[cfg(not(feature = "wasm"))]
        {
            let _ = (oid, args);
            Err(sql_error::unsupported())
        }
        #[cfg(feature = "wasm")]
        {
            use std::collections::btree_map::Entry;
            use wasm_runtime::{Output, Runtime};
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
                    entry.insert(
                        self.session
                            .instance
                            .wasm
                            .bind(&bytes, &export, def.args.len(), *result == Oid::BOOL)
                            .map_err(failure)?,
                    )
                }
            };
            match execution
                .invoke(args.iter().map(|v| v.as_float().ok().flatten()))
                .map_err(failure)?
            {
                Output::Double(value) => Ok(ScalarValue::double(value)),
                Output::Boolean(value) => Ok(ScalarValue::boolean(value)),
            }
        }
    }
}
