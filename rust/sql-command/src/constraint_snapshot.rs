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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SnapshotError<E> {
    NotInitialized,
    InvalidArgument,
    TableMissing,
    SchemaNotReady,
    Engine(E),
}

pub(crate) struct LobTables {
    pub metadata: Option<u64>,
    pub pieces: Option<u64>,
}

pub(crate) trait TabletCatalog {
    type Error;

    fn open_catalog(&mut self) -> Result<(), SnapshotError<Self::Error>>;
    fn table(&mut self, id: u64) -> Result<Option<LobTables>, SnapshotError<Self::Error>>;
    fn append_tablets(&mut self, id: u64) -> Result<(), SnapshotError<Self::Error>>;
}

pub(crate) trait SnapshotHold: TabletCatalog {
    fn convert_version(&mut self, version: i64) -> Result<(), SnapshotError<Self::Error>>;
    fn service_ready(&self) -> bool;
    fn acquire(&mut self) -> Result<(), SnapshotError<Self::Error>>;
    fn record_version(&mut self, version: i64);
}

pub(crate) trait SnapshotRelease: TabletCatalog {
    fn release(&mut self, version: i64) -> Result<(), SnapshotError<Self::Error>>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Hold,
    Release,
}

fn collect_tablets<C: TabletCatalog>(
    catalog: &mut C, table_id: u64, action: Action,
) -> Result<bool, SnapshotError<C::Error>> {
    use SnapshotError::{SchemaNotReady, TableMissing};

    catalog.open_catalog()?;
    let Some(lob) = catalog.table(table_id)? else {
        return match action {
            Action::Hold => Err(TableMissing),
            Action::Release => Ok(false),
        };
    };
    match catalog.append_tablets(table_id) {
        Err(TableMissing | SchemaNotReady) if action == Action::Release => return Ok(false),
        result => result?,
    }
    for id in [lob.metadata, lob.pieces].into_iter().flatten() {
        catalog.append_tablets(id)?;
    }
    Ok(true)
}

pub(crate) fn hold_snapshot<H: SnapshotHold>(
    snapshot: &mut H, table_id: u64, version: i64, initialized: bool, service_available: bool,
) -> Result<(), SnapshotError<H::Error>> {
    if !initialized {
        return Err(SnapshotError::NotInitialized);
    }
    if !service_available || version < 0 {
        return Err(SnapshotError::InvalidArgument);
    }
    snapshot.convert_version(version)?;
    collect_tablets(snapshot, table_id, Action::Hold)?;
    if !snapshot.service_ready() {
        return Err(SnapshotError::NotInitialized);
    }
    snapshot.acquire()?;
    snapshot.record_version(version);
    Ok(())
}

