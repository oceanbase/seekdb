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

use crate::alter_online_execution::ForeignKey;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexAction {
    Add { supports_empty_table: bool },
    Rebuild,
    Drop,
    Other,
}

pub(crate) struct IndexBuild {
    pub primary: bool,
    pub vector: bool,
    pub has_document_rowkey: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValidationKind {
    Check,
    NotNull,
    ForeignKey,
}

pub(crate) struct ForeignKeyObject {
    pub id: Option<u64>,
    pub parent_to_lock: Option<u64>,
}

pub(crate) trait IndexTasks {
    type Error;

    fn index_count(&self) -> usize;
    fn index_action(&self, slot: usize) -> Result<IndexAction, Self::Error>;
    fn last_schema_version(&self) -> Result<i64, Self::Error>;
    fn store_index_version(&mut self, slot: usize, version: i64) -> Result<(), Self::Error>;
    fn collect_tablets(&mut self, increments: bool) -> Result<(), Self::Error>;
    fn index_build(&self, slot: usize) -> IndexBuild;
    fn indexes_applied_by_alter(&self) -> bool;
    fn build_index(&mut self, slot: usize, use_snapshot: bool) -> Result<(), Self::Error>;
    fn drop_index(&mut self, slot: usize) -> Result<(), Self::Error>;
}

pub(crate) fn all_indexes_support_empty_table<T: IndexTasks>(
    transaction: &T,
) -> Result<bool, T::Error> {
    let count = transaction.index_count();
    for slot in 0..count {
        if !matches!(
            transaction.index_action(slot)?,
            IndexAction::Add {
                supports_empty_table: true
            }
        ) {
            return Ok(false);
        }
    }
    Ok(count > 0)
}

pub(crate) fn store_index_versions<T: IndexTasks>(transaction: &mut T) -> Result<(), T::Error> {
    let version = transaction.last_schema_version()?;
    for slot in 0..transaction.index_count() {
        if matches!(transaction.index_action(slot)?, IndexAction::Add { .. }) {
            transaction.store_index_version(slot, version)?;
        }
    }
    Ok(())
}

pub(crate) fn submit_index_tasks<T: IndexTasks>(
    transaction: &mut T,
    include_increments: bool,
    include_decrements: bool,
) -> Result<(), T::Error> {
    let count = transaction.index_count();
    if count == 0 {
        return Ok(());
    }
    if include_increments {
        transaction.collect_tablets(true)?;
    }
    if include_decrements {
        transaction.collect_tablets(false)?;
    }
    for slot in 0..count {
        match transaction.index_action(slot)? {
            IndexAction::Add { .. } | IndexAction::Rebuild => {
                let index = transaction.index_build(slot);
                if !index.primary && !index.vector {
                    transaction.build_index(slot, index.has_document_rowkey)?;
                }
            }
            IndexAction::Drop if !transaction.indexes_applied_by_alter() => {
                transaction.drop_index(slot)?;
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) trait ValidationTasks {
    type Error;

    fn constraint_count(&self) -> usize;
    fn constraint_needs_validation(&self, slot: usize) -> Result<bool, Self::Error>;
    fn record_constraint_response(&mut self) -> Result<u64, Self::Error>;
    fn validates_new_not_null_column(&mut self) -> Result<bool, Self::Error>;
    fn record_schema_version(&mut self);
    fn copied_foreign_key_count(&self) -> usize;
    fn copied_foreign_key(&self) -> ForeignKey;
    fn foreign_key_object_count(&self) -> usize;
    fn matching_foreign_key(&self, slot: usize) -> Option<ForeignKeyObject>;
    fn prepare_parent(&mut self, id: u64) -> Result<(), Self::Error>;
    fn create_task(&mut self, kind: ValidationKind, object_id: u64) -> Result<(), Self::Error>;
    fn bind_lock_owner(&mut self) -> Result<(), Self::Error>;
    fn lock_parent(&mut self) -> Result<(), Self::Error>;
    fn lock_child(&mut self) -> Result<(), Self::Error>;
    fn record_task(&mut self) -> Result<(), Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ValidationError<E> {
    Catalog(E),
    InvalidForeignKeyCount,
    MissingForeignKey,
}

pub(crate) fn validate_constraint<T: ValidationTasks>(transaction: &mut T) -> Result<(), T::Error> {
    let mut needs_validation = false;
    for slot in 0..transaction.constraint_count() {
        if transaction.constraint_needs_validation(slot)? {
            needs_validation = true;
            break;
        }
    }
    let id = transaction.record_constraint_response()?;
    if needs_validation {
        let kind = if transaction.validates_new_not_null_column()? {
            ValidationKind::NotNull
        } else {
            ValidationKind::Check
        };
        submit_validation(transaction, kind, id, false)?;
    }
    Ok(())
}

pub(crate) fn validate_foreign_key<T: ValidationTasks>(
    transaction: &mut T,
) -> Result<(), ValidationError<T::Error>> {
    if transaction.copied_foreign_key_count() != 1 {
        return Err(ValidationError::InvalidForeignKeyCount);
    }
    transaction.record_schema_version();
    if !transaction.copied_foreign_key().defers_activation() {
        return Ok(());
    }
    for slot in 0..transaction.foreign_key_object_count() {
        if let Some(key) = transaction.matching_foreign_key(slot) {
            if let Some(parent) = key.parent_to_lock {
                transaction
                    .prepare_parent(parent)
                    .map_err(ValidationError::Catalog)?;
            }
            let id = key.id.ok_or(ValidationError::MissingForeignKey)?;
            return submit_validation(
                transaction,
                ValidationKind::ForeignKey,
                id,
                key.parent_to_lock.is_some(),
            )
            .map_err(ValidationError::Catalog);
        }
    }
    Err(ValidationError::MissingForeignKey)
}

fn submit_validation<T: ValidationTasks>(
    transaction: &mut T,
    kind: ValidationKind,
    id: u64,
    parent_lock: bool,
) -> Result<(), T::Error> {
    transaction.create_task(kind, id)?;
    transaction.bind_lock_owner()?;
    if parent_lock {
        transaction.lock_parent()?;
    }
    transaction.lock_child()?;
    transaction.record_task()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Event {
        Version,
        Index(usize),
        PersistVersion(usize, i64),
        Tablets(bool),
        Build(usize, bool),
        Drop(usize),
        Constraint(usize),
        ConstraintResponse,
        NotNullPlan,
        SchemaVersion,
        ForeignKey(usize),
        ParentVersion(u64),
        Create(ValidationKind, u64),
        Owner,
        ParentLock,
        ChildLock,
        Record,
    }

    #[derive(Default)]
    struct Trace {
        events: RefCell<Vec<Event>>,
        indexes: Vec<Option<IndexAction>>,
        indexes_applied: bool,
        fk: Option<ForeignKeyObject>,
        fk_count: usize,
        fk_validates: bool,
        fail_parent: bool,
    }

    impl Trace {
        fn note(&self, event: Event) {
            self.events.borrow_mut().push(event);
        }
    }

    impl IndexTasks for Trace {
        type Error = Event;

        fn index_count(&self) -> usize {
            self.indexes.len()
        }

        fn index_action(&self, slot: usize) -> Result<IndexAction, Event> {
            self.note(Event::Index(slot));
            self.indexes[slot].ok_or(Event::Index(slot))
        }

        fn last_schema_version(&self) -> Result<i64, Event> {
            self.note(Event::Version);
            Ok(8)
        }

        fn store_index_version(&mut self, slot: usize, version: i64) -> Result<(), Event> {
            self.note(Event::PersistVersion(slot, version));
            Ok(())
        }

        fn collect_tablets(&mut self, increments: bool) -> Result<(), Event> {
            self.note(Event::Tablets(increments));
            Ok(())
        }

        fn index_build(&self, slot: usize) -> IndexBuild {
            IndexBuild {
                primary: false,
                vector: slot == 1,
                has_document_rowkey: slot == 0,
            }
        }

        fn indexes_applied_by_alter(&self) -> bool {
            self.indexes_applied
        }

        fn build_index(&mut self, slot: usize, use_snapshot: bool) -> Result<(), Event> {
            self.note(Event::Build(slot, use_snapshot));
            Ok(())
        }

        fn drop_index(&mut self, slot: usize) -> Result<(), Event> {
            self.note(Event::Drop(slot));
            Ok(())
        }
    }

    impl ValidationTasks for Trace {
        type Error = Event;

        fn constraint_count(&self) -> usize {
            3
        }

        fn constraint_needs_validation(&self, slot: usize) -> Result<bool, Event> {
            self.note(Event::Constraint(slot));
            Ok(slot == 1)
        }

        fn record_constraint_response(&mut self) -> Result<u64, Event> {
            self.note(Event::ConstraintResponse);
            Ok(3)
        }

        fn validates_new_not_null_column(&mut self) -> Result<bool, Event> {
            self.note(Event::NotNullPlan);
            Ok(false)
        }

        fn record_schema_version(&mut self) {
            self.note(Event::SchemaVersion);
        }

        fn copied_foreign_key_count(&self) -> usize {
            self.fk_count
        }

        fn copied_foreign_key(&self) -> ForeignKey {
            ForeignKey {
                checks_enabled: self.fk_validates,
                needs_validation: true,
                validates: true,
                changes_state: false,
                changes_validation: false,
            }
        }

        fn foreign_key_object_count(&self) -> usize {
            2
        }

        fn matching_foreign_key(&self, slot: usize) -> Option<ForeignKeyObject> {
            self.note(Event::ForeignKey(slot));
            if slot == 1 {
                self.fk.as_ref().map(|key| ForeignKeyObject {
                    id: key.id,
                    parent_to_lock: key.parent_to_lock,
                })
            } else {
                None
            }
        }

        fn prepare_parent(&mut self, id: u64) -> Result<(), Event> {
            self.note(Event::ParentVersion(id));
            Ok(())
        }

        fn create_task(&mut self, kind: ValidationKind, object_id: u64) -> Result<(), Event> {
            self.note(Event::Create(kind, object_id));
            Ok(())
        }

        fn bind_lock_owner(&mut self) -> Result<(), Event> {
            self.note(Event::Owner);
            Ok(())
        }

        fn lock_parent(&mut self) -> Result<(), Event> {
            self.note(Event::ParentLock);
            if self.fail_parent {
                Err(Event::ParentLock)
            } else {
                Ok(())
            }
        }

        fn lock_child(&mut self) -> Result<(), Event> {
            self.note(Event::ChildLock);
            Ok(())
        }

        fn record_task(&mut self) -> Result<(), Event> {
            self.note(Event::Record);
            Ok(())
        }
    }

    #[test]
    fn probes_empty_tables_only_for_nonempty_lists_of_supported_adds() {
        let mut trace = Trace::default();
        assert_eq!(all_indexes_support_empty_table(&trace), Ok(false));
        let ordinary = Some(IndexAction::Add {
            supports_empty_table: true,
        });
        let special = Some(IndexAction::Add {
            supports_empty_table: false,
        });
        trace.indexes = vec![ordinary, ordinary];
        assert_eq!(all_indexes_support_empty_table(&trace), Ok(true));
        trace.indexes = vec![ordinary, special, None];
        assert_eq!(all_indexes_support_empty_table(&trace), Ok(false));
        trace.indexes = vec![ordinary, Some(IndexAction::Drop), None];
        assert_eq!(all_indexes_support_empty_table(&trace), Ok(false));
        trace.indexes = vec![ordinary, None, special];
        assert_eq!(
            all_indexes_support_empty_table(&trace),
            Err(Event::Index(1))
        );
    }

    #[test]
    fn records_only_new_index_versions_and_stops_at_an_invalid_action() {
        let mut trace = Trace {
            indexes: vec![
                Some(IndexAction::Add {
                    supports_empty_table: true,
                }),
                Some(IndexAction::Rebuild),
                None,
                Some(IndexAction::Add {
                    supports_empty_table: true,
                }),
            ],
            ..Trace::default()
        };
        assert_eq!(store_index_versions(&mut trace), Err(Event::Index(2)));
        assert_eq!(
            trace.events.into_inner(),
            [
                Event::Version,
                Event::Index(0),
                Event::PersistVersion(0, 8),
                Event::Index(1),
                Event::Index(2),
            ]
        );
    }

    #[test]
    fn submits_index_builds_in_order_after_collecting_changed_tablets() {
        let mut trace = Trace {
            indexes: vec![
                Some(IndexAction::Add {
                    supports_empty_table: false,
                }),
                Some(IndexAction::Rebuild),
                Some(IndexAction::Drop),
            ],
            ..Trace::default()
        };
        assert_eq!(submit_index_tasks(&mut trace, true, true), Ok(()));
        assert_eq!(
            trace.events.into_inner(),
            [
                Event::Tablets(true),
                Event::Tablets(false),
                Event::Index(0),
                Event::Build(0, true),
                Event::Index(1),
                Event::Index(2),
                Event::Drop(2),
            ]
        );
    }

    #[test]
    fn applies_constraint_response_before_creating_validation_task() {
        let mut trace = Trace::default();
        assert_eq!(validate_constraint(&mut trace), Ok(()));
        assert_eq!(
            trace.events.into_inner(),
            [
                Event::Constraint(0),
                Event::Constraint(1),
                Event::ConstraintResponse,
                Event::NotNullPlan,
                Event::Create(ValidationKind::Check, 3),
                Event::Owner,
                Event::ChildLock,
                Event::Record,
            ]
        );
    }

    #[test]
    fn foreign_key_parent_is_locked_before_child_and_prevents_recording_on_failure() {
        let mut trace = Trace {
            fk: Some(ForeignKeyObject {
                id: Some(4),
                parent_to_lock: Some(7),
            }),
            fk_count: 1,
            fk_validates: true,
            fail_parent: true,
            ..Trace::default()
        };
        assert_eq!(
            validate_foreign_key(&mut trace),
            Err(ValidationError::Catalog(Event::ParentLock))
        );
        assert_eq!(
            trace.events.into_inner(),
            [
                Event::SchemaVersion,
                Event::ForeignKey(0),
                Event::ForeignKey(1),
                Event::ParentVersion(7),
                Event::Create(ValidationKind::ForeignKey, 4),
                Event::Owner,
                Event::ParentLock,
            ]
        );

        let mut trace = Trace {
            fk_count: 1,
            ..Trace::default()
        };
        assert_eq!(validate_foreign_key(&mut trace), Ok(()));
        assert_eq!(trace.events.into_inner(), [Event::SchemaVersion]);
    }
}
