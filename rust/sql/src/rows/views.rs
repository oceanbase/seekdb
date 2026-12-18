// Copyright (c) 2025 OceanBase.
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

//! A stored view still exposes the columns it was defined with. Resolve each
//! view's output independently so a rule can consume columns hidden by callers.
use super::{Access, Privileges, Relation};
use crate::{write::{ViewCommand, WriteView}, WriteKind};
use catalog::ResolvedRelation;
use engine::ObjectLockMode::RowExclusive;

pub(super) struct ViewWrite {
    pub base: Relation,
    pub children: Vec<Relation>,
    pub base_reads: Option<catalog::ColumnAccess>,
    pub views: Vec<WriteView>,
    pub actions: Vec<UpdateAction>,
}

#[derive(Clone)]
pub(crate) struct UpdateAction {
    pub target: Relation,
    pub slots: Vec<(usize, usize)>,
    pub images: Vec<catalog::ImageExpression>,
    pub source: Vec<(usize, sql_types::SqlType)>,
}

pub(super) fn privilege(kind: &WriteKind) -> Privileges {
    match kind {
        WriteKind::Insert => Privileges::INSERT,
        WriteKind::Update => Privileges::UPDATE,
        WriteKind::Delete => Privileges::DELETE,
    }
}

pub(super) fn merge_rules(name: &str) -> error::Error {
    let mut report = sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
        format!(r#"cannot execute MERGE on relation "{name}""#));
    report.detail = Some("MERGE is not supported for relations with rules.".into());
    report.into()
}

fn remove_empty_offset(query: &mut query::Query<'_>) {
    if let Some(limit) = &query.limit {
        if limit.count.is_none() && limit.offset.as_ref().is_some_and(|offset|
            crate::select::constant_value(&offset.expression).and_then(|v| v.as_i64().ok().flatten()) == Some(0))
        {
            query.limit = None;
        }
    }
}

impl Access<'_> {
    pub(super) fn writable_view(
        &self,
        view: ResolvedRelation<'_, '_>,
        kind: &WriteKind,
        rights: Privileges,
        command: ViewCommand,
        depth: usize,
    ) -> error::Result<ViewWrite> {
        if depth >= 64 {
            return Err(sql_error::unsupported());
        }
        let denied = |why| WriteView::denied(view.name().table, kind, why, command);
        if depth != 0 && command == ViewCommand::Merge && view.has_write_rules()? {
            return Err(merge_rules(view.name().table));
        }
        let event = match kind {
            WriteKind::Insert => catalog::TriggerEvent::Insert,
            WriteKind::Update => catalog::TriggerEvent::Update,
            WriteKind::Delete => catalog::TriggerEvent::Delete,
        };
        let (has_triggers, trigger) = view.view_trigger(event)?;
        let mut rule = view.view_rule(event)?;
        let mut changes = None;
        if let Some(body) = trigger {
            if rule.is_some() { return Err(sql_error::unsupported()); }
            let (action, fields) = self.trigger_action(&view, event, &body)?;
            rule = Some(action);
            changes = Some(fields);
        }
        let mut query = view.view_query()?;
        if let Some(action) = rule.as_ref().filter(|a| a.instead) {
            if action.condition.is_some() {
                return Err(denied("Views with conditional DO INSTEAD rules are not automatically updatable."));
            }
            // An explicit rule may target an otherwise read-only projection.
            // OFFSET 0 does not change which OLD rows can match its key.
            remove_empty_offset(&mut query);
            if changes.is_some() {
                self.expand_trigger_source(&mut query, action.target)?;
            }
        }
        if !query.subqueries.is_empty() && query.limit.is_none() {
            catalog::ViewMapping::bind_filter(view.oid(), &mut query);
        }
        let mapping = catalog::ViewMapping::analyze(query).map_err(denied)?;
        if let Some(action) = rule.as_ref().filter(|a| a.instead) {
            if action.target != mapping.source.id { return Err(sql_error::unsupported()); }
            if let Some((target, source)) = action.key {
                if mapping.columns.get(source as usize - 1).and_then(|c| c.target.ok()) != Some(target) {
                    return Err(sql_error::unsupported());
                }
            }
        }
        if !matches!(kind, WriteKind::Delete) && mapping.columns.iter().all(|c| c.target.is_err()) {
            return Err(denied(catalog::ViewMapping::NO_COLUMNS));
        }
        if has_triggers && changes.is_none() && command == ViewCommand::Merge {
            let mut report = sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                format!(r#"cannot merge into view "{}""#, view.name().table));
            report.detail = Some("MERGE is not supported for views with INSTEAD OF triggers for some actions but not all.".into());
            report.hint = Some("To enable merging into the view, either provide a full set of INSTEAD OF triggers or drop the existing INSTEAD OF triggers.".into());
            return Err(report.into());
        }
        let source = &mapping.source;
        let name = catalog::TableName {
            schema: std::str::from_utf8(&source.schema)?,
            table: std::str::from_utf8(&source.name)?,
        };
        let (mut route, access) = self
            .locked_relation(name, RowExclusive, false, |relation| {
                self.check_expansion(&relation)?;
                if relation.oid() != source.id || relation.revision()? != source.version {
                    return Err(engine::TransactionError::Outcome(
                        error::transaction::Failure::StaleSchema,
                    )
                    .into());
                }
                if relation.is_sequence() || relation.is_system() {
                    return Err(denied(catalog::ViewMapping::NO_SOURCE));
                }
                // An invoker trigger performs its own DML as the caller.
                let via = changes.is_none().then_some(view.oid());
                let access = if changes.is_some() {
                    relation.column_access(self.actor()?, None, rights, true)?
                } else if rights == Privileges::UPDATE {
                    relation.mapped_update_grants(self.actor()?, view.oid())?
                } else {
                    relation.column_access(self.actor()?, Some(view.oid()), rights, true)?
                };
                if command == ViewCommand::Conflict {
                    // Rewriting EXCLUDED through a view constructs its entire
                    // projection as the view owner, even when the caller only
                    // references one field of the proposed row.
                    if let Some(grants) = &access {
                        let mut reads = std::collections::BTreeSet::new();
                        for field in &mapping.columns { field.expression.read_columns(&mut reads); }
                        for id in reads { grants.require_select(Some(id))?; }
                    }
                }
                let route = if relation.is_view() {
                    if matches!(kind, WriteKind::Insert) && relation.insert_projection()?.is_some()
                    {
                        return Err(sql_error::unsupported());
                    }
                    self.writable_view(relation, kind, rights, command, depth + 1)?
                } else {
                    // ONLY on the named view does not alter its stored FROM.
                    // INSERT and conflict checks always target the parent.
                    let mut children = Vec::new();
                    if !matches!(kind, WriteKind::Insert) && command != ViewCommand::Conflict
                        && !source.only && relation.has_ordinary_children()?
                    {
                        children.extend(relation.open_for_scan()?.leaves().iter().skip(1).cloned());
                    }
                    ViewWrite {
                        children,
                        // The caller's own SELECT grants govern error details,
                        // even when the view owner authorizes the write.
                        base_reads: relation.column_access(self.actor()?, None, Privileges::default(), true)?,
                        base: self.resolver()?.secure_rows(relation.open_for_write(self.path)?, relation.policy_actor(self.actor()?, via)?)?,
                        actions: Vec::new(),
                        views: Vec::new(),
                    }
                };
                Ok((route, access))
            })?
            .ok_or(catalog::Error::TableNotFound)?;

        let also = rule.as_ref().filter(|rule| !rule.instead).map(|rule| {
            if rule.condition.is_some() || rule.output != catalog::RuleOutput::None {
                return Err(sql_error::unsupported());
            }
            self.rule_target(&view.view_rule_target(rule)?, false)
        }).transpose()?;
        let mut layer = WriteView::new(&view, kind, command, mapping, access, rule)?;
        layer.also = also;
        layer.trigger_return = changes;
        route.views.push(layer);
        if !matches!(kind, WriteKind::Update) {
            return Ok(route);
        }
        if let Some(rule) = view.update_projection()? {
            let name = catalog::TableName {
                schema: &rule.schema,
                table: &rule.name,
            };
            let target = self
                .locked_relation(name, RowExclusive, false, |r| {
                    r.authorize(self.actor()?, Some(view.oid()), Privileges::INSERT)?;
                    Ok(r.open_for_write(self.path)?)
                })?
                .filter(|r| r.oid() == rule.target)
                .ok_or(engine::TransactionError::Outcome(
                    error::transaction::Failure::StaleSchema,
                ))?;
            let visible = target
                .codec()
                .columns()
                .iter()
                .filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible);
            if target.has_triggers()
                || target.is_system()
                || target.oid() == route.base.oid()
                || rule.columns.len() != visible.count()
                || (rule.images.is_empty() && rule.columns.len() > view.view_columns()?.len())
            {
                return Err(sql_error::unsupported());
            }
            let mut slots = Vec::new();
            let mut source = Vec::new();
            for (index, (_, ty)) in view.view_columns()?.into_iter().enumerate() {
                if rule.images.is_empty() && index >= rule.columns.len() { break; }
                let mut id = index as u64 + 1;
                for layer in route.views.iter().rev() {
                    id = layer.target(id, false)?;
                }
                let slot = route.base.codec().columns().iter().position(|c| c.id == id)
                    .ok_or(catalog::Error::InvalidCatalog)?;
                source.push((slot, ty));
            }
            for (index, dest) in rule.columns.into_iter().enumerate() {
                let slot = |r: &Relation, id| {
                    r.codec()
                        .columns()
                        .iter()
                        .position(|c| c.id == id)
                        .ok_or(catalog::Error::InvalidCatalog)
                };
                slots.push((index, slot(&target, dest.target_id)?));
            }
            route.actions.push(UpdateAction { target, slots, source, images: rule.images });
        }
        Ok(route)
    }
}

