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
mod join;
pub(crate) use join::JoinedView;
use super::{Access, Privileges, Relation};
use crate::{write::{ModifyTarget, TriggerView, ViewCommand, WriteView}, WriteKind};
use catalog::ResolvedRelation;
use engine::ObjectLockMode::RowExclusive;

pub(super) struct ViewWrite {
    pub base: ModifyTarget<Relation>,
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
        mut planning: Option<&mut Vec<std::time::Duration>>,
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
        // COPY bypasses the rewrite system. Only an INSTEAD OF
        // trigger on the named view can consume an input tuple.
        let rule = if command == ViewCommand::Copy { None } else { view.view_rule(event)? };
        let (rule, also) = match rule {
            Some(action) if !action.instead => {
                if action.condition.is_some() || action.output != catalog::RuleOutput::None {
                    return Err(sql_error::unsupported());
                }
                let target = self.rule_target(&view.view_rule_target(&action)?, false)?;
                (None, Some(Box::new(crate::write::AlsoRule { target, action })))
            }
            other => (other, None),
        };
        let mut partial_trigger_set = false;
        let joined = rule.as_ref().is_some_and(|r| matches!(r.output, catalog::RuleOutput::Joined { .. }));
        if rule.is_none() || joined {
            let metadata = super::view_metadata(&view)?;
            let triggers = if joined { Vec::new() } else { view.trigger_descriptors(self.path, &metadata.columns)? };
            let instead = |t: &catalog::TriggerDescriptor| t.timing() == catalog::TriggerTiming::InsteadOf;
            if joined || triggers.iter().any(|t| instead(t) && t.fires_on(event)) {
                let join = if matches!(kind, WriteKind::Update) { self.joined_view(&view, rule.as_ref())? } else { None };
                if joined && join.is_none() { return Err(sql_error::unsupported()); }
                let layout = sql_types::RowLayout::new(metadata.columns.iter().map(|c| c.column_type.clone()).collect());
                let target = TriggerView {
                    metadata, layout, triggers, join, also, name: view.name().table.into(),
                    defaults: view.view_defaults()?.into_iter().map(|expr| expr.map(Into::into)).collect(),
                };
                let mut route = ViewWrite {
                    base: ModifyTarget::View(std::sync::Arc::new(target)),
                    children: Vec::new(),
                    base_reads: view.column_access(self.actor()?, None, Privileges::default(), true)?,
                    views: Vec::new(),
                    actions: Vec::new(),
                };
                if !joined && matches!(kind, WriteKind::Update) {
                    self.bind_update_rule(&view, &mut route, planning)?;
                }
                return Ok(route);
            }
            partial_trigger_set = command == ViewCommand::Merge && triggers.iter().any(instead);
        }
        if command == ViewCommand::Copy {
            let mut report = sql_error::Diagnostic::error(
                sql_error::SqlState::WRONG_OBJECT_TYPE,
                format!(r#"cannot copy to view "{}""#, view.name().table),
            );
            report.hint = Some("To enable copying to a view, provide an INSTEAD OF INSERT trigger.".into());
            return Err(report.into());
        }
        let mut query = view.view_query()?;
        if let Some(action) = rule.as_ref().filter(|a| a.instead) {
            if action.condition.is_some() {
                return Err(denied("Views with conditional DO INSTEAD rules are not automatically updatable."));
            }
            // An explicit rule may target an otherwise read-only projection.
            // OFFSET 0 does not change which OLD rows can match its key.
            remove_empty_offset(&mut query);
        }
        if !query.subqueries.is_empty() && query.limit.is_none() {
            catalog::ViewMapping::bind_filter(view.oid(), &mut query);
        }
        let rowid = view.view_source_has_rowid(&query)?;
        let mapping = catalog::ViewMapping::analyze(query, rowid).map_err(denied)?;
        if let Some(action) = rule.as_ref().filter(|a| a.instead) {
            if action.target != mapping.source.id { return Err(sql_error::unsupported()); }
            for (target, source) in action.key.into_iter().chain(action.new_keys.iter().copied()) {
                if mapping.columns.get(source as usize - 1).and_then(|c| c.target.ok()) != Some(target) {
                    return Err(sql_error::unsupported());
                }
            }
        }
        if !matches!(kind, WriteKind::Delete) && mapping.columns.iter().all(|c| c.target.is_err()) {
            return Err(denied(catalog::ViewMapping::NO_COLUMNS));
        }
        // Ineligible views report the missing action first. Only an
        // otherwise automatic target can mix the two routes.
        if partial_trigger_set {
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
                if relation.is_sequence() || (relation.is_system() && !self.catalog_update(relation.oid(), kind)) {
                    return Err(denied(catalog::ViewMapping::NO_SOURCE));
                }
                let access = if rights == Privileges::UPDATE {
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
                    self.writable_view(relation, kind, rights, command, depth + 1, planning.as_deref_mut())?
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
                        base: ModifyTarget::Table(self.resolver()?.secure_write(relation.open_for_write(self.path)?, relation.policy_actor(self.actor()?, Some(view.oid()))?, privilege(kind))?),
                        actions: Vec::new(),
                        views: Vec::new(),
                    }
                };
                Ok((route, access))
            })?
            .ok_or(catalog::Error::TableNotFound)?;

        let mut layer = WriteView::new(&view, kind, command, mapping, access, rule)?;
        layer.also = also;
        route.views.push(layer);
        if matches!(kind, WriteKind::Update) {
            self.bind_update_rule(&view, &mut route, planning)?;
        }
        Ok(route)
    }

    fn bind_update_rule(
        &self, view: &ResolvedRelation<'_, '_>, route: &mut ViewWrite,
        planning: Option<&mut Vec<std::time::Duration>>,
    ) -> error::Result<()> {
        if let Some(rule) = view.update_projection()? {
            let start = planning.as_ref().map(|_| std::time::Instant::now());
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
            if target.has_rules
                || target.is_system()
                || matches!(&route.base, ModifyTarget::Table(table) if target.oid() == table.oid())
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
                let columns = match &route.base {
                    ModifyTarget::Table(table) => table.codec().columns(),
                    ModifyTarget::View(view) => &view.metadata.columns,
                };
                let slot = columns.iter().position(|c| c.id == id).ok_or(catalog::Error::InvalidCatalog)?;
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
            if let (Some(start), Some(times)) = (start, planning) {
                times.push(start.elapsed());
            }
        }
        Ok(())
    }
}

