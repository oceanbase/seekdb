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

use super::WriteKind;
use catalog_types::Table;
use query::{Assignment, AssignmentValue, BoundWrite, CatalogColumnId, Expr};
use sql_error::{Diagnostic, SqlState};
use std::collections::BTreeSet;

/// One layer of an automatic view write. The caller's permissions refer to
/// this view's attribute numbers. Only after binding and checking those
/// numbers can we replace them with columns of the immediate source.
pub(crate) struct WriteView {
    name: String,
    pub metadata: Table,
    mapping: catalog::ViewMapping,
    defaults: Vec<(usize, Expr)>,
    access: Option<catalog::ColumnAccess>,
}

impl WriteView {
    pub fn denied(name: &str, kind: &WriteKind, detail: &str) -> error::Error {
        let (verb, action, event) = match kind {
            WriteKind::Insert => ("insert into", "inserting into", "INSERT"),
            WriteKind::Update => ("update", "updating", "UPDATE"),
            WriteKind::Delete => ("delete from", "deleting from", "DELETE"),
        };
        let mut report = Diagnostic::error(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!(r#"cannot {verb} view "{name}""#),
        );
        report.detail = Some(detail.into());
        report.hint = Some(format!("To enable {action} the view, provide an INSTEAD OF {event} trigger or an unconditional ON {event} DO INSTEAD rule."));
        report.into()
    }

    pub fn new(
        view: &catalog::ResolvedRelation<'_, '_>,
        kind: &WriteKind,
        mapping: catalog::ViewMapping,
        access: Option<catalog::ColumnAccess>,
    ) -> error::Result<Self> {
        let metadata = crate::rows::view_metadata(view)?;
        if metadata.columns.len() != mapping.columns.len() {
            return Err(catalog::Error::InvalidCatalog.into());
        }
        let defaults = if matches!(kind, WriteKind::Delete) {
            Vec::new()
        } else {
            view.view_defaults()?
                .into_iter()
                .enumerate()
                .filter_map(|(slot, value)| value.map(|v| (slot, v)))
                .collect()
        };
        Ok(Self {
            name: view.name().table.into(),
            metadata,
            mapping,
            defaults,
            access,
        })
    }

    pub fn target(&self, id: u64, insert: bool) -> error::Result<u64> {
        let slot = id.checked_sub(1).ok_or(catalog::Error::InvalidCatalog)? as usize;
        let field = self
            .mapping
            .columns
            .get(slot)
            .ok_or(catalog::Error::InvalidCatalog)?;
        match field.target {
            Ok(id) => Ok(id),
            Err(reason) => {
                let name = std::str::from_utf8(&self.metadata.columns[slot].name)?;
                let verb = if insert { "insert into" } else { "update" };
                let mut report = Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!(r#"cannot {verb} column "{name}" of view "{}""#, self.name),
                );
                report.detail = Some(reason.into());
                Err(report.into())
            }
        }
    }

    fn assignments(
        &self,
        destination: &Table,
        row: &mut Vec<Assignment>,
        insert: bool,
        calls: &mut BTreeSet<catalog::Oid>,
    ) -> error::Result<()> {
        for (slot, expr) in &self.defaults {
            let column = &self.metadata.columns[*slot];
            match row.iter_mut().find(|a| a.column.0 == column.id) {
                Some(item) if matches!(item.value, AssignmentValue::Default) => {
                    item.value = AssignmentValue::Scalar(expr.clone());
                }
                None if insert => row.push(Assignment {
                    column: CatalogColumnId(column.id),
                    target_type: column.column_type.sql_type.clone(),
                    value: AssignmentValue::Scalar(expr.clone()),
                }),
                _ => continue,
            }
            calls.extend(expr.called_functions());
        }

        let mut assigned = BTreeSet::new();
        for assignment in row {
            let id = self.target(assignment.column.0, insert)?;
            if !assigned.insert(id) {
                return Err(super::duplicate_assignment(destination, id));
            }
            // UPDATE resolves DEFAULT on the named view. INSERT leaves an
            // unresolved default for the next layer, including identities.
            if !insert && matches!(assignment.value, AssignmentValue::Default) {
                assignment.value = AssignmentValue::Scalar(Expr::Null);
            }
            let column = destination
                .columns
                .iter()
                .find(|c| c.id == id)
                .ok_or(catalog::Error::InvalidCatalog)?;
            if column.generated && !matches!(assignment.value, AssignmentValue::Default) {
                return Err(sql_error::generated_column(&column.name, insert).into());
            }
            assignment.column = CatalogColumnId(id);
        }
        Ok(())
    }

    pub(super) fn project(
        mut self,
        resolver: catalog::Resolver<'_, '_>,
        destination: &Table,
        write: &mut BoundWrite,
    ) -> error::Result<()> {
        let mut calls = BTreeSet::new();
        if let BoundWrite::Insert(rows) = write {
            for row in rows {
                self.assignments(destination, row, true, &mut calls)?;
            }
        } else {
            let mut invalid = false;
            let mut replace = |var: query::Var, levels: usize| {
                let field = var
                    .catalog_id()
                    .and_then(|id| id.0.checked_sub(1))
                    .and_then(|slot| self.mapping.columns.get(slot as usize))
                    .filter(|_| levels == 0 && var.relation.0 == 0);
                let Some(field) = field else {
                    invalid = true;
                    return None;
                };
                calls.extend(field.expression.called_functions());
                Some(field.expression.clone())
            };
            let filter = match write {
                BoundWrite::Update {
                    assignments,
                    filter,
                } => {
                    for assignment in assignments {
                        if let AssignmentValue::Scalar(expr) = &mut assignment.value {
                            expr.substitute_columns(&mut replace);
                        }
                    }
                    filter
                }
                BoundWrite::Delete { filter } => filter,
                BoundWrite::Insert(_) => unreachable!(),
            };
            for predicate in filter.iter_mut() {
                predicate.substitute_columns(&mut replace);
            }
            if invalid {
                return Err(sql_error::unsupported());
            }
            // These predicates already use source IDs. They must not be
            // substituted again at this level or see the newly assigned row.
            for predicate in &self.mapping.filter {
                predicate.any_operand(|expr| {
                    calls.extend(expr.called_functions());
                    false
                });
            }
            let mut source_filter = std::mem::take(&mut self.mapping.filter);
            source_filter.append(filter);
            *filter = source_filter;
            if let BoundWrite::Update { assignments, .. } = write {
                self.assignments(destination, assignments, false, &mut calls)?;
            }
        }
        if let Some(access) = &self.access {
            super::check_write_columns(access, write)?;
        }
        for oid in calls {
            resolver.require_execute(oid)?;
        }
        Ok(())
    }
}
