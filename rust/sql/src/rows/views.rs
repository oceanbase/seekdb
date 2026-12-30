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

//! Resolve each view layer to its trigger or automatically writable base relation.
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
}

pub(super) fn privilege(kind: &WriteKind) -> Privileges {
    match kind {
        WriteKind::Insert => Privileges::INSERT,
        WriteKind::Update => Privileges::UPDATE,
        WriteKind::Delete => Privileges::DELETE,
    }
}

impl Access<'_> {
    pub(super) fn writable_view(
        &self,
        view: ResolvedRelation<'_, '_>,
        kind: &WriteKind,
        rights: Privileges,
        command: ViewCommand,
        visiting: &mut std::collections::BTreeSet<catalog::Oid>,
    ) -> error::Result<ViewWrite> {
        if !visiting.insert(view.oid()) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_OBJECT_DEFINITION,
                format!(r#"infinite recursion detected in rules for relation "{}""#, view.name().table),
            )
            .into());
        }
        struct VisitGuard<'a>(&'a mut std::collections::BTreeSet<catalog::Oid>, catalog::Oid);
        impl Drop for VisitGuard<'_> {
            fn drop(&mut self) {
                self.0.remove(&self.1);
            }
        }
        let oid = view.oid();
        let _guard = VisitGuard(visiting, oid);
        let visiting = &mut *_guard.0;
        if visiting.len() > rewrite::MAX_VIEW_DEPTH {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED,
                "view nesting limit exceeded",
            )
            .into());
        }
        let denied = |why| WriteView::denied(view.name().table, kind, why, command);
        let event = match kind {
            WriteKind::Insert => catalog::TriggerEvent::Insert,
            WriteKind::Update => catalog::TriggerEvent::Update,
            WriteKind::Delete => catalog::TriggerEvent::Delete,
        };
        let metadata = binding::catalog::view_metadata(&view)?;
        let triggers = view.trigger_descriptors(self.path, &metadata.columns)?;
        let instead = |t: &catalog::TriggerDescriptor| t.timing() == catalog::TriggerTiming::InsteadOf;
        if triggers.iter().any(|t| instead(t) && t.fires_on(event)) {
            let join = if matches!(kind, WriteKind::Update) { self.joined_view(&view)? } else { None };
            let layout = sql_types::RowLayout::new(metadata.columns.iter().map(|c| c.column_type.clone()).collect());
            let target = TriggerView {
                metadata, layout, triggers, join, name: view.name().table.into(),
                defaults: view.view_defaults()?.into_iter().map(|expr| expr.map(Into::into)).collect(),
            };
            return Ok(ViewWrite {
                base: ModifyTarget::View(std::sync::Arc::new(target)),
                children: Vec::new(),
                base_reads: view.column_access(self.actor()?, None, Privileges::default(), true)?,
                views: Vec::new(),
            });
        }
        let partial_trigger_set = command == ViewCommand::Merge && triggers.iter().any(instead);
        if command == ViewCommand::Copy {
            let mut report = sql_error::Diagnostic::error(
                sql_error::SqlState::WRONG_OBJECT_TYPE,
                format!(r#"cannot copy to view "{}""#, view.name().table),
            );
            report.hint = Some("To enable copying to a view, provide an INSTEAD OF INSERT trigger.".into());
            return Err(report.into());
        }
        let mut query = view.view_query()?;
        if !query.subqueries.is_empty() && query.limit.is_none() {
            catalog::ViewMapping::bind_filter(view.oid(), &mut query);
        }
        let rowid = view.view_source_has_rowid(&query)?;
        let mapping = catalog::ViewMapping::analyze(query, rowid).map_err(denied)?;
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
                    stacker::maybe_grow(256 * 1024, 1024 * 1024, || {
                        self.writable_view(relation, kind, rights, command, visiting)
                    })?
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
                        base: ModifyTarget::Table(self.resolver()?.secure_write(
                            relation.open_for_write(self.path)?, relation.policy_actor(self.actor()?, Some(view.oid()))?,
                            privilege(kind), self.row_security(),
                        )?),
                        views: Vec::new(),
                    }
                };
                Ok((route, access))
            })?
            .ok_or(catalog::Error::TableNotFound)?;

        route.views.push(WriteView::new(&view, kind, command, mapping, access)?);
        Ok(route)
    }
}
