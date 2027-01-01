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

//! A session keeps a single budget for optional plans, independent of the
//! working memory of subsequent queries. A failed admission is a cache miss.

use super::ddl::ScalarPlans;
use executor::MemoryBudget;
use sql_spi::{Definition, Program};
use sql_types::{Oid, SqlType};
use std::cell::{OnceCell, RefCell};
use std::collections::VecDeque;
use std::sync::Arc;

const CACHE_BYTES: usize = 512 * 1024;

pub(super) struct SessionPlans {
    pub(super) points: super::PointReads,
    memory: MemoryBudget,
    scalars: OnceCell<Box<ScalarPlans>>,
    programs: RefCell<VecDeque<Arc<Compiled>>>,
}

impl Default for SessionPlans {
    fn default() -> Self {
        let memory = MemoryBudget::new(CACHE_BYTES, None);
        Self {
            // Automatic point templates may use the first half of the read
            // allowance. Leave room for explicit prepared statements.
            points: super::PointReads::new(memory.capped(CACHE_BYTES / 4)),
            memory,
            scalars: OnceCell::new(),
            programs: RefCell::default(),
        }
    }
}

/// An eligible statement keeps its reference and the corresponding charge
/// even if session reuse is refused or the session evicts its entry.
#[derive(Default)]
pub(in crate::session) struct ProgramSlot(OnceCell<Arc<Compiled>>);

pub(in crate::session) struct Programs<'a> {
    pub session: &'a super::Session,
    pub slot: Option<&'a ProgramSlot>,
    pub control: executor::ExecContext<'a>,
}

struct Compiled {
    oid: Oid,
    name: Box<str>,
    source: Box<[u8]>,
    names: Box<[String]>,
    args: Box<[SqlType]>,
    result: SqlType,
    program: Arc<Program>,
    charge: executor::Reservation,
}

impl SessionPlans {
    // A session may keep thousands of named statements. Their read plans
    // cannot evict one another, so leave half the budget for routine calls.
    pub(super) fn read_budget(&self) -> MemoryBudget {
        self.memory.capped(CACHE_BYTES / 2)
    }

    pub(super) fn scalars(&self) -> &ScalarPlans {
        self.scalars.get_or_init(|| Box::new(ScalarPlans::new(self.memory.clone())))
    }

    pub(super) fn clear(&mut self) {
        self.points.clear();
        self.scalars.take();
        self.programs = RefCell::default();
    }

    // The key covers plain input slots and a single return type. Other
    // signatures may carry additional per-invocation layout dependencies.
    fn cacheable(def: &Definition<'_>) -> bool {
        !def.returns_set
            && def.outputs.is_empty()
            && def.bindings.is_empty()
            && def.source.len() <= CACHE_BYTES
            && def.args.len() <= 64
    }

    fn reserve_program(&self, bytes: usize) -> Option<executor::Reservation> {
        let mut programs = self.programs.borrow_mut();
        // Do not empty the cache trying to admit a program that still
        // would not fit. A pinned program would release no bytes.
        let available = self.memory.remaining();
        if bytes > available {
            let reclaim = programs.iter().filter(|p| Arc::strong_count(p) == 1)
                .map(|p| p.charge.bytes()).sum::<usize>();
            if bytes - available > reclaim {
                return None;
            }
        }
        let mut charge = self.memory.reserve();
        while charge.grow(bytes).is_err() {
            let index = programs.iter().position(|p| Arc::strong_count(p) == 1)?;
            programs.remove(index);
        }
        Some(charge)
    }
}

impl sql_spi::ProgramCache for Programs<'_> {
    fn lookup(
        &self, oid: Oid, def: &Definition<'_>,
        validate: &mut dyn FnMut(&Program) -> error::Result<bool>,
    ) -> error::Result<Option<Arc<Program>>> {
        if let Some(bound) = self.slot.and_then(|slot| slot.0.get()) {
            return Ok(Some(bound.program.clone()));
        }
        if !SessionPlans::cacheable(def) {
            return Ok(None);
        }
        let saved = self.session.plans.programs.borrow().iter().rev().find(|entry| {
            entry.oid == oid && entry.source.as_ref() == def.source
                && entry.name.as_ref() == def.name && entry.names.as_ref() == def.names
                && entry.args.as_ref() == def.args && &entry.result == def.result
        }).cloned();
        // Resolving language types may reenter SQL. No directory borrow
        // may escape across this callback.
        let Some(saved) = saved else { return Ok(None) };
        if !validate(saved.program.as_ref())? {
            return Ok(None);
        }
        let program = saved.program.clone();
        if let Some(slot) = self.slot {
            let _ = slot.0.set(saved);
        }
        Ok(Some(program))
    }

    fn insert(&self, oid: Oid, def: &Definition<'_>, program: Arc<Program>, bytes: usize) {
        if !SessionPlans::cacheable(def) {
            return;
        }
        let key = size_of::<Compiled>() + 4 * size_of::<usize>() + def.name.len() + def.source.len()
            + size_of_val(def.args) + size_of_val(def.names)
            + def.names.iter().map(String::len).sum::<usize>();
        let bytes = bytes.saturating_add(key);
        let plans = &self.session.plans;
        plans.programs.borrow_mut().retain(|p| p.oid != oid || p.args.as_ref() != def.args);
        let (charge, shared) = if let Some(charge) = plans.reserve_program(bytes) {
            (charge, true)
        } else {
            if self.slot.is_none() {
                return;
            }
            let mut charge = self.session.memory.for_optional_cache(self.control).reserve();
            if charge.grow(bytes).is_err() {
                return;
            }
            (charge, false)
        };
        let compiled = Arc::new(Compiled {
            oid, name: def.name.into(), source: def.source.into(), names: def.names.into(),
            args: def.args.into(), result: def.result.clone(), program, charge,
        });
        if shared {
            plans.programs.borrow_mut().push_back(compiled.clone());
        }
        if let Some(slot) = self.slot {
            let _ = slot.0.set(compiled);
        }
    }
}