impl UpdateAction {
    pub(super) fn apply(&self, old: &[values::ScalarValue], new: &[values::ScalarValue],
        output: &mut [values::ScalarValue]) -> error::Result<()> {
        use catalog::ImageExpression;
        use values::ScalarValue;
        let image = |prior| if prior { old } else { new };
        let types = self.source.iter().map(|(_, ty)| ty.clone()).collect::<Vec<_>>();
        for &(index, dest) in &self.slots {
            output[dest] = match self.images.get(index) {
                None => new[self.source[index].0].clone(),
                Some(ImageExpression::Row { old }) => {
                    let fields = self.source.iter().map(|(i, _)| image(*old)[*i].clone()).collect();
                    scalar::record::construct(fields, &types)?
                }
                Some(ImageExpression::Compare { op, pairs }) => {
                    let mut order = std::cmp::Ordering::Equal;
                    'pairs: for &(a,b) in pairs {
                        for (i, ty) in &self.source {
                            let left = image(a)[*i].view(ty).map_err(scalar::Error::from)?;
                            let right = image(b)[*i].view(ty).map_err(scalar::Error::from)?;
                            order = scalar::compare_for_ordering(left, right, values::NullOrder::Last)?;
                            if !order.is_eq() { break 'pairs; }
                        }
                    }
                    ScalarValue::boolean(op.test(order))
                }
            };
        }
        Ok(())
    }
}

