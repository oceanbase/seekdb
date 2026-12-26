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
pub(in crate::session) use statement::ScalarPlans;
use std::sync::Arc;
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

/// Statement-local function entry, like the resolved call information at
/// a SQL call site. No frame, arguments, access, or transaction are retained.
struct Routine {
    projection: std::sync::OnceLock<Option<statement::Projection>>,
    types: types::TypeNames,
    name: String,
    signature: Arc<str>,
    block: catalog::BlockFunction,
    handler: crate::languages::Handler,
}

// block_function checked EXECUTE with exactly this role, catalog and
// settings image. Never retain a resolver or a caller's Access.
struct Entry {
    oid: Oid,
    generation: u64,
    settings: variables::PlanSettings,
    routine: Arc<Routine>,
}

#[derive(Default)]
pub(in crate::session) struct StatementRoutines {
    definitions: RefCell<Vec<Entry>>,
    interrupt_poll: physical_expr::InterruptPoll,
    frontend_probe: std::cell::OnceCell<Box<dyn Fn(std::time::Instant) -> bool + Send + Sync>>,
}

impl Routine {
    fn scoped(&self) -> bool {
        self.block.definer || !self.block.config.is_empty()
    }
}

impl StatementRoutines {
    fn probe(&self, session: &Session) -> &(dyn Fn(std::time::Instant) -> bool + Sync) {
        self.frontend_probe.get_or_init(|| Box::new(session.cancellation_probe())).as_ref()
    }

    #[inline]
    fn lookup(
        &self, oid: Oid, language: RoutineLanguage, generation: u64,
        caller: &variables::SessionSettings,
    ) -> Option<Arc<Routine>> {
        self.definitions.borrow().iter().find(|entry| {
            entry.oid == oid && entry.generation == generation
                && entry.routine.block.definition.language == language
                && entry.routine.block.role == Oid(caller.current_role())
                && entry.settings.matches(caller)
        }).map(|entry| entry.routine.clone())
    }

    fn remember(
        &self, oid: Oid, generation: u64, caller: &variables::SessionSettings,
        routine: &Arc<Routine>,
    ) {
        if !routine.scoped() && !routine.block.definition.returns_set
            && routine.block.source.len() <= 4096 && routine.block.role == Oid(caller.current_role())
        {
            let mut definitions = self.definitions.borrow_mut();
            if definitions.len() < 16 {
                definitions.push(Entry {
                    oid, generation, settings: caller.plan_settings(), routine: routine.clone(),
                });
            }
        }
    }
}

// Borrowed for one invocation. Never store a resolver, execution services,
// caller settings or a transaction in a statement routine.
struct CallSite<'a> {
    oid: Oid,
    access: &'a Access<'a>,
    owner: &'a engine::Transaction,
    resolver: catalog::Resolver<'a, 'a>,
    active: &'a variables::SessionSettings,
    settings: &'a functions::AttemptSettings,
    services: Option<&'a functions::Calls<'a>>,
}

