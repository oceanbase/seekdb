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

//! Host adapter for installed language components. Calls borrow the current
//! SQL session. The compiled component alone is shared across invocations.
mod driver;
mod spi;
use driver::{Access, Driver, State};
use error::Result;
use sql_error::{Diagnostic, SqlState};
use sql_spi::{wire::*, *};
use sql_types::Oid;
use wasmtime::{
    Config, Engine, Store, StoreLimitsBuilder,
    component::{Component, HasSelf, Linker},
};

mod abi {
    wasmtime::component::bindgen!({
        path: "../sql-spi/wit",
        world: "language",
        imports: {default: async | trappable},
        exports: {default: async},
    });
}

fn failure(reason: impl std::fmt::Display) -> error::Error {
    Diagnostic::error(
        SqlState::EXTERNAL_ROUTINE_EXCEPTION,
        format!("Wasm language: {reason}"),
    )
    .into()
}

pub struct LanguageComponent {
    engine: Engine,
    pre: abi::LanguagePre<State>,
}
enum Entry {
    Validate,
    Inline,
    Call,
}

impl LanguageComponent {
    pub fn compile(bytes: &[u8]) -> wasmtime::Result<Self> {
        let mut config = Config::new();
        config
            .async_support(true)
            .wasm_component_model(true)
            .consume_fuel(true);
        if cfg!(debug_assertions) {
            config.cranelift_opt_level(wasmtime::OptLevel::None);
        }
        let engine = Engine::new(&config)?;
        let component = Component::from_binary(&engine, bytes)?;
        let mut linker = Linker::new(&engine);
        abi::Language::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)?;
        linker.define_unknown_imports_as_traps(&component)?;
        let pre = abi::LanguagePre::new(linker.instantiate_pre(&component)?)?;
        Ok(Self { engine, pre })
    }

    pub fn return_context(&self, name: String, source: String) -> Option<String> {
        let input = encode(&Validate::ReturnContext(name, source)).ok()?;
        self.run(Entry::Validate, &input, Access::default())
            .ok()
            .flatten()
    }

    fn run<T: serde::de::DeserializeOwned>(
        &self,
        entry: Entry,
        input: &[u8],
        access: Access<'_>,
    ) -> Result<T> {
        let state = State::new(
            StoreLimitsBuilder::new()
                .memory_size(64 << 20)
                .memories(1)
                .instances(16)
                .tables(4)
                .table_elements(16384)
                .build(),
        );
        let slot = state.slot.clone();
        let mut store = Store::new(&self.engine, state);
        store.limiter(|s| &mut s.limits);
        store
            .set_fuel(if access.emit.is_some() {
                20_000_000_000
            } else {
                500_000_000
            })
            .map_err(failure)?;
        store
            .fuel_async_yield_interval(Some(100_000))
            .map_err(failure)?;
        let task = async {
            let instance = self.pre.instantiate_async(&mut store).await?;
            match entry {
                Entry::Validate => instance.call_validator(&mut store, input).await,
                Entry::Inline => instance.call_inline_handler(&mut store, input).await,
                Entry::Call => instance.call_call_handler(&mut store, input).await,
            }
        };
        let bytes = Driver::execute(access, slot, std::pin::pin!(task))?;
        decode::<Outcome<T>>(&bytes)?.map_err(|e| e.error())
    }
}

impl Language for LanguageComponent {
    fn validate(&self, input: Validation<'_>) -> Result<()> {
        match input {
            Validation::Trigger(source) => {
                self.run::<Option<Projection>>(
                    Entry::Validate,
                    &encode(&Validate::Trigger(source.into()))?,
                    Access::default(),
                )?;
            }
            Validation::Function {
                types,
                definition,
                span,
                setting,
                notice,
                projection,
            } => {
                let access = Access {
                    catalog: Some(types),
                    setting: Some(setting),
                    notice: Some(notice),
                    ..Default::default()
                };
                *projection = self.run(
                    Entry::Validate,
                    &encode(&Validate::Function(definition.into(), span))?,
                    access,
                )?;
            }
        }
        Ok(())
    }
    fn inline(&self, host: &dyn Host, source: &[u8]) -> Result<()> {
        self.run(Entry::Inline, source, Access::session(host, host.types()))
    }
    fn unresolved_argument(&self, name: &str, ty: Oid) -> error::Error {
        encode(&Validate::Argument(name.into(), ty))
            .and_then(|input| {
                self.run::<Option<Projection>>(Entry::Validate, &input, Access::default())
            })
            .err()
            .unwrap_or_else(sql_error::unsupported)
    }
    fn context(&self, signature: &str, line: usize, label: &str) -> String {
        encode(&Validate::Context(signature.into(), line, label.into()))
            .and_then(|input| self.run(Entry::Validate, &input, Access::default()))
            .unwrap_or_else(|_| format!("function {signature} line {line} at {label}"))
    }
    fn call(&self, host: &dyn Host, input: Invocation<'_, '_>) -> Result<Returned> {
        let (invoke, access) = match input {
            Invocation::Function(call, set) => {
                let mut access = Access::session(host, call.types);
                let fields = set.map(|set| {
                    access.emit = Some(set.emit);
                    set.fields.into()
                });
                (
                    Invoke::Function {
                        oid: call.oid,
                        signature: call.signature.into(),
                        routine: call.definition.into(),
                        arguments: call.arguments.into(),
                        fields,
                    },
                    access,
                )
            }
            Invocation::Trigger(t) => (
                Invoke::Trigger {
                    oid: t.oid,
                    function: t.function.into(),
                    source: t.source.into(),
                    name: t.name.into(),
                    schema: t.schema.into(),
                    table: t.table.into(),
                    table_oid: t.table_oid,
                    row_type: t.row_type,
                    columns: t.columns.into(),
                    operation: t.operation.into(),
                    timing: t.timing,
                    arguments: t.arguments.into(),
                    old: t.old,
                    new: t.new,
                },
                Access::session(host, t.types),
            ),
        };
        self.run(Entry::Call, &encode(&invoke)?, access)
    }
}
