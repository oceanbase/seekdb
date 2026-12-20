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

fn hash_left(
    writer: &mut Writer<'_>,
    join: &JoinedView,
    control: ExecContext<'_>,
    used: &mut usize,
    filter: Option<(&scalar::PhysicalExpr, scalar::EvalContext<'_>)>,
) -> Result<Matches> {
    let mut rows = Matches::new();
    writer.direct().visit(&join.left, ScanBounds::Full, |row| {
        control.check()?;
        if let Some((test, eval)) = filter {
            if test.evaluate_with_context(row.values(), eval)? != ScalarValue::boolean(true) {
                return Ok(());
            }
        }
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

pub(super) fn visit(
    writer: &mut Writer<'_>,
    join: &JoinedView,
    control: ExecContext<'_>,
    eval: scalar::EvalContext<'_>,
    mut consume: impl FnMut(Row) -> Result<()>,
) -> Result<()> {
    let rows = hash_left(writer, join, control, &mut 0, join.filter.as_deref().map(|f| (f, eval)))?;
    writer.direct().visit(&join.right, ScanBounds::Full, |right| {
        control.check()?;
        let key = &right.values()[join.keys[1]];
        if key.is_null() {
            return Ok(());
        }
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
    inputs: HashMap<Vec<u8>, (Values, Option<Values>)>,
    used: usize,
}

impl ActionRows {
    pub(super) fn capture(
        &mut self,
        join: &JoinedView,
        old: &[ScalarValue],
        new: &[ScalarValue],
        control: ExecContext<'_>,
    ) -> Result<bool> {
        let action = join.action.as_ref().ok_or_else(sql_error::invalid_row)?;
        let key = &old[action.old_key];
        if key.is_null() {
            return Ok(false);
        }
        let key = row_store::not_distinct_key(std::slice::from_ref(key))?;
        if self.inputs.contains_key(&key) {
            return Ok(false);
        }
        let values = new.to_vec();
        control.account_rows(&mut self.used, std::slice::from_ref(&values))?;
        control.account_bytes(&mut self.used, key.len())?;
        let source = if action.early_source.is_some() {
            let values = old.to_vec();
            control.account_rows(&mut self.used, std::slice::from_ref(&values))?;
            Some(values)
        } else {
            None
        };
        self.inputs.insert(key, (values, source));
        Ok(true)
    }

    pub(super) fn execute(
        mut self,
        writer: &mut Writer<'_>,
        join: &JoinedView,
        control: ExecContext<'_>,
    ) -> Result<u64> {
        if self.inputs.is_empty() {
            return Ok(0);
        }
        let action = join.action.as_ref().ok_or_else(sql_error::invalid_row)?;
        let mut targets = hash_left(writer, join, control, &mut self.used, None)?;
        let mut matches = Vec::new();
        writer.direct().visit(&join.right, ScanBounds::Full, |row| {
            control.check()?;
            let key = &row.values()[join.keys[1]];
            if !key.is_null() {
                let key = row_store::not_distinct_key(std::slice::from_ref(key))?;
                if let (Some(before), Some((new, source))) = (targets.remove(&key), self.inputs.remove(&key)) {
                    let right = if let Some(values) = source {
                        values
                    } else {
                        let values = row.into_values();
                        control.account_rows(&mut self.used, std::slice::from_ref(&values))?;
                        values
                    };
                    matches.push((before, new, right));
                }
            }
            Ok(())
        })?;
        let assigned = action
            .assignments
            .iter()
            .map(|(i, _)| join.left.codec().columns()[*i].id)
            .collect::<Vec<_>>();
        let mut updated = 0;
        for (targets, new, right) in matches {
            for before in targets {
                control.check()?;
                let mut after = before.clone();
                for (slot, program) in &action.assignments {
                    after[*slot] = writer.session.evaluate_rule(writer.tx, program, &new)?;
                }
                let index = writer.returned.as_ref().map_or(0, Vec::len);
                if writer.direct().update(&join.left, &before, &after, &assigned)? {
                    updated += 1;
                    if let Some(images) = &mut writer.returned {
                        // Capture normalized values and any changes made by
                        // BEFORE triggers, then restore the view's row type.
                        let image = images.get_mut(index).ok_or_else(sql_error::invalid_row)?;
                        let mut projected = Vec::new();
                        for row in image.row.values().chunks_exact(before.len()) {
                            projected.extend(project(
                                action.early_source.as_deref().unwrap_or(&action.output),
                                row,
                                &right,
                            ));
                        }
                        image.row = Row::from_values(projected);
                    }
                }
            }
        }
        Ok(updated)
    }
}
