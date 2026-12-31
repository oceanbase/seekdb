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


//! Bind a fresh, authorized destination before looking up a write operation.
//! Only the winning attempt publishes a plan choice to the statement counters.

use super::{planner, shape, CachedStatement, PlanCache, StatementPlans};
use crate::{
    rows::{Access, BindingId},
    write::{ColumnDefault, CompiledWrite, ModifyTarget, WriteTable, WriteTemplate},
    PreparedMetadata, WriteKind, WriteSource,
};
use ::plan_cache::{Key, PlanDecision, TemplateCost};

pub(crate) struct WriteAttempt<'a> {
    plans: Option<&'a mut StatementPlans>,
    metadata: &'a PreparedMetadata,
    sql: &'a [u8],
    decision: PlanDecision,
}

impl PlanCache {
    pub(crate) fn write_attempt<'a>(
        &'a mut self, access: &Access<'_>, write: WriteSource<'a>, metadata: &'a PreparedMetadata, positioned: bool,
    ) -> error::Result<WriteAttempt<'a>> {
        let decision = planner::decision(access, metadata)?;
        let node = write.node;
        let plans = if decision.allows(TemplateCost::Stable) && !positioned && shape::bounded(write.source, metadata)
            && write.settings.explain_write.is_none() && node.merge_actions().is_none()
            && !node.requires_cte_materialization() && !node.is_merge_action()
        {
            self.open(access, write.settings)
        } else { None };
        Ok(WriteAttempt { plans, metadata, sql: write.source, decision })
    }
}

impl WriteAttempt<'_> {
    pub(crate) fn decision(self) -> PlanDecision { self.decision }
    pub(crate) fn enabled(&self) -> bool { self.plans.is_some() }

    pub(crate) fn target<'a>(
        &'a mut self, access: &Access<'_>, table: &WriteTable<BindingId>,
    ) -> error::Result<Option<WriteTarget<'a>>> {
        let ModifyTarget::Table(id) = table.handle else { return Ok(None) };
        if table.via_view || table.access.is_some() || table.base_reads.is_some()
            || !table.virtuals.is_empty() || table.columns.len() > shape::MAX_COLUMNS
            || table.columns.iter().any(|column| matches!(column.default,
                ColumnDefault::Expression { .. } | ColumnDefault::Unsupported))
        {
            return Ok(None);
        }
        let binding = access.binding(&id)?;
        let relation = &binding.table;
        if relation.is_system() || relation.has_row_security() || relation.is_partitioned() || relation.has_descendants() {
            return Ok(None);
        }
        let Some(plans) = self.plans.as_deref_mut() else { return Ok(None) };
        Ok(Some(WriteTarget { plans, id, metadata: self.metadata, sql: self.sql, decision: &mut self.decision }))
    }

    pub(crate) fn reusable(bound: &query::BoundWrite) -> bool {
        fn safe(expr: &query::Expr) -> bool {
            expr.is_immutable() && expr.regclass_constants().is_empty()
                && expr.called_functions().iter().all(|&id| id < sql_types::Oid::FIRST_USER)
        }
        let assignments = |row: &[query::Assignment]| row.iter().all(|a| match &a.value {
            query::AssignmentValue::Scalar(e) => safe(e),
            query::AssignmentValue::Default => true,
            query::AssignmentValue::Partial(_) => false,
        });
        if let query::BoundWrite::Insert(insert) = bound {
            return insert.rows.len() <= 32 && insert.rows.iter().all(|row| assignments(row));
        }
        assignments(bound.target_list()) && bound.filter().into_iter().flatten().all(|predicate| {
            use query::ComparisonOperator::{Catalog, Native};
            matches!(predicate, query::Predicate::Compare { operator: Catalog(_) | Native(_), .. }
                | query::Predicate::NullTest { .. }) && !predicate.any_child(|expr| !safe(expr))
        })
    }
}

pub(crate) struct WriteTarget<'a> {
    plans: &'a mut StatementPlans,
    metadata: &'a PreparedMetadata,
    sql: &'a [u8],
    id: BindingId,
    decision: &'a mut PlanDecision,
}

impl WriteTarget<'_> {
    pub(crate) fn lookup(&mut self, kind: WriteKind) -> error::Result<Option<CompiledWrite<BindingId>>> {
        self.plans.lookup(|key| key.matches(&self.metadata.usage, self.sql), |statement| {
            let CachedStatement::Write(template) = statement else { return Ok(None) };
            let plan = template.instantiate(self.id, kind, &self.metadata.parameters);
            if plan.is_some() { self.decision.consider(TemplateCost::Stable); }
            Ok(plan)
        })
    }

    pub(crate) fn insert(self, plan: &CompiledWrite<BindingId>) {
        if let Some(template) = WriteTemplate::capture(plan, &self.metadata.parameters) {
            self.decision.consider(TemplateCost::Stable);
            let key = Key::statement(&self.metadata.usage, self.sql);
            self.plans.insert(key, CachedStatement::Write(Box::new(template)));
        }
    }
}
