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
}
