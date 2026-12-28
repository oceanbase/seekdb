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
use serde::{Serialize, de::DeserializeOwned};
use sql_error::Diagnostic;
use sql_spi::{wire::*, *};
use sql_types::{Oid, SqlType};
use values::ScalarValue;

mod spi;
mod types;
pub mod abi {
    #[cfg(feature = "statement-reuse")]
    wit_bindgen::generate!({world:"reusable-language",path:"../../../rust/sql-spi/wit",pub_export_macro:true});
    #[cfg(not(feature = "statement-reuse"))]
    wit_bindgen::generate!({world:"language",path:"../../../rust/sql-spi/wit",pub_export_macro:true});
}
use abi::{Guest, spi_v3};

pub struct Component<L>(std::marker::PhantomData<L>);
struct Session;

fn reply<T: Serialize>(result: SqlResult<T>) -> Vec<u8> {
    let outcome: Outcome<T> = result.map_err(|e| Box::new(Failure::from_error(e)));
    encode(&outcome).expect("language response")
}
fn exchange<T: DeserializeOwned>(
    request: Request,
    mut callback: impl FnMut(Callback) -> SqlResult<Vec<u8>>,
) -> SqlResult<T> {
    let mut request = request;
    loop {
        match decode::<Packet<T>>(&spi_v3(&encode(&request)?))? {
            Packet::Done(result) => return result.map_err(|e| e.error()),
            Packet::Ask(call) => request = Request::Answer(callback(call)?),
        }
    }
}
fn rpc<T: DeserializeOwned>(request: Request) -> SqlResult<T> {
    exchange(request, |_| Err(sql_error::invalid_row()))
}
// The host terminates the invocation on protocol errors in infallible SPI methods.
fn required<T: DeserializeOwned>(request: Request) -> T {
    rpc(request).expect("invalid SPI response")
}

impl<L: Language + Default + 'static> Guest for Component<L> {
    #[cfg(feature = "statement-reuse")]
    fn statement_reuse() {}

    fn validator(input: Vec<u8>) -> Vec<u8> {
        match decode(&input) {
            Ok(Validate::Context(name, line, label)) => {
                reply(Ok(L::default().context(&name, line, &label)))
            }
            Ok(Validate::ReturnContext(name, source)) => {
                reply(Ok(L::default().return_context(&name, source.as_bytes())))
            }
            Ok(Validate::Argument(name, ty)) => {
                reply::<()>(Err(L::default().unresolved_argument(&name, ty)))
            }
            Ok(Validate::Trigger(source)) => reply(
                L::default()
                    .validate(Validation::Trigger(&source))
                    .map(|_| None::<Projection>),
            ),
            Ok(Validate::Function(routine, span)) => {
                let mut projection = None;
                let result = L::default().validate(Validation::Function {
                    definition: routine.definition(),
                    types: &Session,
                    span,
                    setting: &|name| Session.setting(name),
                    notice: &mut |d| Session.notice(d),
                    projection: &mut projection,
                });
                reply(result.map(|_| projection))
            }
            Err(error) => reply::<()>(Err(error)),
        }
    }
    fn inline_handler(source: Vec<u8>) -> Vec<u8> {
        reply(L::default().inline(&Session, &source))
    }
    fn call_handler(input: Vec<u8>) -> Vec<u8> {
        reply(invoke::<L>(&input))
    }
}

#[derive(Default)]
struct OutputRows(Batch);

impl OutputRows {
    fn send(rows: Batch) -> SqlResult<bool> {
        rpc::<()>(Request::Emit(rows)).map(|_| true)
    }
    fn flush(&mut self) -> SqlResult<()> {
        self.0.flush(Self::send).map(|_| ())
    }
}

impl RowReceiver for OutputRows {
    fn emit(&mut self, row: Row) -> SqlResult<()> {
        self.0.push(&row, Self::send).map(|_| ())
    }
    fn append_plan(&mut self, plan: &dyn Plan) -> SqlResult<usize> {
        let id = plan.remote_handle().ok_or_else(sql_error::invalid_row)?;
        // Previously emitted rows must arrive before the forwarded stream.
        self.flush()?;
        rpc(Request::Forward(id))
    }
}

