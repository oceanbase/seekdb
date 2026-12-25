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

//! Bind and evaluate stored RULE actions in the current transaction.

use super::{AfterQueue, MutationInput, Session, StatementEvents, Target};
use crate::rows::{Access, DeferredChecks, RowAction, RowInput, RuleRows, Writer};
use catalog::{Relation, TriggerEvent};

impl crate::rows::KeyUpdate {
    pub(in crate::session) fn bind(
        access: &Access<'_>,
        source: &Relation,
        event: TriggerEvent,
        returning: bool,
        ids: &[u64],
    ) -> error::Result<Option<Self>> {
        if let Some(rule) = access.resolver()?.table_update_rule(source.oid(), event)? {
            if (returning && rule.output != catalog::RuleOutput::Row) || source.has_descendants() {
                return Err(sql_error::unsupported());
            }
            let slot = |id| {
                ids.iter()
                    .position(|&column| column == id)
                    .ok_or(catalog::Error::InvalidCatalog)
            };
            let column = rule.key.ok_or(catalog::Error::InvalidCatalog)?.0;
            // An index can be dropped after the rule was created.
            if event == catalog::TriggerEvent::Delete
                && !crate::write::unique_rule_key(source, column)
            {
                return Err(sql_error::unsupported());
            }
            let key = slot(column)?;
            let mut fields = Vec::new();
            for (id, mut expr) in rule.assignments {
                source.virtual_columns().expand_row(&mut expr);
                for oid in expr.called_functions() {
                    access.resolver()?.require_execute(oid)?;
                }
                fields.push((slot(id)?, plan_builder::build_row_expression(&expr, ids)?));
            }
            return Ok(Some(Self {
                key,
                fields,
                returns_row: rule.output == catalog::RuleOutput::Row,
            }));
        }
        Ok(None)
    }
}

impl Session {
    pub(crate) fn evaluate_rule(
        &self,
        tx: &engine::Transaction,
        expression: &physical_expr::PhysicalExpr,
        row: &[values::ScalarValue],
    ) -> error::Result<values::ScalarValue> {
        let mut access = self.read_access()?;
        access.owner = Some(tx);
        access.snapshot = self.instance.engine().snapshot(Some(tx))?;
        super::super::functions::Calls::new(self, &access)
            .evaluate(|context| Ok(expression.evaluate_with_context(row, context)?))
    }

    pub(in crate::session) fn prepare_row_actions(
        &self,
        access: &crate::rows::Access<'_>,
        writer: &mut crate::rows::Writer<'_>,
        source: &catalog::Relation,
        event: catalog::TriggerEvent,
        returning: bool,
        compiled: Option<BoundRules>,
    ) -> error::Result<Vec<RowAction>> {
        let rules = match compiled {
            Some(rules) => rules,
            None => BoundRules::bind(access,source,event,returning,None)?,
        };
        writer.update_rule = rules.key_update;
        writer.suppress = rules.suppress;
        Ok(rules.actions)
    }
}

#[derive(Default)]
pub(crate) struct BoundRules {
    pub(in crate::session) key_update: Option<crate::rows::KeyUpdate>,
    pub(in crate::session) actions: Vec<RowAction>,
    pub(in crate::session) suppress: Vec<(bool,std::sync::Arc<physical_expr::PhysicalExpr>)>,
}

