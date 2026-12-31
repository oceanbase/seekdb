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

//! Read matching view rows for INSTEAD OF triggers.
use super::{ExecContext, Row, ScalarValue, ScanBounds, Writer};
use crate::rows::JoinedView;
use error::Result;
use std::collections::HashMap;

type Values = Vec<ScalarValue>;
type Matches = HashMap<Vec<u8>, Vec<Values>>;

#[derive(Default)]
pub(crate) struct JoinMetrics {
    pub loops: u64,
    pub read: u64,
    pub removed: u64,
    pub hashed: u64,
    pub probes: u64,
}

fn hash_left<const OBSERVE: bool>(
    stats: &mut JoinMetrics,
    writer: &mut Writer<'_>,
    join: &JoinedView,
    control: ExecContext<'_>,
    held: &mut executor::Reservation,
    filter: Option<(&physical_expr::PhysicalExpr, physical_expr::EvalContext<'_>)>,
) -> Result<Matches> {
    if OBSERVE {
        stats.loops += 1;
    }
    let mut rows = Matches::new();
    writer.direct().visit(&join.left, ScanBounds::Full, |row| {
        control.check()?;
        if OBSERVE {
            stats.read += 1;
        }
        if let Some((test, eval)) = filter {
            let evaluation = physical_expr::ColumnEvaluation::values(row.values(), &[], eval);
            if evaluation.value(test)? != ScalarValue::boolean(true) {
                if OBSERVE {
                    stats.removed += 1;
                }
                return Ok(());
            }
        }
        let key = &row.values()[join.keys[0]];
        if !key.is_null() {
            let key = row_store::not_distinct_key(std::slice::from_ref(key))?;
            if !rows.contains_key(&key) {
                held.grow(key.capacity() + size_of::<(Vec<u8>, Vec<Values>)>())?;
            }
            let matches = rows.entry(key).or_default();
            let values = row.into_values();
            held.reserve_slot(matches)?;
            held.retain_row(&values)?;
            if OBSERVE {
                stats.hashed += 1;
            }
            matches.push(values);
        }
        Ok(())
    })?;
    Ok(rows)
}

fn project(fields: &[(usize, usize)], left: &[ScalarValue], right: &[ScalarValue]) -> Values {
    let inputs = [left, right];
    fields
        .iter()
        .map(|&(i, slot)| inputs[i][slot].clone())
        .collect()
}

pub(super) fn visit<const OBSERVE: bool>(
    stats: &mut JoinMetrics,
    writer: &mut Writer<'_>,
    join: &JoinedView,
    control: ExecContext<'_>,
    eval: physical_expr::EvalContext<'_>,
    mut consume: impl FnMut(Row) -> Result<()>,
) -> Result<()> {
    let mut held = writer.session.memory.for_execution(control).reserve();
    let rows = hash_left::<OBSERVE>(
        stats,
        writer,
        join,
        control,
        &mut held,
        join.filter.as_deref().map(|f| (f, eval)),
    )?;
    writer
        .direct()
        .visit(&join.right, ScanBounds::Full, |right| {
            control.check()?;
            if OBSERVE {
                stats.probes += 1;
            }
            let key = &right.values()[join.keys[1]];
            if key.is_null() {
                return Ok(());
            }
            if let Some(matches) =
                rows.get(&row_store::not_distinct_key(std::slice::from_ref(key))?)
            {
                for left in matches {
                    consume(Row::from_values(project(
                        &join.columns,
                        left,
                        right.values(),
                    )))?;
                }
            }
            Ok(())
        })
}
