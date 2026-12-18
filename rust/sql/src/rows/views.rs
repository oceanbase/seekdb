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
        let rule = view.view_rule(event)?;
        let mut query = view.view_query()?;
        if let Some(action) = rule.as_ref().filter(|a| a.instead) {
            if action.condition.is_some() {
                return Err(denied("Views with conditional DO INSTEAD rules are not automatically updatable."));
            }
            // An explicit rule may target an otherwise read-only projection.
            // OFFSET 0 does not change which OLD rows can match its key.
            if let Some(limit) = &query.limit {
                if limit.count.is_none() && limit.offset.as_ref().is_some_and(|offset|
                    crate::select::constant_value(&offset.expression).and_then(|v| v.as_i64().ok().flatten()) == Some(0))
                {
                    query.limit = None;
                }
            }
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
                let access = if rights == Privileges::UPDATE {
                    relation.mapped_update_grants(self.actor()?, view.oid())?
                } else {
                    relation.column_access(self.actor()?, Some(view.oid()), rights, true)?
                };
                let route = if relation.is_view() {
                    if matches!(kind, WriteKind::Insert) && relation.insert_projection()?.is_some()
                    {
                        return Err(sql_error::unsupported());
                    }
                    self.writable_view(relation, kind, rights, command, depth + 1)?
                } else {
                    if relation.has_ordinary_children()? {
                        return Err(sql_error::unsupported());
                    }
                    ViewWrite {
                        // The caller's own SELECT grants govern error details,
                        // even when the view owner authorizes the write.
                        base_reads: relation.column_access(self.actor()?, None, Privileges::default(), true)?,
                        base: self.resolver()?.secure_rows(relation.open_for_write(self.path)?, relation.policy_actor(self.actor()?, Some(view.oid()))?)?,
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