impl BoundRules {
    pub(super) fn bind(
        access: &Access<'_>, source: &Relation, event: TriggerEvent, returning: bool,
        mut planning: Option<&mut Vec<std::time::Duration>>,
    ) -> error::Result<Self> {
        let mut rules = Self::default();
        if source.has_rules {
            let ids = source
                .codec()
                .columns()
                .iter()
                .map(|c| c.id)
                .collect::<Vec<_>>();
            rules.key_update = crate::rows::KeyUpdate::bind(access, source, event, returning, &ids)?;
            let delete = matches!(event, catalog::TriggerEvent::Delete);
            let resolver = access.resolver()?;
            let new_columns = if delete {
                None
            } else {
                Some(resolver.rule_new_columns(source)?)
            };
            for rule in resolver.row_rules(source.oid(), event)? {
                let start = planning.as_ref().map(|_| std::time::Instant::now());
                let mut fields = rule.fields;
                for (old, expr) in &mut fields {
                    let columns = if *old {
                        source.virtual_columns()
                    } else {
                        new_columns.as_ref().ok_or(catalog::Error::InvalidCatalog)?
                    };
                    columns.expand_row(expr);
                    for oid in expr.called_functions() {
                        resolver.require_execute(oid)?;
                    }
                }
                if let Some(dest) = rule.target {
                    let target = access.rule_target(&dest, delete)?;
                    let columns = crate::rows::write_columns(&target);
                    let mut projection = Vec::new();
                    let width = dest.columns.len();
                    for (index, (id, (old, expr))) in dest.columns.into_iter().cycle().zip(fields).enumerate() {
                        let slot = columns.iter().position(|c| c.id == id).ok_or(catalog::Error::InvalidCatalog)?;
                        let partial = rule.paths.get(index % width).is_some_and(|p| !p.assignment.path.is_empty());
                        let program = if delete || partial {
                            plan_builder::build_row_expression(&expr, &ids)
                        } else {
                            columns[slot].row_assignment(&expr, &ids)
                        }.map_err(|_| sql_error::unsupported())?;
                        projection.push((slot, old, program));
                    }
                    let input = if delete {
                        let [(slot, true, key)]: [_; 1] = projection
                            .try_into()
                            .map_err(|_| sql_error::invalid_row())?
                        else {
                            return Err(sql_error::invalid_row());
                        };
                        RowInput::Delete {
                            slot,
                            key,
                            seen: Default::default(),
                        }
                    } else {
                        RowInput::Rule {
                            new_slots: super::dml::new_slots(projection.iter().map(|(_, old, expr)| (*old, expr))),
                            fields: projection,
                            width,
                            paths: rule.paths.into_iter().map(|p| p.assignment).collect(),
                        }
                    };
                    rules.actions.push(RowAction { target, input });
                    if let (Some(start), Some(times)) = (start, planning.as_deref_mut()) {
                        times.push(start.elapsed());
                    }
                } else {
                    for (old, expr) in fields {
                        let program = plan_builder::build_row_expression(&expr, &ids).map_err(|_| sql_error::unsupported())?;
                        rules.suppress.push((old, program));
                    }
                }
            }
        }
        Ok(rules)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum RuleScope {
    Statement,
    With,
    ModifyingWith,
    Definition,
}

impl RuleScope {
    pub(super) fn with_clause(self) -> Self {
        match self {
            Self::Definition | Self::ModifyingWith => self,
            _ => Self::With,
        }
    }
}

impl super::WritePlan {
    // Both EXPLAIN and execution must select the same replacement before
    // describing or opening any inputs, including commands inside WITH.
    pub(super) fn resolve_rules(
        self, access: &Access<'_>, write: crate::WriteSource<'_>,
        types: binding::state::Parameters<'_>, scope: RuleScope,
    ) -> error::Result<Self> {
        let mut plan = self;
        if let Some(replacement) = plan.delete_replacement(access, write, types)? {
            plan = replacement;
        }
        let scope = if write.node.has_command_with() { scope.with_clause() } else { scope };
        plan.default_input = write.node.default_insert().is_some_and(|(_, field)| {
            field.is_none_or(|expr| matches!(expr.column_path(), Some([_])) || matches!(expr.wildcard_path(), Some([])))
        });
        plan.check_rule_scope(access, scope)?;
        if let Some(batch) = &plan.dml {
            batch.validate(&plan, scope)?;
        }
        if let Some(products) = plan.statement_products() {
            if let Some(rule) = products.rule.as_ref().filter(|_| !products.settings.explain_write.is_some_and(|o| o.analyze)) {
                plan.validate_statement_rule(rule)?;
            }
        }
        Ok(plan)
    }

    pub(super) fn validate_statement_rule(&self, rule: &catalog::StatementRule<catalog::Oid>) -> error::Result<()> {
        // An INSERT DEFAULT VALUES product has its own RETURNING projection.
        // Other INSTEAD actions cannot supply rows for the displaced command.
        if matches!(rule.actions.as_slice(), [catalog::StatementAction::InsertDefaults { .. }]) {
            if !self.default_input { return Err(sql_error::unsupported()); }
        } else if rule.instead && self.returning.is_some() {
            return Err(sql_error::unsupported());
        }
        Ok(())
    }

    fn delete_replacement(
        &self, access: &Access<'_>, write: crate::WriteSource<'_>, types: binding::state::Parameters<'_>,
    ) -> error::Result<Option<Self>> {
        if self.event() != TriggerEvent::Delete { return Ok(None); }
        let super::ModifyTarget::Table(id) = &self.target.table else { return Ok(None) };
        let relation = access.resolve(id)?;
        if !relation.has_rules { return Ok(None); }
        let resolver = access.resolver()?;
        let Some(rule) = resolver.statement_rule(relation.oid(), TriggerEvent::Delete)? else { return Ok(None) };
        let [catalog::StatementAction::InsertReturning(dest, values)] = rule.actions.as_slice() else {
            return Ok(None);
        };
        let sql = resolver.rule_insert_sql(*dest, values, false, false)?;
        let parsed = super::super::parse(sql.as_bytes(), write.settings)?;
        let crate::Statement::Write(action) = parsed.classify()? else { return Err(sql_error::invalid_row()) };
        let insert = write.node.replace_delete_with_insert(action.node).ok_or_else(sql_error::unsupported)?;
        let mut plan = Self::compile(access, crate::WriteSource { node: &insert, ..write }, types)?;
        plan.replaces_delete = true;
        Ok(Some(plan))
    }

    pub(super) fn check_rule_scope(
        &mut self,
        access: &crate::rows::Access<'_>,
        scope: RuleScope,
    ) -> error::Result<()> {
        use catalog::TriggerEvent::{Delete, Insert, Update};
        use physical_plan::write::WriteOperation;
        use sql_error::{Diagnostic, SqlState};
        let conflict = self.conflict.is_some()
            || matches!(
                self.target.operation,
                WriteOperation::Insert {
                    on_conflict_do_nothing: true,
                    ..
                }
            );
        if scope == RuleScope::Statement && !conflict && self.event() != Insert {
            return Ok(());
        }
        let mut extra = !self.target.also.is_empty() || !self.target.update_actions.is_empty();
        let mut update = false;
        if let super::ModifyTarget::Table(id) = &self.target.table {
            let binding = access.binding(id)?;
            let table = &binding.table;
            if table.has_rules {
                let event = match self.target.kind {
                    crate::WriteKind::Insert => Insert,
                    crate::WriteKind::Update => Update,
                    crate::WriteKind::Delete => Delete,
                };
                let resolver = access.resolver()?;
                if let Some(rule) = resolver.statement_rule(table.oid(), event)? {
                    let multiple = !rule.instead || rule.condition.is_some() || rule.actions.len() > 1;
                    if scope == RuleScope::Definition && !conflict {
                        let kind = match rule.actions.as_slice() {
                            _ if !rule.instead => Some("DO ALSO"),
                            _ if rule.condition.is_some() => Some("conditional DO INSTEAD"),
                            [] => Some("DO INSTEAD NOTHING"),
                            [catalog::StatementAction::Notify(_)] => Some("DO INSTEAD NOTIFY"),
                            [_] => None,
                            _ => Some("multi-statement DO INSTEAD"),
                        };
                        if let Some(kind) = kind {
                            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                                format!("{kind} rules are not supported for data-modifying statements in WITH")).into());
                        }
                    }
                    extra |= multiple || conflict;
                }
                for rule in resolver.row_rules(table.oid(), event)? {
                    if rule.instead && rule.target.is_some() {
                        if rule.select && scope == RuleScope::ModifyingWith {
                            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                                "INSERT ... SELECT rule actions are not supported for queries having data-modifying statements in WITH").into());
                        }
                        if self.returning.is_some() || !self.actions.is_empty() || self.pair.is_some() {
                            return Err(sql_error::unsupported());
                        }
                        self.redirect_insert = true;
                        extra |= conflict;
                    } else {
                        extra |= rule.target.is_some();
                    }
                }
                extra |= resolver.table_update_rule(table.oid(), event)?.is_some();
                if conflict {
                    extra |= !resolver.dml_rules(table.oid(), self.target.kind)?.is_empty();
                    update = !resolver.row_rules(table.oid(), Update)?.is_empty()
                        || !resolver.dml_rules(table.oid(), query::WriteKind::Update)?.is_empty();
                }
            }
        }
        let reason = if conflict && (extra || update) {
            "INSERT with ON CONFLICT clause cannot be used with table that has INSERT or UPDATE rules"
        } else if !extra || scope == RuleScope::Statement {
            return Ok(());
        } else if scope == RuleScope::Definition {
            "DO ALSO rules are not supported for data-modifying statements in WITH"
        } else {
            "WITH cannot be used in a query that is rewritten by rules into multiple queries"
        };
        Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, reason.to_owned()).into())
    }
}

