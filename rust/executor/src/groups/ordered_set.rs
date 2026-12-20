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

//! Ordered-set finals operate on typed values, using the same ordering and
//! equality as the sort operator, including DESC and explicit NULL placement.
use super::{
    transition::Ordered, BoundSortKey, Error, MemoryLimit, RowLayout, ScalarValue, SortKey,
};
use crate::{memory::Reservation, operators, plan::OrderedSetCall, spill::SortRow};
use sql_types::postgres::{builtins::procedure::OrderedSet, Array, Oid};

pub(super) fn finish<E: From<Error> + From<MemoryLimit>>(
    call: &OrderedSetCall,
    mut data: Ordered,
    group: &[ScalarValue],
    layout: &RowLayout,
    params: &[ScalarValue],
    eval: scalar::EvalContext<'_>,
    memory: &mut Reservation<'_>,
    check: &dyn Fn() -> Result<(), E>,
) -> Result<ScalarValue, E> {
    let row = call
        .group_slots
        .iter()
        .map(|&i| group.get(i).cloned().ok_or(Error::InvalidRow))
        .collect::<Result<Vec<_>, _>>()?;
    let direct = call
        .direct
        .iter()
        .map(|e| e.evaluate_with_values(&row, params, eval))
        .collect::<Result<Vec<_>, _>>()?;
    let mut order = SortKey::bind_all(&call.order, layout)?;
    for (i, key) in order.iter_mut().enumerate() {
        key.key.slot = scalar::InputSlot(i);
    }
    operators::sort(&mut data.rows, &order, check)?;
    let rows = &data.rows;
    let result = if call.kind.hypothetical() {
        hypothetical(call.kind, direct, rows, &order, check)?
    } else if call.kind == OrderedSet::Mode {
        mode(rows, &order, check)?
    } else {
        let [arg] = direct.as_slice() else {
            return Err(Error::InvalidProgram.into());
        };
        if arg.is_null() || (call.multiple && rows.is_empty()) {
            ScalarValue::NULL
        } else if call.multiple {
            let bytes = arg
                .as_bytes()
                .map_err(Error::from)?
                .ok_or(Error::InvalidRow)?;
            let raw = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
            let mut array = Array::parse(raw, Oid::FLOAT8_ARRAY).ok_or(Error::InvalidText)?;
            for value in &mut array.elements {
                let Some(fraction) = value else { continue };
                let p = fraction.parse::<f64>().map_err(|_| Error::InvalidText)?;
                let datum = percentile(call, rows, p)?;
                *value = (!datum.is_null())
                    .then(|| scalar::postgres_text(&datum, call.element))
                    .transpose()?;
            }
            ScalarValue::binary(array.to_string().into_bytes().into())
        } else {
            let fraction = arg
                .as_float()
                .map_err(Error::from)?
                .ok_or(Error::InvalidRow)?;
            percentile(call, rows, fraction)?
        }
    };
    let retained = rows.iter().fold(
        rows.capacity().saturating_mul(size_of::<SortRow>()),
        |sum, row| sum.saturating_add(row.retained_bytes()),
    );
    memory.release(retained);
    Ok(result)
}

fn value(row: &SortRow) -> Result<&ScalarValue, Error> {
    row.values()?.first().ok_or(Error::InvalidRow)
}

fn percentile(call: &OrderedSetCall, rows: &[SortRow], p: f64) -> Result<ScalarValue, Error> {
    if !(0.0..=1.0).contains(&p) {
        return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            format!("percentile value {p} is not between 0 and 1"),
        ))));
    }
    if rows.is_empty() {
        return Ok(ScalarValue::NULL);
    }
    if call.kind == OrderedSet::PercentileDisc {
        let k = ((p * rows.len() as f64).ceil() as usize).saturating_sub(1);
        return value(&rows[k]).cloned();
    }
    let pos = p * (rows.len() - 1) as f64;
    let a = value(&rows[pos.floor() as usize])?;
    if pos.fract() == 0.0 {
        return Ok(a.clone());
    }
    let b = value(&rows[pos.ceil() as usize])?;
    if call.element == Oid::INTERVAL {
        return Ok(sql_function::interval::interpolate(a, b, pos.fract())?);
    }
    let a = a.as_float()?.ok_or(Error::InvalidRow)?;
    let b = b.as_float()?.ok_or(Error::InvalidRow)?;
    Ok(ScalarValue::double(a + pos.fract() * (b - a)))
}

fn mode<E: From<Error>>(
    rows: &[SortRow],
    keys: &[BoundSortKey<'_>],
    check: &dyn Fn() -> Result<(), E>,
) -> Result<ScalarValue, E> {
    let mut winner = ScalarValue::NULL;
    let mut best = 0;
    let mut count = 0;
    for (i, row) in rows.iter().enumerate() {
        if i.is_multiple_of(1024) {
            check()?;
        }
        if i == 0 || !operators::compare(&rows[i - 1], row, keys)?.is_eq() {
            count = 0;
        }
        count += 1;
        if count > best {
            winner = value(row)?.clone();
            best = count;
        }
    }
    Ok(winner)
}

fn hypothetical<E: From<Error>>(
    kind: OrderedSet,
    args: Vec<ScalarValue>,
    rows: &[SortRow],
    keys: &[BoundSortKey<'_>],
    check: &dyn Fn() -> Result<(), E>,
) -> Result<ScalarValue, E> {
    let target = SortRow::new(args, rows.len(), false)?;
    let mut before = 0i64;
    let mut peers = 0i64;
    let mut groups = 0i64;
    for (i, row) in rows.iter().enumerate() {
        if i.is_multiple_of(1024) {
            check()?;
        }
        match operators::compare(row, &target, keys)? {
            std::cmp::Ordering::Less => {
                before += 1;
                if kind == OrderedSet::DenseRank
                    && (i == 0 || !operators::compare(&rows[i - 1], row, keys)?.is_eq())
                {
                    groups += 1;
                }
            }
            std::cmp::Ordering::Equal => peers += 1,
            std::cmp::Ordering::Greater => break,
        }
    }
    Ok(match kind {
        OrderedSet::Rank => ScalarValue::bigint(before + 1),
        OrderedSet::DenseRank => ScalarValue::bigint(groups + 1),
        OrderedSet::PercentRank => ScalarValue::double(before as f64 / rows.len().max(1) as f64),
        OrderedSet::CumeDist => {
            ScalarValue::double((before + peers + 1) as f64 / (rows.len() + 1) as f64)
        }
        _ => return Err(Error::InvalidProgram.into()),
    })
}
