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

//! Match UPDATE FROM targets against the old view rows using a single
//! statement snapshot. Multiple matching inputs can update a tuple once.
use super::{ExecContext, Row, ScalarValue, ScanBounds, StatementWriter, Writer};
use crate::rows::JoinedView;
use error::Result;
use std::collections::HashMap;

type Values = Vec<ScalarValue>;
type Matches = HashMap<Vec<u8>, Vec<Values>>;

fn hash_left(writer: &mut Writer<'_>, join: &JoinedView, control: ExecContext<'_>, used: &mut usize) -> Result<Matches> {
    let mut rows = Matches::new();
    writer.direct().visit(&join.left, ScanBounds::Full, |row| {
        control.check()?;
        let key = &row.values()[join.keys[0]];
        if !key.is_null() {
            let key = row_store::not_distinct_key(std::slice::from_ref(key))?;
            control.account_bytes(used, key.len())?;
            let values = row.into_values();
            control.account_rows(used, std::slice::from_ref(&values))?;
            rows.entry(key).or_default().push(values);
        }
        Ok(())
    })?;
    Ok(rows)
}

fn project(fields: &[(usize, usize)], left: &[ScalarValue], right: &[ScalarValue]) -> Values {
    let inputs = [left, right];
    fields.iter().map(|&(i, slot)| inputs[i][slot].clone()).collect()
}

pub(super) fn visit(writer: &mut Writer<'_>, join: &JoinedView, control: ExecContext<'_>,
    mut consume: impl FnMut(Row) -> Result<()>) -> Result<()> {
    let rows = hash_left(writer, join, control, &mut 0)?;
    writer.direct().visit(&join.right, ScanBounds::Full, |right| {
        control.check()?;
        let key = &right.values()[join.keys[1]];
        if key.is_null() { return Ok(()); }
        if let Some(matches) = rows.get(&row_store::not_distinct_key(std::slice::from_ref(key))?) {
            for left in matches {
                consume(Row::from_values(project(&join.columns, left, right.values())))?;
            }
        }
        Ok(())
    })
}

#[derive(Default)]
pub(in crate::session) struct ActionRows {
    targets: Matches,
    sources: HashMap<Vec<u8>, Values>,
    pub(super) updated: u64,
}

impl ActionRows {
    pub(super) fn bind(writer: &mut Writer<'_>, join: &JoinedView, control: ExecContext<'_>) -> Result<Self> {
        let mut used = 0;
        let targets = hash_left(writer, join, control, &mut used)?;
        let mut sources = HashMap::new();
        writer.direct().visit(&join.right, ScanBounds::Full, |row| {
            control.check()?;
            let key = &row.values()[join.keys[1]];
            if key.is_null() { return Ok(()); }
            let key = row_store::not_distinct_key(std::slice::from_ref(key))?;
            if targets.contains_key(&key) && !sources.contains_key(&key) {
                let values = row.into_values();
                control.account_rows(&mut used, std::slice::from_ref(&values))?;
                control.account_bytes(&mut used, key.len())?;
                sources.insert(key, values);
            }
            Ok(())
        })?;
        Ok(Self { targets, sources, updated: 0 })
    }

    pub(super) fn apply(&mut self, writer: &mut Writer<'_>, join: &JoinedView, old: &[ScalarValue], new: &[ScalarValue],
        control: ExecContext<'_>) -> Result<bool> {
        let action = join.action.as_ref().ok_or_else(sql_error::invalid_row)?;
        let key = &old[action.old_key];
        if key.is_null() { return Ok(false); }
        let key = row_store::not_distinct_key(std::slice::from_ref(key))?;
        let Some(right) = self.sources.remove(&key) else { return Ok(false) };
        let targets = self.targets.remove(&key).ok_or_else(sql_error::invalid_row)?;
        let assigned = action.assignments.iter().map(|(i, _)| join.left.codec().columns()[*i].id).collect::<Vec<_>>();
        let start = self.updated;
        for before in targets {
            control.check()?;
            let mut after = before.clone();
            for (slot, program) in &action.assignments {
                after[*slot] = writer.session.evaluate_rule(writer.tx, program, new)?;
            }
            let index = writer.returned.as_ref().map_or(0, Vec::len);
            if writer.direct().update(&join.left, &before, &after, &assigned)? {
                self.updated += 1;
                if let Some(images) = &mut writer.returned {
                    // Capture normalized values and any changes made by
                    // BEFORE triggers, then restore the view's row type.
                    let image = images.get_mut(index).ok_or_else(sql_error::invalid_row)?;
                    let mut projected = Vec::new();
                    for row in image.row.values().chunks_exact(before.len()) {
                        projected.extend(project(&action.output, row, &right));
                    }
                    image.row = Row::from_values(projected);
                }
            }
        }
        Ok(start != self.updated)
    }
}