/// Bind one key-preserving DML action against the triggering view's NEW
/// tuple. Both stored rules and PL/pgSQL triggers use the same coercions.
pub(crate) fn bind_view_action(
    action: &parser::Node,
    event: catalog::TriggerEvent,
    key_image: &[u8],
    schema: &catalog_types::Table,
    columns: &catalog_types::Table,
    bind: impl Fn(&parser::Node, ::ddl::ExpressionUse) -> error::Result<query::Expr>,
) -> error::Result<(Option<(u64, u64)>, Vec<(u64, query::Expr)>)> {
    use catalog::TriggerEvent as Event;
    let column = |field: &parser::Node| -> error::Result<&catalog_types::Column> {
        let name = field.column_path().and_then(|p| p.last()).ok_or_else(sql_error::unsupported)?.as_text();
        columns.columns.iter().find(|col| col.name == name)
            .ok_or_else(|| sql_error::undefined_column(name))
    };
    let mut assignments = Vec::new();
    let mut assign = |dest: &catalog_types::Column, expr: &parser::Node| -> error::Result<()> {
        if dest.generated || assignments.iter().any(|(id, _)| *id == dest.id) {
            return Err(sql_error::unsupported());
        }
        let expr = bind(expr, ::ddl::ExpressionUse::Assignment(dest.column_type.sql_type.clone()))?;
        assignments.push((dest.id, expr));
        Ok(())
    };
    let filter = match event {
        Event::Insert => {
            let (_, names) = action.plain_values_target().ok_or_else(sql_error::unsupported)?;
            let mut rows = action.insert_value_rows().ok_or_else(sql_error::unsupported)?;
            let row = rows.next().ok_or_else(sql_error::unsupported)?;
            if rows.next().is_some() || (!names.is_empty() && names.len() != row.len()) {
                return Err(sql_error::unsupported());
            }
            for (i, expr) in row.iter().enumerate() {
                let dest = if names.is_empty() { columns.columns.get(i).ok_or_else(sql_error::unsupported)? }
                    else { column(&names[i])? };
                assign(dest, expr)?;
            }
            None
        }
        Event::Update => {
            let update = action.as_update().ok_or_else(sql_error::unsupported)?;
            for (name, expr) in update.assignments() { assign(column(name)?, expr)?; }
            update.filter()
        }
        Event::Delete => action.as_delete().ok_or_else(sql_error::unsupported)?.filter(),
        Event::Truncate => return Err(sql_error::unsupported()),
    };
    let key = if !matches!(event, Event::Insert) {
        let Some((parser::BinaryOperator::Equal, left, right)) = filter.and_then(|f| f.as_node().binary_expression())
            else { return Err(sql_error::unsupported()); };
        let Some([old, name]) = right.column_path() else { return Err(sql_error::unsupported()) };
        if old.as_text() != key_image { return Err(sql_error::unsupported()); }
        let id = schema.columns.iter().find(|c| c.name == name.as_text())
            .ok_or_else(|| sql_error::undefined_column(name.as_text()))?.id;
        Some((column(left)?.id, id))
    } else { None };
    Ok((key, assignments))
}

