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

use std::{collections::HashSet, mem::size_of, sync::Arc};

use physical_plan::{
    FulltextOutput,
    write::{JoinedTarget, JoinedWrite},
};
use row_data::{OwnedRow, Truth, Value};
use scalar::{AssignmentSite, Error, EvalContext, PhysicalExpr};

use crate::{
    ExecContext, MemoryLimit, ScanBounds, StatementWriter,
    memory::{MemoryBudget, row_bytes},
    retrieval::FulltextScan,
};

struct RowChange {
    before: Vec<Value>,
    after: Option<Vec<Value>>,
}

pub fn execute_joined_write<W: StatementWriter>(
    plan: &JoinedWrite,
    parameters: &[Value],
    writer: &mut W,
    tables: [&W::Storage; 2],
    control: ExecContext<'_>,
) -> Result<u64, W::Error> {
    control.check()?;
    let eval = EvalContext {
        control: control.execution(),
        ..Default::default()
    };
    let memory = MemoryBudget::new(control.memory_budget_bytes(), control.spill_limit());
    let mut row_memory = memory.reserve();
    let mut changes = [Vec::new(), Vec::new()];
    let columns = std::array::from_fn::<_, 2, _>(|side| match &plan.targets[side] {
        JoinedTarget::Update(assignments) => assignments
            .iter()
            .map(|assignment| W::column_id(tables[side], assignment.slot.0))
            .collect::<Vec<_>>(),
        JoinedTarget::Keep | JoinedTarget::Delete => Vec::new(),
    });
    // Select and evaluate both targets on the same snapshot, before changing either table.
    {
        let mut query_memory = memory.reserve();
        let mut lookups = Vec::new();
        lookups
            .try_reserve_exact(plan.lookups.len())
            .map_err(|_| MemoryLimit)?;
        for lookup in &plan.lookups {
            let search = &lookup.search;
            let query = search.search.evaluate_without_row(parameters, eval)?;
            let source = writer.fulltext(
                tables[lookup.table],
                search,
                query.as_ref(),
                control,
                &mut |size| query_memory.grow(size),
            )?;
            let scan =
                FulltextScan::new(source, FulltextOutput::Scores, control, &mut query_memory)?;
            lookups.push((lookup.first_table_slot, search.has_phrase_filter(), scan));
        }
        let right_width = W::layout(tables[1]).len();
        let mut seen = [HashSet::<Vec<u8>>::new(), HashSet::new()];
        let mut qualify = |left: &[Value], right: Option<&[Value]>| -> Result<bool, W::Error> {
            control.check()?;
            let mut row = Vec::new();
            row.try_reserve_exact(left.len() + right_width + plan.lookups.len() * 2)
                .map_err(|_| MemoryLimit)?;
            row.extend_from_slice(left);
            if let Some(right) = right {
                row.extend_from_slice(right);
            } else {
                row.resize_with(left.len() + right_width, || Value::Null);
            }
            for (first, phrase, scan) in &mut lookups {
                scan.append_score(&mut row, *first, *phrase)?;
            }
            if right.is_some() && !matches(&plan.on, &row, parameters, eval)? {
                return Ok(false);
            }
            if !matches(&plan.filter, &row, parameters, eval)? {
                return Ok(true);
            }
            for (side, source) in [Some(left), right].into_iter().enumerate() {
                let Some(source) = source else { continue };
                let target = &plan.targets[side];
                if matches!(target, JoinedTarget::Keep) {
                    continue;
                }
                let key = W::row_key(tables[side], source)?;
                if seen[side].contains(&key) {
                    continue;
                }
                let before = source.to_vec();
                let mut bytes = row_bytes(&before)
                    .saturating_add(key.capacity())
                    .saturating_add(size_of::<RowChange>() + size_of::<Vec<u8>>());
                let after = if let JoinedTarget::Update(assignments) = target {
                    let mut after = before.clone();
                    for (assignment, column) in assignments.iter().zip(&columns[side]) {
                        let assignment_site = Some(AssignmentSite {
                            column: *column,
                            row: changes[side].len() as u64 + 1,
                        });
                        after[assignment.slot.0] = assignment.value.evaluate_with_values(
                            &row,
                            parameters,
                            EvalContext {
                                assignment_site,
                                ..eval
                            },
                        )?;
                    }
                    bytes = bytes.saturating_add(row_bytes(&after));
                    Some(after)
                } else {
                    None
                };
                row_memory.grow(bytes)?;
                seen[side].try_reserve(1).map_err(|_| MemoryLimit)?;
                changes[side].try_reserve(1).map_err(|_| MemoryLimit)?;
                seen[side].insert(key);
                changes[side].push(RowChange { before, after });
            }
            Ok(true)
        };

        writer.visit(tables[0], ScanBounds::Full, |left| {
            control.check()?;
            let left = OwnedRow::materialize(W::layout(tables[0]), &left).map_err(Error::from)?;
            let selection = match plan.right_key_from_left.map(|slot| &left.values()[slot]) {
                Some(Value::Signed(key)) => Some(ScanBounds::PrimaryKey(*key)),
                Some(Value::Null) => None,
                Some(_) => return Err(Error::TypeMismatch.into()),
                None => Some(ScanBounds::Full),
            };
            let mut matched = false;
            if let Some(selection) = selection {
                writer.visit(tables[1], selection, |right| {
                    let right =
                        OwnedRow::materialize(W::layout(tables[1]), &right).map_err(Error::from)?;
                    matched |= qualify(left.values(), Some(right.values()))?;
                    Ok(())
                })?;
            }
            if plan.left_join && !matched {
                qualify(left.values(), None)?;
            }
            Ok(())
        })?;
    }

    let mut changed = 0;
    for (side, rows) in changes.into_iter().enumerate() {
        for row in rows {
            control.check()?;
            if let Some(after) = row.after {
                changed += u64::from(row.before != after);
                writer.update(tables[side], &row.before, &after, &columns[side])?;
            } else {
                writer.delete(tables[side], &row.before)?;
                changed += 1;
            }
        }
    }
    Ok(changed)
}

fn matches(
    predicates: &[Arc<PhysicalExpr>],
    values: &[Value],
    parameters: &[Value],
    eval: EvalContext<'_>,
) -> Result<bool, Error> {
    for predicate in predicates {
        if predicate
            .evaluate_with_values(values, parameters, eval)?
            .truth()?
            != Truth::True
        {
            return Ok(false);
        }
    }
    Ok(true)
}
