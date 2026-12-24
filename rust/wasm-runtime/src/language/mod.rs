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
//! SQL session. Only explicitly reusable guests may retain a statement-local instance.
mod driver;
mod spi;
use driver::{Access, Driver, State};
use error::Result;
use sql_error::{Diagnostic, SqlState};
use sql_spi::{wire::*, *};
use sql_types::Oid;
use std::{cell::Cell, sync::Arc};
use wasmtime::{
    Engine, Store,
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
    reuse: Option<Arc<()>>,
}

/// A single idle instance, local to one SQL command. Taking it before any
/// guest code runs prevents a nested invocation from borrowing a live Store.
#[derive(Default)]
pub struct InstanceSlot(Cell<Option<Box<Idle>>>);

struct Idle {
    component: Arc<()>,
    function: Oid,
    role: Oid,
    store: Store<State>,
    instance: abi::Language,
}

impl InstanceSlot {
    pub fn clear(&self) {
        self.0.take();
    }
}

#[derive(Clone, Copy)]
struct Scope<'a> {
    slot: &'a InstanceSlot,
    function: Oid,
    role: Oid,
}
enum Entry<'a> {
    Validate,
    Inline,
    Call(Option<Scope<'a>>),
}

impl LanguageComponent {
    pub(super) fn compile(engine: &Engine, bytes: &[u8]) -> anyhow::Result<Self> {
        let component = Component::from_binary(engine, bytes)?;
        // Unknown WASI imports trap on use. Reject a mismatched SPI before registration.
        anyhow::ensure!(
            component
                .component_type()
                .get_import(engine, "spi-v3")
                .is_some(),
            "expected language SPI v3"
        );
        let reusable = component
            .component_type()
            .get_export(engine, "statement-reuse")
            .is_some_and(|export| {
                matches!(export.ty,
                wasmtime::component::types::ComponentItem::ComponentFunc(f)
                    if f.params().len() == 0 && f.results().len() == 0)
            });
        let mut linker = Linker::new(engine);
        abi::Language::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)?;
        linker.define_unknown_imports_as_traps(&component)?;
        let pre = abi::LanguagePre::new(linker.instantiate_pre(&component)?)?;
        Ok(Self {
            engine: engine.clone(),
            pre,
            reuse: reusable.then(|| Arc::new(())),
        })
    }

    pub fn return_context(&self, name: String, source: String) -> Option<String> {
        let input = encode(&Validate::ReturnContext(name, source)).ok()?;
        self.run(Entry::Validate, &input, Access::default())
            .ok()
            .flatten()
    }

    fn run<T: serde::de::DeserializeOwned>(
        &self,
        entry: Entry<'_>,
        input: &[u8],
        mut access: Access<'_>,
    ) -> Result<T> {
        let budget = access.budget.take().unwrap_or_default();
        let reuse = match entry {
            Entry::Call(Some(scope)) => match &self.reuse {
                Some(id) => Some((scope, id)),
                None => {
                    scope.slot.clear();
                    None
                }
            },
            _ => None,
        };
        let idle = reuse.and_then(|(scope, id)| {
            scope.slot.0.take().filter(|old| {
                old.store.data().limits.same_statement(&budget)
                    && Arc::ptr_eq(id, &old.component)
                    && old.function == scope.function
                    && old.role == scope.role
            })
        });
        let (mut store, mut instance) = if let Some(old) = idle {
            let Idle {
                mut store,
                instance,
                ..
            } = *old;
            store.data_mut().limits.resume(budget);
            (store, Some(instance))
        } else {
            let mut store = Store::new(&self.engine, State::new(budget.limits(64 << 20)));
            store.limiter(|s| &mut s.limits);
            (store, None)
        };
        let slot = store.data().slot.clone();
        store.set_epoch_deadline(1);
        store.epoch_deadline_async_yield_and_update(1);
        let task = async {
            let instance = match &mut instance {
                Some(existing) => existing,
                empty => empty.insert(self.pre.instantiate_async(&mut store).await?),
            };
            match entry {
                Entry::Validate => instance.call_validator(&mut store, input).await,
                Entry::Inline => instance.call_inline_handler(&mut store, input).await,
                Entry::Call(_) => instance.call_call_handler(&mut store, input).await,
            }
        };
        let result = {
            let mut task = std::pin::pin!(task);
            Driver::execute(access, slot, task.as_mut())
        };
        if store.data().limits.denied {
            return Err(
                Diagnostic::error(SqlState::OUT_OF_MEMORY, "Wasm memory limit exceeded").into(),
            );
        }
        let bytes = result?;
        let output = decode::<Outcome<T>>(&bytes)?.map_err(|e| e.error())?;
        if let Some((scope, component)) = reuse
            && let Some(instance) = instance
            && matches!(*store.data().slot.lock().unwrap(), driver::Slot::Idle)
            && store.data_mut().limits.park()
        {
            scope.slot.0.set(Some(Box::new(Idle {
                component: component.clone(),
                function: scope.function,
                role: scope.role,
                store,
                instance,
            })));
        }
        Ok(output)
    }
}

impl LanguageComponent {
    pub fn validate(&self, input: Validation<'_>) -> Result<()> {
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
    pub fn inline(&self, budget: crate::CallBudget, host: &dyn Host, source: &[u8]) -> Result<()> {
        self.run(
            Entry::Inline,
            source,
            Access::session(budget, host, host.types()),
        )
    }
    pub fn unresolved_argument(&self, name: &str, ty: Oid) -> error::Error {
        encode(&Validate::Argument(name.into(), ty))
            .and_then(|input| {
                self.run::<Option<Projection>>(Entry::Validate, &input, Access::default())
            })
            .err()
            .unwrap_or_else(sql_error::unsupported)
    }
    pub fn context(&self, signature: &str, line: usize, label: &str) -> String {
        encode(&Validate::Context(signature.into(), line, label.into()))
            .and_then(|input| self.run(Entry::Validate, &input, Access::default()))
            .unwrap_or_else(|_| format!("function {signature} line {line} at {label}"))
    }
    pub fn call(
        &self,
        budget: crate::CallBudget,
        host: &dyn Host,
        input: Invocation<'_, '_>,
        reuse: Option<(&InstanceSlot, Oid)>,
    ) -> Result<Returned> {
        let scope = match (&input, reuse) {
            (Invocation::Function(call, None), Some((slot, role))) => Some(Scope {
                slot,
                function: call.oid,
                role,
            }),
            _ => None,
        };
        let (invoke, access) = match input {
            Invocation::Function(call, set) => {
                let mut access = Access::session(budget, host, call.types);
                let fields = set.map(|set| {
                    access.receiver = Some(set.receiver);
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
                Access::session(budget, host, t.types),
            ),
        };
        self.run(Entry::Call(scope), &encode(&invoke)?, access)
    }
}
