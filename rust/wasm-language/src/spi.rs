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

//! Bind the single named int4 argument through the ordinary SQL binder.
use super::{Failure, Request, Response};
use sql_spi::{Bind, CommandKind, Demand, Host, Parameters, Purpose};
use sql_types::{Oid, SqlType, query::NameConflict};
use values::ScalarValue;

struct Argument<'a> {
    name: &'a str,
    value: Option<i32>,
}

impl Parameters for Argument<'_> {
    fn conflict(&self) -> NameConflict<'static> {
        NameConflict::Error("It could refer to either a PL/pgSQL variable or a table column.")
    }
    fn record_fields(&self, _: &str) -> Option<Vec<String>> {
        None
    }
    fn resolve(&mut self, path: &[&str]) -> Option<usize> {
        (path == [self.name] || path == ["$1"]).then_some(0)
    }
    fn value(&self, id: usize) -> error::Result<(SqlType, ScalarValue)> {
        if id != 0 {
            return Err(sql_error::invalid_row());
        }
        Ok((
            Oid::INT4.sql_type(),
            self.value.map_or(ScalarValue::NULL, ScalarValue::integer),
        ))
    }
    fn name(&self, id: usize) -> error::Result<(usize, String)> {
        Ok((id, self.name.into()))
    }
    fn current_of(&self, _: &str) -> error::Result<Option<String>> {
        Ok(None)
    }
}

pub(super) fn integer(value: &ScalarValue) -> error::Result<Option<i32>> {
    value
        .as_i64()
        .map_err(|_| sql_error::invalid_row())?
        .map(|v| i32::try_from(v).map_err(|_| sql_error::invalid_row()))
        .transpose()
}

fn read(
    host: &dyn Host,
    sql: &[u8],
    arg: &mut Argument<'_>,
    many: bool,
) -> error::Result<(u64, Option<i32>)> {
    let plan = host.prepare(sql, Bind::Named(arg), Purpose::Expression)?;
    if !matches!(plan.columns(), [(_, ty)] if ty.oid() == Oid::INT4) {
        return Err(sql_error::unsupported());
    }
    let out = plan.read(if many {
        Demand::CheckMany
    } else {
        Demand::First
    })?;
    let value = match out.first.as_deref() {
        Some([v]) => integer(v)?,
        None if out.processed == 0 => None,
        _ => return Err(sql_error::invalid_row()),
    };
    Ok((out.processed, value))
}

fn deliver<T>(host: &dyn Host, result: error::Result<T>) -> error::Result<Result<T, Failure>> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(error) => {
            let d = host.diagnostic(error)?;
            use sql_error::SqlState;
            if matches!(
                d.state,
                SqlState::QUERY_CANCELED
                    | SqlState::EXTERNAL_ROUTINE_EXCEPTION
                    | SqlState::INTERNAL_ERROR
                    | SqlState::OUT_OF_MEMORY
                    | SqlState::PROGRAM_LIMIT_EXCEEDED
                    | SqlState::STATEMENT_TOO_COMPLEX
            ) {
                return Err(d.into());
            }
            Ok(Err((d.state.code().into(), d.message)))
        }
    }
}

pub(super) fn execute(host: &dyn Host, name: &str, request: Request) -> error::Result<Response> {
    match request {
        Request::Execute(sql, value) => {
            let mut arg = Argument { name, value };
            let result = host
                .execute(&sql, Bind::Named(&mut arg), Demand::Discard, false)
                .map(|out| (out.processed, out.kind == CommandKind::Write));
            Ok(Response::Executed(deliver(host, result)?))
        }
        Request::Read(sql, value, many) => {
            let result = read(host, &sql, &mut Argument { name, value }, many);
            Ok(Response::Read(deliver(host, result)?))
        }
        _ => Err(sql_error::invalid_row()),
    }
}
