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
    snapshot.acquire()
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapshotPhase {
    Waiting,
    Validate,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SnapshotWaitError<E> {
    NotInitialized,
    Discarded,
    Engine(E),
}

pub(crate) trait SnapshotWait {
    type Error;

    fn wait_context_ready(&self) -> bool;
    fn init_wait_context(&mut self) -> Result<(), SnapshotWaitError<Self::Error>>;
    fn poll_snapshot(&mut self) -> Result<i64, SnapshotWaitError<Self::Error>>;
    fn after_wait(&mut self);
    fn begin(&mut self) -> Result<(), SnapshotWaitError<Self::Error>>;
    fn persist_if_absent(&mut self, version: i64) -> Result<i64, SnapshotWaitError<Self::Error>>;
    fn hold(&mut self, version: i64) -> Result<(), SnapshotWaitError<Self::Error>>;
    fn reset_wait_context(&mut self);
    fn finish(&mut self, commit: bool) -> Result<(), SnapshotWaitError<Self::Error>>;
    fn record_version(&mut self, version: i64);
    fn transition(
        &mut self, phase: SnapshotPhase, outcome: Result<(), SnapshotWaitError<Self::Error>>,
    ) -> Result<(), Self::Error>;
}

fn persist_snapshot<W: SnapshotWait>(
    wait: &mut W, fetched: i64,
) -> Result<(), SnapshotWaitError<W::Error>> {
    wait.begin()?;
    let selected = wait.persist_if_absent(fetched).and_then(|persisted| {
        if persisted > 0 {
            return Ok(persisted);
        }
        let held = wait.hold(fetched);
        if matches!(held, Err(SnapshotWaitError::Discarded)) {
            wait.reset_wait_context();
        }
        held?;
        // Preserve the in-memory version assigned on acquisition even if commit fails.
        wait.record_version(fetched);
        Ok(fetched)
    });
    let finish = wait.finish(selected.is_ok());
    let selected = selected?;
    finish?;
    wait.record_version(selected);
    Ok(())
}

pub(crate) fn wait_for_snapshot<W: SnapshotWait>(
    wait: &mut W, initialized: bool, existing_version: i64,
) -> Result<(), W::Error> {
    let fetched = if !initialized {
        Err(SnapshotWaitError::NotInitialized)
    } else if existing_version > 0 {
        Ok(None)
    } else {
        let init = if wait.wait_context_ready() { Ok(()) } else { wait.init_wait_context() };
        init.and_then(|()| wait.poll_snapshot()).map(|version| (version > 0).then_some(version))
    };
    wait.after_wait();

    let (phase, outcome) = match fetched {
        Ok(Some(version)) => match persist_snapshot(wait, version) {
            Ok(()) => (SnapshotPhase::Validate, Ok(())),
            Err(SnapshotWaitError::Discarded) => (SnapshotPhase::Waiting, Ok(())),
            Err(error) => (SnapshotPhase::Waiting, Err(error)),
        },
        Ok(None) if existing_version > 0 => (SnapshotPhase::Validate, Ok(())),
        result => (SnapshotPhase::Waiting, result.map(|_| ())),
    };
    wait.transition(phase, outcome)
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
        assert_eq!(snapshot.steps, [Convert(123), Open, Table(1), Append(1), Append(2), Append(3), Acquire]);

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
    fn reports_preparation_and_acquisition_failures() {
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

#[cfg(test)]
mod wait_tests {
    use super::*;
    use SnapshotPhase::{Validate, Waiting};
    use SnapshotWaitError::{Discarded, Engine, NotInitialized};

    #[derive(Debug, PartialEq, Eq)]
    enum Step {
        Init,
        Poll,
        Sync,
        Begin,
        Persist(i64),
        Hold(i64),
        Reset,
        Finish(bool),
        Record(i64),
        Transition(SnapshotPhase, Result<(), SnapshotWaitError<i32>>),
    }

    type WaitResult<T> = Result<T, SnapshotWaitError<i32>>;

    struct Wait {
        ready: bool,
        fetched: WaitResult<i64>,
        persisted: WaitResult<i64>,
        begin: WaitResult<()>,
        hold: WaitResult<()>,
        finish: WaitResult<()>,
        transition: Result<(), i32>,
        steps: Vec<Step>,
    }

    impl Default for Wait {
        fn default() -> Self {
            Self {
                ready: true,
                fetched: Ok(20),
                persisted: Ok(0),
                begin: Ok(()),
                hold: Ok(()),
                finish: Ok(()),
                transition: Ok(()),
                steps: Default::default(),
            }
        }
    }

    impl SnapshotWait for Wait {
        type Error = i32;

        fn wait_context_ready(&self) -> bool {
            self.ready
        }

        fn init_wait_context(&mut self) -> WaitResult<()> {
            self.steps.push(Step::Init);
            Ok(())
        }

        fn poll_snapshot(&mut self) -> WaitResult<i64> {
            self.steps.push(Step::Poll);
            std::mem::replace(&mut self.fetched, Ok(0))
        }

        fn after_wait(&mut self) {
            self.steps.push(Step::Sync);
        }

        fn begin(&mut self) -> WaitResult<()> {
            self.steps.push(Step::Begin);
            std::mem::replace(&mut self.begin, Ok(()))
        }

        fn persist_if_absent(&mut self, version: i64) -> WaitResult<i64> {
            self.steps.push(Step::Persist(version));
            std::mem::replace(&mut self.persisted, Ok(0))
        }

        fn hold(&mut self, version: i64) -> WaitResult<()> {
            self.steps.push(Step::Hold(version));
            std::mem::replace(&mut self.hold, Ok(()))
        }

        fn reset_wait_context(&mut self) {
            self.steps.push(Step::Reset);
        }

        fn finish(&mut self, commit: bool) -> WaitResult<()> {
            self.steps.push(Step::Finish(commit));
            std::mem::replace(&mut self.finish, Ok(()))
        }

        fn record_version(&mut self, version: i64) {
            self.steps.push(Step::Record(version));
        }

        fn transition(&mut self, phase: SnapshotPhase, outcome: WaitResult<()>) -> Result<(), i32> {
            self.steps.push(Step::Transition(phase, outcome));
            self.transition
        }
    }

    #[test]
    fn switches_to_validation_only_for_existing_or_committed_snapshots() {
        use Step::*;

        let mut wait = Wait { ready: false, ..Wait::default() };
        assert_eq!(wait_for_snapshot(&mut wait, true, 0), Ok(()));
        assert_eq!(wait.steps, [
            Init, Poll, Sync, Begin, Persist(20), Hold(20), Record(20), Finish(true),
            Record(20), Transition(Validate, Ok(())),
        ]);

        let mut wait = Wait { persisted: Ok(11), ..Wait::default() };
        assert_eq!(wait_for_snapshot(&mut wait, true, -1), Ok(()));
        assert_eq!(wait.steps, [
            Poll, Sync, Begin, Persist(20), Finish(true), Record(11), Transition(Validate, Ok(())),
        ]);

        let mut wait = Wait::default();
        assert_eq!(wait_for_snapshot(&mut wait, true, 19), Ok(()));
        assert_eq!(wait.steps, [Sync, Transition(Validate, Ok(()))]);

        let mut wait = Wait { fetched: Ok(-1), ..Wait::default() };
        assert_eq!(wait_for_snapshot(&mut wait, true, 0), Ok(()));
        assert_eq!(wait.steps, [Poll, Sync, Transition(Waiting, Ok(()))]);
    }

    #[test]
    fn rolls_back_before_retrying_a_discarded_hold() {
        use Step::*;

        let mut wait = Wait { hold: Err(Discarded), finish: Err(Engine(-6)), ..Wait::default() };
        assert_eq!(wait_for_snapshot(&mut wait, true, 0), Ok(()));
        assert_eq!(wait.steps, [
            Poll, Sync, Begin, Persist(20), Hold(20), Reset, Finish(false), Transition(Waiting, Ok(())),
        ]);

        let mut wait = Wait { fetched: Err(Discarded), ..Wait::default() };
        assert_eq!(wait_for_snapshot(&mut wait, true, 0), Ok(()));
        assert_eq!(wait.steps, [Poll, Sync, Transition(Waiting, Err(Discarded))]);
    }

    #[test]
    fn preserves_stage_errors_and_leaves_failed_commit_in_waiting() {
        use Step::*;

        let mut wait = Wait { finish: Err(Engine(-7)), transition: Err(-8), ..Wait::default() };
        assert_eq!(wait_for_snapshot(&mut wait, true, 0), Err(-8));
        assert_eq!(wait.steps, [
            Poll, Sync, Begin, Persist(20), Hold(20), Record(20), Finish(true),
            Transition(Waiting, Err(Engine(-7))),
        ]);

        let mut wait = Wait { persisted: Err(Engine(-9)), finish: Err(Engine(-10)), ..Wait::default() };
        assert_eq!(wait_for_snapshot(&mut wait, true, 0), Ok(()));
        assert_eq!(wait.steps, [
            Poll, Sync, Begin, Persist(20), Finish(false), Transition(Waiting, Err(Engine(-9))),
        ]);

        let mut wait = Wait { begin: Err(Engine(-11)), ..Wait::default() };
        assert_eq!(wait_for_snapshot(&mut wait, true, 0), Ok(()));
        assert_eq!(wait.steps, [Poll, Sync, Begin, Transition(Waiting, Err(Engine(-11)))]);

        let mut wait = Wait::default();
        assert_eq!(wait_for_snapshot(&mut wait, false, 19), Ok(()));
        assert_eq!(wait.steps, [Sync, Transition(Waiting, Err(NotInitialized))]);
    }
}
