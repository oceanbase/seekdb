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

use wasm_runtime::scalar::failure;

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
    fn wasm_check(&self) -> impl Fn() -> error::Result<()> + Send + Sync + use<> {
        let probe = self.cancellation_probe();
        let deadlines = self.read_deadlines();
        move || Ok(deadlines.with_cancellation_probe(&probe).check()?)
    }

    pub(in crate::session) fn bind_wasm(
        &self,
        module: &str,
        export: &str,
        args: &[sql_types::SqlType],
        result: Oid,
    ) -> error::Result<query::FunctionBody> {
        if !matches!(result, Oid::FLOAT8 | Oid::BOOL)
            || args.iter().any(|arg| arg.oid() != Oid::FLOAT8)
        {
            return Err(sql_error::unsupported());
        }
        let bytes = read_module(module)?;
        self.instance.wasm.bind(
            Default::default(),
            module.trim_start_matches("$libdir/"),
            &bytes,
            export,
            args.len(),
            result == Oid::BOOL,
            self.wasm_check(),
        )?;
        Ok(query::FunctionBody::Wasm {
            library: module.to_owned(),
            digest: wasm_runtime::Runtime::digest(&bytes),
            result,
        })
    }
}

impl Calls<'_> {
    pub(super) fn invoke_wasm(&self, oid: Oid, args: &[ScalarValue]) -> error::Result<ScalarValue> {
        use std::collections::btree_map::Entry;
        use wasm_runtime::{Output, Runtime};
        if args.iter().any(ScalarValue::is_null) {
            return Ok(ScalarValue::NULL);
        }
        if let Some(slot) = &self.session.wasm_instance { slot.clear(); }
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
                let mut memory = self.session.memory.reserve();
                let budget = self
                    .session
                    .wasm_budget
                    .call(move |bytes| memory.grow(bytes).is_ok());
                entry.insert(self.session.instance.wasm.bind(
                    budget,
                    library.trim_start_matches("$libdir/"),
                    &bytes,
                    &export,
                    def.args.len(),
                    *result == Oid::BOOL,
                    self.session.wasm_check(),
                )?)
            }
        };
        match execution.invoke(args.iter().map(|v| v.as_float().ok().flatten()))? {
            Output::Double(value) => Ok(ScalarValue::double(value)),
            Output::Boolean(value) => Ok(ScalarValue::boolean(value)),
        }
    }
}
