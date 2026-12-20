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

//! Transfer collection states across Gather without exposing internal framing
//! to SQL casts or interpreting binary strings as text.
use super::{AggregateExpr, Error, MemoryLimit, ScalarValue, State};
use crate::memory::Reservation;

fn buffer(state: &mut State) -> Result<&mut Vec<u8>, Error> {
    if matches!(state, State::Empty) {
        *state = State::Text(Vec::new());
    }
    match state {
        State::Text(bytes) => Ok(bytes),
        _ => Err(Error::InvalidProgram),
    }
}

fn length(input: &mut &[u8]) -> Result<u64, Error> {
    let (len, rest) = input.split_first_chunk::<8>().ok_or(Error::InvalidRow)?;
    *input = rest;
    Ok(u64::from_le_bytes(*len))
}

pub(super) fn advance<E: From<Error> + From<MemoryLimit>>(
    expr: &AggregateExpr,
    state: &mut State,
    row: &[ScalarValue],
    memory: &mut Reservation<'_>,
) -> Result<(), E> {
    let get = |slot: scalar::InputSlot| row.get(slot.0).ok_or(Error::InvalidRow);
    let bytes = |slot| get(slot)?.as_bytes().map_err(Error::from);
    match *expr {
        AggregateExpr::PartialString { slot, delimiter } => {
            let Some(value) = bytes(slot)? else {
                return Ok(());
            };
            let sep = bytes(delimiter)?.unwrap_or_default();
            let out = buffer(state)?;
            if out.is_empty() {
                // The first delimiter is discarded only by the first nonempty
                // state received by the final aggregate.
                memory.grow(8)?;
                out.extend_from_slice(&(sep.len() as u64).to_le_bytes());
            }
            memory.grow(sep.len().saturating_add(value.len()))?;
            out.extend_from_slice(sep);
            out.extend_from_slice(value);
        }
        AggregateExpr::CombineString(slot) => {
            let Some(mut value) = bytes(slot)? else {
                return Ok(());
            };
            let skip = usize::try_from(length(&mut value)?).map_err(|_| Error::InvalidRow)?;
            if matches!(state, State::Empty) {
                value = value.get(skip..).ok_or(Error::InvalidRow)?;
            }
            memory.grow(value.len())?;
            buffer(state)?.extend_from_slice(value);
        }
        AggregateExpr::PartialArray { slot, element } => {
            // Frame individual inputs so the final transition checks array
            // dimensions and lower bounds across worker boundaries as well.
            let value = get(slot)?;
            let item = (!value.is_null())
                .then(|| scalar::postgres_text(value, element))
                .transpose()?;
            let out = buffer(state)?;
            memory.grow(8)?;
            out.extend_from_slice(
                &item
                    .as_ref()
                    .map_or(u64::MAX, |s| s.len() as u64)
                    .to_le_bytes(),
            );
            if let Some(text) = item {
                memory.grow(text.len())?;
                out.extend_from_slice(text.as_bytes());
            }
        }
        AggregateExpr::CombineArray { slot, .. } => {
            let Some(mut input) = bytes(slot)? else {
                return Ok(());
            };
            if matches!(state, State::Empty) {
                *state = State::Array {
                    array: Default::default(),
                    last: None,
                };
            }
            let State::Array { array, .. } = state else {
                return Err(Error::InvalidProgram.into());
            };
            while !input.is_empty() {
                let item = match length(&mut input)? {
                    u64::MAX => None,
                    n => {
                        let len = usize::try_from(n).map_err(|_| Error::InvalidRow)?;
                        let (value, rest) = input.split_at_checked(len).ok_or(Error::InvalidRow)?;
                        input = rest;
                        Some(
                            std::str::from_utf8(value)
                                .map_err(|_| Error::InvalidRow)?
                                .to_owned(),
                        )
                    }
                };
                array.push::<E>(item, &[], &[], memory)?;
            }
        }
        _ => return Err(Error::InvalidProgram.into()),
    }
    Ok(())
}
