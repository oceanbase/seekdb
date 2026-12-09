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

//! Read-set selection and transaction coverage for durable tablet tables.

use transaction::{TabletId, TabletPublication};

#[derive(Clone, Copy)]
pub struct TableVersion {
    pub tablet: TabletId,
    pub committed_upper: i64,
    pub certified_through: u64,
}

pub enum ReadTable {
    Major(TableVersion),
    Minor {
        table: TableVersion,
        start: u64,
        end: u64,
    },
}

pub fn certifies_publication(
    publication: TabletPublication,
    tables: impl IntoIterator<Item = ReadTable>,
) -> bool {
    if publication.from_exclusive >= publication.through || publication.replay_lsn == 0 {
        return false;
    }
    let mut reached = publication.from_exclusive;
    for item in tables {
        let table = match item {
            ReadTable::Major(table) | ReadTable::Minor { table, .. } => table,
        };
        if table.tablet != publication.tablet
            || table.committed_upper < 0
            || (table.committed_upper as u64 > publication.through
                && (table.certified_through == 0 || table.certified_through > publication.through))
        {
            return false;
        }
        let end = match item {
            ReadTable::Major(table) => table.certified_through,
            ReadTable::Minor { start, end, .. } if start <= reached => end,
            ReadTable::Minor { .. } => return false,
        };
        if end > publication.through {
            return false;
        }
        reached = reached.max(end);
    }
    reached == publication.through
}

/// Check the SCN interval and WAL position of a publication replacing the pinned root.
pub fn extends_publication(
    previous: Option<TabletPublication>,
    next: TabletPublication,
    physical_start: u64,
    physical_end: u64,
) -> bool {
    if next.through != physical_end || next.from_exclusive >= next.through || next.replay_lsn == 0 {
        return false;
    }
    previous.map_or(physical_start <= next.from_exclusive, |previous| {
        previous.tablet == next.tablet
            && previous.from_exclusive == next.from_exclusive
            && previous.through == physical_start
            && previous.through < next.through
            && previous.replay_lsn < next.replay_lsn
    })
}

#[derive(Clone, Copy)]
pub struct MinorTable {
    pub tablet: TabletId,
    pub committed_upper: i64,
    pub certified_through: u64,
    pub end_scn: Option<u64>,
    pub has_pending: bool,
}

#[derive(Clone, Copy)]
pub struct MajorCoverage {
    pub tablet: TabletId,
    pub through: u64,
}

pub fn minor_extends_major(
    tablet: TabletId,
    certified_through: u64,
    major: Option<MajorCoverage>,
) -> bool {
    certified_through != 0
        && major.is_none_or(|base| base.tablet != tablet || base.through < certified_through)
}

pub struct ReadBase {
    pub tablet: TabletId,
    pub data_version: i64,
    pub last_scn: Option<u64>,
    pub compare_commit_version: bool,
    pub major: Option<MajorCoverage>,
    pub published_through: Option<u64>,
}

/// The table store appends an ordered suffix beginning at the first necessary minor.
pub fn first_read_minor(
    base: ReadBase,
    minors: impl IntoIterator<Item = MinorTable>,
) -> Option<usize> {
    let compacted_through = base.major.and_then(|major| {
        base.published_through
            .filter(|&published| {
                major.tablet == base.tablet && major.through != 0 && major.through <= published
            })
            .map(|_| major.through)
    });
    minors.into_iter().position(|minor| {
        if minor.tablet == base.tablet
            && !minor.has_pending
            && minor.committed_upper <= base.data_version
            && minor
                .end_scn
                .zip(compacted_through)
                .is_some_and(|(end, compacted)| end <= compacted)
        {
            return false;
        }
        (base.compare_commit_version && minor.committed_upper >= base.data_version)
            || minor.end_scn >= base.last_scn
            || minor_extends_major(minor.tablet, minor.certified_through, base.major)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLET: TabletId = TabletId(1001);
    const COVERAGE: TabletPublication = TabletPublication {
        tablet: TABLET,
        from_exclusive: 10,
        through: 80,
        replay_lsn: 1024,
    };
    const MAJOR: TableVersion = TableVersion {
        tablet: TABLET,
        committed_upper: 50,
        certified_through: 50,
    };

    #[test]
    fn selected_tables_must_prove_the_complete_publication() {
        let minor = |start, end, table| ReadTable::Minor { table, start, end };
        let table = TableVersion {
            committed_upper: 81,
            certified_through: 80,
            ..MAJOR
        };
        assert!(certifies_publication(
            COVERAGE,
            [ReadTable::Major(MAJOR), minor(50, 80, table)]
        ));
        assert!(!certifies_publication(
            COVERAGE,
            [ReadTable::Major(MAJOR), minor(51, 80, table)]
        ));
        assert!(!certifies_publication(
            COVERAGE,
            [ReadTable::Major(MAJOR), minor(50, 75, table)]
        ));
        assert!(!certifies_publication(
            COVERAGE,
            [
                ReadTable::Major(MAJOR),
                minor(
                    50,
                    80,
                    TableVersion {
                        certified_through: 0,
                        ..table
                    }
                )
            ]
        ));
        assert!(!certifies_publication(
            COVERAGE,
            [
                ReadTable::Major(MAJOR),
                minor(
                    50,
                    80,
                    TableVersion {
                        tablet: TabletId(1002),
                        ..table
                    }
                )
            ]
        ));
    }

    #[test]
    fn installation_must_continue_the_pinned_publication() {
        assert!(extends_publication(None, COVERAGE, 3, 80));
        assert!(!extends_publication(None, COVERAGE, 11, 80));
        let previous = TabletPublication {
            through: 50,
            replay_lsn: 1000,
            ..COVERAGE
        };
        assert!(extends_publication(Some(previous), COVERAGE, 50, 80));
        assert!(!extends_publication(Some(previous), COVERAGE, 51, 80));
        assert!(!extends_publication(Some(previous), COVERAGE, 50, 81));
        assert!(!extends_publication(
            Some(previous),
            TabletPublication {
                replay_lsn: previous.replay_lsn,
                ..COVERAGE
            },
            50,
            80
        ));
    }

    #[test]
    fn compacted_minor_can_be_skipped_only_when_its_pending_rows_cannot_escape() {
        let base = || ReadBase {
            tablet: TABLET,
            data_version: 50,
            last_scn: Some(u64::MAX),
            compare_commit_version: true,
            major: Some(MajorCoverage {
                tablet: TABLET,
                through: 50,
            }),
            published_through: Some(80),
        };
        let compacted = MinorTable {
            tablet: TABLET,
            committed_upper: 50,
            certified_through: 50,
            end_scn: Some(50),
            has_pending: false,
        };
        let new_coverage = MinorTable {
            committed_upper: 49,
            certified_through: 80,
            end_scn: Some(80),
            ..compacted
        };
        assert_eq!(first_read_minor(base(), [compacted, new_coverage]), Some(1));
        assert_eq!(first_read_minor(base(), [compacted]), None);
        assert_eq!(
            first_read_minor(
                base(),
                [
                    MinorTable {
                        has_pending: true,
                        ..compacted
                    },
                    new_coverage
                ]
            ),
            Some(0)
        );
        assert_eq!(
            first_read_minor(
                base(),
                [MinorTable {
                    tablet: TabletId(1002),
                    ..compacted
                }]
            ),
            Some(0)
        );
    }
}
