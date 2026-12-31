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

//! A stored predicate is cached once per view and execution attempt.
//! OLD visibility and NEW checks can use the same plan with different
//! parameter images and independent runtime counters.
use super::*;
use physical_expr::{PhysicalExpr, PhysicalExprKind};
use physical_plan::write::WriteOperation;
use sql_types::postgres::routines::SessionFunction;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

pub(crate) struct ViewFilters {
    checking: Cell<bool>,
    entries: Vec<Filter>,
}

struct Filter {
    oid: catalog::Oid,
    plan: ReadPlan,
    origins: Box<Origins>,
    old: Option<Invocation>,
    new: Option<Invocation>,
}

struct Invocation {
    args: Vec<String>,
    name: SubplanName,
    metrics: Option<executor::PlanMetrics>,
}

impl ViewFilters {
    pub(in crate::session) fn charge_plans(&self, storage: &mut crate::select::PlanStorage<'_>) {
        // OLD and NEW have separate invocations of the same compiled read.
        for entry in &self.entries {
            storage.totals += entry.plan.planning_memory();
        }
    }

    pub(in crate::session) fn bind(
        base: &super::super::Access<'_>,
        target: &crate::CompiledWrite<BindingId>,
        table: &catalog::Relation,
        options: parser::query::PgExplainOptions,
    ) -> error::Result<Option<Rc<Self>>> {
        let conditions: &[Arc<PhysicalExpr>] = match &target.operation {
            WriteOperation::Update { rows, .. } | WriteOperation::Delete(rows) => &rows.condition,
            WriteOperation::Insert { .. } => &[],
        };
        let mut entries: Vec<Filter> = vec![];
        let checks = target
            .checks
            .iter()
            .flat_map(|check| check.conditions.iter());
        let tests = conditions
            .iter()
            .map(|test| (false, test))
            .chain(checks.map(|test| (true, test)));
        for (checking, test) in tests {
            let mut test = test.as_ref();
            while let PhysicalExprKind::Truth(inner) = test.kind() {
                test = inner;
            }
            let PhysicalExprKind::SessionCall {
                function: SessionFunction::ViewPredicate(oid),
                arguments,
                ..
            } = test.kind()
            else {
                continue;
            };
            let index = match entries.iter().position(|p| p.oid == *oid) {
                Some(index) => index,
                None => {
                    let resolver = base.resolver()?;
                    let query = resolver.view_predicate(*oid)?;
                    let bound = crate::select::stored_definition(resolver, base, *oid, query)?;
                    let (plan, origins) = Origins::nested(resolver, bound, true)?;
                    entries.push(Filter {
                        oid: *oid,
                        plan,
                        origins: origins.ok_or_else(sql_error::invalid_row)?,
                        old: None,
                        new: None,
                    });
                    entries.len() - 1
                }
            };
            let fields = write::slots(table, Some(if checking { "new" } else { "old" }));
            let access = Access {
                base,
                parameters: Parameters::Values(&[]),
            };
            let args = arguments
                .iter()
                .map(|arg| expressions::term(&access, arg, &fields, None, 0))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(sql_error::unsupported)?;
            let call = Invocation {
                args,
                name: SubplanName::view_filter(checking, index + 1),
                metrics: options.analyze.then(|| super::super::metrics(options)),
            };
            let entry = &mut entries[index];
            let slot = if checking {
                &mut entry.new
            } else {
                &mut entry.old
            };
            *slot = Some(call);
        }
        Ok((!entries.is_empty()).then(|| {
            Rc::new(Self {
                checking: Cell::new(false),
                entries,
            })
        }))
    }

    pub(crate) fn check<T>(&self, run: impl FnOnce() -> T) -> T {
        let previous = self.checking.replace(true);
        let result = run();
        self.checking.set(previous);
        result
    }

    pub(in crate::session) fn inputs(&self) -> impl Iterator<Item = (catalog::Oid, usize)> + '_ {
        self.entries.iter().enumerate().map(|(i, f)| (f.oid, i))
    }

    pub(in crate::session) fn selected(
        &self,
        index: usize,
    ) -> error::Result<(&ReadPlan, &executor::PlanMetrics)> {
        let entry = self.entries.get(index).ok_or_else(sql_error::invalid_row)?;
        let call = if self.checking.get() {
            &entry.new
        } else {
            &entry.old
        };
        Ok((
            &entry.plan,
            call.as_ref()
                .and_then(|call| call.metrics.as_ref())
                .ok_or_else(sql_error::invalid_row)?,
        ))
    }

    pub(super) fn reference(&self, oid: catalog::Oid) -> Option<String> {
        let entry = self.entries.iter().find(|entry| entry.oid == oid)?;
        Some(format!("({}).col1", entry.old.as_ref()?.name.title()))
    }

    pub(in crate::session::explain) fn describe(
        &self,
        base: &super::super::Access<'_>,
        options: PgExplainOptions,
        measured: bool,
    ) -> error::Result<Vec<(SubplanName, Plan)>> {
        let mut probes = Vec::new();
        for entry in &self.entries {
            for call in entry.old.iter().chain(&entry.new) {
                if call.metrics.is_some() != measured {
                    continue;
                }
                let mut desc = Description::build(
                    base,
                    &entry.plan,
                    &entry.origins,
                    options,
                    Parameters::Fields(&call.args),
                )
                .ok_or_else(sql_error::unsupported)?;
                if let Some(metrics) = &call.metrics {
                    desc.attach(metrics);
                }
                probes.push((call.name, desc.finish()));
            }
        }
        Ok(probes)
    }
}
