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

//! Lower a bound WHEN once per descriptor. Capture only referenced fields,
//! so a test on a narrow key does not copy two complete tuples.
use super::{Relation, ScalarValue, Session, Transaction};
use crate::session::functions;
use query::{ColumnIdentity, ColumnRef, Expr, OutputOrdinal, RelationIndex};
use std::cell::RefCell;
use std::sync::Arc;

#[derive(Default)]
pub(in crate::session) struct Conditions(RefCell<Vec<(Arc<Expr>, Arc<Condition>)>>);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Input {
    image: usize,
    // A system tableoid is a property of the relation, not a stored slot.
    column: Option<usize>,
}

struct Condition {
    inputs: Vec<Input>,
    predicate: Arc<physical_expr::PhysicalExpr>,
}

impl Conditions {
    fn resolve(&self, table: Option<&Relation>, expr: &Arc<Expr>) -> error::Result<Arc<Condition>> {
        let mut plans = self.0.borrow_mut();
        if let Some((_, plan)) = plans.iter().find(|(key, _)| Arc::ptr_eq(key, expr)) {
            return Ok(plan.clone());
        }
        // Retain a caller's program through nested writes, but release
        // finished statements when their descriptors have gone away.
        plans.retain(|(key, _)| Arc::strong_count(key) > 1);
        let mut bound = expr.as_ref().clone();
        if let Some(table) = table {
            table.virtual_columns().expand_row(&mut bound);
        }
        let mut inputs = Vec::new();
        let mut invalid = false;
        bound.substitute_columns(&mut |mut var, level| {
            let image = var.relation.0;
            let table = match table {
                Some(t) if image < 2 && level == 0 => t,
                _ => {
                    invalid = true;
                    return None;
                }
            };
            let id = var.catalog_id()?.0;
            let column = if id == catalog::TABLE_OID_COLUMN {
                None
            } else {
                let slot = table.codec().columns().iter().position(|c| c.id == id);
                invalid |= slot.is_none();
                slot
            };
            let input = Input { image, column };
            let slot = inputs.iter().position(|i| *i == input).unwrap_or_else(|| {
                inputs.push(input);
                inputs.len() - 1
            });
            var.relation = RelationIndex(0);
            var.identity = ColumnIdentity::Output(OutputOrdinal(slot));
            Some(Expr::Column(ColumnRef::Column(var)))
        });
        if invalid {
            return Err(catalog::Error::InvalidCatalog.into());
        }
        let predicate = plan_builder::build_row_expression(&bound, &vec![0; inputs.len()])?;
        let plan = Arc::new(Condition { inputs, predicate });
        plans.push((expr.clone(), plan.clone()));
        Ok(plan)
    }
}

impl Session {
    pub(super) fn trigger_condition(
        &self,
        tx: &Transaction,
        settings: Option<&functions::AttemptSettings>,
        table: Option<&Relation>,
        old: Option<&[ScalarValue]>,
        new: Option<&[ScalarValue]>,
        expr: &Arc<Expr>,
    ) -> error::Result<bool> {
        let condition = self.trigger_conditions.resolve(table, expr)?;
        let images = [old, new];
        let mut values = Vec::with_capacity(condition.inputs.len());
        for input in &condition.inputs {
            let value = match (images[input.image], input.column) {
                (None, _) => ScalarValue::NULL,
                (Some(row), Some(slot)) => {
                    row.get(slot).ok_or_else(sql_error::invalid_row)?.clone()
                }
                (Some(_), None) => {
                    ScalarValue::bigint(table.ok_or_else(sql_error::invalid_row)?.oid().into())
                }
            };
            values.push(value);
        }
        let mut access = self.access_for(Some(tx), None)?;
        access.statement_settings = settings;
        functions::Calls::new(self, &access).evaluate(|eval| {
            let value = physical_expr::ColumnEvaluation::values(&values, &[], eval).value(&condition.predicate)?;
            Ok(value.as_i64().map_err(physical_expr::Error::from)? == Some(1))
        })
    }
}
