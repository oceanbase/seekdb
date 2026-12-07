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

use sql_parser::Node;

#[derive(Clone, Copy)]
pub enum KillMode {
    Query,
    Connection,
}

pub struct SessionKill {
    mode: KillMode,
}

pub struct KillActor {
    pub login_user: Option<u64>,
    pub super_privilege: bool,
}

pub struct KillTarget {
    pub owner: Option<u64>,
    pub internal: bool,
}

pub enum KillFailure<E> {
    Service(E),
    Denied,
}

pub trait SessionKillService {
    type Error;

    fn evaluate_session_id(&mut self) -> Result<u32, Self::Error>;
    fn actor(&mut self) -> Result<KillActor, Self::Error>;
    fn pin_target(&mut self, session_id: u32) -> Result<KillTarget, Self::Error>;
    fn terminate(&mut self, mode: KillMode) -> Result<(), Self::Error>;
}

impl SessionKill {
    pub fn bind<E>(
        statement: &Node,
        compile_target: impl FnOnce(&Node) -> Result<(), E>,
    ) -> Result<Option<Self>, E> {
        let Some(syntax) = statement.kill_session() else {
            return Ok(None);
        };
        compile_target(syntax.target)?;
        let mode = if syntax.query_only {
            KillMode::Query
        } else {
            KillMode::Connection
        };
        Ok(Some(Self { mode }))
    }

    pub fn execute<S: SessionKillService>(
        &self,
        service: &mut S,
    ) -> Result<(), KillFailure<S::Error>> {
        use KillFailure::*;

        let session = service.evaluate_session_id().map_err(Service)?;
        let actor = service.actor().map_err(Service)?;
        let target = service.pin_target(session).map_err(Service)?;
        let (Some(login), Some(owner)) = (actor.login_user, target.owner) else {
            return Err(Denied);
        };
        if target.internal || (login != owner && !actor.super_privilege) {
            return Err(Denied);
        }
        service.terminate(self.mode).map_err(Service)
    }
}

#[derive(Clone, Copy)]
pub enum TableLockMode {
    Read,
    Write,
}

pub struct TableLockTarget {
    pub table_id: u64,
    pub mode: TableLockMode,
}

pub enum TableLockCommand {
    Disabled,
    Lock(Vec<TableLockTarget>),
    Unlock,
}

pub trait TableLockService {
    type Error;

    fn lock(&mut self, targets: &[TableLockTarget]) -> Result<(), Self::Error>;
    fn unlock(&mut self) -> Result<(), Self::Error>;
}

pub enum TableLockError<E> {
    Service(E),
    Unbound,
}

impl TableLockCommand {
    pub fn bind<E>(
        statement: &Node,
        enabled: bool,
        mut compile: impl FnMut(&Node) -> Result<u64, E>,
    ) -> Result<Option<Self>, E> {
        use sql_parser::TableLockSyntax;

        let Some(syntax) = statement.table_lock_command() else {
            return Ok(None);
        };
        if !enabled {
            return Ok(Some(Self::Disabled));
        }
        let command = match syntax {
            TableLockSyntax::Lock(locks) => Self::Lock(
                locks
                    .map(|lock| {
                        let table_id = compile(lock.table)?;
                        let mode = if lock.write {
                            TableLockMode::Write
                        } else {
                            TableLockMode::Read
                        };
                        Ok(TableLockTarget { table_id, mode })
                    })
                    .collect::<Result<Vec<_>, E>>()?,
            ),
            TableLockSyntax::Unlock => Self::Unlock,
        };
        Ok(Some(command))
    }

    pub fn execute<S: TableLockService>(
        &self,
        enabled: bool,
        service: &mut S,
    ) -> Result<(), TableLockError<S::Error>> {
        if !enabled {
            return Ok(());
        }
        match self {
            Self::Lock(targets) => service.lock(targets).map_err(TableLockError::Service),
            Self::Unlock => service.unlock().map_err(TableLockError::Service),
            Self::Disabled => Err(TableLockError::Unbound),
        }
    }
}
