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

//! Transaction state has one authoritative image. Each reader touches a single
//! shard of the lock, while writers exclude readers on all shards.
use super::{Result, State};
use crossbeam_utils::sync::{ShardedLock, ShardedLockReadGuard, ShardedLockWriteGuard};
use std::sync::{LockResult, Mutex};

pub(crate) type StateRead<'a> = ShardedLockReadGuard<'a, State>;
pub(crate) type StateWrite<'a> = ShardedLockWriteGuard<'a, State>;

pub(crate) struct StateLock {
    state: ShardedLock<State>,
    writers: Mutex<()>,
}

impl StateLock {
    pub(super) fn new(state: State) -> Self {
        Self {
            state: ShardedLock::new(state),
            writers: Mutex::new(()),
        }
    }

    pub(crate) fn read(&self) -> LockResult<StateRead<'_>> {
        self.state.read()
    }

    pub(crate) fn write(&self) -> LockResult<StateWrite<'_>> {
        let _turn = self.writers.lock().unwrap();
        self.state.write()
    }

    /// Keep writer admission closed across the transition to a shared view.
    /// Readers can enter as soon as the exclusive phase ends. No other writer
    /// can change the checkpoint cut before we reacquire the read guard.
    pub(super) fn write_then_read<T>(
        &self,
        update: impl FnOnce(&mut State) -> Result<T>,
    ) -> Result<(T, StateRead<'_>)> {
        let _turn = self.writers.lock().unwrap();
        let result = update(&mut self.state.write().unwrap())?;
        Ok((result, self.state.read().unwrap()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn concurrent_updates_cannot_split_a_checkpoint_cut_from_its_view() {
        let lock = StateLock::new(State::default());
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..500 {
                        lock.write().unwrap().latest_version += 1;
                        let (cut, view) = lock
                            .write_then_read(|state| {
                                state.latest_version += 1;
                                Ok(state.latest_version)
                            })
                            .unwrap();
                        assert_eq!(view.latest_version, cut);
                    }
                });
            }
        });
        assert_eq!(lock.read().unwrap().latest_version, 4000);
    }
}
