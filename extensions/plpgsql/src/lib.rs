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

#![cfg(target_arch = "wasm32")]

use error::Result as SqlResult;
use sql_error::{Diagnostic, SqlState};
use sql_spi::*;
use sql_types::{Oid, SqlType};
use values::ScalarValue;

mod limited;
wit_bindgen::generate!({world: "language"});

struct Component;
struct Session {
    parameter: String,
}

fn report((code, message): (String, String)) -> error::Error {
    Diagnostic::error(
        SqlState::from_code(&code).unwrap_or(SqlState::INTERNAL_ERROR),
        message,
    )
    .into()
}

fn encode(error: error::Error) -> (String, String) {
    match Diagnostic::from_error(&error) {
        Some(d) => (d.state.code().into(), d.message.clone()),
        None => ("XX000".into(), error.to_string()),
    }
}

fn integer(value: &ScalarValue) -> SqlResult<Option<i32>> {
    value
        .as_i64()
        .map_err(|_| sql_error::invalid_row())?
        .map(|v| i32::try_from(v).map_err(|_| sql_error::invalid_row()))
        .transpose()
}

impl Guest for Component {
    fn call_handler(
        oid: u32,
        name: String,
        source: Vec<u8>,
        parameter: String,
        value: Option<i32>,
    ) -> std::result::Result<Option<i32>, (String, String)> {
        let host = Session { parameter };
        let call = Call {
            oid: Oid(oid),
            signature: &format!("{name}(integer)"),
            definition: Definition {
                name: &name,
                source: &source,
                names: std::slice::from_ref(&host.parameter),
                args: &[Oid::INT4.sql_type()],
                result: &Oid::INT4.sql_type(),
                returns_set: false,
                outputs: &[],
                bindings: &[],
            },
            arguments: &[value.map_or(ScalarValue::NULL, ScalarValue::integer)],
            types: &host,
        };
        interpreter::Handler
            .call(&host, Invocation::Function(call, None))
            .and_then(|result| match result {
                Returned::Value(value) => integer(&value),
                _ => Err(sql_error::invalid_row()),
            })
            .map_err(encode)
    }
}
export!(Component);

impl Session {
    fn argument(&self, bind: Bind<'_>) -> SqlResult<Option<i32>> {
        let Bind::Named(params) = bind else {
            return Err(sql_error::unsupported());
        };
        let slot = params
            .resolve(&[&self.parameter])
            .ok_or_else(sql_error::unsupported)?;
        let (ty, val) = params.value(slot)?;
        if ty.oid() != Oid::INT4 {
            return Err(sql_error::unsupported());
        }
        integer(&val)
    }
}

struct Expression {
    source: Vec<u8>,
    argument: Option<i32>,
    columns: [Column; 1],
}

impl Statements for Session {
    fn prepare(
        &self,
        source: &[u8],
        bind: Bind<'_>,
        purpose: Purpose,
    ) -> SqlResult<Box<dyn Plan + '_>> {
        if !matches!(purpose, Purpose::Expression) {
            return Err(sql_error::unsupported());
        }
        Ok(Box::new(Expression {
            source: source.into(),
            argument: self.argument(bind)?,
            columns: [(String::new(), Oid::INT4.sql_type())],
        }))
    }

    fn execute(
        &self,
        source: &[u8],
        bind: Bind<'_>,
        demand: Demand,
        names: bool,
    ) -> SqlResult<Executed> {
        if names || !matches!(demand, Demand::Discard) {
            return Err(sql_error::unsupported());
        }
        let (processed, write) = execute(source, self.argument(bind)?).map_err(report)?;
        Ok(Executed {
            kind: if write {
                CommandKind::Write
            } else {
                CommandKind::Query
            },
            columns: vec![],
            row: None,
            arguments: Arguments::default(),
            processed,
        })
    }
}

impl Plan for Expression {
    fn columns(&self) -> &[Column] {
        &self.columns
    }
    fn parameterized(&self) -> bool {
        true
    }
    fn constant(&self) -> bool {
        false
    }
    fn read(&self, demand: Demand) -> SqlResult<Output> {
        let check_many = match demand {
            Demand::CheckMany => true,
            Demand::First => false,
            _ => return Err(sql_error::unsupported()),
        };
        let (processed, value) = read(&self.source, self.argument, check_many).map_err(report)?;
        Ok(Output {
            processed,
            first: (processed != 0)
                .then(|| vec![value.map_or(ScalarValue::NULL, ScalarValue::integer)]),
        })
    }
    fn stream(&self, _: StreamMode, _: &mut dyn FnMut(Row) -> SqlResult<bool>) -> SqlResult<()> {
        Err(sql_error::unsupported())
    }
    fn open(self: Box<Self>, _: &str, _: &[u8], _: Option<bool>, _: bool) -> SqlResult<u64> {
        Err(sql_error::unsupported())
    }
}

impl Host for Session {
    fn types(&self) -> &dyn Types {
        self
    }
    fn check(&self) -> SqlResult<()> {
        Ok(())
    }
    fn setting(&self, _: &str) -> Option<Setting> {
        None
    }
    fn nested(&self, body: &mut dyn FnMut() -> SqlResult<()>) -> SqlResult<()> {
        body()
    }
    fn assign_element(
        &self,
        _: &ScalarValue,
        _: Oid,
        _: Row,
        _: ScalarValue,
    ) -> SqlResult<ScalarValue> {
        Err(sql_error::unsupported())
    }
    fn check_domain(&self, _: Oid, _: &ScalarValue) -> SqlResult<()> {
        Err(sql_error::unsupported())
    }
    fn assign(&self, _: Oid, _: Oid, _: &ScalarValue) -> SqlResult<Option<ScalarValue>> {
        Err(sql_error::unsupported())
    }
    fn subtransaction(&self, body: &mut dyn FnMut() -> SqlResult<()>) -> SqlResult<()> {
        let token = enter();
        let result = body();
        leave(token, result.is_ok());
        result
    }
}

impl Diagnostics for Session {
    fn diagnostic(&self, error: error::Error) -> SqlResult<Diagnostic> {
        error.downcast::<Diagnostic>()
    }
    fn notice(&self, _: Diagnostic) {}
    fn location(&self, _: usize, _: &'static str) {}
    fn context(&self) -> String {
        String::new()
    }
}