// A component exports one language. A reusable instance belongs to one
// statement, so its handler can retain immutable compilation results.
fn with_handler<L: Language + Default + 'static, T>(run: impl FnOnce(&dyn Language) -> T) -> T {
    #[cfg(feature = "statement-reuse")]
    {
        thread_local! {
            static INSTANCE: std::cell::OnceCell<Box<dyn Language>> = const { std::cell::OnceCell::new() };
        }
        INSTANCE.with(|slot| run(slot.get_or_init(|| Box::new(L::default())).as_ref()))
    }
    #[cfg(not(feature = "statement-reuse"))]
    run(&L::default())
}

fn invoke<L: Language + Default + 'static>(input: &[u8]) -> SqlResult<Returned> {
    let returned = match decode(input)? {
        Invoke::Function {
            oid,
            signature,
            routine,
            arguments,
            fields,
        } => {
            let mut output = OutputRows::default();
            let set = fields.as_deref().map(|fields| Set {
                fields,
                receiver: &mut output,
            });
            let result = with_handler::<L, _>(|handler| handler.call(
                &Session,
                Invocation::Function(
                    Call {
                        oid,
                        program: None,
                        signature: &signature,
                        definition: routine.definition(),
                        arguments: &arguments,
                        types: &Session,
                    },
                    set,
                ),
            ))?;
            output.flush()?;
            result
        }
        Invoke::Trigger {
            oid,
            function,
            source,
            name,
            schema,
            table,
            table_oid,
            row_type,
            columns,
            operation,
            timing,
            arguments,
            old,
            new,
        } => L::default().call(
            &Session,
            Invocation::Trigger(Trigger {
                oid,
                function: &function,
                source: &source,
                name: &name,
                schema: &schema,
                table: &table,
                table_oid,
                row_type,
                columns: &columns,
                operation: &operation,
                timing,
                arguments: &arguments,
                old,
                new,
                types: &Session,
            }),
        )?,
    };
    Ok(returned)
}

impl Diagnostics for Session {
    fn notice(&self, report: Diagnostic) {
        required::<()>(Request::Notice(Box::new(report)))
    }
    fn diagnostic(&self, e: error::Error) -> SqlResult<Diagnostic> {
        e.downcast()
    }
    fn location(&self, line: usize, statement: &str) {
        required::<()>(Request::Location(line, statement.into()))
    }
    fn context(&self) -> String {
        required(Request::Context)
    }
}
impl Host for Session {
    fn types(&self) -> &dyn Types {
        self
    }
    // The engine yields on a bounded fuel interval even in loops without SPI.
    fn check(&self) -> SqlResult<()> {
        Ok(())
    }
    fn setting(&self, name: &str) -> Option<Setting> {
        required(Request::Setting(name.into()))
    }
    fn nested(&self, body: &mut dyn FnMut() -> SqlResult<()>) -> SqlResult<()> {
        rpc::<()>(Request::Nested)?;
        let result = body();
        rpc::<()>(Request::FinishNested)?;
        result
    }
    fn subtransaction(&self, body: &mut dyn FnMut() -> SqlResult<()>) -> SqlResult<()> {
        let token = rpc(Request::Enter)?;
        let result = body();
        rpc::<()>(Request::Leave(token, result.is_ok()))?;
        result
    }
    fn assign_element(
        &self,
        array: &ScalarValue,
        ty: Oid,
        indices: Row,
        value: ScalarValue,
    ) -> SqlResult<ScalarValue> {
        rpc(Request::AssignElement(array.clone(), ty, indices, value))
    }
    fn assign(&self, a: Oid, b: Oid, v: &ScalarValue) -> SqlResult<Option<ScalarValue>> {
        rpc(Request::Assign(a, b, v.clone()))
    }
    fn check_domain(&self, oid: Oid, v: &ScalarValue) -> SqlResult<()> {
        rpc(Request::CheckDomain(oid, v.clone()))
    }
}
