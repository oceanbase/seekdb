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
use super::{ExecContext, Row, ScalarValue, ScanBounds, StatementWriter, Writer};
use crate::rows::JoinedView;
use crate::write::ImageIo;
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
    pub left_io: Option<ImageIo>,
    pub right_io: Option<ImageIo>,
}

impl JoinMetrics {
    pub(in crate::session) fn new(io: bool) -> Self {
        Self {
            left_io: io.then(ImageIo::default),
            right_io: io.then(ImageIo::default),
            ..Self::default()
        }
    }
}

fn hash_left<const OBSERVE: bool>(
    stats: &mut JoinMetrics,
    writer: &mut Writer<'_>,
    join: &JoinedView,
    control: ExecContext<'_>,
    used: &mut usize,
    filter: Option<(&physical_expr::PhysicalExpr, physical_expr::EvalContext<'_>)>,
) -> Result<Matches> {
    if OBSERVE {
        stats.loops += 1;
    }
    let mut rows = Matches::new();
    writer.direct_input(stats.left_io.as_ref()).visit(&join.left, ScanBounds::Full, |row| {
        control.check()?;
        if OBSERVE {
            stats.read += 1;
        }
        if let Some((test, eval)) = filter {
            if test.evaluate_with_context(row.values(), eval)? != ScalarValue::boolean(true) {
                if OBSERVE {
                    stats.removed += 1;
                }
                return Ok(());
            }
        }
        let key = &row.values()[join.keys[0]];
        if !key.is_null() {
            let key = row_store::not_distinct_key(std::slice::from_ref(key))?;
            control.account_bytes(used, key.len())?;
            let values = row.into_values();
            control.account_rows(used, std::slice::from_ref(&values))?;
            if OBSERVE {
                stats.hashed += 1;
            }
            rows.entry(key).or_default().push(values);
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
    let rows = hash_left::<OBSERVE>(
        stats,
        writer,
        join,
        control,
        &mut 0,
        join.filter.as_deref().map(|f| (f, eval)),
    )?;
    writer
        .direct_input(stats.right_io.as_ref())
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
