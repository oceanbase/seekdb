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
mod stack;
mod statement;
pub(in crate::session) use stack::RoutineStack;
pub(in crate::session) use statement::ScalarPlans;
mod transaction;
mod trigger;
mod types;

use super::{invocation::InvocationSettings, Notices, Session};
use crate::rows::{DeferredChecks, CommonRows};
use crate::session::{functions, parse, plans, spi, Access, Parameters};
pub(super) use host::setting;
use sql_error::{Diagnostic, SqlState};
use sql_spi::{Call, Definition, Language, Row, Set};
use sql_types::{
    postgres::routines::{RoutineLanguage, Volatility},
    Oid, SqlType,
};
use std::cell::{OnceCell, RefCell};
use std::sync::Arc;
pub(super) use types::Schema;
use values::ScalarValue;

pub(super) fn stack_bounds() -> parser::StackBounds {
    parser::StackBounds::with_remaining(stacker::remaining_stack().unwrap_or(1024 * 1024))
}

/// Statement-local function entry, like the resolved call information at
/// a SQL call site. No frame, arguments, access, or transaction are retained.
struct Routine {
    program: Option<plans::ProgramSlot>,
    types: types::TypeNames,
    name: String,
    signature: Arc<str>,
    block: catalog::BlockFunction,
    handler: &'static dyn Language,
}

// block_function checked EXECUTE with exactly this role, catalog and
// settings image. Never retain a resolver or a caller's Access.
struct Entry {
    next: OnceCell<Box<Entry>>,
    oid: Oid,
    generation: u64,
    settings: variables::PlanSettings,
    routine: Routine,
}

const MAX_DEFINITION_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(in crate::session) struct StatementRoutines {
    // Stable addresses let a nested call publish its own entry while
    // borrowing an earlier one. The byte limit also bounds chain depth.
    definitions: OnceCell<Box<Entry>>,
    interrupt_poll: physical_expr::InterruptPoll,
    frontend_probe: OnceCell<Box<dyn Fn(std::time::Instant) -> bool + Send + Sync>>,
}

impl Routine {
    fn scoped(&self) -> bool {
        self.block.definer || !self.block.config.is_empty()
    }

    fn reusable_by(&self, caller: &variables::SessionSettings) -> bool {
        !self.scoped() && !self.block.definition.returns_set
            && self.block.role == Oid(caller.current_role())
    }
}

impl StatementRoutines {
    #[inline]
    fn probe(&self, session: &Session) -> &(dyn Fn(std::time::Instant) -> bool + Sync) {
        self.frontend_probe.get_or_init(|| Box::new(session.cancellation_probe())).as_ref()
    }

    #[inline]
    fn lookup(
        &self, oid: Oid, language: RoutineLanguage, generation: u64,
        caller: &variables::SessionSettings,
    ) -> Option<&Routine> {
        std::iter::successors(self.definitions.get(), |entry| entry.next.get()).find(|entry| {
            entry.oid == oid && entry.generation == generation
                && entry.routine.block.definition.language == language
                && entry.routine.block.role == Oid(caller.current_role())
                && entry.settings.matches(caller)
        }).map(|entry| &entry.routine)
    }

    fn vacant(
        &self,
        routine: &Routine,
    ) -> Option<&OnceCell<Box<Entry>>> {
        let mut bytes = size_of::<Entry>() + routine.block.source.len();
        let mut slot = &self.definitions;
        while let Some(entry) = slot.get() {
            bytes += size_of::<Entry>() + entry.routine.block.source.len();
            slot = &entry.next;
        }
        (bytes <= MAX_DEFINITION_BYTES).then_some(slot)
    }
}

// Borrowed for one invocation. Never store a resolver, execution services,
// caller settings or a transaction in a statement routine.
struct CallSite<'a> {
    oid: Oid,
    access: &'a Access<'a>,
    owner: &'a engine::Transaction,
    active: &'a variables::SessionSettings,
    settings: &'a functions::AttemptSettings,
    reusable: bool,
    services: Option<&'a functions::Calls<'a>>,
}

