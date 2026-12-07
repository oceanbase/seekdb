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

pub(crate) struct TypeFacts {
    pub forbid_lob: bool,
    pub extension: bool,
    pub json: bool,
    pub geometry: bool,
    pub collection: bool,
    pub generated: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Diagnostic {
    WrongType,
    Json,
    Spatial,
    Generated,
    Duplicate,
    TooMany,
    TooLong,
    WrongLength,
    Nullable,
}

fn column_type(facts: TypeFacts) -> Result<(), Diagnostic> {
    if facts.forbid_lob || facts.extension {
        Err(Diagnostic::WrongType)
    } else if facts.json {
        Err(Diagnostic::Json)
    } else if facts.geometry {
        Err(Diagnostic::Spatial)
    } else if facts.collection {
        Err(Diagnostic::WrongType)
    } else if facts.generated {
        Err(Diagnostic::Generated)
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Layout {
    Index,
    Heap,
}

pub(crate) struct Context {
    pub members: usize,
    pub rowkeys: usize,
    pub max_columns: usize,
    pub max_bytes: i64,
    pub layout: Layout,
}

pub(crate) struct Member {
    pub id: u64,
    pub column_type: TypeFacts,
    pub already_rowkey: bool,
    pub string: bool,
    pub string_lob: bool,
}

pub(crate) enum Error<E> {
    Service(E),
    Member { slot: usize, diagnostic: Diagnostic },
}

pub(crate) trait Writer {
    type Error;

    fn member(&self, slot: usize) -> Result<Member, Self::Error>;
    fn install(
        &mut self,
        id: u64,
        position: Option<usize>,
        measure: bool,
    ) -> Result<i64, Self::Error>;
    fn finish_member(&mut self, id: u64, record_rowkey: bool) -> Result<bool, Self::Error>;
    fn apply_options(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn apply<W: Writer>(ctx: Context, writer: &mut W) -> Result<(), Error<W::Error>> {
    use Diagnostic::*;
    use Error::Service;

    let index = matches!(ctx.layout, Layout::Index);
    let mut key_bytes = 0i64;
    for slot in 0..ctx.members {
        let error = |diagnostic| Error::Member { slot, diagnostic };
        let member = writer.member(slot).map_err(Service)?;
        column_type(member.column_type).map_err(error)?;
        let rowkeys = ctx.rowkeys + slot;
        if index && member.already_rowkey {
            return Err(error(Duplicate));
        }
        if (index && rowkeys == ctx.max_columns) || (!index && ctx.members > ctx.max_columns) {
            return Err(error(TooMany));
        }

        let measure = member.string && (index || !member.string_lob);
        let bytes = writer
            .install(member.id, index.then_some(rowkeys + 1), measure)
            .map_err(Service)?;
        if measure {
            if index {
                if bytes <= 0 {
                    return Err(error(WrongLength));
                }
                if !member.string_lob {
                    key_bytes = key_bytes.saturating_add(bytes);
                }
            } else {
                key_bytes = bytes;
            }
            if key_bytes > ctx.max_bytes {
                return Err(error(TooLong));
            }
            if !index && key_bytes <= 0 {
                return Err(error(WrongLength));
            }
        }
        if writer.finish_member(member.id, index).map_err(Service)? {
            return Err(error(Nullable));
        }
    }
    writer.apply_options().map_err(Service)
}

#[derive(Clone, Copy)]
pub(crate) enum AlterAction {
    Add,
    Replace,
    Drop,
    DropForReplacement,
    DropInCompound,
}

pub(crate) struct AlterContext {
    pub with_primary: bool,
    pub without_primary: bool,
    pub heap: bool,
    pub implicit_partition_key: bool,
    pub max_columns: usize,
}

pub(crate) struct AlterMember {
    pub column_type: TypeFacts,
    pub duplicate: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AlterDiagnostic {
    AlreadyExists,
    MissingPrimary,
    HeapDrop,
    ImplicitPartitionKey,
    CompoundDrop,
    VectorExtraInfo,
    MissingColumn,
    IndexLimit,
    ForeignKey,
    MissingReplacementKey,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AlterError<E> {
    Service(E),
    Operation(AlterDiagnostic),
    Column(Diagnostic),
}

pub(crate) trait AlterWriter {
    type Error;

    fn has_vector_extra_info(&self) -> Result<bool, Self::Error>;
    fn begin_key(&mut self, replace: bool) -> Result<(), Self::Error>;
    fn prepare_member(&mut self, name: &[u8]) -> Result<Option<AlterMember>, Self::Error>;
    fn append_member(&mut self) -> Result<(), Self::Error>;
    fn submit_key(&mut self) -> Result<(), Self::Error>;
    fn drop_key(&mut self) -> Result<(), Self::Error>;
}

fn check_drop_target(
    without_primary: bool,
    implicit_partition_key: bool,
) -> Result<(), AlterDiagnostic> {
    if without_primary {
        Err(AlterDiagnostic::MissingPrimary)
    } else if implicit_partition_key {
        Err(AlterDiagnostic::ImplicitPartitionKey)
    } else {
        Ok(())
    }
}

fn check_vector_info<E>(has_extra_info: Result<bool, E>) -> Result<(), AlterError<E>> {
    if has_extra_info.map_err(AlterError::Service)? {
        Err(AlterError::Operation(AlterDiagnostic::VectorExtraInfo))
    } else {
        Ok(())
    }
}

pub(crate) fn alter<'a, W: AlterWriter>(
    context: AlterContext,
    action: AlterAction,
    names: impl ExactSizeIterator<Item = &'a [u8]>,
    writer: &mut W,
) -> Result<(), AlterError<W::Error>> {
    use AlterAction::*;
    use AlterDiagnostic::*;
    use AlterError::{Column, Operation, Service};

    match action {
        Add if context.with_primary => return Err(Operation(AlreadyExists)),
        Add => {}
        Replace if context.without_primary => return Err(Operation(MissingPrimary)),
        Replace => check_vector_info(writer.has_vector_extra_info())?,
        Drop | DropForReplacement | DropInCompound => {
            if context.heap {
                return Err(Operation(HeapDrop));
            }
            check_drop_target(context.without_primary, context.implicit_partition_key)
                .map_err(Operation)?;
            return match action {
                DropInCompound => Err(Operation(CompoundDrop)),
                DropForReplacement => Ok(()),
                _ => writer.drop_key().map_err(Service),
            };
        }
    }

    writer
        .begin_key(matches!(action, Replace))
        .map_err(Service)?;
    if names.len() > context.max_columns {
        return Err(Column(Diagnostic::TooMany));
    }
    for name in names {
        let member = writer
            .prepare_member(name)
            .map_err(Service)?
            .ok_or(Operation(MissingColumn))?;
        column_type(member.column_type).map_err(Column)?;
        if member.duplicate {
            return Err(Column(Diagnostic::Duplicate));
        }
        writer.append_member().map_err(Service)?;
    }
    writer.submit_key().map_err(Service)
}

pub(crate) enum ExecutionChange {
    Add {
        with_primary: bool,
        indexes: i64,
        index_limit: i64,
        auxiliary_tables: i64,
        auxiliary_limit: i64,
    },
    Replace {
        without_primary: bool,
    },
    Drop {
        without_primary: bool,
        implicit_partition_key: bool,
        foreign_keys: usize,
    },
}

pub(crate) struct ForeignKey {
    pub references_table: bool,
    pub child_columns: usize,
}

pub(crate) trait ExecutionCatalog {
    type Error;

    fn has_vector_extra_info(&self) -> Result<bool, Self::Error>;
    fn foreign_key(&self, index: usize) -> ForeignKey;
    fn child_column_is_rowkey(
        &self,
        foreign_key: usize,
        column: usize,
    ) -> Result<bool, Self::Error>;
}

#[derive(Clone, Copy)]
pub(crate) enum ChangeAction {
    Add,
    Replace,
    Drop,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Task {
    Add,
    Replace,
    Drop,
    Redefine,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TaskError<E> {
    Catalog(E),
    Heap,
    Compound,
    MultiplePrimaryKeys,
}

pub(crate) struct ColumnChange {
    pub modify: bool,
    pub declares_primary_key: bool,
}

pub(crate) fn route_task<E>(
    action: ChangeAction,
    has_task: bool,
    heap: bool,
    column_changes: impl IntoIterator<Item = Result<ColumnChange, E>>,
) -> Result<Task, TaskError<E>> {
    match action {
        ChangeAction::Add if heap => Err(TaskError::Heap),
        ChangeAction::Add if !has_task => Ok(Task::Add),
        ChangeAction::Add => {
            for change in column_changes {
                let change = change.map_err(TaskError::Catalog)?;
                if !change.modify {
                    return Err(TaskError::Compound);
                }
                if change.declares_primary_key {
                    return Err(TaskError::MultiplePrimaryKeys);
                }
            }
            Ok(Task::Redefine)
        }
        _ if has_task => Err(TaskError::Compound),
        ChangeAction::Replace if heap => Err(TaskError::Heap),
        ChangeAction::Replace => Ok(Task::Replace),
        ChangeAction::Drop => Ok(Task::Drop),
    }
}

pub(crate) enum Application {
    Drop,
    Set,
    SetDuringRedefinition,
}

pub(crate) enum ApplicationError {
    InvalidMembers,
    TooManyMembers,
}

pub(crate) fn plan_application(
    action: ChangeAction,
    members: usize,
    max_members: usize,
    alters_columns: bool,
) -> Result<Application, ApplicationError> {
    match action {
        ChangeAction::Drop if members == 0 => Ok(Application::Drop),
        ChangeAction::Drop => Err(ApplicationError::InvalidMembers),
        _ if members == 0 => Err(ApplicationError::InvalidMembers),
        _ if members > max_members => Err(ApplicationError::TooManyMembers),
        ChangeAction::Add if alters_columns => Ok(Application::SetDuringRedefinition),
        ChangeAction::Add | ChangeAction::Replace => Ok(Application::Set),
    }
}

pub(crate) fn validate_execution<C: ExecutionCatalog>(
    change: ExecutionChange,
    catalog: &C,
) -> Result<(), AlterError<C::Error>> {
    use AlterDiagnostic::*;
    use AlterError::{Operation, Service};

    match change {
        ExecutionChange::Add {
            indexes,
            index_limit,
            auxiliary_tables,
            auxiliary_limit,
            ..
        } if crate::index_definition::index_capacity_exhausted(
            indexes, index_limit, auxiliary_tables, auxiliary_limit,
        ) => {
            Err(Operation(IndexLimit))
        }
        ExecutionChange::Add {
            with_primary: true, ..
        } => Err(Operation(AlreadyExists)),
        ExecutionChange::Replace {
            without_primary: true,
        } => Err(Operation(MissingReplacementKey)),
        ExecutionChange::Add { .. } | ExecutionChange::Replace { .. } => Ok(()),
        ExecutionChange::Drop {
            without_primary,
            implicit_partition_key,
            foreign_keys,
        } => {
            check_drop_target(without_primary, implicit_partition_key).map_err(Operation)?;
            check_vector_info(catalog.has_vector_extra_info())?;
            'foreign_keys: for index in 0..foreign_keys {
                let key = catalog.foreign_key(index);
                if !key.references_table {
                    for column in 0..key.child_columns {
                        if !catalog
                            .child_column_is_rowkey(index, column)
                            .map_err(Service)?
                        {
                            continue 'foreign_keys;
                        }
                    }
                }
                return Err(Operation(ForeignKey));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_task_conflicts_are_reported_in_statement_order() {
        let modification = || {
            Ok::<_, ()>(ColumnChange {
                modify: true,
                declares_primary_key: false,
            })
        };
        let incompatible = || {
            Ok::<_, ()>(ColumnChange {
                modify: false,
                declares_primary_key: true,
            })
        };
        let untouched = || -> Result<ColumnChange, ()> { panic!("columns are not needed") };

        assert_eq!(
            route_task(ChangeAction::Add, true, false, [modification()]),
            Ok(Task::Redefine)
        );
        assert_eq!(
            route_task(ChangeAction::Add, true, false, [incompatible(), Err(())]),
            Err(TaskError::Compound)
        );
        assert_eq!(
            route_task(
                ChangeAction::Add,
                true,
                true,
                std::iter::once_with(untouched)
            ),
            Err(TaskError::Heap)
        );
        assert_eq!(
            route_task(
                ChangeAction::Replace,
                true,
                true,
                std::iter::once_with(untouched)
            ),
            Err(TaskError::Compound)
        );
    }

    #[test]
    fn adding_a_primary_key_defers_rebuild_only_with_column_changes() {
        assert!(matches!(
            plan_application(ChangeAction::Add, 1, 64, true),
            Ok(Application::SetDuringRedefinition)
        ));
        assert!(matches!(
            plan_application(ChangeAction::Replace, 1, 64, true),
            Ok(Application::Set)
        ));
        assert!(matches!(
            plan_application(ChangeAction::Replace, 65, 64, true),
            Err(ApplicationError::TooManyMembers)
        ));
    }

    #[test]
    fn alter_primary_admission_precedes_column_binding() {
        struct Table;
        impl AlterWriter for Table {
            type Error = ();

            fn has_vector_extra_info(&self) -> Result<bool, ()> {
                Ok(true)
            }
            fn begin_key(&mut self, _: bool) -> Result<(), ()> {
                panic!("a rejected operation must not allocate a key")
            }
            fn prepare_member(&mut self, _: &[u8]) -> Result<Option<AlterMember>, ()> {
                unreachable!()
            }
            fn append_member(&mut self) -> Result<(), ()> {
                unreachable!()
            }
            fn submit_key(&mut self) -> Result<(), ()> {
                unreachable!()
            }
            fn drop_key(&mut self) -> Result<(), ()> {
                panic!("a rejected operation must not drop the current key")
            }
        }

        let existing_key = || AlterContext {
            with_primary: true,
            without_primary: false,
            heap: false,
            implicit_partition_key: true,
            max_columns: 64,
        };
        let missing_column = [b"absent".as_slice()];
        for (action, expected) in [
            (AlterAction::Add, AlterDiagnostic::AlreadyExists),
            (AlterAction::Replace, AlterDiagnostic::VectorExtraInfo),
            (
                AlterAction::DropInCompound,
                AlterDiagnostic::ImplicitPartitionKey,
            ),
        ] {
            assert_eq!(
                alter(
                    existing_key(),
                    action,
                    missing_column.into_iter(),
                    &mut Table
                ),
                Err(AlterError::Operation(expected))
            );
        }
    }

    #[test]
    fn execution_drop_requires_every_child_column_to_be_a_rowkey() {
        struct Catalog<'a>(&'a [bool]);
        impl ExecutionCatalog for Catalog<'_> {
            type Error = ();

            fn has_vector_extra_info(&self) -> Result<bool, ()> {
                Ok(false)
            }

            fn foreign_key(&self, _: usize) -> ForeignKey {
                ForeignKey {
                    references_table: false,
                    child_columns: 3,
                }
            }

            fn child_column_is_rowkey(&self, _: usize, column: usize) -> Result<bool, ()> {
                self.0.get(column).copied().ok_or(())
            }
        }

        let drop_key = || ExecutionChange::Drop {
            without_primary: false,
            implicit_partition_key: false,
            foreign_keys: 1,
        };
        assert_eq!(
            validate_execution(drop_key(), &Catalog(&[true, false])),
            Ok(())
        );
        assert_eq!(
            validate_execution(drop_key(), &Catalog(&[true, true, true])),
            Err(AlterError::Operation(AlterDiagnostic::ForeignKey))
        );
    }

    #[test]
    fn declared_index_key_checks_total_bytes_before_finishing_a_column() {
        struct Key {
            finished: Vec<u64>,
        }
        impl Writer for Key {
            type Error = ();
            fn member(&self, slot: usize) -> Result<Member, ()> {
                Ok(Member {
                    id: slot as u64,
                    column_type: TypeFacts {
                        forbid_lob: false,
                        extension: false,
                        json: false,
                        geometry: false,
                        collection: false,
                        generated: false,
                    },
                    already_rowkey: false,
                    string: true,
                    string_lob: false,
                })
            }
            fn install(
                &mut self,
                _id: u64,
                _position: Option<usize>,
                _measure: bool,
            ) -> Result<i64, ()> {
                Ok(10)
            }
            fn finish_member(&mut self, id: u64, _record_rowkey: bool) -> Result<bool, ()> {
                self.finished.push(id);
                Ok(id == 1)
            }
            fn apply_options(&mut self) -> Result<(), ()> {
                panic!("the second column must fail")
            }
        }
        let mut key = Key { finished: vec![] };
        let context = Context {
            members: 2,
            rowkeys: 0,
            max_columns: 64,
            max_bytes: 19,
            layout: Layout::Index,
        };
        assert!(matches!(
            apply(context, &mut key),
            Err(Error::Member {
                slot: 1,
                diagnostic: Diagnostic::TooLong
            })
        ));
        assert_eq!(key.finished, [0]);
    }
}
