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

use super::*;
pub type OwnedScan<E> = Box<dyn Iterator<Item = Result<Row, E>> + Send>;

/// A heap lookup can skip an invisible row. Return control to the executor
/// between candidates so it can check the current fetch's cancellation signal.
pub enum ScanRows<E> {
    Visible(OwnedScan<E>),
    Candidates(Box<dyn Iterator<Item = Result<Option<Row>, E>> + Send>),
}

impl<E: From<ReadInterruption>> ScanRows<E> {
    pub(super) fn read(&mut self, control: ExecContext<'_>, max: NonZeroUsize) -> Batch<E> {
        Scan(|| loop {
            control.check()?;
            match self {
                Self::Visible(rows) => return rows.next().transpose(),
                Self::Candidates(rows) => match rows.next().transpose()? {
                    Some(None) => continue,
                    row => return Ok(row.flatten()),
                },
            }
        })
        .next_batch(max)
    }
}

impl MemoryBudget {
    /// A scoped iterator cannot keep borrowed transaction handles between
    /// commands. Keep the allocation charged until drop, releasing each row's
    /// payload as ownership passes to the consumer.
    pub fn retain_scan<E: From<crate::operator::MemoryLimit>>(
        &self,
        rows: impl Iterator<Item = Result<Row, E>>,
    ) -> Result<OwnedScan<E>, E> {
        let mut charge = self.reserve();
        let mut retained = Vec::new();
        for row in rows {
            let row = row?;
            charge.reserve_slot(&mut retained)?;
            charge.grow(row_bytes(&row))?;
            retained.push(row);
        }
        Ok(Box::new(retained.into_iter().map(move |row| {
            charge.release(row_bytes(&row));
            Ok(row)
        })))
    }
}

pub trait ResumableReader: IndexReader {
    fn resume_index(
        &self,
        memory: &MemoryBudget,
        base: &Self::Storage,
        probe: &Self::Probe,
        key: &IndexSearch,
        check: &mut dyn FnMut() -> Result<(), Self::Error>,
    ) -> Result<ScanRows<Self::Error>, Self::Error>;

    fn resume_scan(
        &self,
        memory: &MemoryBudget,
        table: &Self::Table,
        slots: Option<&[usize]>,
        bounds: ScanBounds<'_>,
    ) -> Result<OwnedScan<Self::Error>, Self::Error> {
        self.resume_scan_batched(memory, table, slots, bounds, NonZeroUsize::MAX)
    }

    /// Cap each read, not the total number of rows returned by the cursor.
    fn resume_scan_batched(
        &self,
        memory: &MemoryBudget,
        table: &Self::Table,
        slots: Option<&[usize]>,
        bounds: ScanBounds<'_>,
        max_batch: NonZeroUsize,
    ) -> Result<OwnedScan<Self::Error>, Self::Error>;
}

/// Store the iterator only after its first demand. A parallel primary plan
/// covers the full key space, so a suspended scan can visit its ranges in order.
#[derive(Default)]
pub(super) struct Source<E> {
    rows: Option<ScanRows<E>>,
    range: usize,
}

impl<E> Source<E> {
    pub fn new() -> Self {
        Self {
            rows: None,
            range: 0,
        }
    }

    pub fn read<R: ResumableReader + StatementReader<Error = E>>(
        &mut self,
        table: &R::Table,
        access: &ScanAccess<R::Index>,
        ctx: &Context<'_, R>,
        max: NonZeroUsize,
    ) -> Batch<E>
    where
        E: Send + From<ReadInterruption> + From<Error> + From<crate::operator::MemoryLimit> + 'static,
    {
        let reader = ctx.reader;
        let slots = ctx.inputs.scan_slots;
        loop {
            if self.rows.is_none() {
                self.rows = Some(match access {
                    ScanAccess::Table(PrimaryScan::Point(args)) => {
                        let mut values = Vec::new();
                        let Some(bounds) =
                            crate::operator::access::point(args, ctx.inputs.parameters, &mut values)?
                        else {
                            return Ok(None);
                        };
                        ScanRows::Visible(reader.resume_scan(ctx.memory, table, slots, bounds)?)
                    }
                    ScanAccess::BitmapProbes { .. } | ScanAccess::BitmapOr(_) => {
                        return Err(R::invalid_row());
                    }
                    ScanAccess::Table(PrimaryScan::Serial(selection)) => {
                        let Some(bounds) =
                            crate::operator::access::resolve(*selection, ctx.inputs.parameters)?
                        else {
                            return Ok(None);
                        };
                        ScanRows::Visible(reader.resume_scan(ctx.memory, table, slots, bounds)?)
                    }
                    ScanAccess::Table(PrimaryScan::ParallelRanges(ranges)) => {
                        let Some(range) = ranges.get(self.range) else {
                            return Ok(None);
                        };
                        ScanRows::Visible(reader.resume_scan(
                            ctx.memory,
                            table,
                            slots,
                            ScanBounds::PrimaryRange {
                                first: *range.start(),
                                last: *range.end(),
                            },
                        )?)
                    }
                    ScanAccess::Secondary { index, key } => {
                        let base = match slots {
                            Some(slots) => reader.prepare_selected(table, slots)?,
                            None => reader.prepare(table)?,
                        };
                        let probe = reader.prepare_index(&base, index)?;
                        let bound;
                        let key = if let IndexSearch::ParameterPrefix { parameter, bitmap, .. } = key {
                            let Some(search) = ctx.inputs.parameter_prefix(*parameter, *bitmap)? else {
                                return Ok(None);
                            };
                            bound = search;
                            &bound
                        } else {
                            key
                        };
                        match key {
                            IndexSearch::Point(value) if value.is_null() => return Ok(None),
                            IndexSearch::SignedRange { lower, upper } if lower > upper => {
                                return Ok(None);
                            }
                            _ => {
                                reader.resume_index(ctx.memory, &base, &probe, key, &mut || {
                                    Ok(ctx.control.check()?)
                                })?
                            }
                        }
                    }
                    ScanAccess::Fulltext(search) => {
                        reader.fulltext(table, search)?;
                        return Err(R::invalid_row());
                    }
                    ScanAccess::Ann(search) => {
                        reader.ann(table, search)?;
                        return Err(R::invalid_row());
                    }
                });
            }
            let rows = self.rows.as_mut().unwrap();
            let batch = rows.read(ctx.control, max)?;
            if batch.is_some()
                || !matches!(access, ScanAccess::Table(PrimaryScan::ParallelRanges(_)))
            {
                return Ok(batch);
            }
            self.rows = None;
            self.range += 1;
        }
    }
}