impl Session {
    /// A rewritten action is an independent command in the same transaction,
    /// including the empty-input case. Its AFTER queue is private, while
    /// constraint events deferred to transaction end stay with the caller.
    fn run_rule(
        &self,
        access: &Access<'_>,
        writer: &Writer<'_>,
        pending: &mut DeferredChecks,
        target: &Relation,
        event: TriggerEvent,
        run: impl FnOnce(&mut Writer<'_>) -> error::Result<()>,
    ) -> error::Result<()> {
        let _active = self.use_relation(target.oid());
        let mut nested = writer.nested();
        nested.prepare_references(access.instance.catalog()?, target)?;
        let events = StatementEvents::single(event);
        events.bind(&mut nested, target)?;
        let mut after = AfterQueue::default();
        after.begin(&nested, Target::Table(target), &events, pending)?;
        run(&mut nested)?;
        after.submit(&mut nested, Target::Table(target), &events, pending)?;
        after.finish(access, &nested, pending)
    }

    pub(in crate::session) fn run_row_rule(
        &self,
        access: &Access<'_>,
        writer: &Writer<'_>,
        pending: &mut DeferredChecks,
        rule: &mut RowAction,
        metrics: Option<&crate::rows::RuleStats>,
        run: impl FnOnce(&mut RuleRows<'_, '_>) -> error::Result<()>,
    ) -> error::Result<()> {
        let RowAction { target, input } = rule;
        self.run_rule(access, writer, pending, target, input.event(), |writer| {
            run(&mut RuleRows {
                writer,
                input,
                target,
                delete_key: None,
                metrics,
            })
        })
    }
}

impl super::WritePlan {
    pub(in crate::session) fn event(&self) -> TriggerEvent {
        match self.target.kind {
            crate::WriteKind::Insert => TriggerEvent::Insert,
            crate::WriteKind::Delete => TriggerEvent::Delete,
            crate::WriteKind::Update => TriggerEvent::Update,
        }
    }

