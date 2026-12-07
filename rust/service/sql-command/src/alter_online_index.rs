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

use crate::index_definition::index_capacity_exhausted;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Ordinary,
    TextOrArray,
    Global,
    Primary,
}

pub(crate) struct Request {
    pub kind: Kind,
    pub internal: bool,
    pub table_partitioned: bool,
    pub index_partitioned: bool,
    pub has_rowkey: bool,
    pub without_primary_key: bool,
    pub indexes: i64,
    pub index_limit: i64,
    pub auxiliary_tables: i64,
    pub auxiliary_limit: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    Current,
    GlobalLocalStorage,
    GlobalStorage,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admission<E> {
    Create,
    SkipPrimary,
    DuplicatePrimary,
    UnsupportedPrimary,
    IndexLimit,
    Conflict(E),
}

pub(crate) fn prepare<E>(
    request: &Request,
    check_conflict: impl FnOnce() -> Result<(), E>,
) -> (Layout, Admission<E>) {
    let storage = match (
        request.kind,
        request.table_partitioned || request.index_partitioned,
    ) {
        (Kind::Global, false) => Layout::GlobalLocalStorage,
        (Kind::Global, true) => Layout::GlobalStorage,
        _ => Layout::Current,
    };
    let admission = if request.kind == Kind::TextOrArray && !request.internal {
        check_conflict().err().map(Admission::Conflict)
    } else {
        None
    };
    let admission = admission.unwrap_or_else(|| {
        if index_capacity_exhausted(
            request.indexes,
            request.index_limit,
            request.auxiliary_tables,
            request.auxiliary_limit,
        ) {
            Admission::IndexLimit
        } else if request.kind != Kind::Primary {
            Admission::Create
        } else if !request.has_rowkey {
            Admission::SkipPrimary
        } else if request.without_primary_key {
            Admission::UnsupportedPrimary
        } else {
            Admission::DuplicatePrimary
        }
    });
    (storage, admission)
}

pub(crate) struct ApplicationRequest {
    pub copy_global_schema: bool,
    pub index_partitioned: bool,
    pub empty_table: bool,
    pub text_or_array: bool,
    pub fulltext: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Step {
    CopyGlobalSchema,
    CopyArgument,
    UseRowkeyDoc,
    GenerateAuxName,
    MarkAvailable,
    BindIndexExpressions,
    LockTable,
    BuildSchema { infer_columns: bool },
    InsertSchema,
    RecordSchemaVersion,
    CreateTablets { table_empty: bool },
    ObtainSnapshot,
    PublishSchema,
}

pub(crate) trait Application {
    type Error;

    fn uses_tablet_sequence(&self) -> Result<bool, Self::Error>;
    fn has_rowkey_doc(&mut self) -> Result<bool, Self::Error>;
    fn has_tablets(&self) -> bool;
    fn apply(&mut self, step: Step) -> Result<(), Self::Error>;
}

pub(crate) fn apply_index<A: Application>(
    application: &mut A,
    request: ApplicationRequest,
) -> Result<(), A::Error> {
    if request.copy_global_schema {
        application.apply(Step::CopyGlobalSchema)?;
    }
    let tablet_sequence = application.uses_tablet_sequence()?;
    application.apply(Step::CopyArgument)?;
    let creates_rowkey_doc =
        tablet_sequence && request.text_or_array && !application.has_rowkey_doc()?;
    if creates_rowkey_doc {
        application.apply(Step::UseRowkeyDoc)?;
    }
    if request.fulltext || creates_rowkey_doc {
        application.apply(Step::GenerateAuxName)?;
    }
    if request.empty_table {
        application.apply(Step::MarkAvailable)?;
    }
    application.apply(Step::BindIndexExpressions)?;
    if creates_rowkey_doc {
        application.apply(Step::LockTable)?;
    }
    application.apply(Step::BuildSchema {
        infer_columns: !request.index_partitioned,
    })?;
    application.apply(Step::InsertSchema)?;
    if request.empty_table {
        application.apply(Step::RecordSchemaVersion)?;
    }
    if application.has_tablets() {
        application.apply(Step::CreateTablets {
            table_empty: request.empty_table,
        })?;
    }
    if creates_rowkey_doc {
        application.apply(Step::ObtainSnapshot)?;
    }
    application.apply(Step::PublishSchema)
}

#[cfg(test)]
mod tests {
    use super::*;

    const APPLICATION: ApplicationRequest = ApplicationRequest {
        copy_global_schema: false,
        index_partitioned: false,
        empty_table: false,
        text_or_array: true,
        fulltext: true,
    };

    struct Writer {
        tablet_sequence: bool,
        rowkey_doc: Result<bool, &'static str>,
        looked_up: bool,
        fail_at: Option<Step>,
        steps: Vec<Step>,
    }

    impl Writer {
        fn new() -> Self {
            Self {
                tablet_sequence: true,
                rowkey_doc: Ok(false),
                looked_up: false,
                fail_at: None,
                steps: Vec::new(),
            }
        }
    }

    impl Application for Writer {
        type Error = &'static str;

        fn uses_tablet_sequence(&self) -> Result<bool, Self::Error> {
            Ok(self.tablet_sequence)
        }

        fn has_rowkey_doc(&mut self) -> Result<bool, Self::Error> {
            self.looked_up = true;
            self.rowkey_doc
        }

