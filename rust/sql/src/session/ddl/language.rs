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

//! Session-side adapter for Wasm procedural languages.
mod cursor;
mod host;
mod statement;
pub(in crate::session) use statement::StatementExpressions;
mod trigger;
mod types;

use super::{Ddl, Notices, Session};
use crate::rows::{DeferredChecks, CommonRows};
use crate::session::{functions, parse, spi, Access, Parameters};
pub(super) use host::setting;
use sql_error::{Diagnostic, SqlState};
use sql_spi::{Call, Definition, Row, Set};
use sql_types::{
    postgres::routines::{RoutineLanguage, Volatility},
    Oid, SqlType,
};
use std::cell::RefCell;
pub(super) use types::Schema;
use values::ScalarValue;

pub(super) fn stack_bounds() -> parser::StackBounds {
    parser::StackBounds::with_remaining(stacker::remaining_stack().unwrap_or(1024 * 1024))
}

struct Invocation<'a, 'tx> {
    session: &'a Session,
    // Only immutable scalar expressions may use the calling statement's
    // services. Regular SPI reads still acquire their own query snapshot.
    expression_access: &'a Access<'a>,
    routine: Option<(Oid, Oid)>,
    point: RefCell<Option<Box<statement::SavedPoint>>>,
    expression_epoch: std::cell::Cell<u64>,
    expression_calls: std::cell::OnceCell<Box<functions::Calls<'a>>>,
    ddl: &'a Ddl<'tx>,
    run: spi::Run<'a>,
    pending: RefCell<Option<&'a mut DeferredChecks>>,
    notices: RefCell<&'a mut Notices>,
    transitions: Vec<CommonRows>,
    caller_snapshot: Option<&'a engine::Snapshot>,
}

impl Invocation<'_, '_> {
    // Reads of local slots need no catalog lock. Operations that can run
    // arbitrary SQL or change visibility invalidate bindings at their boundary.
    fn invalidate_expressions(&self) {
        self.expression_epoch.set(self.expression_epoch.get().wrapping_add(1));
    }

    fn budget(&self) -> wasm_runtime::CallBudget {
        let mut memory = self.session.memory.for_execution(self.run.control).reserve();
        self.session.wasm_budget.call(move |bytes| memory.grow(bytes).is_ok())
    }
}

struct StackEntry<'a>(&'a Session);
impl Drop for StackEntry<'_> {
    fn drop(&mut self) {
        self.0.routine_stack.borrow_mut().pop();
    }
}