    pub(super) fn run_rules(
        &self,
        access: &Access<'_>,
        writer: &Writer<'_>,
        source: Target<'_>,
        control: executor::ExecContext<'_>,
        pending: &mut DeferredChecks,
        input: MutationInput<'_>,
        rules: &mut [RowAction],
    ) -> error::Result<u64> {
        let session = writer.session;
        let calls = super::super::functions::Calls::new(session, access);
        let captured = self.returning.as_ref().map_or(0, |r| r.source_width);
        let params = |p: &[values::ScalarValue]| {
            p.len()
                .checked_sub(captured)
                .ok_or_else(sql_error::invalid_row)
        };
        calls.evaluate(|eval| {
            let mut affected = 0;
            let timed = self.target.terms.as_ref().is_some_and(|t| t.rule_time.is_some());
            let mut samples = self.target.terms.iter().flat_map(|t| &t.row_metrics);
            for rule in rules {
                let start = timed.then(std::time::Instant::now);
                let metrics = samples.next();
                let terms = metrics.map(|sample| &sample.input);
                session.run_row_rule(access, writer, pending, rule, metrics, |rows| {
                    rows.delete_key = self.target.delete_key;
                    affected += self.for_inputs(access, source, input, eval, control, None, terms, |p| {
                        let table = match source {
                            Target::Table(table) => table,
                            Target::View(view) => {
                                let RowInput::Projection(action) = &*rows.input else {
                                    return Err(sql_error::invalid_row());
                                };
                                return self.apply_view(
                                    access,
                                    rows.writer,
                                    view,
                                    p,
                                    eval,
                                    control,
                                    input.batch,
                                    terms,
                                    Some(action),
                                );
                            }
                        };
                        executor::WriteState {
                            operation: &self.target.operation, writer: rows, storage: table, eval, control,
                        }.execute(&p[..params(p)?], input.batch)
                    })?;
                    Ok(())
                })?;
                if let (Some(sample), Some(start)) = (metrics, start) {
                    sample.elapsed.set(Some(start.elapsed()));
                }
                if let (Some(input), Target::Table(table)) = (terms.and_then(|t| t.source.as_ref()), source) {
                    input.rule_projection(access, table, &self.target.operation, &rule.input)?;
                }
            }
            for (target, operation) in &self.target.also {
                let start = timed.then(std::time::Instant::now);
                let metrics = samples.next();
                let terms = metrics.map(|sample| &sample.input);
                session.run_rule(
                    access,
                    writer,
                    pending,
                    target,
                    TriggerEvent::Insert,
                    |nested| {
                        self.for_inputs(access, source, input, eval, control, None, terms, |p| {
                            let mut rows = nested.direct();
                            rows.terms = terms;
                            executor::WriteState {
                                operation, writer: &mut rows, storage: target, eval, control,
                            }.execute(&p[..params(p)?], input.batch)
                        })?;
                        Ok(())
                    },
                )?;
                if let (Some(sample), Some(start)) = (metrics, start) {
                    sample.elapsed.set(Some(start.elapsed()));
                }
            }
            Ok(affected)
        })
    }
}

impl Session {
    // Run the entire product as a command so the rule's own WITH has
    // separate bindings and all identity defaults belong to its targets.
    pub(super) fn default_rule_action(
        &self, writer: &Writer<'_>, control: executor::ExecContext<'_>, pending: &mut DeferredChecks,
        source: catalog::Oid, sql: &str, plan: &super::WritePlan,
    ) -> error::Result<super::WriteResult> {
        let trace = plan.statement_products();
        let mut settings = self.compile_settings();
        settings.explain_write = trace.and_then(|t| t.settings.explain_write);
        let parsed = super::super::parse(sql.as_bytes(), settings)?;
        let crate::Statement::Write(write) = parsed.classify()? else { return Err(sql_error::invalid_row()) };
        let nested = super::super::nested::NestedSql::new(self, writer.tx, control);
        self.rewriting.borrow_mut().push((source, TriggerEvent::Insert));
        let result = if let Some(trace) = trace {
            nested.rule_write(pending,write).map(|(count,rows,plan)| {
                trace.replacement.replace(Some(super::Replacement::Command(plan.into_plan())));
                (count,rows)
            })
        } else {
            nested.write(pending, write, (binding::state::Parameters::Simple, &[]))
        };
        self.rewriting.borrow_mut().pop();
        let (count, rows) = result?;
        let returned = if let Some(output) = &plan.returning {
            let (_, rows) = rows.ok_or_else(sql_error::invalid_row)?;
            Some((output.columns.clone(), rows))
        } else { None };
        Ok(super::WriteResult { reply: super::Reply::Command("INSERT", Some(count)), returned, settings: None })
    }

