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

use crate::alter_table_tasks::{Task, Work};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConstraintAction {
    Add,
    ChangeState,
    Drop,
    Unknown,
}

pub(crate) struct Constraints {
    pub action: ConstraintAction,
    pub only_columns: bool,
    pub count: usize,
    pub columns: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum Constraint {
    Other,
    NotNull {
        count: usize,
        column: Option<u64>,
        validate: bool,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum ConstraintColumn {
    New,
    Existing {
        id: u64,
        renamed: bool,
        modify: bool,
        decimal_int: bool,
        numeric_target: bool,
    },
}

pub(crate) trait ConstraintCatalog {
    fn constraint(&self, slot: usize) -> Option<Constraint>;
    fn column(&self, slot: usize) -> Option<ConstraintColumn>;
}

pub(crate) struct Encoding {
    pub charset: i32,
    pub collation: Option<i32>,
    pub original_collation: i32,
}

pub(crate) struct CharacterColumn {
    pub id: u64,
    pub convertible: bool,
}

pub(crate) trait CharacterCatalog {
    type Error;

    fn encoding(&self) -> Encoding;
    fn apply_default_collation(&mut self, charset: i32) -> i32;
    fn valid_collation(&self, charset: i32, collation: i32) -> bool;
    fn column(&self, slot: usize) -> Option<CharacterColumn>;
    fn in_foreign_key(&self, id: u64) -> bool;
    fn in_partition_key(&self, id: u64) -> Result<bool, Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    Catalog(E),
    InvalidSchema,
    ConflictingActions,
    ConflictingConstraint,
    CollationMismatch,
    ForeignKeyEncoding,
}

pub(crate) enum Partition {
    Repartition,
    Edit,
}

pub(crate) fn route<C>(
    catalog: &mut C,
    task: &mut Task,
    partition: Option<Partition>,
    constraints: Option<&Constraints>,
    convert: Option<usize>,
) -> Result<(), Error<C::Error>>
where
    C: ConstraintCatalog + CharacterCatalog,
{
    if let Some(partition) = partition {
        if task.work() != Work::Metadata {
            return Err(Error::ConflictingActions);
        }
        *task = match partition {
            Partition::Repartition => Task::PartitionBy,
            Partition::Edit => Task::Normal,
        };
    }

    if let Some(constraints) = constraints {
        route_constraints(catalog, constraints, task).map_err(|error| match error {
            ConstraintError::InvalidSchema => Error::InvalidSchema,
            ConstraintError::Conflicting => Error::ConflictingConstraint,
        })?;
    }

    if let Some(count) = convert {
        route_character(catalog, count, task)?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum ConstraintError {
    InvalidSchema,
    Conflicting,
}

fn route_constraints<C: ConstraintCatalog>(
    catalog: &C,
    request: &Constraints,
    task: &mut Task,
) -> Result<(), ConstraintError> {
    if request.action == ConstraintAction::Unknown {
        return Err(ConstraintError::InvalidSchema);
    }
    if request.action == ConstraintAction::Drop {
        if *task == Task::Drop {
            return Ok(());
        }
        if *task == Task::Modify && modifies_decimal_columns(catalog, request.columns)? {
            return Ok(());
        }
        if task.work() != Work::Metadata {
            return Err(ConstraintError::Conflicting);
        }
        *task = Task::Normal;
        return Ok(());
    }

    let renamed = renamed_column(catalog, request.columns, None)?;
    let renames_constrained_column = renamed && renames_its_not_null_column(catalog, request)?;
    if (matches!(task, Task::Modify | Task::Redefinition) && !renamed) || renames_constrained_column
    {
        *task = Task::Redefinition;
    } else if task.work() != Work::Metadata {
        return Err(ConstraintError::Conflicting);
    } else if renamed {
        *task = Task::ChangeColumnName;
        return Err(ConstraintError::Conflicting);
    } else if request.count > 1
        && modifies_multiple_not_null(request, |slot| catalog.constraint(slot))?
    {
        *task = Task::Redefinition;
    } else {
        *task = Task::Normal;
    }
    Ok(())
}

fn renamed_column<C: ConstraintCatalog>(
    catalog: &C,
    columns: usize,
    except: Option<u64>,
) -> Result<bool, ConstraintError> {
    for slot in 0..columns {
        if let ConstraintColumn::Existing {
            id, renamed: true, ..
        } = catalog.column(slot).ok_or(ConstraintError::InvalidSchema)?
        {
            if except != Some(id) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn renames_its_not_null_column<C: ConstraintCatalog>(
    catalog: &C,
    request: &Constraints,
) -> Result<bool, ConstraintError> {
    if request.action == ConstraintAction::Add && request.only_columns && request.count == 1 {
        if let Constraint::NotNull { column, .. } = catalog
            .constraint(0)
            .ok_or(ConstraintError::InvalidSchema)?
        {
            // A newly allocated ID cannot equal the ID of an existing column.
            return renamed_column(catalog, request.columns, column)
                .map(|other_renamed| !other_renamed);
        }
    }
    Ok(false)
}

fn modifies_decimal_columns<C: ConstraintCatalog>(
    catalog: &C,
    columns: usize,
) -> Result<bool, ConstraintError> {
    for slot in 0..columns {
        if !matches!(
            catalog.column(slot).ok_or(ConstraintError::InvalidSchema)?,
            ConstraintColumn::Existing {
                modify: true,
                decimal_int: true,
                numeric_target: true,
                ..
            }
        ) {
            return Ok(false);
        }
    }
    Ok(columns > 0)
}

fn modifies_multiple_not_null(
    request: &Constraints,
    mut constraint: impl FnMut(usize) -> Option<Constraint>,
) -> Result<bool, ConstraintError> {
    if request.action != ConstraintAction::Add || !request.only_columns {
        return Ok(false);
    }
    for slot in 0..request.count {
        match constraint(slot).ok_or(ConstraintError::InvalidSchema)? {
            Constraint::NotNull { count, .. } if count != 1 => {
                return Err(ConstraintError::InvalidSchema)
            }
            Constraint::NotNull {
                column: Some(_), ..
            } => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

#[derive(Default)]
pub(crate) struct NotNullValidation {
    pub on_new_columns: bool,
    pub on_existing_columns: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ValidationError {
    InvalidSchema,
    MixedActions,
}

pub(crate) enum DeferralRoute {
    Inplace,
    Copy,
}

pub(crate) trait NotNullDeferral {
    fn prepare_inplace(&mut self) -> Option<u64>;
    fn constraint_count(&self) -> usize;
    fn constraint_column(&self, slot: usize) -> Option<u64>;
    fn column_count(&self) -> usize;
    fn column_id(&self, slot: usize) -> Option<u64>;
    fn clear_validation(&mut self, slot: usize);
}

pub(crate) fn defer_not_null(
    schema: &mut impl NotNullDeferral, route: DeferralRoute,
) -> Result<(), ValidationError> {
    use ValidationError::InvalidSchema;
    match route {
        DeferralRoute::Inplace => {
            let id = schema.prepare_inplace().ok_or(InvalidSchema)?;
            defer_column(schema, id)
        }
        DeferralRoute::Copy => {
            for slot in 0..schema.constraint_count() {
                let id = schema.constraint_column(slot).ok_or(InvalidSchema)?;
                defer_column(schema, id)?;
            }
            Ok(())
        }
    }
}

fn defer_column(schema: &mut impl NotNullDeferral, id: u64) -> Result<(), ValidationError> {
    use ValidationError::InvalidSchema;
    let mut column = None;
    for slot in 0..schema.column_count() {
        if schema.column_id(slot).ok_or(InvalidSchema)? == id {
            column = Some(slot);
        }
    }
    schema.clear_validation(column.ok_or(InvalidSchema)?);
    Ok(())
}

pub(crate) fn not_null_validation(
    request: &Constraints,
    mut constraint: impl FnMut(usize) -> Option<Constraint>,
    validation: &mut NotNullValidation,
) -> Result<(), ValidationError> {
    match request.count {
        0 => Ok(()),
        1 => {
            if let Constraint::NotNull {
                count,
                column,
                validate,
            } = constraint(0).ok_or(ValidationError::InvalidSchema)?
            {
                if count != 1 {
                    return Err(ValidationError::InvalidSchema);
                }
                if validate {
                    validation.on_new_columns = column.is_none();
                    validation.on_existing_columns = column.is_some();
                }
            }
            Ok(())
        }
        _ => {
            let result = (|| {
                for slot in 0..request.count {
                    if let Constraint::NotNull { count, column, .. } =
                        constraint(slot).ok_or(ValidationError::InvalidSchema)?
                    {
                        if count != 1 {
                            return Err(ValidationError::InvalidSchema);
                        }
                        if column.is_some() {
                            if !modifies_multiple_not_null(request, &mut constraint)
                                .map_err(|_| ValidationError::InvalidSchema)?
                            {
                                return Err(ValidationError::MixedActions);
                            }
                            validation.on_existing_columns = true;
                        }
                    }
                }
                Ok(())
            })();
            validation.on_new_columns = !validation.on_existing_columns;
            result
        }
    }
}

fn route_character<C: CharacterCatalog>(
    catalog: &mut C,
    columns: usize,
    task: &mut Task,
) -> Result<(), Error<C::Error>> {
    let encoding = catalog.encoding();
    let collation = match encoding.collation {
        None => catalog.apply_default_collation(encoding.charset),
        Some(collation) if catalog.valid_collation(encoding.charset, collation) => collation,
        Some(_) => return Err(Error::CollationMismatch),
    };
    if collation == encoding.original_collation {
        return Ok(());
    }
    if task.work() != Work::Metadata {
        return Err(Error::ConflictingActions);
    }

    let mut partition_key = false;
    let result = (|| {
        for slot in 0..columns {
            let column = catalog.column(slot).ok_or(Error::InvalidSchema)?;
            if column.convertible {
                if catalog.in_foreign_key(column.id) {
                    return Err(Error::ForeignKeyEncoding);
                }
                // Partition membership of the last convertible column controls the task.
                partition_key = false;
                partition_key = catalog
                    .in_partition_key(column.id)
                    .map_err(Error::Catalog)?;
            }
        }
        Ok(())
    })();
    *task = if partition_key {
        Task::PartitionBy
    } else {
        Task::ConvertCharacter
    };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Deferral {
        constraints: Vec<Option<u64>>,
        columns: Vec<Option<u64>>,
        prepared: bool,
        cleared: Vec<usize>,
    }

    impl NotNullDeferral for Deferral {
        fn prepare_inplace(&mut self) -> Option<u64> {
            self.prepared = true;
            self.constraint_column(0)
        }

        fn constraint_count(&self) -> usize {
            self.constraints.len()
        }

        fn constraint_column(&self, slot: usize) -> Option<u64> {
            self.constraints.get(slot).copied().flatten()
        }

        fn column_count(&self) -> usize {
            self.columns.len()
        }

        fn column_id(&self, slot: usize) -> Option<u64> {
            self.columns[slot]
        }

        fn clear_validation(&mut self, slot: usize) {
            self.cleared.push(slot);
        }
    }

    #[test]
    fn defers_inplace_and_copy_validation_for_the_same_column_id() {
        let mut schema = Deferral {
            constraints: vec![Some(8), Some(11)],
            columns: vec![Some(8), Some(11), Some(8)],
            prepared: false,
            cleared: Vec::new(),
        };
        assert_eq!(defer_not_null(&mut schema, DeferralRoute::Copy), Ok(()));
        assert!(!schema.prepared);
        assert_eq!(schema.cleared, [2, 1]);

        schema.cleared.clear();
        assert_eq!(defer_not_null(&mut schema, DeferralRoute::Inplace), Ok(()));
        assert!(schema.prepared);
        assert_eq!(schema.cleared, [2]);
    }

    #[test]
    fn reports_missing_entries_at_the_original_point_in_deferral() {
        let mut schema = Deferral {
            constraints: vec![Some(8), None],
            columns: vec![Some(8), Some(11)],
            prepared: false,
            cleared: Vec::new(),
        };
        assert_eq!(defer_not_null(&mut schema, DeferralRoute::Copy), Err(ValidationError::InvalidSchema));
        assert_eq!(schema.cleared, [0]);

        for columns in [vec![Some(8), None], vec![Some(11)]] {
            schema.columns = columns;
            schema.cleared.clear();
            assert_eq!(defer_not_null(&mut schema, DeferralRoute::Inplace), Err(ValidationError::InvalidSchema));
            assert!(schema.prepared);
            assert!(schema.cleared.is_empty());
        }
    }

    #[derive(Default)]
    struct TestCatalog {
        encoding_reads: std::cell::Cell<usize>,
        default_applied: bool,
        foreign_column: Option<u64>,
        invalid_partition: Option<u64>,
        constraint: Option<Constraint>,
        requested_column: Option<ConstraintColumn>,
    }

    impl ConstraintCatalog for TestCatalog {
        fn constraint(&self, _: usize) -> Option<Constraint> {
            self.constraint
        }

        fn column(&self, _: usize) -> Option<ConstraintColumn> {
            Some(self.requested_column.unwrap_or(ConstraintColumn::New))
        }
    }

    impl CharacterCatalog for TestCatalog {
        type Error = &'static str;

        fn encoding(&self) -> Encoding {
            self.encoding_reads.set(self.encoding_reads.get() + 1);
            Encoding {
                charset: 1,
                collation: None,
                original_collation: 1,
            }
        }

        fn apply_default_collation(&mut self, _: i32) -> i32 {
            self.default_applied = true;
            2
        }

        fn valid_collation(&self, _: i32, _: i32) -> bool {
            true
        }

        fn column(&self, slot: usize) -> Option<CharacterColumn> {
            Some(CharacterColumn {
                id: slot as u64,
                convertible: true,
            })
        }

        fn in_foreign_key(&self, id: u64) -> bool {
            self.foreign_column == Some(id)
        }

        fn in_partition_key(&self, id: u64) -> Result<bool, Self::Error> {
            if self.invalid_partition == Some(id) {
                Err("partition membership")
            } else {
                Ok(id == 0)
            }
        }
    }

    #[test]
    fn partition_assigns_the_task_before_charset_conversion_checks_it() {
        let mut catalog = TestCatalog::default();
        let mut task = Task::Empty;
        assert_eq!(
            route(
                &mut catalog,
                &mut task,
                Some(Partition::Repartition),
                None,
                Some(1)
            ),
            Err(Error::ConflictingActions)
        );
        assert_eq!(task, Task::PartitionBy);
        assert!(catalog.default_applied);

        assert_eq!(
            route(
                &mut catalog,
                &mut task,
                Some(Partition::Edit),
                None,
                Some(1)
            ),
            Err(Error::ConflictingActions)
        );
        assert_eq!(catalog.encoding_reads.get(), 1);
    }

    #[test]
    fn character_routing_preserves_order_and_the_task_on_errors() {
        let mut catalog = TestCatalog::default();
        let mut task = Task::Empty;
        assert_eq!(route(&mut catalog, &mut task, None, None, Some(2)), Ok(()));
        assert_eq!(task, Task::ConvertCharacter);

        task = Task::Empty;
        catalog.foreign_column = Some(1);
        assert_eq!(
            route(&mut catalog, &mut task, None, None, Some(2)),
            Err(Error::ForeignKeyEncoding)
        );
        assert_eq!(task, Task::PartitionBy);

        task = Task::Empty;
        catalog.foreign_column = None;
        catalog.invalid_partition = Some(1);
        assert_eq!(
            route(&mut catalog, &mut task, None, None, Some(2)),
            Err(Error::Catalog("partition membership"))
        );
        assert_eq!(task, Task::ConvertCharacter);
    }

    #[test]
    fn validates_not_null_in_the_same_cases_that_route_to_redefinition() {
        let mut catalog = TestCatalog {
            constraint: Some(Constraint::NotNull {
                count: 1,
                column: Some(1),
                validate: true,
            }),
            requested_column: Some(ConstraintColumn::Existing {
                id: 1,
                renamed: false,
                modify: true,
                decimal_int: true,
                numeric_target: true,
            }),
            ..TestCatalog::default()
        };
        let mut request = Constraints {
            action: ConstraintAction::Add,
            only_columns: true,
            count: 2,
            columns: 1,
        };
        let mut task = Task::Empty;
        assert_eq!(
            route(&mut catalog, &mut task, None, Some(&request), None),
            Ok(())
        );
        assert_eq!(task, Task::Redefinition);
        let mut result = NotNullValidation::default();
        assert_eq!(
            not_null_validation(&request, |_| catalog.constraint, &mut result),
            Ok(())
        );
        assert!(result.on_existing_columns);
        assert!(!result.on_new_columns);

        request.action = ConstraintAction::Drop;
        task = Task::Modify;
        assert_eq!(
            route(&mut catalog, &mut task, None, Some(&request), None),
            Ok(())
        );
        assert_eq!(task, Task::Modify);
    }
}
