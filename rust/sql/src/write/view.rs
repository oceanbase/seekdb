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
use rewrite::{ViewChecks, ViewFilter, ViewProjection, WriteViewError};

/// The SQL command can differ from the operation on a particular row.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ViewCommand { Ordinary, Joined, Merge, Conflict, Copy }

/// One layer of an automatic view write. The caller's permissions refer to
/// this view's attribute numbers. Only after binding and checking those
/// numbers can we replace them with columns of the immediate source.
#[derive(Clone)]
pub(crate) struct WriteView {
    command: ViewCommand,
    pub(crate) oid: catalog::Oid,
    pub metadata: Table,
    projection: ViewProjection,
    access: Option<catalog::ColumnAccess>,
}

fn locator_field(column: &catalog_types::Column) -> Expr {
    Expr::Column(query::ColumnRef::Column(query::Var {
        relation: query::RelationIndex(0),
        identity: query::ColumnIdentity::Catalog(CatalogColumnId(column.id)),
        column_type: column.column_type.clone(),
        width: column.width, generated: false,
    }))
}

/// Private fields of the target branch of a joined modification. A
/// physical target needs its locator. A view needs every attribute of
/// OLD, including those omitted by an outer automatically updatable view.
pub(crate) enum WriteInput {
    /// The joined source already returns the target primary key.
    Projected,
    Key { columns: Vec<catalog_types::Column>, inherited: bool },
    View(Table),
}

impl WriteInput {
    pub fn project(self, query: &mut query::Query<'_>) -> error::Result<()> {
        let target = query.relations.first_mut().ok_or_else(sql_error::invalid_row)?;
        match self {
            Self::Projected => {}
            Self::Key { columns, inherited } => {
                for (i, column) in columns.iter().enumerate() {
                    let key = query.projection.get_mut(i).ok_or_else(sql_error::invalid_row)?;
                    key.expression = Self::field(target, column, None)?;
                    key.sql_type = Some(column.column_type.sql_type.clone());
                }
                if inherited {
                    let mut column = columns.into_iter().next().ok_or_else(sql_error::invalid_row)?;
                    column.id = catalog::TABLE_OID_COLUMN;
                    column.column_type = binding::column_type(sql_types::Oid::OID.sql_type(), false)?;
                    let field = Self::field(target, &column, None)?;
                    query.projection.push(Self::entry(field));
                }
            }
            Self::View(table) => {
                for column in &table.columns {
                    let field = Self::field(target, column, Some(table.id))?;
                    query.projection.push(Self::entry(field));
                }
            }
        }
        Ok(())
    }

    fn entry(expression: Expr) -> query::TargetEntry<'static> {
        query::TargetEntry {
            sql_type: Some(expression.return_type().clone()), expression,
            source_name: Default::default(), original_name: None, display_name: Default::default(),
            from_star: false, explicit_alias: false, parameter_template: None,
        }
    }

    fn field(
        source: &mut query::RangeTableEntry<'_>,
        column: &catalog_types::Column,
        view: Option<catalog::Oid>,
    ) -> error::Result<Expr> {
        match source {
            query::RangeTableEntry::Table(_) if view.is_none() => Ok(locator_field(column)),
            query::RangeTableEntry::View { table, .. } if Some(table.id) == view => Ok(locator_field(column)),
            query::RangeTableEntry::View { query, .. } => {
                let [base] = &mut query.relations[..] else { return Err(sql_error::unsupported()) };
                let field = Self::field(base, column, view)?;
                query.projection.push(Self::entry(field));
                let mut output = column.clone();
                output.id = query.projection.len() as u64;
                Ok(locator_field(&output))
            }
            _ => Err(sql_error::unsupported()),
        }
    }
}

impl AsRef<ViewProjection> for WriteView {
    fn as_ref(&self) -> &ViewProjection { &self.projection }
}

impl WriteView {
    pub fn denied(name: &str, kind: &WriteKind, detail: &str, command: ViewCommand) -> error::Error {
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
        report.hint = Some(if command == ViewCommand::Merge {
            format!("To enable {action} the view using MERGE, provide an INSTEAD OF {event} trigger.")
        } else {
            format!("To enable {action} the view, provide an INSTEAD OF {event} trigger.")
        });
        report.into()
    }

    pub fn new(
        view: &catalog::ResolvedRelation<'_, '_>,
        kind: &WriteKind,
        command: ViewCommand,
        mapping: catalog::ViewMapping,
        access: Option<catalog::ColumnAccess>,
    ) -> error::Result<Self> {
        let metadata = binding::catalog::view_metadata(view)?;
        if metadata.columns.len() != mapping.columns.len() {
            return Err(catalog::Error::InvalidCatalog.into());
        }
        let defaults = if matches!(kind, WriteKind::Delete) {
            Vec::new()
        } else {
            view.view_defaults()?
                .into_iter()
                .zip(&metadata.columns)
                .filter_map(|(value, column)| value.map(|expr| Assignment {
                    column: CatalogColumnId(column.id),
                    target_type: column.column_type.sql_type.clone(),
                    value: AssignmentValue::Scalar(expr),
                }))
                .collect()
        };
        Ok(Self {
            command,
            oid: view.oid(),
            metadata,
            projection: ViewProjection {
                name: view.name().table.into(),
                check: view.view_check_option(),
                columns: mapping.columns,
                filter: mapping.filter,
                defaults,
            },
            access,
        })
    }

