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
    write::{Assignment, DuplicateAction, WriteAccess, WriteOperation, WriteRows},
    FulltextOutput, PrimaryKeySelection,
};
use bound_statement::{AssignmentValue, BoundWrite, DuplicateAction as BoundDuplicate};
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
        BoundWrite::Insert { rows, duplicate } => {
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
            let duplicate = lower_duplicate(&mut lowering, columns, duplicate)?;
            WriteOperation::Insert { rows: compiled, duplicate }
        }
        BoundWrite::Update {
            filter,
            assignments,
        } => {
            let rows = select_rows(&mut lowering, filter, selection, indexes)?;
            let assignments = lower_update(&mut lowering, columns, assignments)?;
            WriteOperation::Update { rows, assignments }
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

fn lower_update(
    lowering: &mut Lowering<'_>, columns: &[WriteColumn], assignments: Vec<bound_statement::Assignment>,
) -> Result<Vec<Assignment>, LoweringError> {
    let mut seen = std::collections::HashSet::new();
    let mut updates = Vec::with_capacity(assignments.len());
    for assignment in assignments {
        let assignment = lower(lowering, columns, assignment)?;
        if !seen.insert(assignment.slot.0) {
            return Err(LoweringError::Unsupported);
        }
        updates.push(assignment);
    }
    Ok(updates)
}

pub struct LoweredInsertSelect {
    pub assignments: Vec<Assignment>,
    pub duplicate: DuplicateAction,
    pub parameter_types: std::collections::BTreeMap<usize, SqlType>,
}

pub fn generate_insert_select(
    columns: &[WriteColumn], targets: &[u64], duplicate: BoundDuplicate,
) -> Result<LoweredInsertSelect, LoweringError> {
    let ids = columns.iter().map(|column| column.id).collect::<Vec<_>>();
    let mut lowering = Lowering::new(&ids);
    let mut assignments = Vec::with_capacity(columns.len());
    for (input, id) in targets.iter().enumerate() {
        let slot = columns.iter().position(|column| column.id == *id)
            .ok_or(LoweringError::Unsupported)?;
        let value = scalar::PhysicalExpr::try_new(scalar::PhysicalExprKind::Input(scalar::InputSlot(input)))?;
        let value = lowering.assign_input(value, columns[slot].ty)?;
        assignments.push(Assignment { slot: scalar::InputSlot(slot), value });
    }
    for (slot, column) in columns.iter().enumerate() {
        if !matches!(column.default, ColumnDefault::Absent) && !targets.contains(&column.id) {
            let value = lower_default(&mut lowering, column)?;
            assignments.push(Assignment { slot: scalar::InputSlot(slot), value });
        }
    }
    let duplicate = lower_duplicate(&mut lowering, columns, duplicate)?;
    Ok(LoweredInsertSelect { assignments, duplicate, parameter_types: lowering.parameter_types() })
}

fn lower_duplicate(
    lowering: &mut Lowering<'_>, columns: &[WriteColumn], duplicate: BoundDuplicate,
) -> Result<DuplicateAction, LoweringError> {
    Ok(match duplicate {
        BoundDuplicate::Error => DuplicateAction::Error,
        BoundDuplicate::Replace => DuplicateAction::Replace,
        BoundDuplicate::Update(assignments) => {
            lowering.allow_inserted_value = true;
            DuplicateAction::Update(lower_update(lowering, columns, assignments)?)
        }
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

pub enum BoundJoinedTarget {
    Keep,
    Delete,
    Update(Vec<bound_statement::Assignment>),
}

pub fn generate_joined_write(
    columns: [&[WriteColumn]; 2],
    fulltext: [&[FulltextIndex]; 2],
    on: &[bound_statement::BoundPredicate],
    filter: &[bound_statement::BoundPredicate],
    right_primary: Option<u64>,
    left_join: bool,
    targets: [BoundJoinedTarget; 2],
) -> Result<(physical_plan::write::JoinedWrite, std::collections::BTreeMap<usize, SqlType>), LoweringError> {
    use bound_statement::{BoundExpr, BoundColumnRef, BoundPredicate, Comparison, ComparisonType, RelationId};
    use physical_plan::{FulltextLookup, write::{JoinedTarget, JoinedWrite}};
    use sql_types::{IntegerType, column::ScalarType};

    let ids = columns.map(|columns| columns.iter().map(|column| column.id).collect::<Vec<_>>());
    let right_key_from_left = on.iter().find_map(|predicate| {
        let BoundPredicate::Compare {
            operator: Comparison::Equal,
            comparison_type: ComparisonType::Value,
            left: BoundExpr::Column(BoundColumnRef::Column(left)),
            right: BoundExpr::Column(BoundColumnRef::Column(right)),
        } = predicate else { return None; };
        let (left, right) = match (left.relation, right.relation) {
            (RelationId(0), RelationId(1)) => (left, right),
            (RelationId(1), RelationId(0)) => (right, left),
            _ => return None,
        };
        let right = right.catalog_id()?.0;
        if right_primary != Some(right) || !matches!(left.ty.scalar, ScalarType::Integer(IntegerType::Signed(_))) {
            return None;
        }
        let left = left.catalog_id()?.0;
        ids[0].iter().position(|&id| id == left)
    });

    let mut lowering = Lowering::join(&ids[0], &ids[1]);
    lowering.allow_fulltext_lookup = true;
    let on = on.iter().map(|predicate| lowering.predicate(predicate)).collect::<Result<_,_>>()?;
    let filter = filter.iter().map(|predicate| lowering.predicate(predicate)).collect::<Result<_,_>>()?;
    let mut lowered = [JoinedTarget::Keep, JoinedTarget::Keep];
    for (slot, target) in targets.into_iter().enumerate() {
        lowered[slot] = match target {
            BoundJoinedTarget::Keep => JoinedTarget::Keep,
            BoundJoinedTarget::Delete => JoinedTarget::Delete,
            BoundJoinedTarget::Update(assignments) => {
                JoinedTarget::Update(lower_update(&mut lowering, columns[slot], assignments)?)
            }
        };
    }
    lowering.allow_fulltext_lookup = false;
    let lookups = std::mem::take(&mut lowering.fulltext_lookups).into_iter().map(|lookup| {
        let matched = match_expression(&lookup).ok_or(LoweringError::Unsupported)?;
        let relation = matched.column.relation;
        let index = fulltext.get(relation.0).ok_or(LoweringError::Unsupported)?;
        let plan = fulltext_search(matched, relation, *index).map_err(|_| LoweringError::Unsupported)?;
        Ok(FulltextLookup {
            table: relation.0,
            search: compile_fulltext_scan(plan, &mut lowering)?,
            first_table_slot: if relation.0 == 0 { 0 } else { ids[0].len() },
        })
    }).collect::<Result<Vec<_>, LoweringError>>()?;
    Ok((JoinedWrite { on, filter, right_key_from_left, left_join, targets: lowered, lookups }, lowering.parameter_types()))
}