impl Session {
    fn enter_language(&self, language: &crate::languages::Handler, signature: &str) -> StackEntry<'_> {
        self.routine_stack
            .borrow_mut()
            .push(crate::session::RoutineLocation {
                language: language.component.clone(),
                signature: signature.to_owned(),
                line: 0,
                label: "statement block".into(),
            });
        StackEntry(self)
    }

    fn with_block_depth<T>(&self, run: impl FnOnce() -> error::Result<T>) -> error::Result<T> {
        Self::with_routine_depth(&self.block_depth, run)
    }

    pub(in crate::session) fn invoke_language(
        &self,
        language: RoutineLanguage,
        access: &Access<'_>,
        oid: Oid,
        polymorphic: sql_types::postgres::polymorphic::PolymorphicTypes,
        args: &[ScalarValue],
        set: Option<Set<'_>>,
        pending: Option<&mut crate::rows::DeferredChecks>,
        settings: &functions::AttemptSettings,
    ) -> error::Result<ScalarValue> {
        self.with_block_depth(|| {
            let owner = access.owner.ok_or_else(sql_error::unsupported)?;
            let current = settings.borrow().clone();
            let caller = access.settings.map_or(self.execution_settings(), |(_, settings)| settings);
            let path = self.path_for(current.as_deref().unwrap_or(caller));
            let resolver = access.resolver()?.with_search_path(path);
            let name = resolver.function_scan_name(oid, false)?;
            let block = resolver.block_function(oid)?;
            let local;
            let parent = settings;
            let scoped = block.definer || !block.config.is_empty();
            let settings = if scoped {
                local = RefCell::new(Some(Box::new(self.invocation_settings(access, &block, current.as_deref().unwrap_or(caller))?)));
                &local
            } else {
                settings
            };
            let catalog::BlockFunction { source, names, definition: mut def, role, .. } = block;
            if def.language != language {
                return Err(catalog::Error::InvalidCatalog.into());
            }
            let signature = resolver.object_name(Oid::REGPROCEDURE, oid)?;
            if polymorphic != Default::default() {
                std::sync::Arc::make_mut(&mut def)
                    .specialize(polymorphic, |oid| resolver.function_type(oid))?;
            }
            let types = &def.args;
            let (outputs, bindings) = match &def.body {
                query::FunctionBody::Block {
                    outputs, bindings, ..
                } if !def.result.is_composite() => (outputs.as_slice(), bindings.as_slice()),
                _ => (&[][..], &[][..]),
            };

            let handler = self.instance.languages.handler(resolver, language)?;
            let notice = |message| self.function_notice(message);
            let ddl = self.ddl_context(owner)?.as_role(role).with_notice(&notice);
            let mut notices = Notices::default();
            let probe = self.cancellation_probe();
            let host = Invocation {
                session: self,
                expression_access: access,
                expression_calls: Default::default(),
                routine: (!scoped && set.is_none() && !def.returns_set &&
                    self.routine_stack.borrow().is_empty()).then_some((oid, role)),
                point: Default::default(),
                expression_epoch: Default::default(),
                ddl: &ddl,
                run: spi::Run {
                    control: self.read_control(&probe),
                    settings,
                },
                pending: RefCell::new(pending),
                notices: RefCell::new(&mut notices),
                transitions: Vec::new(),
                caller_snapshot: (def.volatility != Volatility::Volatile).then_some(&access.snapshot),
            };
            let _entry = self.enter_language(&handler, &signature);
            let reuse = self.wasm_instance.as_ref().and_then(|slot| {
                if scoped || set.is_some() || def.returns_set || self.routine_stack.borrow().len() != 1 {
                    slot.clear();
                    None
                } else {
                    Some((slot, role))
                }
            });
            let result = self.with_execution_role(owner, role, || handler.call(
                host.budget(),
                &host,
                sql_spi::Invocation::Function(
                    Call {
                        oid,
                        signature: &signature,
                        types: &Schema(resolver),
                        arguments: args,
                        definition: Definition {
                            name: &name,
                            source: source.as_bytes(),
                            names: &names,
                            args: types,
                            result: &def.result,
                            returns_set: def.returns_set,
                            outputs,
                            bindings,
                        },
                    },
                    set,
                ),
                reuse,
            ));
            self.notices.borrow_mut().extend(notices.0);
            let result = result?;
            if scoped {
                let mut updated = settings.take().ok_or_else(sql_error::invalid_row)?;
                updated.exit_function();
                parent.replace(Some(updated));
            }
            match result {
                sql_spi::Returned::Value(value) => Ok(value),
                sql_spi::Returned::Trigger(_) => Err(sql_error::invalid_row()),
            }
        })
    }

    pub(super) fn run_inline(
        &self,
        ddl: &Ddl<'_>,
        language: Option<&[u8]>,
        source: &[u8],
        notices: &mut Notices,
        settings: &functions::AttemptSettings,
        pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        let env = self.environment(ddl.storage().transaction(), settings);
        let access = env.access()?;
        let handler = self.instance.languages.resolve(access.resolver()?, language.unwrap_or(crate::languages::DEFAULT_LANGUAGE.as_bytes()))?;
        ddl.require_language(handler.oid)?;
        let probe = self.cancellation_probe();
        let host = Invocation {
            session: self,
            expression_access: &access,
            expression_calls: Default::default(),
            routine: None,
            point: Default::default(),
            expression_epoch: Default::default(),
            ddl,
            run: spi::Run {
                control: self.read_control(&probe),
                settings,
            },
            pending: RefCell::new(Some(pending)),
            notices: RefCell::new(notices),
            transitions: Vec::new(),
            caller_snapshot: None,
        };
        let _entry = self.enter_language(&handler, "inline_code_block");
        if let Some(slot) = &self.wasm_instance { slot.clear(); }
        handler.inline(host.budget(), &host, source)
    }
}