struct Invocation<'a, 'tx> {
    session: &'a Session,
    // Only immutable scalar expressions may use the calling statement's
    // services. Regular SPI reads still acquire their own query snapshot.
    expression_services: statement::ExpressionServices<'a>,
    routine: Option<(Oid, Oid)>,
    saved_read: RefCell<Option<Box<statement::SavedRead>>>,
    expression_epoch: std::cell::Cell<u64>,
    casts: statement::BoundCasts,
    interrupt_poll: &'a physical_expr::InterruptPoll,
    expression_context: std::cell::OnceCell<physical_expr::EvalContext<'a>>,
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
        self.casts.clear();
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
    fn enter_language(&self, language: &crate::languages::Handler, signature: Arc<str>) -> StackEntry<'_> {
        self.routine_stack
            .borrow_mut()
            .push(crate::session::RoutineLocation {
                language: language.component.clone(),
                signature,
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
        caller: functions::RoutineCaller<'_>,
        oid: Oid,
        polymorphic: sql_types::postgres::polymorphic::PolymorphicTypes,
        args: &[ScalarValue],
        set: Option<Set<'_>>,
        pending: Option<&mut crate::rows::DeferredChecks>,
    ) -> error::Result<ScalarValue> {
        let (access, settings, caller_services) = caller.parts();
        self.with_block_depth(|| {
            let owner = access.owner.ok_or_else(sql_error::unsupported)?;
            let current = settings.borrow().clone();
            let caller = access.settings.map_or_else(|| self.execution_settings(), |(_, settings)| settings);
            let active = current.as_deref().unwrap_or(caller);
            // Only an unmodified top-level caller can reuse authorization
            // and search-path decisions from this statement's snapshot.
            let routines = self.statement.as_ref().map(|s| &s.routines);
            let cache = routines.filter(|_| {
                set.is_none() && current.is_none() && polymorphic == Default::default()
                    && self.routine_stack.borrow().is_empty() && self.worker.is_none()
                    && self.temporary.get().is_none()
            });
            let bound = cache.and_then(|c| Some((c, access.snapshot.catalog_generation()?)));
            let cached = bound.and_then(|(entries, generation)| {
                entries.lookup(oid, language, generation, caller)
            });
            let projection = cached.as_deref().and_then(|routine| {
                let plan = routine.projection.get()?.as_ref()?;
                // Let the handler enter a different execution identity.
                (routine.block.role == Oid(self.execution_settings().current_role()))
                    .then_some((routine, plan))
            });
            if let (Some(calls), Some((entries, generation)), Some((routine, plan))) =
                (caller_services, bound, projection)
            {
                let execution = calls.projection_control(entries.probe(self));
                entries.interrupt_poll.check(&execution)?;
                if routine.block.definition.volatility != Volatility::Volatile ||
                    self.instance.engine().snapshot_catalog_generation(owner, &access.snapshot)? == Some(generation)
                {
                    let context = physical_expr::EvalContext {
                        interrupt_poll: Some(&entries.interrupt_poll),
                        ..calls.value_context(&execution)
                    };
                    if let Some(result) = plan.run(args, &context, generation, active) {
                        return result.map_err(|e| spi::annotate(calls.execution_error(e.into()), |report| {
                            if let Some(site) = routine.handler.return_context(
                                routine.signature.to_string(), routine.block.source.to_string(),
                            ) {
                                spi::add_context(report, site);
                            }
                        }));
                    }
                }
            }
            let resolver = access.resolver_for(self.path_for(active))?;
            let routine = if let Some(routine) = cached {
                routine
            } else {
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
                let handler = self.instance.languages.handler(resolver, language)?;
                let routine = Arc::new(Routine {
                    name, block, signature, handler, types: Default::default(), projection: Default::default(),
                });
                if let Some((entries, generation)) = bound {
                    entries.remember(oid, generation, caller, &routine);
                }
                routine
            };
            let services = caller_services.filter(|_| {
                cache.is_some() && !routine.scoped() && !routine.block.definition.returns_set
                    && routine.block.role == Oid(caller.current_role())
            });
            let site = CallSite { oid, access, owner, resolver, active, settings, services };
            self.run_handler(&routine, site, args, set, pending)
        })
    }

    fn run_handler(
        &self,
        routine: &Routine,
        site: CallSite<'_>,
        args: &[ScalarValue],
        set: Option<Set<'_>>,
        pending: Option<&mut DeferredChecks>,
    ) -> error::Result<ScalarValue> {
        let CallSite { oid, access, owner, resolver, active, settings, services } = site;
        let Routine { name, signature, block, handler, .. } = routine;
        let routines = self.statement.as_ref().map(|s| &s.routines);
        let local;
        let (schemas, user);
        let parent = settings;
        let scoped = routine.scoped();
        let (settings, schema) = if scoped {
            // Resolve declarations in the function's entry environment.
            // SPI can change the active settings while the handler runs.
            let initial = self.invocation_settings(access, block, active)?;
            schemas = initial.search_path().to_vec();
            user = initial.current_user().to_owned();
            let path = self.path_for_user(&schemas, &user);
            let schema = Schema::new(resolver.with_search_path(path));
            local = RefCell::new(Some(Box::new(initial)));
            (&local, schema)
        } else {
            (settings, Schema::new(resolver).with_names(&routine.types, active))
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

        let notice = |message| self.function_notice(message);
        let ddl = self.ddl_as_role(owner, role)?.with_notice(&notice);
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
        let control = self.read_control(probe);
        let scalar_control = control.execution();
        // Only an ordinary top-level scalar can borrow the caller's SQL
        // services. The control remains the one chosen for this call.
        let local_calls = std::cell::OnceCell::new();
        let projection = std::cell::OnceCell::new();
        let expression_services = match services {
            Some(calls) => statement::ExpressionServices::Borrowed(calls, &scalar_control, &projection),
            None => statement::ExpressionServices::Local(access, &local_calls),
        };
        let host = Invocation {
            session: self,
            expression_services,
            expression_context: Default::default(),
            routine: (!scoped && set.is_none() && !def.returns_set &&
                self.routine_stack.borrow().is_empty()).then_some((oid, role)),
            saved_read: Default::default(),
            expression_epoch: Default::default(),
            casts: Default::default(),
            interrupt_poll,
            ddl: &ddl,
            run: spi::Run {
                control,
                settings,
            },
            pending: RefCell::new(pending),
            notices: RefCell::new(&mut notices),
            transitions: Vec::new(),
            caller_snapshot: (def.volatility != Volatility::Volatile).then_some(&access.snapshot),
        };
        let _entry = self.enter_language(handler, signature.clone());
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
            reuse,
        ));
        let unchanged = host.expression_epoch.get() == 0;
        self.notices.borrow_mut().extend(notices.0);
        let result = result?;
        // Publish only after the language has finished, including any
        // assignment conversion. Never use the CREATE-time expression as
        // a substitute for a plan bound in the current SQL environment.
        if services.is_some() && unchanged && settings.borrow().is_none()
            && matches!(def.body, query::FunctionBody::Expression(_))
            && def.notices.is_empty() && def.assertions.is_empty()
        {
            routine.projection.get_or_init(|| {
                projection.into_inner().filter(|plan| plan.accepts(&def.args, &def.result))
            });
        }
        if scoped {
            let mut updated = settings.take().ok_or_else(sql_error::invalid_row)?;
            updated.exit_function();
            parent.replace(Some(updated));
        }
        match result {
            sql_spi::Returned::Value(value) => Ok(value),
            sql_spi::Returned::Trigger(_) => Err(sql_error::invalid_row()),
        }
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
            expression_services: statement::ExpressionServices::Local(&access, &Default::default()),
            expression_context: Default::default(),
            routine: None,
            saved_read: Default::default(),
            expression_epoch: Default::default(),
            casts: Default::default(),
            interrupt_poll: &Default::default(),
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
        let _entry = self.enter_language(&handler, "inline_code_block".into());
        if let Some(slot) = &self.wasm_instance { slot.clear(); }
        handler.inline(host.budget(), &host, source)
    }
}
