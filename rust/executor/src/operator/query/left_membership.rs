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

//! A LEFT JOIN B ON (a.key, b.key) IN C. No row from B has been
//! consumed until both hash tables are ready, so a budget miss can
//! still switch to a streaming left join on the same statement snapshot.
use super::*;
use crate::operator::full_hash::ProbeState;
use physical_expr::InputSlot;
use physical_plan::{Inner, JoinMethod, JoinOutput};

fn one<E: From<Error>>(input: &mut Pull<'_, E>) -> Result<Option<Row>, E> {
    match input(NonZeroUsize::MIN)? {
        Some(mut batch) if batch.len() == 1 => Ok(batch.pop()),
        None => Ok(None),
        _ => Err(Error::InvalidRow.into()),
    }
}

/// Both a statement and a suspended cursor retain just the current
/// probe position. In particular, never materialize the join output.
pub(super) enum State<E> {
    Hash {
        tables: Box<(ProbeState, ProbeState)>,
        candidates: Option<OwnedScan<E>>,
    },
    Rescan {
        owners: ScanRows<E>,
        join: Box<crate::operator::nested_loop::JoinState<Option<ScanRows<E>>>>,
    },
}

pub(super) fn pull<'a, R: StatementReader>(
    state: &mut Option<State<R::Error>>,
    node: &'a Operator<R::Table, R::Index>,
    ctx: &Context<'_, R>,
    measurements: &mut Option<state::Measurements<'a, R::Table, R::Index>>,
    stream: &mut Option<&mut Pull<'_, R::Error>>,
    max: NonZeroUsize,
) -> Batch<R::Error> {
    let Operator::Join {
        outer: first, inner: Inner::Table(owner),
        method: JoinMethod::HashPairs { keys, widths, build_left: false }, ..
    } = node else { return Err(Error::InvalidProgram.into()) };
    let Operator::Join {
        outer: candidates, inner: Inner::Query(pairs),
        method: JoinMethod::HashPairs { keys: first_keys, widths: first_widths, build_left: false }, ..
    } = first.as_ref() else { return Err(Error::InvalidProgram.into()) };
    let Operator::Scan { table, .. } = candidates.as_ref() else { return Err(Error::InvalidProgram.into()) };
    let Context { reader, control, memory, .. } = *ctx;
    // A candidate can contain unbounded text. Reading ahead may use up
    // memory needed for the current row in both probe states.
    let open_candidates = || reader.resume_scan_batched(
        memory, table, None, ScanBounds::Full, NonZeroUsize::MIN,
    );
    if state.is_none() {
        let built = build(node, owner, &pairs.root, keys, first_keys, ctx)?;
        let active = if let Some((mut index, mut retained)) = built {
            let first_count = index.start_probing(memory);
            let owner_count = retained.start_probing(memory);
            if let Some(metrics) = control.metrics {
                metrics.record_build(first, first_count as u64, Some(first_count));
                metrics.record_build(node, owner_count as u64, Some(owner_count));
            }
            State::Hash {
                tables: Box::new((index, retained)),
                candidates: stream.is_none().then(open_candidates).transpose()?,
            }
        } else {
            State::Rescan {
                owners: ScanRows::Visible(reader.resume_scan(memory, owner, None, ScanBounds::Full)?),
                join: Box::new(crate::operator::nested_loop::JoinState::new(memory)),
            }
        };
        *state = Some(active);
    }

    let mut scanned = measurements.as_mut().map(|m| m.take(candidates));
    let result = match state.as_mut().ok_or(Error::InvalidProgram)? {
        State::Hash { tables, candidates: rows } => {
            let (index, retained) = tables.as_mut();
            let mut matched = measurements.as_mut().map(|m| m.take(first));
            let result = retained.pull(
                || Invocation::row(&mut matched, || one(&mut |limit| index.pull(
                    || match rows {
                        Some(cursor) => Invocation::row(&mut scanned, || cursor.next().transpose()),
                        None => one(stream.as_deref_mut().ok_or(Error::InvalidProgram)?),
                    },
                    first_keys, *first_widths, false, JoinOutput::Matches,
                    false, false, control, limit, |_| Ok(true),
                ))),
                keys, *widths, false, JoinOutput::Matches, true, false, control, max, |_| Ok(true),
            );
            if let (Some(m), Some(sample)) = (measurements.as_mut(), matched) {
                m.put(first, sample);
            }
            result
        }
        State::Rescan { owners, join } => {
            let ([(InputSlot(column), owner_key)], [(candidate_key, InputSlot(1))]) =
                (keys.as_slice(), first_keys.as_slice()) else { return Err(Error::InvalidProgram.into()) };
            if *column != first_widths.0 { return Err(Error::InvalidProgram.into()); }
            let Operator::Aggregate { input, keys, .. } = &pairs.root else { return Err(Error::InvalidProgram.into()) };
            let [left, right] = keys.as_slice() else { return Err(Error::InvalidProgram.into()) };
            let Operator::Scan { table: source, .. } = input.as_ref() else { return Err(Error::InvalidProgram.into()) };
            let witnesses = reader.prepare(source)?;
            let int4 = sql_types::Oid::INT4.sql_type();
            let mut batch = join.pull_with(
                &mut |limit| owners.read(control, limit), Some(*owner_key), None, |_, _| Ok(None),
                |cursor, _, limit| {
                    if cursor.is_none() {
                        scanned = measurements.as_mut().map(|m| m.take(candidates));
                        *cursor = Some(ScanRows::Visible(open_candidates()?));
                    }
                    let mut read = || cursor.as_mut().ok_or(Error::InvalidProgram)?.read(control, limit);
                    match &mut scanned {
                        Some(sample) => sample.pull(read, Vec::len),
                        None => read(),
                    }
                },
                JoinOutput::PreserveLeft { null_width: first_widths.0 },
                |row| {
                    let value = |i: usize| row.get(i).ok_or(Error::MissingInput)?.as_i64().map_err(Error::from);
                    let (Some(a), Some(b)) = (value(owner_key.0)?, value(widths.1 + candidate_key.0)?) else {
                        return Ok(false);
                    };
                    // A positive IN needs just one matching witness.
                    let mut scan = reader.scan(&witnesses, ScanBounds::Full)?;
                    let mut sample = control.metrics.map(|m| Invocation::new(m, input.as_ref()));
                    loop {
                        control.check()?;
                        let Some(witness) = Invocation::row(&mut sample, || scan.advance())? else {
                            return Ok(false);
                        };
                        let column = |slot: InputSlot| witness.value(slot.0, &int4)
                            .and_then(|v| v.as_i64()).map_err(Error::from);
                        if column(left.slot)? == Some(a) && column(right.slot)? == Some(b) {
                            return Ok(true);
                        }
                    }
                },
                max,
            )?;
            // Restore [B, two internal group slots, A] for the projection.
            for row in batch.iter_mut().flatten() {
                row.resize(row.len() + 2, ScalarValue::NULL);
                row.rotate_left(widths.1);
            }
            Ok(batch)
        }
    };
    if let (Some(m), Some(sample)) = (measurements, scanned) {
        m.put(candidates, sample);
    }
    result
}

