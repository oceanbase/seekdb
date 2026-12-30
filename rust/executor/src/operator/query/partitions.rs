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

//! A portal has no worker threads between calls. Keep the progress of
//! each logical partition and request more rows only from the winner.
use super::{
    columnar::Columns,
    state::{Measurements, OperatorState},
    *,
};
use crate::operator::{memory::Reservation, parallel, sort, streams, MemoryLimit};
use physical_plan::{GatherMode, SortKey};

struct Branch<E> {
    root: Box<OperatorState<E>>,
    range: Option<(i64, i64)>,
    batch: DataChunk,
    offset: usize,
    head: Row,
    held: Reservation,
}

pub(super) struct Gather<E> {
    initial: Option<Box<OperatorState<E>>>,
    branches: Vec<Branch<E>>,
    heap: Vec<usize>,
    started: bool,
    current: usize,
    slots: Option<Vec<usize>>,
    held: Option<Reservation>,
}

impl<E: Send + From<ReadInterruption> + From<Error> + From<MemoryLimit> + 'static> Gather<E> {
    pub(super) fn new(root: Box<OperatorState<E>>) -> Self {
        Self {
            initial: Some(root),
            branches: Vec::new(),
            heap: Vec::new(),
            started: false,
            current: 0,
            slots: None,
            held: None,
        }
    }

    fn open<T, I>(
        &mut self,
        input: &Operator<T, I>,
        mode: &GatherMode,
        splits: &[i64],
        leader: Option<i64>,
        ordered: bool,
        memory: &MemoryBudget,
    ) -> Result<(), E> {
        self.slots = crate::operator::projection::scan_slots(input);
        let mut ranges = Vec::new();
        match mode {
            GatherMode::SingleCopy => ranges.push(None),
            GatherMode::Partitions { workers, .. } => ranges.resize(*workers, None),
            GatherMode::Ranges => {
                let mut first = i64::MIN;
                for last in leader.into_iter().chain(splits.iter().copied()) {
                    if last < first {
                        return Err(Error::InvalidProgram.into());
                    }
                    ranges.push(Some((first, last)));
                    first = last.checked_add(1).ok_or(Error::InvalidProgram)?;
                }
                ranges.push(Some((first, i64::MAX)));
            }
        }
        if ranges.is_empty() {
            return Err(Error::InvalidProgram.into());
        }
        let mut held = memory.reserve();
        held.grow(
            ranges
                .len()
                .saturating_mul(size_of::<Branch<E>>() + size_of::<usize>()),
        )?;
        self.branches
            .try_reserve_exact(ranges.len())
            .map_err(|_| MemoryLimit)?;
        if ordered {
            self.heap
                .try_reserve_exact(ranges.len())
                .map_err(|_| MemoryLimit)?;
        }
        self.held = Some(held);
        for range in ranges {
            let root = self
                .initial
                .take()
                .unwrap_or_else(|| OperatorState::start(input, memory));
            self.branches.push(Branch {
                root,
                range,
                batch: DataChunk::default(),
                offset: 0,
                head: Vec::new(),
                held: memory.reserve(),
            });
        }
        Ok(())
    }

    pub(super) fn next<'a, R: StatementReader<Error = E>>(
        &mut self,
        node: &'a Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        measurements: &mut Option<Measurements<'a, R::Table, R::Index>>,
        limit: NonZeroUsize,
        output: &mut DataChunk,
    ) -> Result<bool, E> {
        let OperatorKind::Gather {
            input,
            mode,
            splits,
            leader_end,
            keys,
        } = &node.kind
        else {
            return Err(Error::InvalidProgram.into());
        };
        if self.initial.is_some() {
            self.open(
                input,
                mode,
                splits,
                *leader_end,
                !keys.is_empty(),
                ctx.memory,
            )?;
        }
        let context = |id, range| {
            let worker = match mode {
                GatherMode::Partitions { owners, .. } => Some((id, owners.as_slice())),
                _ => None,
            };
            Context {
                inputs: Inputs {
                    worker,
                    range,
                    scan_slots: self.slots.as_deref(),
                    ..ctx.inputs
                },
                ..*ctx
            }
        };
        if keys.is_empty() {
            while let Some(branch) = self.branches.get_mut(self.current) {
                let child = context(self.current, branch.range);
                if branch
                    .root
                    .next(input, &child, measurements, &mut None, limit, output)?
                    == PullResult::Data
                {
                    return Ok(true);
                }
                *branch.root = OperatorState::Empty;
                self.current += 1;
            }
            return Ok(false);
        }
        let bound = match (&input.kind, mode) {
            (OperatorKind::Sort { input_layout, .. }, GatherMode::Partitions { .. }) => {
                Some(SortKey::bind_all(keys, input_layout)?)
            }
            (_, GatherMode::Ranges) => None,
            _ => return Err(Error::InvalidProgram.into()),
        };
        let compare = |a: &Row, b: &Row| match &bound {
            Some(keys) => sort::compare_rows(a, b, keys),
            None => parallel::compare_ranges(a, b, keys),
        };
        let mut refill = |id: usize, branch: &mut Branch<E>, demand| -> Result<bool, E> {
            if branch.offset == branch.batch.logical_len() {
                branch.batch.clear();
                let child = context(id, branch.range);
                if branch.root.next(
                    input,
                    &child,
                    measurements,
                    &mut None,
                    demand,
                    &mut branch.batch,
                )? == PullResult::End
                {
                    *branch.root = OperatorState::Empty;
                    return Ok(false);
                }
                branch.offset = 0;
            }
            let position = branch
                .batch
                .rows()
                .position(branch.offset, branch.batch.physical_len())
                .ok_or(Error::InvalidRow)?;
            branch
                .batch
                .row(&input.output, position, &mut branch.head)
                .map_err(Error::from)?;
            branch.held.resize(row_bytes(&branch.head))?;
            Ok(true)
        };
        let mut columns = Columns::new(&node.output, ctx.inputs.cache, limit.get());
        for offset in 0..limit.get() {
            ctx.control.check()?;
            if !self.started {
                for (id, branch) in self.branches.iter_mut().enumerate() {
                    if refill(id, branch, limit)? {
                        self.heap.push(id);
                    }
                }
                for root in (0..self.heap.len() / 2).rev() {
                    streams::sift(&mut self.heap, root, |a, b| {
                        compare(&self.branches[a].head, &self.branches[b].head)
                    })?;
                }
                self.started = true;
            } else if let Some(&id) = self.heap.first() {
                if !refill(
                    id,
                    &mut self.branches[id],
                    NonZeroUsize::new(limit.get() - offset).unwrap(),
                )? {
                    self.heap.swap_remove(0);
                }
                streams::sift(&mut self.heap, 0, |a, b| {
                    compare(&self.branches[a].head, &self.branches[b].head)
                })?;
            }
            let Some(&winner) = self.heap.first() else {
                break;
            };
            let branch = &mut self.branches[winner];
            let more = columns.append(&branch.head)?;
            branch.head.clear();
            branch.held.resize(0)?;
            branch.offset += 1;
            if !more {
                break;
            }
        }
        columns.finish(output).map_err(E::from)
    }
}