    // A SELECT action with no NEW references is a cross product with the
    // qualified INSERT input. The source can be a consumed DELETE RETURNING
    // stream, so read the independent side once using the same snapshot.
    pub(super) fn rule_select(
        &self, access: &Access<'_>, writer: &Writer<'_>, control: executor::ExecContext<'_>,
        table: catalog::Oid, column: i64, label: &str, matches: usize, trace: Option<&super::StatementProducts>,
    ) -> error::Result<crate::session::QueryRows> {
        let sql = access.resolver()?.rule_select_sql(table, column, label)?;
        let parsed = super::super::parse(sql.as_bytes(), self.compile_settings())?;
        let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
            return Err(sql_error::invalid_row());
        };
        let nested = super::super::nested::NestedSql::new(self, writer.tx, control)
            .with_snapshot(Some(&access.snapshot));
        let ((columns,rows),plan) = nested.query_with_plan(query,(binding::state::Parameters::Simple,&[]),
            (matches == 0).then_some(0),None,trace.and_then(|t| t.settings.explain_write))?;
        let mut output = Vec::new();
        if !rows.is_empty() {
            let mut retained = 0;
            for _ in 0..matches {
                control.check()?;
                control.account_rows(&mut retained, &rows)?;
                output.extend_from_slice(&rows);
            }
        }
        if let (Some(trace), Some(plan)) = (trace, plan) {
            let copies = if rows.is_empty() { 0 } else { matches };
            trace.replacement.replace(Some(super::Replacement::Select(plan,Some((copies,output.len())))));
        }
        Ok((columns, output))
    }

