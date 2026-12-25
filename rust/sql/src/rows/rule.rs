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

//! Project the unmodified source images of a rewritten query. Only the
//! rule target receives writes, so a BEFORE trigger on the original table
//! cannot change or suppress the input of a different command.
use super::{views::UpdateAction, Writer};
use catalog::{Relation, TriggerEvent};
use executor::{ScanBounds, StatementWriter};
use physical_plan::write::{WriteOperation, WriteValue};
use sql_types::RowLayout;
use std::sync::Arc;
use values::{Row, ScalarValue};

pub(crate) struct RowAction {
    pub target: Relation,
    pub input: RowInput,
}

pub(crate) enum RowInput {
    Capture {
        projection: std::sync::Arc<crate::session::write::Projection>,
        rows: Vec<Vec<ScalarValue>>,
    },
    Delete {
        slot: usize,
        key: Arc<physical_expr::PhysicalExpr>,
        seen: std::collections::HashSet<i64>,
    },
    Projection(UpdateAction),
    Rule {
        new_slots: std::collections::BTreeSet<usize>,
        fields: Vec<(usize, bool, Arc<physical_expr::PhysicalExpr>)>,
        width: usize,
        paths: Vec<sql_types::postgres::PartialAssignment<ScalarValue>>,
    },
}

impl RowInput {
    pub fn event(&self) -> TriggerEvent {
        match self {
            Self::Delete { .. } => TriggerEvent::Delete,
            _ => TriggerEvent::Insert,
        }
    }
}

#[derive(Default)]
pub(crate) struct RuleStats {
    pub elapsed: std::cell::Cell<Option<std::time::Duration>>,
    pub input: crate::write::WriteTerms,
    pub target: std::cell::Cell<executor::ImageStats>,
}

/// In a single VALUES row or an UPDATE, NEW denotes the corresponding
/// assignment expression. A multi-row VALUES input is already a row source.
#[derive(Clone, Copy)]
struct Assignments<'a> {
    expressions: &'a [Option<&'a physical_expr::PhysicalExpr>],
    parameters: &'a [ScalarValue],
    eval: physical_expr::EvalContext<'a>,
}

pub(crate) struct RuleRows<'w, 'a> {
    assignments: Option<Assignments<'w>>,
    pub metrics: Option<&'w RuleStats>,
    pub writer: &'w mut Writer<'a>,
    pub target: &'w Relation,
    pub input: &'w mut RowInput,
    pub delete_key: Option<crate::write::PrimaryKeyLookup>,
}

impl<'w, 'a> RuleRows<'w, 'a> {
    pub(crate) fn new(writer: &'w mut Writer<'a>, target: &'w Relation, input: &'w mut RowInput) -> Self {
        Self { writer, target, input, assignments: None, metrics: None, delete_key: None }
    }

    pub(crate) fn execute(
        &mut self,
        operation: &WriteOperation,
        parameters: &[ScalarValue],
        source: &Relation,
        eval: physical_expr::EvalContext<'_>,
        control: executor::ExecContext<'_>,
        batch: executor::WriteBatch<'_>,
    ) -> error::Result<(u64, u64)> {
        let targets = match operation {
            WriteOperation::Insert { rows, .. } if rows.len() == 1 => rows[0].as_slice(),
            WriteOperation::Update { assignments, .. } => assignments.as_slice(),
            _ => &[],
        };
        let mut expressions = Vec::new();
        if !targets.is_empty() && matches!(self.input, RowInput::Rule { .. } | RowInput::Capture { .. }) {
            let columns = source.codec().columns();
            expressions.resize(columns.len(), None);
            for assignment in targets {
                let WriteValue::Expression(expr) = &assignment.value else { continue };
                let slot = assignment.slot.0;
                if self.needs_assignment(0, slot, columns[slot].id) {
                    expressions[slot] = Some(expr.as_ref());
                }
            }
        }
        // Borrow parameters only for this batch. Identity and partial writes
        // still use the executor's normal assignment machinery.
        let assignments = (!expressions.is_empty()).then_some(Assignments {
            expressions: &expressions,
            parameters,
            eval,
        });
        let mut rows = RuleRows { assignments, writer: self.writer, input: self.input, ..*self };
        executor::WriteState { operation, writer: &mut rows, storage: source, eval, control }.execute(parameters, batch)
    }

