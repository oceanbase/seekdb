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

use physical_plan::{
    write::{Assignment, WriteAccess, WriteOperation, WriteRows},
    FulltextOutput, PrimaryKeySelection,
};
use bound_statement::{AssignmentValue, BoundWrite};
use catalog_metadata::FulltextIndex;
use crate::access::{fulltext_search, match_expression, match_predicate};
use scalar::{PhysicalExpr, Value};
use std::sync::Arc;
use sql_types::SqlType;

use super::{Lowering, LoweringError, compile_fulltext_scan};

pub struct WriteColumn {
    pub id: u64,
    pub ty: SqlType,
    pub default: ColumnDefault,
}

pub enum ColumnDefault {
    Absent,
    Constant(Value),
    Unsupported,
}

pub struct LoweredWrite {
    pub parameter_types: std::collections::BTreeMap<usize, sql_types::SqlType>,
    pub operation: WriteOperation,
}

pub fn generate_write(
    write: BoundWrite,
    columns: &[WriteColumn],
    selection: PrimaryKeySelection,
    indexes: &[FulltextIndex],
) -> Result<LoweredWrite, LoweringError> {
    let ids = columns.iter().map(|column| column.id).collect::<Vec<_>>();
    let mut lowering = Lowering::new(&ids);
    let operation = match write {
        BoundWrite::Insert(rows) => {
            let mut compiled = Vec::with_capacity(rows.len());
            for row in rows {
                let mut row = row
                    .into_iter()
                    .map(|assignment| lower(&mut lowering, columns, assignment))
                    .collect::<Result<Vec<_>, _>>()?;
                for (slot, column) in columns.iter().enumerate() {
                    if !matches!(column.default, ColumnDefault::Absent)
                        && !row.iter().any(|assignment| assignment.slot.0 == slot)
                    {
                        row.push(Assignment { slot: scalar::InputSlot(slot), value: lower_default(&mut lowering, column)? });
                    }
                }
                compiled.push(row);
            }
            WriteOperation::Insert(compiled)
        }
        BoundWrite::Update {
            filter,
            assignments,
        } => {
            let rows = select_rows(&mut lowering, filter, selection, indexes)?;
            let mut seen = std::collections::HashSet::new();
            let mut updates = Vec::with_capacity(assignments.len());
            for assignment in assignments {
                let assignment = lower(&mut lowering, columns, assignment)?;
                if !seen.insert(assignment.slot.0) {
                    return Err(LoweringError::Unsupported);
                }
                updates.push(assignment);
            }
            WriteOperation::Update {
                rows,
                assignments: updates,
            }
        }
        BoundWrite::Delete { filter } => {
            WriteOperation::Delete(select_rows(&mut lowering, filter, selection, indexes)?)
        }
    };
    Ok(LoweredWrite {
        parameter_types: lowering.parameter_types(),
        operation,
    })
}

fn select_rows(
    lowering: &mut Lowering<'_>,
    mut filter: Vec<bound_statement::BoundPredicate>,
    selection: PrimaryKeySelection,
    indexes: &[FulltextIndex],
) -> Result<WriteRows, LoweringError> {
    let mut access = WriteAccess::Primary(selection);
    if let Some((position, expression, matched)) = match_predicate(&filter) {
        let plan = fulltext_search(matched, matched.column.relation, indexes)
            .map_err(|_| LoweringError::Unsupported)?;
        match selection {
            PrimaryKeySelection::Point(key) => {
                use sql_types::query::FulltextMode;
                if matches!(plan.mode, FulltextMode::Natural | FulltextMode::Phrase) {
                    let search = compile_fulltext_scan(plan, lowering)?;
                    access = WriteAccess::PrimaryMatch { key, search };
                    filter.remove(position);
                }
            }
            _ => {
                access = WriteAccess::Fulltext(compile_fulltext_scan(plan, lowering)?);
                lowering.fulltext = Some(Box::new(expression.clone()));
                filter.remove(position);
            }
        }
    }
    lowering.allow_fulltext_lookup = true;
    let condition = filter.iter().map(|test| lowering.predicate(test)).collect::<Result<_, _>>()?;
    lowering.allow_fulltext_lookup = false;
    lowering.fulltext = None;
    let mut lookups = Vec::new();
    for expression in std::mem::take(&mut lowering.fulltext_lookups) {
        let matched = match_expression(&expression).ok_or(LoweringError::Unsupported)?;
        let plan = fulltext_search(matched, matched.column.relation, indexes)
            .map_err(|_| LoweringError::Unsupported)?;
        lookups.push(compile_fulltext_scan(plan, lowering)?);
    }
    if lowering.reads_fulltext_score {
        if let WriteAccess::Fulltext(selected) = &mut access {
            selected.output = FulltextOutput::Scores;
        }
    }
    Ok(WriteRows { access, condition, lookups })
}

fn lower(
    lowering: &mut Lowering<'_>,
    columns: &[WriteColumn],
    assignment: bound_statement::Assignment,
) -> Result<Assignment, LoweringError> {
    let slot = columns
        .iter()
        .position(|column| bound_statement::CatalogColumnId(column.id) == assignment.column)
        .ok_or(LoweringError::Unsupported)?;
    let column = &columns[slot];
    let value = match assignment.value {
        AssignmentValue::Default => lower_default(lowering, column)?,
        AssignmentValue::Scalar(expr) => lowering.assignment(&expr, assignment.target_type)?,
    };
    Ok(Assignment { slot: scalar::InputSlot(slot), value })
}

fn lower_default(
    lowering: &mut Lowering<'_>,
    column: &WriteColumn,
) -> Result<Arc<PhysicalExpr>, LoweringError> {
    let value = match &column.default {
        ColumnDefault::Absent => Value::Null,
        ColumnDefault::Constant(value) => value.clone(),
        ColumnDefault::Unsupported => return Err(LoweringError::Unsupported),
    };
    lowering.constant_assignment(value, column.ty)
}
