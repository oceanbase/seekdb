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

use crate::ddl_wait::DdlTaskId;
use sql_parser::{DatabaseRecycleSyntax, ForkDatabaseSyntax, Node, Span};

#[derive(Debug)]
pub enum BindError {
    IdentifierTooLong { name: Box<[u8]>, span: Span },
    EmptyPurgeName,
}

/// An owned request to restore or purge a database from the recycle bin.
pub struct DatabaseRecycleCommand(DatabaseAction);

enum DatabaseAction {
    Restore {
        source: Box<[u8]>,
        target: Option<Box<[u8]>>,
    },
    Purge(Box<[u8]>),
}

/// The catalog service serializes the operation against other schema writes,
/// commits the schema transaction, and publishes the resulting version.
pub trait RecycleDatabaseService {
    type Error;

    fn restore_recycled_database(
        &mut self,
        source: &[u8],
        target: Option<&[u8]>,
    ) -> Result<(), Self::Error>;

    fn purge_recycled_database(&mut self, database: &[u8]) -> Result<(), Self::Error>;
}

impl DatabaseRecycleCommand {
    pub fn bind(statement: &Node, max_name_len: usize) -> Result<Option<Self>, BindError> {
        let Some(syntax) = statement.database_recycle() else {
            return Ok(None);
        };
        let bind_name = |node: &Node| {
            let name = node.as_text();
            if name.len() > max_name_len {
                Err(BindError::IdentifierTooLong {
                    name: name.into(),
                    span: node.span(),
                })
            } else {
                Ok(Box::<[u8]>::from(name))
            }
        };
        let action = match syntax {
            DatabaseRecycleSyntax::Restore { source, target } => DatabaseAction::Restore {
                source: bind_name(source)?,
                target: target.map(bind_name).transpose()?,
            },
            DatabaseRecycleSyntax::Purge { database } => {
                let name = bind_name(database)?;
                if name.is_empty() {
                    return Err(BindError::EmptyPurgeName);
                }
                DatabaseAction::Purge(name)
            }
        };
        Ok(Some(Self(action)))
    }

    pub fn execute<S: RecycleDatabaseService>(&self, service: &mut S) -> Result<(), S::Error> {
        match &self.0 {
            DatabaseAction::Restore { source, target } => {
                service.restore_recycled_database(source, target.as_deref())
            }
            DatabaseAction::Purge(database) => service.purge_recycled_database(database),
        }
    }
}

pub struct ForkDatabaseNames {
    pub source: Box<[u8]>,
    pub destination: Box<[u8]>,
}

pub trait ForkNameRules {
    type Error;
    fn normalize(
        &mut self,
        syntax: ForkDatabaseSyntax<'_>,
    ) -> Result<ForkDatabaseNames, Self::Error>;
}

pub struct ForkSubmission {
    pub database_id: u64,
    /// The first recorded child when the service submitted background work.
    pub first_task: Option<DdlTaskId>,
}

pub trait ForkDatabaseService {
    type Error;
    fn submit_fork_database(
        &mut self,
        names: &ForkDatabaseNames,
    ) -> Result<ForkSubmission, Self::Error>;
}

pub enum DatabaseCommand {
    Recycle(DatabaseRecycleCommand),
    Fork(ForkDatabaseNames),
}

pub enum DatabaseBindError<E> {
    Syntax(BindError),
    NameRules(E),
}

pub enum DatabaseOutcome {
    Recycled,
    ForkSubmitted(ForkSubmission),
}

impl DatabaseCommand {
    pub fn bind<N: ForkNameRules>(
        statement: &Node,
        max_name_len: usize,
        name_rules: &mut N,
    ) -> Result<Option<Self>, DatabaseBindError<N::Error>> {
        if let Some(syntax) = statement.fork_database() {
            return name_rules
                .normalize(syntax)
                .map(|names| Some(Self::Fork(names)))
                .map_err(DatabaseBindError::NameRules);
        }
        DatabaseRecycleCommand::bind(statement, max_name_len)
            .map(|result| result.map(Self::Recycle))
            .map_err(DatabaseBindError::Syntax)
    }

    pub fn execute<S, E>(&self, service: &mut S) -> Result<DatabaseOutcome, E>
    where
        S: RecycleDatabaseService<Error = E> + ForkDatabaseService<Error = E>,
    {
        match self {
            Self::Recycle(command) => command.execute(service).map(|()| DatabaseOutcome::Recycled),
            Self::Fork(names) => service
                .submit_fork_database(names)
                .map(DatabaseOutcome::ForkSubmitted),
        }
    }
}