pub(crate) fn release_snapshot<R: SnapshotRelease>(
    snapshot: &mut R, table_id: u64, version: i64, initialized: bool,
) -> Result<(), SnapshotError<R::Error>> {
    if !initialized {
        return Err(SnapshotError::NotInitialized);
    }
    if collect_tablets(snapshot, table_id, Action::Release)? {
        snapshot.release(version)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Step {
        Convert(i64),
        Open,
        Table(u64),
        Append(u64),
        Acquire,
        Record(i64),
        Release(i64),
    }

    struct Snapshot {
        table: Option<LobTables>,
        ready: bool,
        failure: Option<(Step, SnapshotError<i32>)>,
        steps: Vec<Step>,
    }

    impl Default for Snapshot {
        fn default() -> Self {
            Self {
                table: Some(LobTables { metadata: Some(2), pieces: Some(3) }),
                ready: true,
                failure: None,
                steps: Vec::new(),
            }
        }
    }

    impl Snapshot {
        fn visit(&mut self, step: Step) -> Result<(), SnapshotError<i32>> {
            self.steps.push(step);
            if self.failure.as_ref().is_some_and(|(failed, _)| *failed == step) {
                return Err(self.failure.take().unwrap().1);
            }
            Ok(())
        }
    }

    impl TabletCatalog for Snapshot {
        type Error = i32;

        fn open_catalog(&mut self) -> Result<(), SnapshotError<i32>> {
            self.visit(Step::Open)
        }

        fn table(&mut self, id: u64) -> Result<Option<LobTables>, SnapshotError<i32>> {
            self.visit(Step::Table(id))?;
            Ok(self.table.as_ref().map(|lob| LobTables { metadata: lob.metadata, pieces: lob.pieces }))
        }

        fn append_tablets(&mut self, id: u64) -> Result<(), SnapshotError<i32>> {
            self.visit(Step::Append(id))
        }
    }

    impl SnapshotHold for Snapshot {
        fn convert_version(&mut self, version: i64) -> Result<(), SnapshotError<i32>> {
            self.visit(Step::Convert(version))
        }

        fn service_ready(&self) -> bool {
            self.ready
        }

        fn acquire(&mut self) -> Result<(), SnapshotError<i32>> {
            self.visit(Step::Acquire)
        }

        fn record_version(&mut self, version: i64) {
            self.steps.push(Step::Record(version));
        }
    }

    impl SnapshotRelease for Snapshot {
        fn release(&mut self, version: i64) -> Result<(), SnapshotError<i32>> {
            self.visit(Step::Release(version))
        }
    }

    #[test]
    fn holds_and_releases_the_same_ordered_tablet_sources() {
        use Step::*;

        let mut snapshot = Snapshot::default();
        assert_eq!(hold_snapshot(&mut snapshot, 1, 123, true, true), Ok(()));
        assert_eq!(snapshot.steps, [Convert(123), Open, Table(1), Append(1), Append(2), Append(3), Acquire, Record(123)]);

        snapshot.steps.clear();
        assert_eq!(release_snapshot(&mut snapshot, 1, 123, true), Ok(()));
        assert_eq!(snapshot.steps, [Open, Table(1), Append(1), Append(2), Append(3), Release(123)]);

        let mut snapshot = Snapshot { table: Some(LobTables { metadata: None, pieces: None }), ..Snapshot::default() };
        assert_eq!(release_snapshot(&mut snapshot, 1, 123, true), Ok(()));
        assert_eq!(snapshot.steps, [Open, Table(1), Append(1), Release(123)]);
    }

    #[test]
    fn only_release_tolerates_an_absent_table_or_unavailable_primary_tablets() {
        use SnapshotError::*;
        use Step::*;

        let mut missing = Snapshot { table: None, ..Snapshot::default() };
        assert_eq!(release_snapshot(&mut missing, 1, 123, true), Ok(()));
        assert_eq!(missing.steps, [Open, Table(1)]);
        missing.steps.clear();
        assert_eq!(hold_snapshot(&mut missing, 1, 123, true, true), Err(TableMissing));
        assert_eq!(missing.steps, [Convert(123), Open, Table(1)]);

        for reason in [TableMissing, SchemaNotReady] {
            let mut snapshot = Snapshot { failure: Some((Append(1), reason)), ..Snapshot::default() };
            assert_eq!(release_snapshot(&mut snapshot, 1, 123, true), Ok(()));
            assert_eq!(snapshot.steps, [Open, Table(1), Append(1)]);
        }
        let mut strict = Snapshot { failure: Some((Append(1), SchemaNotReady)), ..Snapshot::default() };
        assert_eq!(hold_snapshot(&mut strict, 1, 123, true, true), Err(SchemaNotReady));
        assert_eq!(strict.steps, [Convert(123), Open, Table(1), Append(1)]);

        let mut unsupported = Snapshot { failure: Some((Append(2), TableMissing)), ..Snapshot::default() };
        assert_eq!(release_snapshot(&mut unsupported, 1, 123, true), Err(TableMissing));
        assert_eq!(unsupported.steps, [Open, Table(1), Append(1), Append(2)]);
    }

    #[test]
    fn records_the_version_after_a_successful_acquire() {
        use SnapshotError::*;
        use Step::*;

        let mut snapshot = Snapshot::default();
        assert_eq!(hold_snapshot(&mut snapshot, 1, -1, true, true), Err(InvalidArgument));
        assert!(snapshot.steps.is_empty());
        snapshot.ready = false;
        assert_eq!(hold_snapshot(&mut snapshot, 1, 123, true, true), Err(NotInitialized));
        assert_eq!(snapshot.steps, [Convert(123), Open, Table(1), Append(1), Append(2), Append(3)]);
        snapshot.steps.clear();
        snapshot.ready = true;
        snapshot.failure = Some((Acquire, Engine(-7)));
        assert_eq!(hold_snapshot(&mut snapshot, 1, 123, true, true), Err(Engine(-7)));
        assert_eq!(snapshot.steps.last(), Some(&Acquire));
    }
}