impl UpdateAction {
    pub(crate) fn write(&self, writer: &mut super::Writer<'_>, old: &[values::ScalarValue], new: &[values::ScalarValue]) -> error::Result<bool> {
        use executor::StatementWriter;
        let mut row = vec![values::ScalarValue::NULL; self.target.codec().columns().len()];
        self.apply(old, new, &mut row)?;
        writer.direct().insert(&self.target, &row, false)
    }

    fn apply(&self, old: &[values::ScalarValue], new: &[values::ScalarValue],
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
                    executor::expression::record::construct(fields, &types)?
                }
                Some(ImageExpression::Compare { op, pairs }) => {
                    let mut order = std::cmp::Ordering::Equal;
                    'pairs: for &(a,b) in pairs {
                        for (i, ty) in &self.source {
                            let left = image(a)[*i].view(ty).map_err(executor::expression::Error::from)?;
                            let right = image(b)[*i].view(ty).map_err(executor::expression::Error::from)?;
                            order = executor::expression::compare_for_ordering(left, right, values::NullOrder::Last)?;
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

/// Bind a key-preserving rule action against the view's NEW tuple.
pub(crate) fn bind_view_action(
    action: &parser::Node,
    event: catalog::TriggerEvent,
    key_image: &[u8],
    schema: &catalog_types::Table,
    columns: &catalog_types::Table,
    bind: impl Fn(&parser::Node, ::ddl::ExpressionUse) -> error::Result<query::Expr>,
) -> error::Result<(Option<(u64, u64)>, Vec<(u64, u64)>, Vec<(u64, query::Expr)>)> {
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
            if rows.next().is_some() { return Err(sql_error::unsupported()); }
            let mut index = 0;
            let mut append = |expr: &parser::Node| -> error::Result<()> {
                let dest = if names.is_empty() { columns.columns.get(index).ok_or_else(sql_error::unsupported)? }
                    else { column(names.get(index).ok_or_else(sql_error::unsupported)?)? };
                index += 1;
                assign(dest, expr)
            };
            for expr in row {
                if matches!(expr.wildcard_path(), Some([name]) if name.as_text() == b"new") {
                    for source in &schema.columns {
                        let field = expr.wildcard_field(std::str::from_utf8(&source.name)?)
                            .ok_or_else(sql_error::unsupported)?;
                        append(&field)?;
                    }
                } else {
                    append(expr)?;
                }
            }
            if !names.is_empty() && names.len() != index { return Err(sql_error::unsupported()); }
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
    let mut key = None;
    let mut new_keys = Vec::new();
    if !matches!(event, Event::Insert) {
        let mut pending = vec![filter.ok_or_else(sql_error::unsupported)?.as_node()];
        while let Some(term) = pending.pop() {
            let Some((op, left, right)) = term.binary_expression() else { return Err(sql_error::unsupported()) };
            if matches!(op, parser::BinaryOperator::LogicalAnd) {
                pending.extend([right,left]);
                continue;
            }
            if !matches!(op, parser::BinaryOperator::Equal) {return Err(sql_error::unsupported());}
            let Some([image, name]) = right.column_path() else { return Err(sql_error::unsupported()) };
            let id = schema.columns.iter().find(|c| c.name == name.as_text())
                .ok_or_else(|| sql_error::undefined_column(name.as_text()))?.id;
            let pair = (column(left)?.id, id);
            if image.as_text() == key_image && key.is_none() && new_keys.is_empty() {
                key = Some(pair);
            } else if image.as_text() == b"new" && key_image == b"old" && key.is_none()
                && event == Event::Update && matches!(left.column_path(),Some([_]))
                && !new_keys.iter().any(|&(_,field)| field == id) {
                new_keys.push(pair);
            } else {
                return Err(sql_error::unsupported());
            }
        }
    }
    Ok((key, new_keys, assignments))
}
