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

#[cfg(test)]
mod tests {
    use super::*;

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
