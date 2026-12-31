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
    pub(super) fn next_row(&mut self, control: ExecContext<'_>) -> Result<Option<Row>, E> {
        loop {
            control.check()?;
            match self {
                Self::Visible(rows) => return rows.next().transpose(),
                Self::Candidates(rows) => match rows.next().transpose()? {
                    Some(None) => continue,
                    row => return Ok(row.flatten()),
                },
            }
        }
    }
}

pub trait ResumableReader: IndexReader {
    /// A reader that evaluates expressions while fetching a row may have
    /// to deliver it before looking at the next one.
    fn scan_requires_row_order(&self, table: &Self::Table) -> Result<bool, Self::Error>;

    /// Retain ordered candidate locators. Fetch each heap row on demand.
    fn resume_bitmap(
        &self,
        memory: &MemoryBudget,
        base: &Self::Storage,
        searches: &[(&Self::Probe, &physical_plan::TupleSearch)],
        inputs: Option<&mut [crate::operator::ProbeStats]>,
        check: &mut dyn FnMut() -> Result<(), Self::Error>,
    ) -> Result<(ScanRows<Self::Error>, u64), Self::Error>;

    fn resume_index(
        &self,
        memory: &MemoryBudget,
        base: &Self::Storage,
        probe: &Self::Probe,
        key: &IndexSearch,
        partition: Option<(i64, i64)>,
        bitmap_rows: Option<&mut Option<u64>>,
        check: &mut dyn FnMut() -> Result<(), Self::Error>,
    ) -> Result<ScanRows<Self::Error>, Self::Error>;

    /// `slots` determines the bound scan layout, including system columns.
    /// `payload` can further restrict decoding without changing that layout.
    fn resume_scan(
        &self,
        memory: &MemoryBudget,
        table: &Self::Table,
        slots: Option<&[usize]>,
        payload: Option<&[usize]>,
        bounds: ScanBounds,
        owner: Option<crate::operator::ScanOwner>,
    ) -> Result<OwnedScan<Self::Error>, Self::Error>;
}

/// Store the iterator only after its first demand. A parallel primary plan
/// covers the full key space, so a suspended scan can visit its ranges in order.
#[derive(Default)]
pub(super) struct Source<E> {
    rows: Option<ScanRows<E>>,
    range: usize,
    ranges: Option<std::collections::btree_set::IntoIter<i64>>,
}

impl<E> Source<E> {
    pub fn new() -> Self {
        Self {
            rows: None,
            range: 0,
            ranges: None,
        }
    }

