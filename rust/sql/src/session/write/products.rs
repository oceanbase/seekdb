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

//! Statement rules use nested SQL commands. Both planning and execution
//! consume the same catalog action, target and repetition policy.
use super::super::explain::{self, mutation::Modification, Plan};
use super::{Access, RuleScope, WritePlan};
use catalog::{Oid, StatementAction, StatementRule, TriggerEvent};
use error::Result;
use std::cell::RefCell;

pub(super) fn reads_input(rule: &StatementRule<Oid>) -> bool {
    rule.condition.is_some()
        || rule.event == TriggerEvent::Insert && !rule.actions.is_empty()
        || rule
            .actions
            .iter()
            .any(|a| matches!(a, StatementAction::Update(..)))
}

pub(super) fn bind_filter(
    access: &Access<'_>,
    table: &catalog::Relation,
    rule: &StatementRule<Oid>,
) -> Result<crate::rows::write::StatementFilter> {
    let mut filter = crate::rows::write::StatementFilter {
        old: false,
        expr: None,
        instead: rule.instead,
        matched: 0,
    };
    if let Some((old, expr)) = &rule.condition {
        let resolver = access.resolver()?;
        let mut expr = expr.clone();
        if *old {
            table.virtual_columns().expand_row(&mut expr);
        } else {
            resolver.rule_new_columns(table)?.expand_row(&mut expr);
        }
        for oid in expr.called_functions() {
            resolver.require_execute(oid)?;
        }
        let ids = table
            .codec()
            .columns()
            .iter()
            .map(|col| col.id)
            .collect::<Vec<_>>();
        filter.old = *old;
        filter.expr = Some(plan_builder::build_row_expression(&expr, &ids)?);
    }
    Ok(filter)
}

pub(super) fn command(
    resolver: catalog::Resolver<'_, '_>,
    action: &StatementAction<Oid>,
    matches: usize,
) -> Result<(String, usize)> {
    use StatementAction::*;
    let relation = |oid| {
        resolver
            .relation_label(oid)?
            .ok_or(catalog::Error::TableNotFound)
    };
    Ok(match action {
        Update(id, update) => (resolver.rule_update_sql(*id, update, false)?, 1),
        DeleteAll(id) => (format!("DELETE FROM {}", relation(*id)?), 1),
        InsertDefault(id) => (
            format!("INSERT INTO {} DEFAULT VALUES", relation(*id)?),
            matches,
        ),
        InsertDefaults {
            definitions,
            target,
            output,
        } => (
            resolver.rule_defaults_sql(definitions, *target, *output)?,
            1,
        ),
        Notify(_) => return Err(sql_error::unsupported()),
        InsertReturning(..) | SelectColumn(..) => return Err(sql_error::invalid_row()),
    })
}