    fn project(&mut self, old: &[ScalarValue], new: &[ScalarValue]) -> error::Result<bool> {
        let field = |prior: bool, program: &physical_expr::PhysicalExpr| {
            if let Some(assigned) = self.assignments.filter(|_| !prior) {
                return Ok(program.evaluate_with_input(
                    |slot| match assigned.expressions.get(slot.0).ok_or(physical_expr::Error::MissingInput)? {
                        Some(expr) => expr.evaluate_with_values(old, assigned.parameters, assigned.eval),
                        None => new.get(slot.0).cloned().ok_or(physical_expr::Error::MissingInput),
                    },
                    &[],
                    assigned.eval,
                )?);
            }
            self.writer.session.evaluate_rule(self.writer.tx, program, if prior { old } else { new })
        };
        match self.input {
            RowInput::Capture { projection, rows } => {
                if let Some(fields) = projection.project(self.writer, field)? {
                    rows.push(fields);
                }
                Ok(false)
            }
            RowInput::Rule { fields, width, paths, .. } => {
                let mut inserted = false;
                for tuple in fields.chunks_exact(*width) {
                    let mut row = vec![ScalarValue::NULL; self.target.codec().columns().len()];
                    for (i, (dest, prior, program)) in tuple.iter().enumerate() {
                        let value = field(*prior, program)?;
                        row[*dest] = if let Some(edit) = paths.get_mut(i).filter(|p| !p.path.is_empty()) {
                            edit.value = value;
                            physical_expr::record::assign(&row[*dest], std::slice::from_ref(edit),
                                engine::MAX_ROW_BYTES, |v| Ok(v.clone()))?
                        } else {
                            value
                        };
                    }
                    inserted |= self.writer.direct().insert(self.target, &row, false)?;
                }
                Ok(inserted)
            }
            RowInput::Projection(projection) => projection.write(self.writer, old, new),
            RowInput::Delete { .. } => Err(sql_error::invalid_row()),
        }
    }
}

impl StatementWriter for RuleRows<'_, '_> {
    type Storage = Relation;
    const MAX_ROW_BYTES: usize = engine::MAX_ROW_BYTES;
    type Row<'row> = Row;
    type Error = error::Error;

    fn image_stats(&self) -> Option<&std::cell::Cell<executor::ImageStats>> {
        self.metrics.map(|stats| &stats.input.images)
    }

    fn needs_assignment(&self, row: usize, slot: usize, column: u64) -> bool {
        if self.assignments.is_some_and(|a| a.expressions[slot].is_some()) {
            return false;
        }
        match &*self.input {
            RowInput::Capture { projection, .. } => projection.needs_assignment(row, slot, column),
            RowInput::Rule { new_slots, .. } => new_slots.contains(&slot),
            _ => true,
        }
    }

    fn finish_insert(&mut self, inputs: usize) {
        if let Some(terms) = self.metrics.map(|s| &s.input) {
            terms.finish_insert(inputs);
        }
    }

    fn layout(storage: &Relation) -> &RowLayout {
        storage.codec().layout()
    }

    fn column_id(storage: &Relation, slot: usize) -> u64 {
        storage.codec().columns()[slot].id
    }

    fn next_value(&self, storage: &Relation, slot: usize) -> error::Result<ScalarValue> {
        self.writer.identity_value(storage, slot)
    }

    fn visit(
        &mut self,
        storage: &Relation,
        selection: ScanBounds,
        consume: impl FnMut(Row) -> error::Result<()>,
    ) -> error::Result<()> {
        let mut source = self.writer.direct();
        source.delete_key = self.delete_key;
        source.visit(storage, selection, consume)
    }

    fn insert(&mut self, _: &Relation, row: &[ScalarValue], _: bool) -> error::Result<bool> {
        self.project(&[], row)
    }

    fn update(
        &mut self,
        _: &Relation,
        old: &[ScalarValue],
        new: &[ScalarValue],
        _: &[u64],
    ) -> error::Result<bool> {
        self.project(old, new)
    }

    fn delete(&mut self, _: &Relation, old: &[ScalarValue]) -> error::Result<bool> {
        if matches!(self.input, RowInput::Capture { .. }) {
            return self.project(old, &[]);
        }
        let RowInput::Delete { slot, key, seen } = self.input else {
            return Err(sql_error::invalid_row());
        };
        let Some(value) = self
            .writer
            .session
            .evaluate_rule(self.writer.tx, key, old)?
            .as_i64()
            .map_err(physical_expr::Error::from)?
        else {
            return Ok(false);
        };
        // A join can match the same target row through several source rows.
        if !seen.insert(value) {
            return Ok(false);
        }
        let mut rows = Vec::new();
        let mut rejected = 0;
        let mut nested = self.writer.direct();
        nested.visit(self.target, ScanBounds::Full, |row| {
            if row.values()[*slot].as_i64().map_err(physical_expr::Error::from)? == Some(value) {
                rows.push(row);
            } else if self.metrics.is_some() {
                rejected += 1;
            }
            Ok(())
        })?;
        if let Some(stats) = self.metrics {
            let mut sample = stats.target.get();
            sample.loops += 1;
            sample.rows += rows.len() as u64;
            sample.removed += rejected;
            stats.target.set(sample);
        }
        let mut changed = false;
        for row in rows {
            changed |= nested.delete(self.target, row.values())?;
        }
        Ok(changed)
    }
}