    pub fn retarget(&mut self, leaf: &catalog::Relation) -> error::Result<()> {
        self.projection.retarget(
            |id| Ok(leaf.leaf_ids(&[id])?[0]),
            sql_error::unsupported,
        )?;
        // The parent plan already checked the original permission numbers.
        self.access = None;
        Ok(())
    }

    /// Extend the private mutation schema only. Propagate the source
    /// locator through each layer without adding it to the stored view.
    pub fn add_locator(&mut self, mut column: catalog_types::Column) -> catalog_types::Column {
        let expression = locator_field(&column);
        self.projection.columns.push(catalog::ViewColumn {
            expression, target: Ok(column.id),
        });
        column.id = self.projection.columns.len() as u64;
        self.metadata.columns.push(column.clone());
        column
    }

    fn projection_error(
        &self, error: WriteViewError, destination: &Table, insert: bool,
    ) -> error::Error {
        match error {
            WriteViewError::InvalidColumn => catalog::Error::InvalidCatalog.into(),
            WriteViewError::UnsupportedReference => sql_error::unsupported(),
            WriteViewError::Duplicate(id) => super::duplicate_assignment(destination, id),
            WriteViewError::Generated(id) => {
                let Some(column) = destination.columns.iter().find(|c| c.id == id) else {
                    return catalog::Error::InvalidCatalog.into();
                };
                sql_error::generated_column(&column.name, insert).into()
            }
            WriteViewError::ReadOnly { slot, reason } => {
                let name = match std::str::from_utf8(&self.metadata.columns[slot].name) {
                    Ok(name) => name,
                    Err(error) => return error.into(),
                };
                let verb = match self.command {
                    ViewCommand::Merge => "merge into",
                    ViewCommand::Conflict | ViewCommand::Copy => "insert into",
                    ViewCommand::Ordinary if insert => "insert into",
                    ViewCommand::Ordinary | ViewCommand::Joined => "update",
                };
                let mut report = Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!(r#"cannot {verb} column "{name}" of view "{}""#, self.projection.name),
                );
                report.detail = Some(reason.into());
                report.into()
            }
        }
    }

    pub(super) fn project_and_authorize(
        &self, resolver: catalog::Resolver<'_, '_>, destination: &Table,
        write: &mut BoundWrite, checks: &mut ViewChecks, conflict: bool,
    ) -> error::Result<()> {
        let insert = matches!(write, BoundWrite::Insert(_));
        let mode = if conflict {
            ViewFilter::Conflict
        } else if insert || matches!(self.command, ViewCommand::Merge | ViewCommand::Joined) {
            ViewFilter::Preselected
        } else {
            ViewFilter::Apply {
                barrier: resolver.security_barrier(self.oid)?,
                inexpensive: optimizer::query_optimizer::inexpensive_filter,
            }
        };
        let calls = self.projection.project(write, checks, mode, |id| {
            destination.columns.iter().find(|c| c.id == id).map(|c| c.generated)
        }).map_err(|err| self.projection_error(err, destination, insert))?;
        if let Some(access) = &self.access {
            super::check_write_columns(access, write, destination)?;
        }
        for oid in calls {
            resolver.require_execute(oid)?;
        }
        Ok(())
    }
}

pub(crate) struct ViewCheck {
    pub name: String,
    pub(crate) conditions: Vec<std::sync::Arc<physical_expr::PhysicalExpr>>,
}

impl ViewCheck {
    pub fn accepts(
        &self,
        row: &[values::ScalarValue],
        eval: physical_expr::EvalContext<'_>,
    ) -> error::Result<bool> {
        let evaluation = physical_expr::ColumnEvaluation::values(row, &[], eval);
        for condition in &self.conditions {
            // Unlike a table CHECK, membership in a view requires TRUE.
            let result = evaluation.value(condition)?;
            if result.truth().map_err(physical_expr::Error::from)? != values::Truth::True {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn compile(
        pending: Vec<(String, Vec<Expr>)>,
        columns: &[super::WriteColumn],
        virtuals: &query::VirtualColumns,
        resolver: catalog::Resolver<'_, '_>,
    ) -> error::Result<Vec<ViewCheck>> {
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let slots: Vec<_> = columns.iter().map(|c| c.id).collect();
        // PostgreSQL reports the innermost failing view first.
        pending
            .into_iter()
            .rev()
            .map(|(name, expressions)| {
                let conditions = expressions
                    .into_iter()
                    .map(|mut expr| {
                        virtuals.expand_row(&mut expr);
                        for oid in expr.called_functions() {
                            resolver.require_execute(oid)?;
                        }
                        Ok(plan_builder::build_session_expression(&expr, &slots)?)
                    })
                    .collect::<error::Result<_>>()?;
                Ok(ViewCheck { name, conditions })
            })
            .collect()
    }
}
