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

//! Transaction-wide AFTER events, including events produced by nested SQL.
//! A query decides what to defer before running its immediate triggers.
//! Those triggers can then change constraint modes and drain this queue.
use super::{Check, Event};
use catalog::{ConstraintTiming, Oid};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Clone, Default)]
struct Modes {
    all: Option<bool>,
    named: BTreeMap<Oid, bool>,
}

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Pending,
    Firing,
    Done,
}

#[derive(Default)]
struct State {
    events: Vec<(Status, Arc<Event>)>,
    // An aborted statement or savepoint can make a previously fired
    // event pending again. Keep its slot until the outermost release.
    fired: Vec<usize>,
    modes: Option<Arc<Modes>>,
}

pub(crate) struct Checkpoint {
    events: usize,
    fired: usize,
    modes: Option<Arc<Modes>>,
}

#[derive(Default)]
pub(crate) struct ConstraintEvents(RefCell<State>);

impl ConstraintEvents {
    pub(crate) fn reset(&self) {
        self.0.replace(State::default());
    }

    pub(super) fn has_pending(&self) -> bool {
        let state = self.0.borrow();
        state.events.len() != state.fired.len()
    }

    pub(crate) fn contains(&self, relation: Oid) -> bool {
        self.0.borrow().events.iter().any(|(status, event)| {
            *status != Status::Done
                && event.relation == relation
                // Serialize concurrent inserts at commit, but only an
                // actual uniqueness conflict should block DDL.
                && !matches!(event.check, Check::Index { conflict: false, .. })
        })
    }

    pub(super) fn record(&self, event: Event) {
        self.0
            .borrow_mut()
            .events
            .push((Status::Pending, Arc::new(event)));
    }

    pub(crate) fn defers(&self, oid: Oid, timing: ConstraintTiming) -> bool {
        timing != ConstraintTiming::Immediate
            && self
                .0
                .borrow()
                .modes
                .as_ref()
                .and_then(|m| m.named.get(&oid).copied().or(m.all))
                .unwrap_or(timing == ConstraintTiming::Deferred)
    }

    pub(crate) fn set_mode(&self, selected: Option<&BTreeSet<Oid>>, deferred: bool) {
        let mut state = self.0.borrow_mut();
        if let Some(ids) = selected {
            let modes = Arc::make_mut(state.modes.get_or_insert_with(Arc::default));
            modes.named.extend(ids.iter().map(|&id| (id, deferred)));
        } else {
            state.modes = Some(Arc::new(Modes {
                all: Some(deferred),
                named: BTreeMap::new(),
            }));
        }
    }

    pub(crate) fn checkpoint(&self) -> Checkpoint {
        let state = self.0.borrow();
        Checkpoint {
            events: state.events.len(),
            fired: state.fired.len(),
            modes: state.modes.clone(),
        }
    }

    pub(crate) fn restore(&self, checkpoint: &Checkpoint) {
        let mut state = self.0.borrow_mut();
        let State {
            events,
            fired,
            modes,
        } = &mut *state;
        for i in fired.drain(checkpoint.fired..) {
            events[i].0 = Status::Pending;
        }
        events.truncate(checkpoint.events);
        modes.clone_from(&checkpoint.modes);
    }

    pub(crate) fn attempt<T>(
        &self,
        operation: impl FnOnce() -> error::Result<T>,
    ) -> error::Result<T> {
        let checkpoint = self.checkpoint();
        let result = operation();
        if result.is_err() {
            self.restore(&checkpoint);
        }
        result
    }

    /// Called only between top-level commands, outside any savepoint.
    pub(super) fn discard_done(&self) {
        let mut state = self.0.borrow_mut();
        if !state.fired.is_empty() {
            state.events.retain(|(status, _)| *status != Status::Done);
            state.fired.clear();
        }
    }

    /// Claim the whole round before entering user code. A recursive SET
    /// CONSTRAINTS can fire other pending events, but cannot take this batch.
    pub(super) fn fire(
        &self,
        selected: Option<&BTreeSet<Oid>>,
        at_commit: bool,
        mut run: impl FnMut(&[(usize, Arc<Event>)]) -> error::Result<()>,
    ) -> error::Result<()> {
        let mut begin = 0;
        let mut round = Vec::new();
        loop {
            let mut state = self.0.borrow_mut();
            let State { events, fired, .. } = &mut *state;
            for (i, (status, event)) in events.iter_mut().enumerate().skip(begin) {
                if *status == Status::Pending
                    && selected.is_none_or(|ids| ids.contains(&event.constraint))
                {
                    *status = Status::Firing;
                    fired.push(i);
                    round.push((i, event.clone()));
                }
            }
            if round.is_empty() {
                return Ok(());
            }
            begin = events.len();
            drop(state);
            run(&round)?;
            let mut state = self.0.borrow_mut();
            for (i, _) in round.drain(..) {
                state.events[i].0 = Status::Done;
            }
            if !at_commit {
                return Ok(());
            }
        }
    }
}