    pub(super) fn consume<R: StatementReader<Error = E>>(
        &mut self,
        node: &Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        max: NonZeroUsize,
        payload: Option<&[usize]>,
        mut consume: impl FnMut(Row) -> Result<bool, E>,
    ) -> Result<usize, E>
    where
        E: Send
            + From<ReadInterruption>
            + From<Error>
            + From<crate::operator::MemoryLimit>
            + 'static,
    {
        let OperatorKind::Scan { table, access } = &node.kind else {
            return Err(R::invalid_row());
        };
        let reader = ctx.reader;
        let slots = ctx.inputs.scan_slots;
        let owner = ctx.control.metrics.map(|metrics| metrics.scan_owner(node));
        loop {
            if self.rows.is_none() {
                self.rows = Some(match access {
                    ScanAccess::Table(PrimaryScan::Point(args)) => {
                        let mut values = Vec::new();
                        let Some(bounds) = crate::operator::access::point(
                            args,
                            ctx.inputs.parameters,
                            &mut values,
                        )?
                        else {
                            return Ok(0);
                        };
                        ScanRows::Visible(reader.resume_scan(
                            ctx.memory,
                            table,
                            slots,
                            payload,
                            bounds,
                            owner.clone(),
                        )?)
                    }
                    ScanAccess::BitmapProbes { .. } | ScanAccess::BitmapOr(_) => {
                        let base = match slots {
                            Some(slots) => reader.prepare_selected(table, slots)?,
                            None => reader.prepare(table)?,
                        };
                        let mut bound = Vec::new();
                        let probes =
                            search::bitmap(reader, &base, access, ctx.eval.outer, &mut bound)?;
                        let searches = probes
                            .iter()
                            .map(|(probe, key)| (probe, *key))
                            .collect::<Vec<_>>();
                        let mut inputs = owner
                            .as_ref()
                            .map(|_| vec![crate::operator::ProbeStats::default(); searches.len()]);
                        let (scan, rows) = reader.resume_bitmap(
                            ctx.memory,
                            &base,
                            &searches,
                            inputs.as_deref_mut(),
                            &mut || Ok(ctx.control.check()?),
                        )?;
                        if let (Some(metrics), Some(inputs)) = (ctx.control.metrics, inputs) {
                            metrics.record_probes(
                                node,
                                crate::operator::ProbeStats { loops: 1, rows },
                            );
                            metrics.scan_owner(node).record(inputs);
                        }
                        scan
                    }
                    ScanAccess::Table(PrimaryScan::Serial(selection)) => {
                        let Some(bounds) =
                            crate::operator::access::resolve(*selection, ctx.inputs.parameters)?
                        else {
                            return Ok(0);
                        };
                        let bounds = match ctx.inputs.range {
                            Some((first, last)) if matches!(bounds, ScanBounds::Full) => {
                                ScanBounds::ParallelRange { first, last }
                            }
                            Some(_) => return Err(R::invalid_row()),
                            None => bounds,
                        };
                        ScanRows::Visible(reader.resume_scan(
                            ctx.memory,
                            table,
                            slots,
                            payload,
                            bounds,
                            owner.clone(),
                        )?)
                    }
                    ScanAccess::Table(PrimaryScan::ParallelRanges(ranges)) => {
                        let range = match ctx.inputs.worker {
                            Some(worker) => crate::operator::parallel::worker_ranges(ranges, worker.count).nth(worker.id),
                            None => ranges.get(self.range).cloned(),
                        };
                        let Some(range) = range else {
                            return Ok(0);
                        };
                        ScanRows::Visible(reader.resume_scan(
                            ctx.memory,
                            table,
                            slots,
                            payload,
                            ScanBounds::ParallelRange {
                                first: *range.start(),
                                last: *range.end(),
                            },
                            owner.clone(),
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
                                if let Some(metrics) = ctx.control.metrics {
                                    metrics.record_probes(node, crate::operator::ProbeStats::default());
                                }
                                return Ok(0);
                            };
                            bound = search;
                            &bound
                        } else {
                            key
                        };
                        let outer = ctx.eval.outer;
                        let mut resolved = None;
                        let key = match key {
                            IndexSearch::Endpoint(bounds) => {
                                let Some(row) = search::endpoint(
                                    reader,
                                    &base,
                                    &probe,
                                    bounds,
                                    outer,
                                    ctx.control,
                                )?
                                else {
                                    return Ok(0);
                                };
                                consume(row)?;
                                // Mark the one-shot endpoint exhausted.
                                self.rows = Some(ScanRows::Visible(Box::new(std::iter::empty())));
                                return Ok(1);
                            }
                            IndexSearch::OuterAny(slots) => {
                                if self.ranges.is_none() {
                                    self.ranges = Some(search::keys(slots, outer)?.into_iter());
                                }
                                let Some(value) = self.ranges.as_mut().and_then(Iterator::next)
                                else {
                                    return Ok(0);
                                };
                                resolved.insert(IndexSearch::Tuple(search::member(value)))
                            }
                            _ => {
                                let Some(key) = search::resolve(key, outer, &mut resolved, || {
                                    if let Some(metrics) = ctx.control.metrics {
                                        metrics.record_probes(
                                            node,
                                            crate::operator::ProbeStats::default(),
                                        );
                                    }
                                })?
                                else {
                                    return Ok(0);
                                };
                                key
                            }
                        };
                        match key {
                            IndexSearch::Point(value) if value.is_null() => return Ok(0),
                            IndexSearch::SignedRange { lower, upper } if lower > upper => {
                                return Ok(0);
                            }
                            _ => {
                                let mut locators = None;
                                let sample = ctx.control.metrics.map(|_| &mut locators);
                                let rows = reader.resume_index(
                                    ctx.memory,
                                    &base,
                                    &probe,
                                    key,
                                    ctx.inputs.range,
                                    sample,
                                    &mut || Ok(ctx.control.check()?),
                                )?;
                                if let (Some(metrics), Some(rows)) = (ctx.control.metrics, locators)
                                {
                                    metrics.record_probes(
                                        node,
                                        crate::operator::ProbeStats { loops: 1, rows },
                                    );
                                }
                                rows
                            }
                        }
                    }
                    ScanAccess::Fulltext(search) => {
                        let source = reader.fulltext(table, search)?;
                        let rows = crate::operator::retrieval::documents(source)?;
                        ScanRows::Candidates(Box::new(rows))
                    }
                    ScanAccess::Ann(search) => {
                        use crate::operator::retrieval::CandidateLookup;
                        let (keys, mut lookup) = reader.ann(table, search)?;
                        let mut held = ctx.memory.reserve();
                        held.grow(keys.capacity().saturating_mul(size_of::<u64>()))?;
                        ScanRows::Candidates(Box::new(keys.into_iter().map(move |key| {
                            let _reservation = &held;
                            lookup.lookup(key).map(|value| value.map(|v| vec![v]))
                        })))
                    }
                });
            }
            let rows = self.rows.as_mut().unwrap();
            let mut count = 0;
            while count < max.get() {
                let Some(row) = rows.next_row(ctx.control)? else {
                    break;
                };
                count += 1;
                if !consume(row)? {
                    break;
                }
            }
            if count == 0 && self.ranges.as_ref().is_some_and(|ranges| ranges.len() != 0) {
                self.rows = None;
                continue;
            }
            if count != 0
                || ctx.inputs.worker.is_some()
                || !matches!(access, ScanAccess::Table(PrimaryScan::ParallelRanges(_)))
            {
                return Ok(count);
            }
            self.rows = None;
            self.range += 1;
        }
    }
}