struct Invocation<'a, 'tx> {
    session: &'a Session,
    // Only immutable scalar expressions may use the calling statement's
    // services. Regular SPI reads still acquire their own query snapshot.
    expression_services: statement::ExpressionServices<'a>,
    cache_identity: Option<(Oid, Oid)>,
    saved_reads: RefCell<std::collections::BTreeMap<usize, Arc<statement::SavedRead>>>,
    expression_epoch: std::cell::Cell<u64>,
    casts: statement::BoundCasts,
    interrupt_poll: &'a physical_expr::InterruptPoll,
    expression_context: OnceCell<physical_expr::EvalContext<'a>>,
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

impl Invocation<'_, '_> {
    // Reads of local slots need no catalog lock. Operations that can run
    // arbitrary SQL or change visibility invalidate bindings at their boundary.
    fn invalidate_expressions(&self) {
        self.expression_epoch.set(self.expression_epoch.get().wrapping_add(1));
        self.casts.clear();
    }

}

impl Session {
    fn with_block_depth<T>(&self, run: impl FnOnce() -> error::Result<T>) -> error::Result<T> {
        Self::with_routine_depth(&self.block_depth, run)
    }

    pub(in crate::session) fn invoke_language(
        &self,
        language: RoutineLanguage,
        caller: functions::RoutineCaller<'_>,
        oid: Oid,
        polymorphic: sql_types::postgres::polymorphic::PolymorphicTypes,
        args: &[ScalarValue],
        set: Option<(Set<'_>, &mut Vec<Row>)>,
        pending: Option<&mut crate::rows::DeferredChecks>,
    ) -> error::Result<ScalarValue> {
        let (access, settings, caller_services) = caller.parts();
        self.with_block_depth(|| {
            let owner = access.owner.ok_or_else(sql_error::unsupported)?;
            let current = settings.borrow().clone();
            let caller = access.settings.map_or_else(|| self.execution_settings(), |(_, settings)| settings);
            let active = current.as_deref().unwrap_or(caller);
            // An inner call must also have explicit settings and the same
            // execution identity as the session.
            let top_level = self.routine_stack.is_empty();
            let routines = self.statement.as_ref().map(|s| &s.routines);
            let cache = routines.filter(|_| {
                set.is_none() && current.is_none() && polymorphic == Default::default()
                    && self.worker.is_none()
                    && (top_level || (access.settings.is_some()
                        && caller.current_role() == self.execution_settings().current_role()))
            });
            let bound = cache.and_then(|c| Some((c, access.snapshot.catalog_generation()?)));
            let cached = bound.and_then(|(entries, generation)| {
                entries.lookup(oid, language, generation, caller)
            });
            let local;
            let (routine, reusable) = if let Some(routine) = cached {
                (routine, true)
            } else {
                let resolver = access.resolver_for(self.path_for(active))?;
                let name = resolver.function_scan_name(oid, false)?;
                let mut block = resolver.block_function(oid)?;
                if block.definition.language != language {
                    return Err(catalog::Error::InvalidCatalog.into());
                }
                let signature = resolver.object_name(Oid::REGPROCEDURE, oid)?.into();
                if polymorphic != Default::default() {
                    Arc::make_mut(&mut block.definition)
                        .specialize(polymorphic, |oid| resolver.function_type(oid))?;
                }
                let handler = self.instance.languages.handler(language)?;
                let mut routine = Routine {
                    name, block, signature, handler,
                    program: None, types: Default::default(),
                };
                // Capacity limits retention, not use of the caller's SQL services.
                let reusable = cache.is_some() && routine.reusable_by(caller);
                let vacant = bound.filter(|_| reusable).and_then(|(entries, generation)| {
                    entries.vacant(&routine).map(|slot| (slot, generation))
                });
                if let Some((slot, generation)) = vacant {
                    // Only a statement entry can prove on the next lookup
                    // that the definition and its resolution scope still match.
                    routine.program = Some(plans::ProgramSlot::default());
                    let entry = slot.get_or_init(|| Box::new(Entry {
                        next: OnceCell::new(), oid, generation, settings: caller.plan_settings(), routine,
                    }));
                    (&entry.routine, true)
                } else {
                    local = routine;
                    (&local, reusable)
                }
            };
            let services = caller_services.filter(|_| reusable);
            let site = CallSite { oid, access, owner, active, settings, reusable, services };
            self.run_handler(routine, site, args, set, pending)
        })
    }

    fn run_handler(
        &self,
        routine: &Routine,
        site: CallSite<'_>,
        args: &[ScalarValue],
        set: Option<(Set<'_>, &mut Vec<Row>)>,
        pending: Option<&mut DeferredChecks>,
    ) -> error::Result<ScalarValue> {
        let CallSite { oid, access, owner, active, settings, reusable, services } = site;
        let Routine { name, signature, block, handler, .. } = routine;
        let routines = self.statement.as_ref().map(|s| &s.routines);
        let invocation;
        let (schemas, user);
        let scoped = routine.scoped();
        let (settings, schema) = if scoped {
            // Resolve declarations in the function's entry environment.
            // SPI can change the active settings while the handler runs.
            let initial = self.function_parameters(access, block, active)?;
            schemas = initial.search_path().to_vec();
            user = initial.current_user().to_owned();
            let path = self.path_for_user(&schemas, &user);
            let schema = Schema::new(access.resolver_for(path)?);
            invocation = InvocationSettings::function(settings, initial);
            (invocation.changes(), schema)
        } else {
            invocation = InvocationSettings::Shared(settings);
            (invocation.changes(), Schema::for_routine(access, self.path_for(active), &routine.types, active))
        };
        let role = block.role;
        let def = &block.definition;
        let types = &def.args;
        let (outputs, bindings) = match &def.body {
            query::FunctionBody::Block {
                outputs, bindings, ..
            } if !def.result.is_composite() => (outputs.as_slice(), bindings.as_slice()),
            _ => (&[][..], &[][..]),
        };

        let mut notices = Notices::default();
        // Use the statement's single rate-limited frontend probe on every row.
        let local_probe;
        let probe: &(dyn Fn(std::time::Instant) -> bool + Sync) = match routines {
            Some(routines) => routines.probe(self),
            None => {
                local_probe = self.cancellation_probe();
                &local_probe
            }
        };
        // Restarting the poll counter would read the clock at every
        // function entry. Keep the worker's stop interval local.
        let local_poll = physical_expr::InterruptPoll::default();
        let interrupt_poll = match routines {
            Some(routines) if self.worker.is_none() => &routines.interrupt_poll,
            _ => &local_poll,
        };
        let control = self.read_control(probe, &self.instance.active_workers);
        let scalar_control = control.execution();
        // Only immutable expressions use the caller's SQL services. Stored
        // calls get a separate SPI context owned by this invocation.
        let local_calls = OnceCell::new();
        let spi = OnceCell::new();
        let frame = statement::StatementFrame::new(owner, &access.snapshot, &spi);
        let expression_services = match services {
            Some(calls) => statement::ExpressionServices::Borrowed {
                calls,
                control: &scalar_control,
                frame: &frame,
            },
            None => statement::ExpressionServices::Local(access, &local_calls),
        };
        let host = Invocation {
            session: self,
            expression_services,
            expression_context: Default::default(),
            tx: owner,
            transactions: None,
            routine: oid,
            records: &self.routine_records,
            cache_identity: reusable.then_some((oid, role)),
            saved_reads: Default::default(),
            expression_epoch: Default::default(),
            casts: Default::default(),
            interrupt_poll,
            run: spi::Run {
                control,
                settings,
            },
            pending: RefCell::new(pending),
            notices: RefCell::new(&mut notices),
            transitions: Vec::new(),
            caller_snapshot: (def.volatility != Volatility::Volatile).then_some(&access.snapshot),
        };
        let _entry = self.routine_stack.enter(*handler, signature.clone());
        let result = self.with_routine_role(owner, role, block.definer, || handler.call(
            &host,
            sql_spi::Invocation::Function(
                Call {
                    oid,
                    programs: &plans::Programs { session: self, slot: routine.program.as_ref(), control },
                    signature,
                    types: &schema,
                    arguments: args,
                    definition: Definition {
                        name,
                        source: block.source.as_bytes(),
                        names: &block.names,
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
        self.notices.borrow_mut().extend(notices.0);
        let result = result?;
        invocation.finish()?;
        match result {
            sql_spi::Returned::Value(value) => Ok(value),
            sql_spi::Returned::Trigger(_) => Err(sql_error::invalid_row()),
        }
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
        let env = self.environment(tx, settings);
        let access = env.access()?;
        let host = Invocation {
            session: self,
            expression_services: statement::ExpressionServices::Local(&access, &Default::default()),
            expression_context: Default::default(),
            cache_identity: None,
            saved_reads: Default::default(),
            expression_epoch: Default::default(),
            casts: Default::default(),
            interrupt_poll: &Default::default(),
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
        let _entry = self.routine_stack.enter(handler, "inline_code_block".into());
        handler.inline(&host, source)
    }
}
