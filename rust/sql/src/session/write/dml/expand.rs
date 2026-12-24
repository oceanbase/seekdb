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

//! Resolve the complete rule tree before planning any of its writes.
//! Index 0 denotes the caller's bound statement. Other indices are
//! assigned in parent-first order, independent of execution order.

use crate::rows::{Access, BindingId};
use crate::write::{ModifyTarget, WriteTable, WriteView};
use query::{BoundWrite, ColumnRef, Expr, Var};
use rewrite::write;

type Event = write::Event<usize, catalog::RuleAction>;

pub(super) struct Action {
    pub parent: usize,
    pub condition: Option<Expr>,
    pub filter: Option<Expr>,
    pub fields: Vec<Var>,
    pub table: WriteTable<BindingId>,
    pub statement: BoundWrite,
}

pub(super) struct Expansion {
    pub actions: Vec<Action>,
    pub commands: Vec<write::Product<usize>>,
    pub replaces_original: bool,
}

/// Event columns use the namespace of the view where the rule was
/// declared. Project only those columns through the inner views. The
/// destination of an UPDATE or DELETE keeps its own namespace.
fn map_view_rule(rule: &mut catalog::WriteRule, views: &[WriteView]) -> error::Result<()> {
    let mut invalid = false;
    let mut project = |expr: &mut Expr| {
        expr.substitute_columns(&mut |var, _| {
            if var.relation == query::dml_rule::TARGET {
                return None;
            }
            let Some(mut field) = var.catalog_id().and_then(|id| WriteView::base_field(views, id.0)) else {
                invalid = true;
                return None;
            };
            field.substitute_columns(&mut |mut column, _| {
                column.relation = var.relation;
                Some(Expr::Column(ColumnRef::Column(column)))
            });
            Some(field)
        });
    };
    if let Some(expr) = &mut rule.condition {
        project(expr);
    }
    for action in &mut rule.actions {
        if let Some(filter) = &mut action.filter {
            project(filter);
        }
        action.statement.for_each_expr_mut(&mut project);
    }
    if invalid {
        return Err(sql_error::unsupported());
    }
    Ok(())
}

impl Expansion {
    fn event(
        access: &Access<'_>,
        table: &WriteTable<BindingId>,
        kind: query::WriteKind,
        target: usize,
    ) -> error::Result<Option<Event>> {
        let ModifyTarget::Table(id) = &table.handle else { return Ok(None) };
        let base = access.resolve(id)?;
        if !base.has_rules && table.views.is_empty() {
            return Ok(None);
        }
        let resolver = access.resolver()?;
        let mut relation = base.oid();
        let mut rules = if base.has_rules { resolver.dml_rules(relation, kind)? } else { Vec::new() };
        for (index, view) in table.views.iter().enumerate() {
            relation = view.metadata.id;
            let mut layer = resolver.dml_rules(relation, kind)?;
            for rule in &mut layer {
                map_view_rule(rule, &table.views[..=index])?;
            }
            // A redirect reaches the base via its action, never twice.
            if layer.iter().any(query::DmlRule::replaces_original) {
                rules.clear();
            }
            rules.extend(layer);
        }
        Ok((!rules.is_empty()).then_some(Event { relation, target, kind, rules }))
    }

    pub(super) fn resolve(
        access: &Access<'_>,
        table: &WriteTable<BindingId>,
        statement: &BoundWrite,
    ) -> error::Result<Option<Self>> {
        let Some(event) = Self::event(access, table, statement.kind(), 0)? else { return Ok(None) };
        let replaces_original = event.rules.iter().any(query::DmlRule::replaces_original);
        let mut actions = Vec::new();
        let products = crate::REWRITER.rewrite(rewrite::Input::Write(rewrite::Write {
            event,
            fire: &mut |&parent, condition, rule| {
                let action = Action::resolve(access, parent, condition.cloned(), rule)?;
                let target = actions.len() + 1;
                let kind = action.statement.kind();
                let child = Self::event(access, &action.table, kind, target)?.unwrap_or_else(|| Event {
                    relation: action.table.catalog.id,
                    target,
                    kind,
                    rules: Vec::new(),
                });
                actions.push(action);
                Ok(child)
            },
        }))?;
        let commands = products
            .into_iter()
            .map(|product| match product {
                rewrite::Product::Write(command) => Ok(command),
                _ => Err(sql_error::invalid_row()),
            })
            .collect::<error::Result<_>>()?;
        Ok(Some(Self { actions, commands, replaces_original }))
    }
}

impl Action {
    fn resolve(
        access: &Access<'_>,
        parent: usize,
        condition: Option<Expr>,
        mut rule: catalog::RuleAction,
    ) -> error::Result<Self> {
        let table = access.action_table(&rule)?;
        let fields = write::capture_images(&mut rule.statement);
        let resolver = access.resolver()?;
        let mut calls = std::collections::BTreeSet::new();
        rule.statement.for_each_expr_mut(|expr| calls.extend(expr.called_functions()));
        for oid in calls {
            resolver.require_execute(oid)?;
        }
        if let Some(grants) = &table.access {
            crate::write::check_write_columns(grants, &rule.statement, &table.catalog)?;
        }
        Ok(Self { parent, condition, filter: rule.filter, fields, table, statement: rule.statement })
    }
}