fn build<R: StatementReader>(
    node: &Operator<R::Table, R::Index>,
    owner: &R::Table,
    pairs: &Operator<R::Table, R::Index>,
    keys: &[(InputSlot, InputSlot)],
    first_keys: &[(InputSlot, InputSlot)],
    ctx: &Context<'_, R>,
) -> Result<Option<(ProbeState, ProbeState)>, R::Error> {
    let Context { inputs, reader, control, eval, memory } = *ctx;
    let owners = reader.prepare(owner)?;
    // Share one allowance across the grouped pairs and both hash tables.
    // Stream grouped rows into the hash table instead of retaining a copy.
    // The hash target sizes bucket directories, not the decoded row data.
    let (budget, exhausted) = memory.for_inner_build();
    let build = || {
        let mut index = None;
        instantiate(pairs, inputs.subquery(), reader, control, eval, &budget, &mut |rows| {
            index = Some(ProbeState::build(|| one(rows), first_keys, false, control, &budget)?);
            Ok(())
        })?;
        let mut rows = match control.metrics {
            Some(metrics) => reader.measured_scan(&owners, ScanBounds::Full, metrics.scan_owner(node))?,
            None => reader.scan(&owners, ScanBounds::Full)?,
        };
        let retained = ProbeState::build(|| {
            rows.advance()?.map(|row| row.into_row_values(R::layout(&owners))
                .map_err(|e| R::Error::from(Error::from(e)))).transpose()
        }, keys, false, control, &budget)?;
        Ok::<_, R::Error>((index.ok_or(Error::InvalidProgram)?, retained))
    };
    match build() {
        Ok(built) => Ok(Some(built)),
        Err(_) if exhausted.load(Ordering::Relaxed) => {
            control.check()?;
            if let Some(metrics) = control.metrics {
                metrics.record_build(node, 0, None);
            }
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