impl Access<'_> {
    // An outer trigger can write the base table directly. Intermediate
    // views participate in the OLD scan, but their DML triggers must not run.
    fn expand_trigger_source(
        &self, query: &mut query::Query<'static>, target: catalog::Oid,
    ) -> error::Result<()> {
        for _ in 0..64 {
            let [query::RangeTableEntry::Table(source)] = query.relations.as_slice()
                else { return Err(sql_error::unsupported()); };
            if source.id == target { return Ok(()); }
            let name = catalog::TableName { schema: std::str::from_utf8(&source.schema)?,
                table: std::str::from_utf8(&source.name)? };
            let inner = self.locked_relation(name, engine::ObjectLockMode::AccessShare, false, |relation| {
                if relation.oid() != source.id || relation.revision()? != source.version {
                    return Err(engine::TransactionError::Outcome(error::transaction::Failure::StaleSchema).into());
                }
                let mut inner = relation.view_query()?;
                remove_empty_offset(&mut inner);
                catalog::ViewMapping::analyze(inner).map_err(|_| sql_error::unsupported())
            })?.ok_or(catalog::Error::TableNotFound)?;
            let mut invalid = false;
            let mut replace = |var: query::Var, level| {
                let column = var.catalog_id().and_then(|id| id.0.checked_sub(1))
                    .and_then(|slot| inner.columns.get(slot as usize));
                invalid |= level != 0 || var.relation.0 != 0 || column.is_none();
                Some(column?.expression.clone())
            };
            for field in &mut query.projection { field.expression.substitute_columns(&mut replace); }
            for filter in &mut query.filter { filter.substitute_columns(&mut replace); }
            if invalid { return Err(sql_error::unsupported()); }
            query.filter.splice(..0, inner.filter);
            query.relations[0] = query::RangeTableEntry::Table(inner.source);
        }
        Err(sql_error::unsupported())
    }

    fn trigger_action(
        &self,
        view: &ResolvedRelation<'_, '_>,
        event: catalog::TriggerEvent,
        body: &str,
    ) -> error::Result<(catalog::ViewRule, Vec<(usize, query::Expr)>)> {
        use catalog::TriggerEvent as Event;
        let operation: &[u8] = match event {
            Event::Insert => b"INSERT", Event::Update => b"UPDATE", Event::Delete => b"DELETE",
            _ => return Err(sql_error::unsupported()),
        };
        let trigger = parser::view_trigger(body, operation).ok_or_else(sql_error::unsupported)?;
        let target = binding::write_target(&trigger.action).ok_or_else(sql_error::unsupported)?;
        let dest = super::table_name((&target.source).into())?;
        let resolver = self.resolver()?;
        let table = resolver.relation(dest)?.ok_or(catalog::Error::TableNotFound)?;
        let columns = table.open()?.metadata();
        let schema = super::view_metadata(view)?;
        let lookup = binding::state::Binder::simple(resolver);
        let context = crate::CompileSettings::default().binding(view.name().schema.as_bytes(), false);
        let bind = |expr: &parser::Node, usage| {
            binding::bind_row_expression(expr, schema.clone(), b"new", context, &lookup, usage)
        };
        let (key, assignments) = bind_view_action(&trigger.action, event, b"old", &schema, &columns, bind)?;
        let mut changes = Vec::new();
        for (name, expression) in trigger.fields {
            let slot = schema.columns.iter().position(|col| col.name == name)
                .ok_or_else(|| sql_error::undefined_column(&name))?;
            let ty = schema.columns[slot].column_type.sql_type.clone();
            let value = bind(&expression, ::ddl::ExpressionUse::Assignment(ty))?;
            if crate::select::constant_value(&value).is_none() { return Err(sql_error::unsupported()); }
            changes.push((slot, value));
        }
        Ok((catalog::ViewRule {
            exists_alias: None,
            event, target: table.oid(), instead: true, key, assignments, condition: None, output: catalog::RuleOutput::Row,
        }, changes))
    }
}
