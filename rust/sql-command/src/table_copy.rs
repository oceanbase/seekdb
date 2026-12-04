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
use sql_parser::{Node, TableCopyKind, TableCopySyntax};

pub struct TableName {
    pub database: Box<[u8]>,
    pub table: Box<[u8]>,
}

pub struct Tables {
    pub source: TableName,
    pub destination: TableName,
}

pub struct TableCopyFacts {
    pub tables: Tables,
    pub same_table: bool,
    pub protected_destination: bool,
    pub defining_user: u64,
}

pub trait TableCopyCatalog {
    type Error;
    fn resolve_tables(
        &mut self,
        syntax: &TableCopySyntax<'_>,
    ) -> Result<TableCopyFacts, Self::Error>;
}

pub enum BindError<E> {
    Catalog(E),
    ProtectedDestination,
    SameTable(Box<[u8]>),
}

#[derive(Clone, Copy)]
pub struct LikeOptions {
    pub temporary: bool,
    pub if_not_exists: bool,
    pub defining_user: u64,
}

enum CopyMethod {
    Like(LikeOptions),
    Fork,
}

pub struct TableCopy {
    pub tables: Tables,
    method: CopyMethod,
}

pub struct ForkSubmission {
    pub table_id: u64,
    pub task: Option<DdlTaskId>,
}

pub enum CopyOutcome {
    EmptyTableCreated,
    ForkSubmitted(ForkSubmission),
}

pub trait TableCopyService {
    type Error;
    fn create_like(&mut self, tables: &Tables, options: LikeOptions) -> Result<(), Self::Error>;
    fn submit_fork(&mut self, tables: &Tables) -> Result<ForkSubmission, Self::Error>;
}

impl TableCopy {
    pub fn bind<C: TableCopyCatalog>(
        statement: &Node,
        catalog: &mut C,
    ) -> Result<Option<Self>, BindError<C::Error>> {
        let Some(syntax) = statement.table_copy() else {
            return Ok(None);
        };
        let facts = catalog
            .resolve_tables(&syntax)
            .map_err(BindError::Catalog)?;
        let method = match syntax.kind {
            TableCopyKind::Like {
                temporary,
                if_not_exists,
            } => {
                if facts.protected_destination {
                    return Err(BindError::ProtectedDestination);
                }
                if facts.same_table {
                    return Err(BindError::SameTable(facts.tables.source.table));
                }
                CopyMethod::Like(LikeOptions {
                    temporary,
                    if_not_exists,
                    defining_user: facts.defining_user,
                })
            }
            TableCopyKind::Fork => CopyMethod::Fork,
        };
        Ok(Some(Self {
            tables: facts.tables,
            method,
        }))
    }

    pub fn causes_implicit_commit(&self) -> bool {
        !matches!(
            self.method,
            CopyMethod::Like(LikeOptions {
                temporary: true,
                ..
            })
        )
    }

    pub fn execute<S: TableCopyService>(&self, service: &mut S) -> Result<CopyOutcome, S::Error> {
        match self.method {
            CopyMethod::Like(options) => service
                .create_like(&self.tables, options)
                .map(|()| CopyOutcome::EmptyTableCreated),
            CopyMethod::Fork => service
                .submit_fork(&self.tables)
                .map(CopyOutcome::ForkSubmitted),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CopyBaseSource {
    UserTable,
    SystemTable,
    SystemView,
    Other,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum CopyBaseKind {
    Keep,
    UserTable,
    UserView,
    Temporary,
}

pub(crate) struct CopyBaseFacts {
    pub constraints: usize,
    pub source: CopyBaseSource,
}

pub(crate) trait CopyBaseCatalog {
    type Error;

    fn clone_schema(&mut self) -> Result<CopyBaseFacts, Self::Error>;
    fn reserve_ids(&mut self, count: usize) -> Result<(), Self::Error>;
    fn install_identity(&mut self) -> Result<bool, Self::Error>;
    fn copy_constraints(&mut self) -> Result<(), Self::Error>;
    fn set_kind(&mut self, kind: CopyBaseKind);
    fn publish(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn copy_base_schema<C: CopyBaseCatalog>(
    catalog: &mut C,
    temporary: bool,
) -> Result<(), C::Error> {
    use CopyBaseKind as Kind;
    use CopyBaseSource as Source;

    let facts = catalog.clone_schema()?;
    catalog.reserve_ids(facts.constraints + 1)?;
    if catalog.install_identity()? {
        catalog.copy_constraints()?;
    }
    let kind = match (facts.source, temporary) {
        (Source::UserTable | Source::SystemTable, true) => Kind::Temporary,
        (Source::SystemTable, false) => Kind::UserTable,
        (Source::SystemView, _) => Kind::UserView,
        _ => Kind::Keep,
    };
    catalog.set_kind(kind);
    catalog.publish()
}

#[cfg(test)]
mod base_copy_tests {
    use super::*;

    #[derive(Debug, Eq, PartialEq)]
    enum Step {
        Clone,
        Reserve(usize),
        Identity,
        Checks,
        Kind(CopyBaseKind),
        Publish,
    }

    struct Catalog {
        source: CopyBaseSource,
        reject_checks: bool,
        calls: Vec<Step>,
    }

    impl CopyBaseCatalog for Catalog {
        type Error = &'static str;

        fn clone_schema(&mut self) -> Result<CopyBaseFacts, Self::Error> {
            self.calls.push(Step::Clone);
            Ok(CopyBaseFacts {
                source: self.source,
                constraints: 2,
            })
        }

        fn reserve_ids(&mut self, count: usize) -> Result<(), Self::Error> {
            self.calls.push(Step::Reserve(count));
            Ok(())
        }

        fn install_identity(&mut self) -> Result<bool, Self::Error> {
            self.calls.push(Step::Identity);
            Ok(true)
        }

        fn copy_constraints(&mut self) -> Result<(), Self::Error> {
            self.calls.push(Step::Checks);
            if self.reject_checks {
                Err("CHECK")
            } else {
                Ok(())
            }
        }

        fn set_kind(&mut self, kind: CopyBaseKind) {
            self.calls.push(Step::Kind(kind));
        }

        fn publish(&mut self) -> Result<(), Self::Error> {
            self.calls.push(Step::Publish);
            Ok(())
        }
    }

    #[test]
    fn like_sets_the_session_table_kind_after_copied_constraints() {
        use Step::*;
        for (source, expected) in [
            (CopyBaseSource::UserTable, CopyBaseKind::Temporary),
            (CopyBaseSource::SystemTable, CopyBaseKind::Temporary),
            (CopyBaseSource::SystemView, CopyBaseKind::UserView),
        ] {
            let mut catalog = Catalog {
                source,
                reject_checks: false,
                calls: vec![],
            };
            assert_eq!(copy_base_schema(&mut catalog, true), Ok(()));
            assert_eq!(
                catalog.calls,
                [Clone, Reserve(3), Identity, Checks, Kind(expected), Publish]
            );
        }

        let mut catalog = Catalog {
            source: CopyBaseSource::UserTable,
            reject_checks: true,
            calls: vec![],
        };
        assert_eq!(copy_base_schema(&mut catalog, true), Err("CHECK"));
        assert_eq!(catalog.calls, [Clone, Reserve(3), Identity, Checks]);
    }
}