pub(super) fn recursion(name: &str) -> error::Error {
    sql_error::Diagnostic::error(
        sql_error::SqlState::INVALID_OBJECT_DEFINITION,
        format!(r#"infinite recursion detected in rules for relation "{name}""#),
    )
    .into()
}

pub(in crate::session) enum Replacement {
    Command(Plan),
    Select(Plan, Option<(usize, usize)>),
}

pub(crate) struct StatementProducts {
    pub(in crate::session) filter: Option<crate::rows::write::StatementFilter>,
    pub(in crate::session) matched: std::cell::Cell<u64>,
    pub(super) rule: Option<StatementRule<Oid>>,
    pub(super) settings: crate::CompileSettings,
    source: Oid,
    pub(in crate::session) after: bool,
    pub(in crate::session) replacement: RefCell<Option<Replacement>>,
    pub(in crate::session) observed: RefCell<Vec<Modification>>,
}

impl StatementProducts {
    pub(super) fn bind(
        access: &Access<'_>,
        table: &catalog::Relation,
        event: TriggerEvent,
        settings: crate::CompileSettings,
    ) -> Result<Option<Box<Self>>> {
        let source = table.oid();
        let Some(rule) = access.resolver()?.statement_rule(source, event)? else {
            return Ok(None);
        };
        let after = reads_input(&rule);
        let filter = after
            .then(|| bind_filter(access, table, &rule))
            .transpose()?;
        Ok(Some(Box::new(Self {
            after,
            filter,
            matched: Default::default(),
            rule: Some(rule),
            source,
            settings,
            replacement: Default::default(),
            observed: Default::default(),
        })))
    }

    pub(in crate::session) fn describe(
        &self,
        access: &Access<'_>,
        action: &mut Modification,
        path: &mut Vec<(Oid, TriggerEvent)>,
    ) -> Result<()> {
        let rule = self.rule.as_ref().ok_or_else(sql_error::invalid_row)?;
        let resolver = access.resolver()?;
        let key = (self.source, rule.event);
        if path.contains(&key) {
            let name = resolver
                .relation_label(self.source)?
                .ok_or(catalog::Error::TableNotFound)?;
            return Err(recursion(name.rsplit('.').next().unwrap_or(&name)));
        }
        let analyze = self
            .settings
            .explain_write
            .ok_or_else(sql_error::invalid_row)?
            .analyze;
        let mut plans = vec![];
        if !analyze {
            if let [single] = rule.actions.as_slice() {
                if let Some(plan) = self.replacement_plan(access, single)? {
                    return action.replace(plan, None);
                }
            }
            path.push(key);
            plans = self.bind_actions(access, rule, path)?;
            path.pop();
        }
        action.statement_products(
            rule.instead && rule.condition.is_none(),
            reads_input(rule),
            plans,
        );
        Ok(())
    }

    fn replacement_plan(
        &self,
        access: &Access<'_>,
        action: &StatementAction<Oid>,
    ) -> Result<Option<Replacement>> {
        let resolver = access.resolver()?;
        let types = binding::state::Parameters::Simple;
        let verbose = self
            .settings
            .explain_write
            .ok_or_else(sql_error::invalid_row)?
            .verbose;
        match action {
            StatementAction::InsertDefaults { .. } => {
                let (sql, _) = command(resolver, action, 1)?;
                let parsed = super::super::parse(sql.as_bytes(), self.settings)?;
                let crate::Statement::Write(write) = parsed.classify()? else {
                    return Err(sql_error::invalid_row());
                };
                let plan = if super::commands::has_commands(write.into()) {
                    super::commands::describe(access, write.into(), types, verbose, None)?
                } else {
                    let plan = WritePlan::describe_command(access, write, types)?;
                    Plan::modification(Modification::direct(access, &plan, verbose, &[])?)
                };
                Ok(Some(Replacement::Command(plan)))
            }
            StatementAction::SelectColumn(table, column, label) => {
                let sql = resolver.rule_select_sql(*table, *column, label)?;
                let parsed = super::super::parse(sql.as_bytes(), self.settings)?;
                let crate::Statement::Select {
                    query,
                    explain: None,
                } = parsed.classify()?
                else {
                    return Err(sql_error::invalid_row());
                };
                let (input, origins) = explain::plan_input(access, query, types, &[])?;
                let description = origins
                    .bound(access, &input, verbose, &[])
                    .ok_or_else(sql_error::unsupported)?;
                Ok(Some(Replacement::Select(description.finish(), None)))
            }
            _ => Ok(None),
        }
    }

    fn bind_actions(
        &self,
        access: &Access<'_>,
        rule: &StatementRule<Oid>,
        path: &mut Vec<(Oid, TriggerEvent)>,
    ) -> Result<Vec<Modification>> {
        let mut settings = self.settings;
        let options = settings
            .explain_write
            .as_mut()
            .ok_or_else(sql_error::invalid_row)?;
        options.analyze = false;
        let verbose = options.verbose;
        let mut plans = vec![];
        for action in &rule.actions {
            let (sql, _) = command(access.resolver()?, action, 1)?;
            let parsed = super::super::parse(sql.as_bytes(), settings)?;
            let crate::Statement::Write(write) = parsed.classify()? else {
                return Err(sql_error::invalid_row());
            };
            let plan =
                WritePlan::describe_command(access, write, binding::state::Parameters::Simple)?;
            plans.push(Modification::in_scope(access, &plan, verbose, &[], path)?);
        }
        Ok(plans)
    }

    pub(super) fn skipped(&self, access: &Access<'_>, rule: &StatementRule<Oid>) -> Result<()> {
        let mut plans = self.bind_actions(access, rule, &mut vec![(self.source, rule.event)])?;
        for action in &mut plans {
            action.skip();
        }
        self.observed.replace(plans);
        Ok(())
    }
}

pub(in crate::session) enum CommandPlan {
    Group(Plan),
    Write(Box<Modification>),
}

impl CommandPlan {
    pub(in crate::session) fn into_plan(self) -> Plan {
        match self {
            Self::Group(plan) => plan,
            Self::Write(write) => Plan::modification(*write),
        }
    }
}

impl super::Session {
    pub(in crate::session) fn run_rule_product(
        &self,
        access: &Access<'_>,
        writer: &mut super::Writer<'_>,
        control: executor::ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks,
        write: crate::WriteSource<'_>,
    ) -> Result<(u64, Option<super::super::QueryRows>, CommandPlan)> {
        let mut after = super::AfterQueue::default();
        let (result, plan) = if super::commands::has_commands(write.into()) {
            let (output, plan) = self.command_group(
                access,
                writer,
                control,
                pending,
                &mut after,
                write.into(),
                (binding::state::Parameters::Simple, &[]),
                &[],
                None,
            )?;
            let super::commands::Output::Write(result) = output else {
                return Err(sql_error::invalid_row());
            };
            (
                result,
                CommandPlan::Group(plan.ok_or_else(sql_error::invalid_row)?.plan),
            )
        } else {
            let mut plan = self.bind_mutation(
                access,
                writer,
                write,
                binding::state::Parameters::Simple,
                RuleScope::Statement,
                &[],
            )?;
            let (result, action) = self.run_action(
                access,
                writer,
                control,
                pending,
                &mut after,
                write,
                &mut plan,
                &[],
                &[],
                0,
                None,
            )?;
            (result, CommandPlan::Write(Box::new(action)))
        };
        after.finish(access, writer, pending)?;
        let super::WriteResult {
            reply: super::Reply::Command(_, Some(changed)),
            settings: None,
            returned,
        } = result
        else {
            return Err(sql_error::unsupported());
        };
        Ok((changed, returned, plan))
    }
}

impl WritePlan {
    pub(in crate::session) fn describe_command(
        access: &Access<'_>,
        write: crate::WriteSource<'_>,
        types: binding::state::Parameters<'_>,
    ) -> Result<Self> {
        Self::compile(access, write, types)?.resolve_rules(
            access,
            write,
            types,
            RuleScope::Statement,
        )
    }
}
