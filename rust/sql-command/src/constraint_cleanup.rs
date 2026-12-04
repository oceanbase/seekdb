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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LockTarget {
    Table,
    Peer,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LockError<E> {
    TableMissing,
    Engine(E),
}

pub(crate) trait LockRelease {
    type Error;

    fn open_catalog(&mut self) -> Result<(), LockError<Self::Error>>;
    fn read_table(&mut self, target: LockTarget, id: u64) -> Result<i64, LockError<Self::Error>>;
    fn dependency_count(&self) -> usize;
    fn table_dependency(&self, slot: usize) -> Option<u64>;
    fn prepare_timeout(&mut self, partition_count: i64) -> Result<(), LockError<Self::Error>>;
    fn begin(&mut self) -> Result<(), LockError<Self::Error>>;
    fn prepare_owner(&mut self) -> Result<(), LockError<Self::Error>>;
    fn unlock(&mut self, target: LockTarget) -> Result<(), LockError<Self::Error>>;
    fn end(&mut self, commit: bool) -> Result<(), LockError<Self::Error>>;
}

pub(crate) fn release_locks<R: LockRelease>(
    release: &mut R, table_id: u64, foreign_key: bool,
) -> Result<(), LockError<R::Error>> {
    let result = (|| {
        release.open_catalog()?;
        let mut partitions = release.read_table(LockTarget::Table, table_id)?;
        let peer = if foreign_key {
            (0..release.dependency_count())
                .filter_map(|slot| release.table_dependency(slot))
                .find(|id| *id != table_id)
        } else {
            None
        };
        if let Some(peer) = peer {
            partitions = partitions.saturating_add(release.read_table(LockTarget::Peer, peer)?);
        }
        release.prepare_timeout(partitions)?;
        release.begin()?;
        release.prepare_owner()?;
        release.unlock(LockTarget::Table)?;
        if peer.is_some() {
            release.unlock(LockTarget::Peer)?;
        }
        Ok(())
    })();
    let ended = release.end(result.is_ok());
    match result.and(ended) {
        Err(LockError::TableMissing) => Ok(()),
        outcome => outcome,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TerminalStage {
    Failed,
    Succeeded,
    Cleanup,
}

pub(crate) trait TerminalTask {
    type Error;

    fn rollback(&mut self) -> Result<(), Self::Error>;
    fn after_rollback(&mut self);
    fn cleanup(&mut self) -> Result<(), Self::Error>;
    fn release_snapshot(&mut self, version: i64) -> Result<(), Self::Error>;
    fn release_locks(&mut self) -> Result<(), Self::Error>;
    fn report_result(&mut self) -> Result<(), Self::Error>;
    fn after_report(&mut self);
    fn remove_record(&mut self) -> Result<(), Self::Error>;
    fn stop_retrying(&mut self);
    fn notify_parent(&mut self);
}

pub(crate) fn finish_task<T: TerminalTask>(
    task: &mut T, stage: TerminalStage, ready: Result<(), T::Error>, snapshot_version: i64,
) -> Result<(), T::Error> {
    match stage {
        TerminalStage::Failed => {
            let rolled_back = ready.and_then(|()| task.rollback());
            task.after_rollback();
            rolled_back?;
            task.cleanup()
        }
        TerminalStage::Succeeded => {
            ready?;
            task.cleanup()
        }
        TerminalStage::Cleanup => {
            let reported = ready.and_then(|()| {
                if snapshot_version > 0 {
                    task.release_snapshot(snapshot_version)?;
                }
                task.release_locks()?;
                task.report_result()
            });
            task.after_report();
            reported?;
            task.remove_record()?;
            task.stop_retrying();
            task.notify_parent();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Event {
        Catalog,
        Read(LockTarget, u64),
        Timeout(i64),
        Begin,
        Owner,
        Unlock(LockTarget),
        End(bool),
    }

    #[derive(Default)]
    struct Release {
        dependencies: Vec<Option<u64>>,
        failures: Vec<(Event, LockError<i32>)>,
        events: Vec<Event>,
    }

    impl Release {
        fn visit(&mut self, event: Event) -> Result<(), LockError<i32>> {
            self.events.push(event);
            match self.failures.iter().find(|(failed, _)| *failed == event) {
                Some((_, LockError::TableMissing)) => Err(LockError::TableMissing),
                Some((_, LockError::Engine(code))) => Err(LockError::Engine(*code)),
                None => Ok(()),
            }
        }
    }

    impl LockRelease for Release {
        type Error = i32;

        fn open_catalog(&mut self) -> Result<(), LockError<i32>> {
            self.visit(Event::Catalog)
        }

        fn read_table(&mut self, target: LockTarget, id: u64) -> Result<i64, LockError<i32>> {
            self.visit(Event::Read(target, id))?;
            Ok(match target {
                LockTarget::Table => 2,
                LockTarget::Peer => 5,
            })
        }

        fn dependency_count(&self) -> usize {
            self.dependencies.len()
        }

        fn table_dependency(&self, slot: usize) -> Option<u64> {
            self.dependencies[slot]
        }

        fn prepare_timeout(&mut self, partitions: i64) -> Result<(), LockError<i32>> {
            self.visit(Event::Timeout(partitions))
        }

        fn begin(&mut self) -> Result<(), LockError<i32>> {
            self.visit(Event::Begin)
        }

        fn prepare_owner(&mut self) -> Result<(), LockError<i32>> {
            self.visit(Event::Owner)
        }

        fn unlock(&mut self, target: LockTarget) -> Result<(), LockError<i32>> {
            self.visit(Event::Unlock(target))
        }

        fn end(&mut self, commit: bool) -> Result<(), LockError<i32>> {
            self.visit(Event::End(commit))
        }
    }

    #[test]
    fn unlocks_the_table_and_only_the_first_distinct_foreign_key_peer() {
        use Event::*;
        use LockTarget::*;
        let mut release = Release { dependencies: vec![None, Some(3), Some(7), Some(9)], ..Release::default() };
        assert_eq!(release_locks(&mut release, 3, true), Ok(()));
        assert_eq!(
            release.events,
            [Catalog, Read(Table, 3), Read(Peer, 7), Timeout(7), Begin, Owner, Unlock(Table), Unlock(Peer), End(true)],
        );

        for (foreign_key, dependencies) in [(true, vec![None, Some(3)]), (false, vec![Some(7)])] {
            let mut release = Release { dependencies, ..Release::default() };
            assert_eq!(release_locks(&mut release, 3, foreign_key), Ok(()));
            assert_eq!(release.events, [Catalog, Read(Table, 3), Timeout(2), Begin, Owner, Unlock(Table), End(true)]);
        }
    }

    #[test]
    fn always_ends_the_transaction_and_preserves_the_first_error() {
        use Event::*;
        use LockError::*;
        use LockTarget::*;
        let mut release = Release {
            dependencies: vec![Some(7)],
            failures: vec![(Unlock(Peer), Engine(-7)), (End(false), Engine(-10))],
            ..Release::default()
        };
        assert_eq!(release_locks(&mut release, 3, true), Err(Engine(-7)));
        assert_eq!(&release.events[5..], &[Owner, Unlock(Table), Unlock(Peer), End(false)]);

        let mut release = Release {
            dependencies: vec![Some(7)],
            failures: vec![(Read(Peer, 7), TableMissing), (End(false), Engine(-10))],
            ..Release::default()
        };
        assert_eq!(release_locks(&mut release, 3, true), Ok(()));
        assert_eq!(release.events, [Catalog, Read(Table, 3), Read(Peer, 7), End(false)]);

        let mut release = Release { failures: vec![(End(true), Engine(-10))], ..Release::default() };
        assert_eq!(release_locks(&mut release, 3, false), Err(Engine(-10)));
        assert_eq!(release.events.last(), Some(&End(true)));
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Step {
        Rollback,
        AfterRollback,
        Cleanup,
        ReleaseSnapshot(i64),
        ReleaseLocks,
        Report,
        AfterReport,
        Remove,
        StopRetrying,
        NotifyParent,
    }

    #[derive(Default)]
    struct Terminal {
        steps: Vec<Step>,
        failure: Option<Step>,
        snapshot: i64,
    }

    impl Terminal {
        fn visit(&mut self, step: Step) -> Result<(), Step> {
            self.steps.push(step);
            if self.failure == Some(step) { Err(step) } else { Ok(()) }
        }
    }

    impl TerminalTask for Terminal {
        type Error = Step;

        fn rollback(&mut self) -> Result<(), Step> {
            self.visit(Step::Rollback)
        }

        fn after_rollback(&mut self) {
            self.steps.push(Step::AfterRollback);
        }

        fn cleanup(&mut self) -> Result<(), Step> {
            self.steps.push(Step::Cleanup);
            let snapshot = self.snapshot;
            finish_task(self, TerminalStage::Cleanup, Ok(()), snapshot)
        }

        fn release_snapshot(&mut self, version: i64) -> Result<(), Step> {
            self.visit(Step::ReleaseSnapshot(version))
        }

        fn release_locks(&mut self) -> Result<(), Step> {
            self.visit(Step::ReleaseLocks)
        }

        fn report_result(&mut self) -> Result<(), Step> {
            self.visit(Step::Report)
        }

        fn after_report(&mut self) {
            self.steps.push(Step::AfterReport);
        }

        fn remove_record(&mut self) -> Result<(), Step> {
            self.visit(Step::Remove)
        }

        fn stop_retrying(&mut self) {
            self.steps.push(Step::StopRetrying);
        }

        fn notify_parent(&mut self) {
            self.steps.push(Step::NotifyParent);
        }
    }

    #[test]
    fn finishes_successful_and_rolled_back_tasks_through_common_cleanup() {
        use Step::*;
        use TerminalStage::{Failed, Succeeded};

        let mut task = Terminal { snapshot: 20, ..Terminal::default() };
        assert_eq!(finish_task(&mut task, Failed, Ok(()), 20), Ok(()));
        assert_eq!(task.steps, [
            Rollback, AfterRollback, Cleanup, ReleaseSnapshot(20), ReleaseLocks, Report,
            AfterReport, Remove, StopRetrying, NotifyParent,
        ]);

        let mut task = Terminal::default();
        assert_eq!(finish_task(&mut task, Succeeded, Ok(()), 0), Ok(()));
        assert_eq!(task.steps, [
            Cleanup, ReleaseLocks, Report, AfterReport, Remove, StopRetrying, NotifyParent,
        ]);
    }

    #[test]
    fn preserves_failure_and_does_not_notify_until_the_record_is_removed() {
        use Step::*;

        let mut task = Terminal { failure: Some(Rollback), ..Terminal::default() };
        assert_eq!(finish_task(&mut task, TerminalStage::Failed, Ok(()), 20), Err(Rollback));
        assert_eq!(task.steps, [Rollback, AfterRollback]);

        for (failure, expected) in [
            (ReleaseSnapshot(20), vec![ReleaseSnapshot(20), AfterReport]),
            (ReleaseLocks, vec![ReleaseSnapshot(20), ReleaseLocks, AfterReport]),
            (Report, vec![ReleaseSnapshot(20), ReleaseLocks, Report, AfterReport]),
            (Remove, vec![ReleaseSnapshot(20), ReleaseLocks, Report, AfterReport, Remove]),
        ] {
            let mut task = Terminal { failure: Some(failure), ..Terminal::default() };
            assert_eq!(finish_task(&mut task, TerminalStage::Cleanup, Ok(()), 20), Err(failure));
            assert_eq!(task.steps, expected);
        }

        let mut task = Terminal::default();
        assert_eq!(finish_task(&mut task, TerminalStage::Cleanup, Err(Cleanup), 20), Err(Cleanup));
        assert_eq!(task.steps, [AfterReport]);
    }
}