    pub(super) fn run_statement_actions(
        &self, access: &Access<'_>, writer: &Writer<'_>, control: executor::ExecContext<'_>,
        pending: &mut DeferredChecks, source: catalog::Oid,
        rule: &catalog::StatementRule<catalog::Oid>, matches: usize, trace: Option<&super::StatementProducts>,
    ) -> error::Result<u64> {
        if matches == 0 {
            if let Some(trace) = trace { trace.skipped(access, rule)?; }
            return Ok(0);
        }
        let resolver = access.resolver()?;
        let nested = super::super::nested::NestedSql::new(self, writer.tx, control);
        self.rewriting.borrow_mut().push((source, rule.event));
        let result = (|| {
            let mut affected = 0;
            for action in &rule.actions {
                let (sql, repeats) = super::products::command(resolver, action, matches)?;
                let mut settings = self.compile_settings();
                settings.explain_write = trace.and_then(|t| t.settings.explain_write);
                let parsed = super::super::parse(sql.as_bytes(), settings)?;
                let crate::Statement::Write(write) = parsed.classify()? else { return Err(sql_error::invalid_row()) };
                let mut changed = 0;
                for iteration in 0..repeats {
                    control.check()?;
                    if let Some(trace) = trace {
                        let (count, _, super::CommandPlan::Write(plan)) = nested.rule_write(pending, write)? else {
                            return Err(sql_error::invalid_row());
                        };
                        changed += count;
                        let mut products = trace.observed.borrow_mut();
                        if iteration == 0 {
                            products.push(*plan);
                        } else {
                            products.last_mut().ok_or_else(sql_error::invalid_row)?.repeat_default(*plan)?;
                        }
                    } else {
                        changed += nested.write(pending, write, (binding::state::Parameters::Simple, &[]))?.0;
                    }
                }
                if matches!(action, catalog::StatementAction::InsertDefault(_)) { affected = changed; }
            }
            Ok(affected)
        })();
        self.rewriting.borrow_mut().pop();
        result
    }
}