        fn has_tablets(&self) -> bool {
            true
        }

        fn apply(&mut self, step: Step) -> Result<(), Self::Error> {
            self.steps.push(step);
            if self.fail_at == Some(step) {
                return Err("write failed");
            }
            Ok(())
        }
    }

    #[test]
    fn creates_and_locks_a_missing_companion_before_publishing_with_a_snapshot() {
        let mut writer = Writer::new();
        assert_eq!(apply_index(&mut writer, APPLICATION), Ok(()));
        assert!(writer.looked_up);
        assert_eq!(
            writer.steps,
            [
                Step::CopyArgument,
                Step::UseRowkeyDoc,
                Step::GenerateAuxName,
                Step::BindIndexExpressions,
                Step::LockTable,
                Step::BuildSchema {
                    infer_columns: true
                },
                Step::InsertSchema,
                Step::CreateTablets { table_empty: false },
                Step::ObtainSnapshot,
                Step::PublishSchema,
            ]
        );
    }

    #[test]
    fn reuses_a_companion_for_multivalue_and_skips_lookup_for_heap_fulltext() {
        let mut writer = Writer::new();
        writer.rowkey_doc = Ok(true);
        let multivalue = ApplicationRequest {
            fulltext: false,
            ..APPLICATION
        };
        assert_eq!(apply_index(&mut writer, multivalue), Ok(()));
        assert!(writer.looked_up);
        assert!(!writer.steps.contains(&Step::GenerateAuxName));
        assert!(!writer.steps.contains(&Step::UseRowkeyDoc));
        assert!(!writer.steps.contains(&Step::ObtainSnapshot));

        let mut writer = Writer::new();
        writer.tablet_sequence = false;
        assert_eq!(apply_index(&mut writer, APPLICATION), Ok(()));
        assert!(!writer.looked_up);
        assert!(writer.steps.contains(&Step::GenerateAuxName));
        assert!(!writer.steps.contains(&Step::LockTable));
        assert!(!writer.steps.contains(&Step::ObtainSnapshot));
    }

    #[test]
    fn stops_on_catalog_and_physical_write_errors() {
        let mut writer = Writer::new();
        writer.rowkey_doc = Err("lookup failed");
        assert_eq!(apply_index(&mut writer, APPLICATION), Err("lookup failed"));
        assert_eq!(writer.steps, [Step::CopyArgument]);

        for failed in [
            Step::CreateTablets { table_empty: false },
            Step::ObtainSnapshot,
        ] {
            let mut writer = Writer::new();
            writer.fail_at = Some(failed);
            assert_eq!(apply_index(&mut writer, APPLICATION), Err("write failed"));
            assert_eq!(writer.steps.last(), Some(&failed));
            assert!(!writer.steps.contains(&Step::PublishSchema));
        }
    }

    const REQUEST: Request = Request {
        kind: Kind::Ordinary,
        internal: false,
        table_partitioned: false,
        index_partitioned: false,
        has_rowkey: false,
        without_primary_key: false,
        indexes: 127,
        index_limit: 128,
        auxiliary_tables: 640,
        auxiliary_limit: 641,
    };

    #[test]
    fn rejects_a_conflicting_task_before_testing_directory_capacity() {
        let request = Request {
            kind: Kind::TextOrArray,
            indexes: 128,
            ..REQUEST
        };
        assert_eq!(
            prepare(&request, || Err(7)),
            (Layout::Current, Admission::Conflict(7))
        );
        assert_eq!(
            prepare(&request, || Ok::<_, ()>(())),
            (Layout::Current, Admission::IndexLimit)
        );
        let internal = Request {
            internal: true,
            ..request
        };
        assert_eq!(
            prepare::<()>(&internal, || panic!("internal index")),
            (Layout::Current, Admission::IndexLimit)
        );
    }

    #[test]
    fn normalizes_global_storage_even_when_admission_fails() {
        let request = Request {
            kind: Kind::Global,
            auxiliary_tables: 641,
            ..REQUEST
        };
        assert_eq!(
            prepare::<()>(&request, || panic!("global index")),
            (Layout::GlobalLocalStorage, Admission::IndexLimit)
        );
        let request = Request {
            table_partitioned: true,
            auxiliary_tables: 0,
            ..request
        };
        assert_eq!(
            prepare::<()>(&request, || panic!("global index")),
            (Layout::GlobalStorage, Admission::Create)
        );
        let request = Request {
            index_partitioned: true,
            table_partitioned: false,
            ..request
        };
        assert_eq!(
            prepare::<()>(&request, || panic!("global index")),
            (Layout::GlobalStorage, Admission::Create)
        );
    }

    #[test]
    fn distinguishes_primary_requests_by_the_existing_rowkey() {
        let request = Request {
            kind: Kind::Primary,
            ..REQUEST
        };
        assert_eq!(
            prepare::<()>(&request, || panic!("primary")),
            (Layout::Current, Admission::SkipPrimary)
        );
        let request = Request {
            has_rowkey: true,
            ..request
        };
        assert_eq!(
            prepare::<()>(&request, || panic!("primary")),
            (Layout::Current, Admission::DuplicatePrimary)
        );
        let request = Request {
            without_primary_key: true,
            ..request
        };
        assert_eq!(
            prepare::<()>(&request, || panic!("primary")),
            (Layout::Current, Admission::UnsupportedPrimary)
        );
    }
}
