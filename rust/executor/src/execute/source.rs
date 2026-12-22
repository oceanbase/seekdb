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

pub trait ResumableReader: IndexReader {
    fn resume_index(
        &self,
        base: &Self::Storage,
        probe: &Self::Probe,
        key: &IndexSearch,
        check: &mut dyn FnMut() -> Result<(), Self::Error>,
    ) -> Result<OwnedScan<Self::Error>, Self::Error>;

    fn resume_scan(
        &self,
        table: &Self::Table,
        slots: Option<&[usize]>,
        bounds: ScanBounds,
    ) -> Result<OwnedScan<Self::Error>, Self::Error>;
}

/// Store the iterator only after its first demand. A parallel primary plan
/// covers the full key space, so a suspended scan can visit its ranges in order.
#[derive(Default)]
pub(super) struct Source<E> {
    pub rows: Option<OwnedScan<E>>,
    range: usize,
}

impl<E> Source<E> {
    pub fn new() -> Self {
        Self { rows: None, range: 0 }
    }

    pub fn read<R: StatementReader<Error = E>>(
        &mut self,
        table: &R::Table,
        access: &ScanAccess<R::Index>,
        ctx: &Context<'_, R>,
        max: NonZeroUsize,
    ) -> Batch<E>
    where
        E: Send + From<ReadInterruption> + From<Error> + From<crate::MemoryLimit> + 'static,
    {
        let reader = ctx.reader;
        let slots = ctx.inputs.scan_slots;
        loop {
            if self.rows.is_none() {
                self.rows = Some(match access {
                    ScanAccess::Table(PrimaryScan::Serial(selection)) => {
                        let Some(bounds) = crate::access::resolve(*selection, ctx.inputs.parameters)? else {
                            return Ok(None);
                        };
                        reader.resume_scan(table, slots, bounds)?
                    }
                    ScanAccess::Table(PrimaryScan::ParallelRanges(ranges)) => {
                        let Some(range) = ranges.get(self.range) else {
                            return Ok(None);
                        };
                        reader.resume_scan(
                            table,
                            slots,
                            ScanBounds::PrimaryRange {
                                first: *range.start(),
                                last: *range.end(),
                            },
                        )?
                    }
                    ScanAccess::Secondary { index, key } => {
                        let base = match slots {
                            Some(slots) => reader.prepare_selected(table, slots)?,
                            None => reader.prepare(table)?,
                        };
                        let probe = reader.prepare_index(&base, index)?;
                        match key {
                            IndexSearch::Point(value) if value.is_null() => return Ok(None),
                            IndexSearch::SignedRange { lower, upper } if lower > upper => return Ok(None),
                            _ => {
                                reader.resume_index(&base, &probe, key, &mut || Ok(ctx.control.check()?))?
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
            let batch = Scan(|| {
                ctx.control.check()?;
                rows.next().transpose()
            })
            .next_batch(max)?;
            if batch.is_some() || !matches!(access, ScanAccess::Table(PrimaryScan::ParallelRanges(_))) {
                return Ok(batch);
            }
            self.rows = None;
            self.range += 1;
        }
    }
}
