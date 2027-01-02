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

//! Revalidate a generic read on the caller's current snapshot. The scope
//! carries identity only. A previous statement's handles and rows cannot
//! escape through a prepared plan.

use crate::rows::{Access, BindingId};
use std::sync::Arc;

struct Relation {
    schema: Arc<str>,
    table: Box<str>,
    binding: BindingId,
}

pub(in crate::session) struct ReadScope {
    generation: u64,
    settings: variables::PlanSettings,
    actor: catalog::Oid,
    relation: Option<Relation>,
}

impl ReadScope {
    pub(in crate::session) fn capture(
        access: &Access<'_>,
        binding: Option<&BindingId>,
    ) -> error::Result<Option<Self>> {
        let (Some(generation), Some((_, settings))) =
            (access.snapshot.catalog_generation(), access.settings)
        else {
            return Ok(None);
        };
        if access.bindings.borrow().len() != usize::from(binding.is_some()) {
            return Ok(None);
        }
        let relation = if let Some(binding) = binding {
            if binding.is_virtual() {
                return Ok(None);
            }
            let relation = access.binding(binding)?;
            let table = &relation.table;
            if table.is_partitioned()
                || table.is_temporary()
                || table.has_descendants()
                || table.has_row_security()
            {
                return Ok(None);
            }
            Some(Relation {
                schema: table.schema_name.clone(),
                table: table.name.as_str().into(),
                binding: *binding,
            })
        } else {
            None
        };
        Ok(Some(Self {
            generation,
            settings: settings.plan_settings(),
            actor: access.actor()?,
            relation,
        }))
    }

    pub(in crate::session) fn heap_bytes(&self) -> usize {
        self.relation.as_ref().map_or(0, |r| r.table.len() + r.schema.len() + 2 * size_of::<usize>())
    }

    pub(in crate::session) fn current(&self, access: &Access<'_>) -> bool {
        access.snapshot.catalog_generation() == Some(self.generation)
            && access.settings.is_some_and(|(_, settings)| {
                self.actor.0 == settings.current_role() && self.settings.matches(settings)
            })
    }

    /// Reacquire locks and grants. A miss precedes all row and function
    /// evaluation, so normal planning can still provide its own diagnostics.
    pub(in crate::session) fn reopen(&self, access: &Access<'_>) -> error::Result<bool> {
        if !self.current(access) {
            return Ok(false);
        }
        self.bind_relation(access)
    }

    pub(in crate::session) fn reopen_shared(&self, access: &Access<'_>) -> error::Result<bool> {
        if access.snapshot.catalog_generation() != Some(self.generation)
            || !access.settings.is_some_and(|(_, settings)| {
                self.actor.0 == settings.current_role() && self.settings.equivalent(settings)
            })
        {
            return Ok(false);
        }
        self.bind_relation(access)
    }

    fn bind_relation(&self, access: &Access<'_>) -> error::Result<bool> {
        if !access.bindings.borrow().is_empty() {
            return Ok(false);
        }
        let Some(relation) = &self.relation else {
            return Ok(true);
        };
        let name = catalog::TableName {
            schema: &relation.schema,
            table: &relation.table,
        };
        let Some(table) = access.cached_table(name)? else {
            return Ok(false);
        };
        if table.version() != relation.binding.version || table.has_descendants() {
            return Ok(false);
        }
        if access.bind(table) != relation.binding {
            return Err(sql_error::invalid_row());
        }
        Ok(true)
    }
}
