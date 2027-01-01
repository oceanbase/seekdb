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

//! Session-side adapter for statically linked procedural languages.
mod cursor;
mod host;
mod statement;
mod transaction;
mod trigger;
mod types;

use super::{invocation::InvocationSettings, Notices, Session};
use crate::rows::{DeferredChecks, CommonRows};
use crate::session::{functions, parse, spi, Access, Parameters};
pub(super) use host::setting;
use sql_error::{Diagnostic, SqlState};
use sql_spi::{Call, Definition, Language, Row, Set};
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
    tx: &'tx engine::Transaction,
    routine: Oid,
    records: &'a RefCell<crate::session::record::RoutineRecords>,
    transactions: Option<&'a transaction::Transactions>,
    run: spi::Run<'a>,
    pending: RefCell<Option<&'a mut DeferredChecks>>,
    notices: RefCell<&'a mut Notices>,
    transitions: Vec<CommonRows>,
    caller_snapshot: Option<&'a engine::Snapshot>,
}

struct StackEntry<'a>(&'a Session);
impl Drop for StackEntry<'_> {
    fn drop(&mut self) {
        self.0.routine_stack.borrow_mut().pop();
    }
}

impl Session {
    fn enter_language(&self, language: &'static dyn Language, signature: &str) -> StackEntry<'_> {
        self.routine_stack
            .borrow_mut()
            .push(crate::session::RoutineLocation {
                language,
                signature: signature.to_owned(),
                line: 0,
                label: "statement block",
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
        set: Option<(Set<'_>, &mut Vec<Row>)>,
        pending: Option<&mut crate::rows::DeferredChecks>,
        settings: &functions::AttemptSettings,
    ) -> error::Result<ScalarValue> {
        self.with_block_depth(|| {
            let owner = access.owner.ok_or_else(sql_error::unsupported)?;
            let current = settings.borrow().clone();
            let caller = access.settings.map_or(self.execution_settings(), |(_, settings)| settings);
            let caller = current.as_deref().unwrap_or(caller);
            let path = self.path_for(caller);
            let resolver = access.resolver()?.with_search_path(path);
            let name = resolver.function_scan_name(oid, false)?;
            let block = resolver.block_function(oid)?;
            let frame = if block.definer || !block.config.is_empty() {
                InvocationSettings::function(settings, self.function_parameters(access, &block, caller)?)
            } else {
                InvocationSettings::Shared(settings)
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

            let handler = self.instance.languages.handler(language)?;
            let mut notices = Notices::default();
            let probe = self.cancellation_probe();
            let host = Invocation {
                session: self,
                tx: owner,
                transactions: None,
                routine: oid,
                records: &self.routine_records,
                run: spi::Run {
                    control: self.read_control(&probe, &self.instance.active_workers),
                    settings: frame.changes(),
                },
                pending: RefCell::new(pending),
                notices: RefCell::new(&mut notices),
                transitions: Vec::new(),
                caller_snapshot: (def.volatility != Volatility::Volatile).then_some(&access.snapshot),
            };
            let start = self.notices.borrow().len();
            let _entry = self.enter_language(handler, &signature);
            let result = self.with_routine_role(owner, role, block.definer, || handler.call(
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
            ));
            {
                let routine_settings = frame.changes().borrow();
                let active = routine_settings.as_deref().unwrap_or(caller);
                let mut session_notices = self.notices.borrow_mut();
                let tail: Vec<_> = session_notices
                    .drain(start..)
                    .chain(notices.0.into_iter().map(Into::into))
                    .filter(|notice| Self::notice_enabled(active, notice.severity))
                    .collect();
                session_notices.extend(tail);
            }
            let sql_spi::Returned::Value(value) = result? else {
                return Err(sql_error::invalid_row());
            };
            frame.finish()?;
            Ok(value)
        })
    }

    pub(super) fn run_inline(
        &self,
        tx: &engine::Transaction,
        language: Option<&[u8]>,
        source: &[u8],
        notices: &mut Notices,
        settings: &functions::AttemptSettings,
        pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        self.run_inline_body(tx, (language, source), notices, settings, pending, None)
    }

    fn run_inline_body(
        &self,
        tx: &engine::Transaction,
        (language, source): (Option<&[u8]>, &[u8]),
        notices: &mut Notices,
        settings: &functions::AttemptSettings,
        pending: &mut DeferredChecks,
        transactions: Option<&transaction::Transactions>,
    ) -> error::Result<()> {
        let handler = match language {
            Some(name) => {
                let env = self.environment(tx, settings);
                self.instance
                    .languages
                    .resolve(env.access()?.resolver()?, name)?
            }
            None => self.instance.languages.default_handler()?,
        };
        let probe = self.cancellation_probe();
        let host = Invocation {
            session: self,
            tx,
            routine: Oid::INVALID,
            records: &RefCell::default(),
            transactions,
            run: spi::Run {
                control: self.read_control(&probe, &self.instance.active_workers),
                settings,
            },
            pending: RefCell::new(Some(pending)),
            notices: RefCell::new(notices),
            transitions: Vec::new(),
            caller_snapshot: None,
        };
        let _entry = self.enter_language(handler, "inline_code_block");
        handler.inline(&host, source)
    }
}
