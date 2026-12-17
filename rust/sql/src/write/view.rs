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

use catalog_types::Table;
use query::{Assignment, AssignmentValue, CatalogColumnId, Expr};
use sql_error::{Diagnostic, SqlState};

/// One automatic INSERT rewrite. Column numbers belong to this view until
/// this layer has applied its own defaults and checked writable targets.
pub(crate) struct InsertView {
    name: String,
    source: String,
    pub metadata: Table,
    defaults: Vec<(usize, Expr)>,
    targets: Vec<Option<u64>>,
}

impl InsertView {
    pub fn new(
        name: &str,
        source: &str,
        metadata: Table,
        defaults: Vec<Option<Expr>>,
        targets: Vec<Option<u64>>,
    ) -> error::Result<Self> {
        if metadata.columns.len() != targets.len() || defaults.len() != targets.len() {
            return Err(catalog::Error::InvalidCatalog.into());
        }
        if targets.iter().all(Option::is_none) {
            let mut report = Diagnostic::error(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!(r#"cannot insert into view "{name}""#),
            );
            report.detail = Some(
                "Views that have no updatable columns are not automatically updatable.".into(),
            );
            report.hint = Some("To enable inserting into the view, provide an INSTEAD OF INSERT trigger or an unconditional ON INSERT DO INSTEAD rule.".into());
            return Err(report.into());
        }
        let defaults = defaults
            .into_iter()
            .enumerate()
            .filter_map(|(slot, value)| value.map(|v| (slot, v)))
            .collect();
        Ok(Self {
            name: name.into(),
            source: source.into(),
            metadata,
            defaults,
            targets,
        })
    }

    pub(super) fn project(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        destination: &Table,
        rows: &mut [Vec<Assignment>],
    ) -> error::Result<()> {
        for row in rows {
            for (slot, expr) in &self.defaults {
                let column = &self.metadata.columns[*slot];
                let item = row.iter_mut().find(|a| a.column.0 == column.id);
                if item
                    .as_ref()
                    .is_some_and(|a| !matches!(a.value, AssignmentValue::Default))
                {
                    continue;
                }
                for oid in expr.called_functions() {
                    resolver.require_execute(oid)?;
                }
                let value = AssignmentValue::Scalar(expr.clone());
                if let Some(assignment) = item {
                    assignment.value = value;
                } else {
                    row.push(Assignment {
                        column: CatalogColumnId(column.id),
                        target_type: column.column_type.sql_type.clone(),
                        value,
                    });
                }
            }

            let mut assigned = std::collections::BTreeSet::new();
            for assignment in row {
                let slot = assignment
                    .column
                    .0
                    .checked_sub(1)
                    .ok_or(catalog::Error::InvalidCatalog)? as usize;
                let Some(id) = *self
                    .targets
                    .get(slot)
                    .ok_or(catalog::Error::InvalidCatalog)?
                else {
                    let name = std::str::from_utf8(&self.metadata.columns[slot].name)?;
                    let mut report = Diagnostic::error(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!(
                            r#"cannot insert into column "{name}" of view "{}""#,
                            self.name
                        ),
                    );
                    report.detail = Some("View columns that are not columns of their base relation are not updatable.".into());
                    return Err(report.into());
                };
                if !assigned.insert(id) {
                    return Err(super::duplicate_assignment(destination, id));
                }
                let column = destination
                    .columns
                    .iter()
                    .find(|c| c.id == id)
                    .ok_or(catalog::Error::InvalidCatalog)?;
                if column.generated && !matches!(assignment.value, AssignmentValue::Default) {
                    return Err(sql_error::generated_column(
                        self.source.as_bytes(),
                        &column.name,
                    ));
                }
                assignment.column = CatalogColumnId(id);
            }
        }
        Ok(())
    }
}
