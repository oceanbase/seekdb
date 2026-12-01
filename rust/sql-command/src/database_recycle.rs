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

use sql_parser::{DatabaseRecycleSyntax, Node, Span};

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
