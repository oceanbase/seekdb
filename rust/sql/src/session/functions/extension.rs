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

fn failure(reason: impl std::fmt::Display) -> error::Error {
    sql_error::Diagnostic::error(
        sql_error::SqlState::EXTERNAL_ROUTINE_EXCEPTION,
        format!("EXTENSION: {reason}"),
    )
    .into()
}

fn read_module(path: &str) -> error::Result<native_runtime::Image> {
    let name = path.strip_prefix("$libdir/").ok_or_else(|| {
        sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            "expected $libdir/module".to_owned(),
        )
    })?;
    crate::extensions::read_package_file(name, &format!("lib{name}.so"), 32 << 20)
        .map(native_runtime::Image::new)
}

impl Session {
    pub(in crate::session) fn bind_extension(
        &self,
        module: &str,
        export: &str,
        args: &[sql_types::SqlType],
        result: Oid,
    ) -> error::Result<query::FunctionBody> {
        if !(1..=native_runtime::MAX_ARGS).contains(&args.len())
            || !matches!(result, Oid::FLOAT8 | Oid::BOOL)
            || args.iter().any(|arg| arg.oid() != Oid::FLOAT8)
        {
            return Err(sql_error::unsupported());
        }
        let image = read_module(module)?;
        bind(&image, export, args.len(), result)?;
        Ok(query::FunctionBody::Extension {
            library: module.to_owned(),
            abi: native_runtime::ABI_MAJOR,
            digest: image.digest(),
            result,
        })
    }
}

fn bind(
    image: &native_runtime::Image,
    export: &str,
    arity: usize,
    result: Oid,
) -> error::Result<native_runtime::Function> {
    // SAFETY: only the administrator-controlled plugin directory supplies
    // code, including on recovery. SQL never specifies a filesystem path.
    unsafe { image.bind(export, arity, result == Oid::BOOL) }.map_err(failure)
}

impl Calls<'_> {
    fn extension_function(&self, oid: Oid) -> error::Result<native_runtime::Function> {
        if let Some(f) = self.extension.borrow().get(&oid) {
            return Ok(*f);
        }
        let catalog::BlockFunction {
            source, definition, ..
        } = self.access.resolver()?.block_function(oid)?;
        let query::FunctionBody::Extension {
            library,
            digest,
            abi,
            result,
        } = &definition.body
        else {
            return Err(sql_error::invalid_row());
        };
        if *abi != native_runtime::ABI_MAJOR {
            return Err(failure("unsupported registered ABI"));
        }
        let image = read_module(library)?;
        if image.digest() != *digest {
            return Err(failure("library changed since registration"));
        }
        let f = bind(&image, &source, definition.args.len(), *result)?;
        self.extension.borrow_mut().insert(oid, f);
        Ok(f)
    }

    pub(super) fn invoke_extension(
        &self,
        oid: Oid,
        args: &[ScalarValue],
    ) -> error::Result<ScalarValue> {
        if args.iter().any(ScalarValue::is_null) {
            return Ok(ScalarValue::NULL);
        }
        let mut values = [0.; native_runtime::MAX_ARGS];
        let mut columns: [&[f64]; native_runtime::MAX_ARGS] = [&[]; native_runtime::MAX_ARGS];
        if args.len() > columns.len() {
            return Err(sql_error::invalid_row());
        }
        for ((arg, slot), col) in args.iter().zip(&mut values).zip(&mut columns) {
            *slot = arg
                .as_float()
                .map_err(|_| sql_error::invalid_row())?
                .ok_or_else(sql_error::invalid_row)?;
            *col = std::slice::from_ref(slot);
        }
        let mut out = [ScalarValue::NULL];
        self.invoke_batch(oid, &columns[..args.len()], &[0], &mut out)?;
        Ok(out[0].clone())
    }

    pub(super) fn invoke_batch(
        &self,
        oid: Oid,
        columns: &[&[f64]],
        positions: &[usize],
        out: &mut [ScalarValue],
    ) -> error::Result<()> {
        use native_runtime::Output;
        let f = self.extension_function(oid)?;
        let report = |e: native_runtime::Failure| match e.row.and_then(|i| positions.get(i)) {
            Some(row) => failure(format!("batch row {}: {}", row + 1, e.message)),
            None => failure(e.message),
        };
        let n = positions.len();
        if f.boolean() {
            let mut values = vec![0; n];
            f.invoke(columns, Output::Boolean(&mut values))
                .map_err(report)?;
            for (&pos, v) in positions.iter().zip(values) {
                *out.get_mut(pos).ok_or_else(sql_error::invalid_row)? =
                    ScalarValue::boolean(v != 0);
            }
        } else {
            let mut values = vec![0.; n];
            f.invoke(columns, Output::Double(&mut values))
                .map_err(report)?;
            for (&pos, v) in positions.iter().zip(values) {
                *out.get_mut(pos).ok_or_else(sql_error::invalid_row)? = ScalarValue::double(v);
            }
        }
        Ok(())
    }
}
