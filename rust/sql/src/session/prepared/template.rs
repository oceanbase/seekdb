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

//! A prepared statement can own one generic read. The source, compile
//! options, input contract and binding scope must still match. A cached
//! plan never contains argument values or execution state.

use super::{PreparedMetadata, ReadScope};
use crate::{rows::Access, session::ReadPlan, CompileSettings, QuerySource};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(super) struct GenericRead(Mutex<Option<Arc<Template>>>);

struct Template {
    source: Box<[u8]>,
    options: CompileSettings,
    scope: ReadScope,
    plan: Arc<ReadPlan>,
    _charge: executor::Reservation,
}

impl PreparedMetadata {
    pub(in crate::session) fn discard_read(&self) {
        self.usage.read.0.lock().unwrap().take();
    }

    fn accepts_inputs(&self, plan: &ReadPlan) -> bool {
        self.parameters
            .iter()
            .enumerate()
            .all(|(i, ty)| ty.as_ref() == plan.parameter_type(i))
    }

    pub(in crate::session) fn reopen_read(
        &self,
        access: &Access<'_>,
        query: QuerySource<'_>,
    ) -> error::Result<Option<Arc<ReadPlan>>> {
        // Acquire a reference only. No catalog or lock operation runs
        // under the prepared statement's synchronization primitive.
        let cached = self.usage.read.0.lock().unwrap().clone();
        let Some(entry) = cached else { return Ok(None) };
        if entry.source.as_ref() != query.source
            || entry.options != query.settings
            || !self.accepts_inputs(&entry.plan)
            || !entry.scope.reopen(access)?
        {
            let mut slot = self.usage.read.0.lock().unwrap();
            if slot
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
            {
                *slot = None;
            }
            return Ok(None);
        }
        self.records.validate(access.resolver()?, true)?;
        self.validate_result(entry.plan.columns())?;
        Ok(Some(entry.plan.clone()))
    }

    pub(in crate::session) fn save_read(
        &self,
        access: &Access<'_>,
        query: QuerySource<'_>,
        plan: &Arc<ReadPlan>,
        memory: &executor::MemoryBudget,
    ) -> error::Result<()> {
        if !self.accepts_inputs(plan) {
            return Ok(());
        }
        let Some((binding, bytes)) = plan.generic_read() else {
            return Ok(());
        };
        let Some(scope) = ReadScope::capture(access, binding)? else {
            return Ok(());
        };
        let bytes = bytes + size_of::<Template>() + query.source.len() + scope.heap_bytes()
            + 4 * size_of::<usize>();
        let mut charge = memory.reserve();
        if charge.grow(bytes).is_err() {
            return Ok(());
        }
        let entry = Arc::new(Template {
            source: query.source.into(),
            options: query.settings,
            scope,
            plan: plan.clone(),
            _charge: charge,
        });
        *self.usage.read.0.lock().unwrap() = Some(entry);
        Ok(())
    }
}
