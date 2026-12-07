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

use crate::index_drop::{self, DropIndex, DropIndexCatalog};
use crate::recycle_objects::{self, RecycleCatalog, RecycleCommand, RecycleService};
use crate::{ddl_wait::DdlTaskId, table_copy::TableName};
use sql_parser::{Node, TableMutationSyntax, TableNameSyntax};
use std::collections::HashSet;

pub enum DropType {
    Table,
    TemporaryTable,
    View,
}

pub struct DropContext {
    pub recycle: bool,
    pub case_mode: i8,
    pub comparable_names: bool,
    pub max_tables: usize,
}

pub struct NameListRules {
    pub case_mode: i8,
    pub comparable_names: bool,
    pub max_tables: usize,
}

pub struct RenameContext {
    pub lock_session: u32,
    pub session_creation: i64,
}

pub struct RenameTable {
    pub source: TableName,
    pub destination: TableName,
    pub source_id: Option<u64>,
}

pub trait TableMutationCatalog {
    type Error;

    fn drop_context(&mut self) -> Result<DropContext, Self::Error>;
    fn optimize_context(&mut self) -> Result<NameListRules, Self::Error>;
    fn named_table(&mut self, syntax: TableNameSyntax<'_>) -> Result<TableName, Self::Error>;
    fn truncate_target(&mut self, syntax: TableNameSyntax<'_>) -> Result<TableName, Self::Error>;
    fn rename_pair(
        &mut self,
        source: TableNameSyntax<'_>,
        destination: TableNameSyntax<'_>,
    ) -> Result<RenameTable, Self::Error>;
    fn rename_context(&mut self) -> RenameContext;
}

pub struct DropTables {
    pub names: Vec<TableName>,
    pub kind: DropType,
    pub if_exists: bool,
    pub recycle: bool,
    pub case_mode: i8,
}

pub struct RenameTables {
    pub pairs: Vec<RenameTable>,
    pub lock_session: u32,
    pub session_creation: i64,
    pub high_priority: bool,
}

pub enum TableMutation {
    Drop(DropTables),
    Truncate(TableName),
    Rename(RenameTables),
    Optimize {
        names: Vec<TableName>,
        case_mode: i8,
    },
    Recycle(RecycleCommand),
    DropIndex(DropIndex),
}

pub enum BindError<E> {
    Catalog(E),
    DuplicateTable(Box<[u8]>),
    TooManyTables,
    Recycle(recycle_objects::BindError<E>),
    IndexDrop(index_drop::BindError<E>),
}

pub struct Submission {
    pub schema_id: Option<u64>,
    pub task: Option<DdlTaskId>,
    pub schema_version: i64,
}

pub struct Submitted<E> {
    pub submission: Submission,
    pub result: Result<(), E>,
}

pub struct MutationOutcome<E> {
    pub submission: Option<Submission>,
    pub result: Result<(), E>,
}

pub trait TableMutationService {
    type Error;

    fn drop_tables(&mut self, request: &DropTables) -> Submitted<Self::Error>;
    fn truncate_table(&mut self, request: &TableName) -> Submitted<Self::Error>;
    fn drop_index(&mut self, request: &DropIndex) -> Submitted<Self::Error>;
    fn wait_for_index_drop(&mut self, task: Option<DdlTaskId>) -> Result<(), Self::Error>;
    fn optimize_tables(&mut self, names: &[TableName], case_mode: i8) -> Result<(), Self::Error>;
    fn rename_tables(&mut self, request: &RenameTables) -> Result<(), Self::Error>;

    fn wait_for_table_change(&mut self, task: DdlTaskId) -> Result<(), Self::Error>;
}

pub enum Privilege {
    Drop,
    Index,
    RenameFrom,
    RenameTo,
    Optimize,
}

fn bind_table_names<C: TableMutationCatalog>(
    relations: &[Node],
    catalog: &mut C,
    comparable: bool,
    max_tables: usize,
) -> Result<Vec<TableName>, BindError<C::Error>> {
    let mut names = Vec::with_capacity(relations.len().min(max_tables));
    let mut seen = HashSet::new();
    for relation in relations {
        let table = catalog
            .named_table(TableNameSyntax::from_relation(relation))
            .map_err(BindError::Catalog)?;
        if comparable
            && !table.database.is_empty()
            && !table.table.is_empty()
            && !seen.insert((table.database.clone(), table.table.clone()))
        {
            return Err(BindError::DuplicateTable(table.table));
        }
        if names.len() == max_tables {
            return Err(BindError::TooManyTables);
        }
        names.push(table);
    }
    Ok(names)
}

impl TableMutation {
    pub fn bind<C, E>(statement: &Node, catalog: &mut C) -> Result<Option<Self>, BindError<E>>
    where
        C: TableMutationCatalog<Error = E>
            + RecycleCatalog<Error = E>
            + DropIndexCatalog<Error = E>,
    {
        if let Some(request) = DropIndex::bind(statement, catalog).map_err(BindError::IndexDrop)? {
            return Ok(Some(Self::DropIndex(request)));
        }
        let Some(syntax) = statement.table_mutation() else {
            return RecycleCommand::bind(statement, catalog)
                .map(|request| request.map(Self::Recycle))
                .map_err(BindError::Recycle);
        };
        let request = match syntax {
            TableMutationSyntax::Drop {
                relations,
                view,
                temporary,
                if_exists,
            } => {
                let context = catalog.drop_context().map_err(BindError::Catalog)?;
                let names = bind_table_names(
                    relations,
                    catalog,
                    context.comparable_names,
                    context.max_tables,
                )?;
                let kind = if view {
                    DropType::View
                } else if temporary {
                    DropType::TemporaryTable
                } else {
                    DropType::Table
                };
                Self::Drop(DropTables {
                    names,
                    kind,
                    if_exists,
                    recycle: context.recycle,
                    case_mode: context.case_mode,
                })
            }
            TableMutationSyntax::Optimize(relations) => {
                let context = catalog.optimize_context().map_err(BindError::Catalog)?;
                let names = bind_table_names(
                    relations,
                    catalog,
                    context.comparable_names,
                    context.max_tables,
                )?;
                Self::Optimize {
                    names,
                    case_mode: context.case_mode,
                }
            }
            TableMutationSyntax::Truncate(name) => {
                Self::Truncate(catalog.truncate_target(name).map_err(BindError::Catalog)?)
            }
            TableMutationSyntax::Rename(renames) => {
                let context = catalog.rename_context();
                let high_priority = config::config::enable_lock_priority();
                let pairs = renames
                    .pairs()
                    .map(|(source, destination)| {
                        catalog
                            .rename_pair(source, destination)
                            .map_err(BindError::Catalog)
                    })
                    .collect::<Result<_, _>>()?;
                Self::Rename(RenameTables {
                    pairs,
                    lock_session: context.lock_session,
                    session_creation: context.session_creation,
                    high_priority,
                })
            }
        };
        Ok(Some(request))
    }

    pub fn privileges<'a>(&'a self, mut add: impl FnMut(&'a TableName, Privilege)) {
        match self {
            Self::Drop(request) => {
                for name in &request.names {
                    add(name, Privilege::Drop);
                }
            }
            Self::Optimize { names, .. } => {
                for name in names {
                    add(name, Privilege::Optimize);
                }
            }
            Self::Truncate(name) => add(name, Privilege::Drop),
            Self::Recycle(_) => {}
            Self::DropIndex(index) => add(&index.table, Privilege::Index),
            Self::Rename(request) => {
                for pair in &request.pairs {
                    add(&pair.source, Privilege::RenameFrom);
                    add(&pair.destination, Privilege::RenameTo);
                }
            }
        }
    }

    pub fn execute<S, E>(&self, service: &mut S) -> MutationOutcome<E>
    where
        S: TableMutationService<Error = E> + RecycleService<Error = E>,
    {
        let Submitted { submission, result } = match self {
            Self::Drop(request) => service.drop_tables(request),
            Self::Truncate(name) => service.truncate_table(name),
            Self::DropIndex(request) => {
                let Submitted { submission, result } = service.drop_index(request);
                let result = result.and_then(|()| service.wait_for_index_drop(submission.task));
                return MutationOutcome {
                    submission: Some(submission),
                    result,
                };
            }
            Self::Recycle(request) => {
                return MutationOutcome {
                    submission: None,
                    result: request.execute(service),
                };
            }
            Self::Optimize { names, case_mode } => {
                return MutationOutcome {
                    submission: None,
                    result: service.optimize_tables(names, *case_mode),
                };
            }
            Self::Rename(request) => {
                return MutationOutcome {
                    submission: None,
                    result: service.rename_tables(request),
                }
            }
        };
        let result = result.and_then(|()| match (submission.schema_id, submission.task) {
            (Some(_), Some(task)) => service.wait_for_table_change(task),
            _ => Ok(()),
        });
        MutationOutcome {
            submission: Some(submission),
            result,
        }
    }
}
