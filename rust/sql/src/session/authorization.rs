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

//! Temporary execution identities never change SET ROLE, SESSION USER,
//! or the settings eventually published by the outer statement. Catalog
//! paths borrow the effective role name for the lifetime of a statement.
use super::{Session, SessionSettings};
use catalog::Oid;
use engine::Transaction;
use std::cell::{Cell, OnceCell};

#[derive(Default)]
pub(super) struct ExecutionRoles {
    current: Cell<Option<Oid>>,
    // Keep borrowed names stable while a nested call selects another role.
    // Load only distinct identities actually assumed in this command.
    first: OnceCell<Box<Identity>>,
}

struct Identity {
    settings: SessionSettings,
    next: OnceCell<Box<Identity>>,
}

struct Restore<'a> {
    slot: &'a Cell<Option<Oid>>,
    previous: Option<Oid>,
}

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        self.slot.set(self.previous);
    }
}

impl ExecutionRoles {
    pub(super) fn reset(&mut self) {
        debug_assert!(self.current.get().is_none());
        self.first.take();
    }

    fn slot(&self, oid: Oid) -> &OnceCell<Box<Identity>> {
        let mut slot = &self.first;
        while let Some(entry) = slot.get() {
            if entry.settings.current_role() == oid.0 {
                break;
            }
            slot = &entry.next;
        }
        slot
    }
}

impl Session {
    // SET ROLE always checks the session user, even after an earlier SET ROLE.
    pub(super) fn can_set_role(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        target: Oid,
    ) -> error::Result<bool> {
        let session = Oid(self.settings.session_role());
        Ok(self.settings.session_superuser()
            || session == target
            || resolver.has_role_id(session, target, "SET")?)
    }

    #[inline]
    pub(super) fn execution_settings(&self) -> &SessionSettings {
        match self.execution_roles.current.get() {
            None => &self.settings,
            Some(oid) => {
                &self
                    .execution_roles
                    .slot(oid)
                    .get()
                    .expect("active identity")
                    .settings
            }
        }
    }

    pub(super) fn with_execution_role<T>(
        &self,
        tx: &Transaction,
        role: Oid,
        run: impl FnOnce() -> error::Result<T>,
    ) -> error::Result<T> {
        if role.0 == self.execution_settings().current_role() {
            return run();
        }
        let roles = &self.execution_roles;
        let next = if role.0 == self.settings.current_role() {
            None
        } else {
            let slot = roles.slot(role);
            if slot.get().is_none() {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let (name, superuser) = self
                    .instance
                    .catalog()?
                    .resolver(&snapshot)
                    .execution_identity(role)?;
                let mut settings = self.settings.clone();
                settings.set_identity(false, Some((role.0, name, superuser)), true, true);
                slot.get_or_init(|| {
                    Box::new(Identity {
                        settings,
                        next: Default::default(),
                    })
                });
            }
            Some(role)
        };
        let _restore = Restore {
            slot: &roles.current,
            previous: roles.current.replace(next),
        };
        run()
    }
}
