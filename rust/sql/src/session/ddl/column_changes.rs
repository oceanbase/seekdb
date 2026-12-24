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

use crate::ColumnChange;
use ddl::Alteration;

use super::{Ddl, Session};

impl Session {
    pub(super) fn plan_alter_commands(
        &self,
        ddl: &Ddl<'_>,
        access: &crate::rows::Access<'_>,
        relation: &catalog::ResolvedRelation<'_, '_>,
        expected: catalog::RelationVersion,
        actions: ::ddl::command::alter::AlterTable<'_>,
        notices: &mut super::Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
    ) -> error::Result<()> {
        use ::ddl::command::alter::AlterTableCmd as Cmd;
        let owner = relation.name();
        let resolver = access.resolver()?;
        let attempt = super::super::AttemptSettings::from(settings.take());
        let functions = super::super::functions::Calls::new(self, access).with_settings(&attempt);
        let outcome = functions.evaluate(|eval| {
            let mut dropped_checks = std::collections::BTreeMap::new();
            let mut added = std::collections::BTreeMap::<&[u8], std::collections::BTreeSet<catalog::Oid>>::new();
            let mut drops = std::collections::BTreeMap::<&[u8],std::collections::BTreeSet<catalog::Oid>>::new();
            ddl.alter_table(owner, expected, actions.mode(), |locked, plan| {
                let root = locked.target.oid() == expected.oid;
                let relname = owner.table;
                let context = self.compile_settings().binding(owner.schema.as_bytes(), false);
                let mut edits = ColumnEdits::default();
                let mut local_notices = super::Notices::default();
                for command in &actions.commands {
                    match *command {
                        Cmd::TriggerMode(_) | Cmd::SetSchema(_) | Cmd::OfType(_) | Cmd::Attribute(_) | Cmd::Rename { .. } | Cmd::RenameConstraint { .. } | Cmd::Exclude(_) | Cmd::Cluster(_) | Cmd::Owner(_) | Cmd::Partition { .. } | Cmd::Inheritance { .. } => {
                            return Err(sql_error::unsupported());
                        }
                        // Rows never have implicit OIDs. This command still requires
                        // a real relation with the definition lock held.
                        Cmd::SetPersistence(unlogged) => {
                            if root { plan.set_persistence(locked, unlogged)?; }
                        }
                        Cmd::Options(reset, nodes) => {
                            if root {
                                plan.alter_options(&::ddl::command::bind_alter_options(nodes, reset, false)?);
                            }
                        }
                        Cmd::UsingIndex { index, name, primary, offset } => {
                            if root {
                                locked.use_index(plan, index, name, primary).map_err(|error| {
                                    if let Some(problem @ catalog::Error::IndexNonDefaultOrder(..)) = error.downcast_ref() {
                                        let mut report = sql_error::Diagnostic::error(
                                            sql_error::SqlState::WRONG_OBJECT_TYPE, problem.to_string(),
                                        ).at_offset(offset);
                                        report.diagnostic.detail = Some("Cannot create a primary key or unique constraint using such an index.".into());
                                        return report.into();
                                    }
                                    if let Some(problem @ catalog::Error::IndexAlreadyOwned(_)) = error.downcast_ref() {
                                        return sql_error::Diagnostic::error(
                                            sql_error::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, problem.to_string(),
                                        ).at_offset(offset).into();
                                    }
                                    error
                                })?;
                                if let Some(new) = name.filter(|&n| n != index) {
                                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, format!(
                                        r#"ALTER TABLE / ADD CONSTRAINT USING INDEX will rename index "{index}" to "{new}""#,
                                    )));
                                }
                            }
                        }
                        Cmd::AddIndex(ref index) => {
                            if root {
                                plan.add_index(index.clone(), actions.only);
                            }
                        }
                        Cmd::AddForeignKey(ref key) => {
                            if root {
                                let spec = super::foreign_key::bind(resolver, key)?;
                                if actions.only && relation.is_partitioned_table() {
                                    return Err(sql_error::Diagnostic::error(sql_error::SqlState::WRONG_OBJECT_TYPE,
                                        format!(r#"cannot use ONLY for foreign key on partitioned table "{relname}" referencing relation "{}""#, spec.referenced.table)
                                    ).into());
                                }
                                plan.add_foreign_key(spec);
                            }
                        }
                        Cmd::NotNullInheritance(name, local) => {
                            plan.set_not_null_inheritance(locked, name, local)?;
                        }
                        Cmd::LocalNotNull(column, enabled) => {
                            if root {
                                plan.local_not_null(locked, column, enabled)?;
                            }
                        }
                        Cmd::AddNotNull(column, node) => {
                            if root || !node.not_null_no_inherit() {
                                let spec = ::ddl::command::definition::not_null(column, node)?;
                                plan.add_not_null(locked, spec)?;
                            }
                        }
                        Cmd::AddCheck(check) => {
                            if actions.only && locked.has_descendants && !check.no_inherit {
                                return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TABLE_DEFINITION,
                                    "constraint must be added to child tables too").into());
                            }
                            if root || (locked.target.ordinary() && !check.no_inherit) {
                                edits.checks.push(check);
                            }
                        }
                        // Apply these after binding all ADD expressions.
                        Cmd::Properties(..) if actions.only && relation.is_partitioned_table() => {
                            let mut report = sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TABLE_DEFINITION,
                                "constraint must be altered in child tables too");
                            report.hint = Some("Do not specify the ONLY keyword.".into());
                            return Err(report.into());
                        }
                        Cmd::Properties(..) | Cmd::Validate(_) => {}
                        Cmd::DropConstraint {name, behavior, if_exists} => {
                            let removed = dropped_checks.entry(name).or_default();
                            let result = plan.drop_constraint(locked, name, behavior, if_exists, actions.only, removed)
                                .map_err(|error| {
                                    if matches!(error.downcast_ref::<catalog::Error>(), Some(catalog::Error::ConstraintNotFound)) {
                                        sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_OBJECT,
                                            format!(r#"constraint "{}" of relation "{relname}" does not exist"#, String::from_utf8_lossy(name))
                                        ).into()
                                    } else {
                                        error
                                    }
                                })?;
                            if root && !result {
                                notices.push((
                                    sql_error::SqlState::SUCCESSFUL_COMPLETION,
                                    format!("constraint \"{}\" of relation \"{relname}\" does not exist, skipping", String::from_utf8_lossy(name)),
                                ));
                            }
                        }
                        Cmd::Column(ColumnChange::Primary { column, name })
                            if relation.is_partitioned_table() || locked.target.is_partition() => {
                            if root {
                                let index = ::ddl::command::definition::primary(
                                    owner.table.as_bytes(), vec![column.to_vec()], Vec::new(), name.map(str::as_bytes),
                                );
                                plan.add_index(index, actions.only);
                            }
                        }
                        Cmd::Column(action) => {
                            if let (true, ColumnChange::Identity { change, .. }) = (root, action) {
                                let only_parent = actions.only && relation.is_partitioned_table() && locked.has_descendants;
                                if locked.target.is_partition() || only_parent {
                                    let operation = match change {
                                        parser::IdentityChange::Add(_) => "add identity to a column",
                                        parser::IdentityChange::Set(_) => "change identity column",
                                        parser::IdentityChange::Drop { .. } => "drop identity from a column",
                                    };
                                    let target = if only_parent { "only the partitioned table" } else { "a partition" };
                                    let mut report = sql_error::Diagnostic::error(
                                        sql_error::SqlState::INVALID_TABLE_DEFINITION,
                                        format!("cannot {operation} of {target}"),
                                    );
                                    if only_parent {
                                        report.hint = Some("Do not specify the ONLY keyword.".into());
                                    }
                                    return Err(report.into());
                                }
                            }
                            if root && locked.target.is_partition() {
                                use sql_error::{Diagnostic, SqlState};
                                match action {
                                    ColumnChange::Add { .. } => return Err(catalog::Error::PartitionMembership(
                                        "cannot add column to a partition".into()).into()),
                                    ColumnChange::Drop { name, .. } => return Err(catalog::Error::InheritedColumn(
                                        std::str::from_utf8(name)?.into()).into()),
                                    ColumnChange::Type { name, column, .. } => return Err(Diagnostic::error(
                                        SqlState::INVALID_TABLE_DEFINITION,
                                        format!(r#"cannot alter inherited column "{}""#, std::str::from_utf8(name)?),
                                    ).at_offset(column.span().start).into()),
                                    ColumnChange::NotNull(name, false) if locked.inherited_requirement(name)? => {
                                        if plan.column(name).is_some_and(|c| c.identity.is_some()) {
                                            return Err(identity_error(relname, name, false));
                                        }
                                        return Err(Diagnostic::error(SqlState::INVALID_TABLE_DEFINITION,
                                            format!(r#"column "{}" is marked NOT NULL in parent table"#,
                                                std::str::from_utf8(name)?)).into());
                                    }
                                    _ => {}
                                }
                            }
                            match action {
                                ColumnChange::Generation { name, expression, .. } => {
                                    if actions.only && !root { continue; }
                                    if root && expression.is_none() {
                                        if actions.only && locked.has_descendants {
                                            return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TABLE_DEFINITION,
                                                "ALTER TABLE / DROP EXPRESSION must be applied to child tables too").into());
                                        }
                                        if let Err(error) = locked.check_generation_parents(std::str::from_utf8(name)?) {
                                            if matches!(error.downcast_ref(), Some(catalog::Error::InheritedColumn(_))) {
                                                return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TABLE_DEFINITION,
                                                    "cannot drop generation expression from inherited column").into());
                                            }
                                            return Err(error);
                                        }
                                    }
                                }
                                ColumnChange::NotNull(column, false) if root && locked.target.ordinary() => {
                                    locked.check_drop_requirement(column)?;
                                }
                                ColumnChange::NotNull(column, false) if !root && locked.target.ordinary() => {
                                    if !locked.drop_inherited_not_null(column)? { continue; }
                                }
                                ColumnChange::Storage { only: true, .. } | ColumnChange::Compression { only: true, .. } if !root => continue,
                                ColumnChange::Add { name, definition, .. } if root || locked.target.ordinary() => {
                                    if actions.only && locked.has_descendants {
                                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TABLE_DEFINITION,
                                            "column must be added to child tables too").into());
                                    }
                                    let parents = added.entry(name).or_default();
                                    let incoming = if root { 0 } else { locked.adding_parents(parents)? };
                                    if !root && incoming == 0 { continue; }
                                    let prior = plan.column(name);
                                    if !root {
                                        if let Some(column) = prior {
                                            let col = definition.as_column_definition().ok_or_else(sql_error::unsupported)?;
                                            check_merge(resolver, column, col.data_type, col.attributes)?;
                                        }
                                        // The lock walk visits a diamond child once. Its first
                                        // incoming edge creates a missing column, the rest merge.
                                        for _ in usize::from(prior.is_none())..incoming {
                                            notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION,
                                                format!(r#"merging definition of column "{}" for child "{}""#,
                                                    std::str::from_utf8(name)?, locked.target.name())));
                                        }
                                        if prior.is_some() {
                                            // Merging a column still propagates a new NOT NULL
                                            // requirement through each branch of a diamond.
                                            let col = definition.as_column_definition().ok_or_else(sql_error::unsupported)?;
                                            if col.attributes.iter().any(|a| a.kind() == parser::NodeKind::NotNull && !a.not_null_no_inherit()) {
                                                plan.set_not_null(locked, name)?;
                                            }
                                            continue;
                                        }
                                    }
                                    if prior.is_none() { parents.insert(locked.target.oid()); }
                                }
                                ColumnChange::Drop { name, .. } => {
                                    if actions.only {
                                        if !root { continue; }
                                        if relation.is_partitioned_table() && locked.has_descendants {
                                            let mut report = sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TABLE_DEFINITION,
                                                "cannot drop column from only the partitioned table when partitions exist");
                                            report.hint = Some("Do not specify the ONLY keyword.".into());
                                            return Err(report.into());
                                        }
                                        plan.retain_child_column(name);
                                    }
                                    locked.target.check_partition_key(name, true)?;
                                    let dropped = drops.entry(name).or_default();
                                    if !locked.follows_drop(name,dropped)? {continue;}
                                    dropped.insert(locked.target.oid());
                                }
                                ColumnChange::Primary { .. } | ColumnChange::Identity { .. }
                                    if locked.target.inherited() && locked.target.ordinary() => continue,
                                ColumnChange::Type { name, column, using, .. } => {
                                    if catalog::is_system_column(name) {
                                        return Err(sql_error::Diagnostic::error(
                                            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                                            format!(r#"cannot alter system column "{}""#, String::from_utf8_lossy(name)),
                                        ).at_offset(column.span().start).into());
                                    }
                                    let value = using.unwrap_or(column);
                                    let explicit = using.is_some();
                                    locked.check_type_change(name, plan).map_err(|error| {
                                        if let Some(problem @ catalog::Error::PartitionKeyChange { .. }) = error.downcast_ref() {
                                            return sql_error::Diagnostic::error(
                                                sql_error::SqlState::INVALID_TABLE_DEFINITION, problem.to_string(),
                                            ).at_offset(value.span().start).into();
                                        }
                                        error
                                    })?;
                                    if root && explicit && locked.has_descendants {
                                        let owner = locked.target.name().as_bytes();
                                        let original = locked.target.schema();
                                        let shadows = original.columns.iter().any(|c| {
                                            c.lifetime.contains(original.generation) && c.definition.name == owner
                                        });
                                        if !shadows && value.references_unqualified_column(&|name| name == owner) {
                                            let mut report = sql_error::Diagnostic::error(
                                                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                                                "cannot convert whole-row table reference",
                                            );
                                            report.detail = Some("USING expression contains a whole-row table reference.".into());
                                            return Err(report.into());
                                        }
                                    }
                                }
                                _ => {}
                            }
                            apply_column(locked, plan, resolver, context, eval, action, &mut edits, relname, if root { notices } else { &mut local_notices }, |column| {
                                self.serial_column(ddl, relation.name(), locked.target.unlogged(), column, Some(eval))
                            })?;
                        }
                    }
                }
                if !edits.conversions.is_empty() {
                    self.prepare_conversions(relation.name(), resolver, locked.target, plan, edits.conversions, eval)?;
                }
                // Partition checks are projected from the parent by DDL.
                if root {
                    for key in &edits.foreign_keys {
                        plan.add_foreign_key(super::foreign_key::bind(resolver, key)?);
                    }
                }
                let local = root || locked.target.ordinary();
                let mut expressions = self.table_expressions(owner, resolver, edits.generated,
                    if local { edits.checks } else { Vec::new() })?;
                // The ALTER rewrite binds row definitions separately from the client
                // statement. Only the USING expression retains client offsets.
                let definition_error = |error: error::Error| match error.downcast::<sql_error::LocatedDiagnostic>() {
                    Ok(located) => located.diagnostic.into(),
                    Err(error) => error,
                };
                expressions.checks = expressions.checks.into_iter().map(|change| match change {
                    ddl::CheckChange::Add { name, state, no_inherit, bind } => ddl::CheckChange::Add {
                        name, state, no_inherit,
                        bind: Box::new(move |table| bind(table).map_err(definition_error)),
                    },
                    other => other,
                }).collect();
                expressions.generated = expressions.generated.into_iter().map(|item| {
                    ddl::GeneratedColumn {
                        name: item.name,
                        bind: Box::new(move |table, slot| (item.bind)(table, slot).map_err(definition_error)),
                    }
                }).collect();
                // Index expressions are rebound against the new layout before
                // generation definitions are published. Keep their Vars consistent
                // with queries bound against the final table.
                let generated: Vec<_> = expressions.generated.iter().map(|item| item.name).collect();
                plan.bind_expressions(expressions, move |table, sql, usage| {
                    let name = catalog::TableName { schema: &table.schema_name, table: &table.name };
                    let syntax = crate::statement::parse_stored_expression(sql, self.compile_settings())?;
                    let mut metadata = table.metadata();
                    for column in &mut metadata.columns {
                        column.generated |= generated.contains(&column.name.as_slice());
                    }
                    self.bind_row_expression(name, resolver, metadata, syntax.root(), usage).map_err(definition_error)
                });
                if local {
                    for command in &actions.commands {
                        match *command {
                            Cmd::Validate(name) => plan.validate_constraint(locked, name)?,
                            Cmd::Properties(name, timing, enforced) => plan.alter_constraint(
                                locked, name, timing.map(super::foreign_key::timing), enforced, actions.only,
                            )?,
                            _ => {}
                        }
                    }
                }
                Ok(())
            })
        })?;
        super::report_dropped(outcome.cascaded, notices);
        super::merged_constraints(notices, outcome.merged);
        *settings = attempt.take();
        Ok(())
    }

    fn prepare_conversions<'eval>(
        &self,
        name: catalog::TableName<'_>,
        resolver: catalog::Resolver<'_, '_>,
        source_layout: catalog::ColumnTarget<'_>,
        plan: &mut Alteration<'eval>,
        conversions: Vec<(u64, &parser::Node, bool)>,
        eval: scalar::EvalContext<'eval>,
    ) -> error::Result<()> {
        let source = source_layout.binding_metadata(name.schema)?;
        let virtuals = source_layout.virtual_columns(resolver)?;
        let original = source_layout.schema();
        let ids: Vec<_> = original
            .columns
            .iter()
            .filter(|c| c.lifetime.contains(original.generation))
            .map(|c| c.definition.storage.id)
            .collect();
        for (id, node, explicit) in conversions {
            plan.bind_conversion(
                original,
                id,
                |target, ty| convert_generation(resolver, source_layout.oid(), target, ty),
                |target, ty| self.bind_row_expression(
                    name, resolver, source.clone(), node, ddl::ExpressionUse::Assignment(ty.clone()),
                ).map_err(|error| {
                    if error.downcast_ref::<sql_error::Diagnostic>()
                        .is_some_and(|d| d.state == sql_error::SqlState::DATATYPE_MISMATCH)
                    {
                        cast_error(&target.name, ty.clone(), if explicit { CastSource::Using } else { CastSource::Column })
                    } else {
                        error
                    }
                }),
                |old, ty| convert_default(resolver, old, ty),
                |mut expr, target| {
                    virtuals.expand_row(&mut expr);
                    let program = crate::column_defaults::compile_assignment(&expr, &ids, target)?;
                    Ok(crate::row_transform(program, eval))
                },
            )?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct ColumnEdits<'a> {
    foreign_keys: Vec<::ddl::command::definition::ForeignKey<'a>>,
    conversions: Vec<(u64, &'a parser::Node, bool)>,
    checks: Vec<parser::CheckConstraintSyntax<'a>>,
    generated: Vec<(&'a [u8], &'a parser::Node)>,
}

fn apply_column<'a, 'eval>(
    locked: &ddl::LockedTable<'_>,
    plan: &mut Alteration<'eval>,
    resolver: catalog::Resolver<'_, '_>,
    context: binding::BindingContext<'_>,
    eval: scalar::EvalContext<'eval>,
    change: ColumnChange<'a>,
    edits: &mut ColumnEdits<'a>,
    relname: &str,
    notices: &mut super::Notices,
    serial: impl FnOnce(
        &mut catalog_types::column_history::ColumnDefinition,
    ) -> error::Result<(catalog::Oid, Option<row_store::RowTransform<'eval>>)>,
) -> error::Result<()> {
    // Honor IF NOT EXISTS and name lookup before checking a proposed type.
    // Containment cycles must be diagnosed before storage or cast selection.
    let check_type = |node: &parser::Node| -> error::Result<()> {
        if let Some(oid) = ::ddl::command::declared_type_oid(resolver, node)? {
            if sql_types::postgres::Oid::as_builtin(oid).is_none() {
                locked.check_attribute_type(oid)?;
            }
        }
        Ok(())
    };
    if let ColumnChange::Primary { name, column } = change {
        plan.primary_key(relname, column, name)?;
        return Ok(());
    }
    match &change {
        ColumnChange::NotNull(name, true) => return plan.set_not_null(locked, name),
        ColumnChange::Identity { name, change: parser::IdentityChange::Add(_) } => {
            locked.check_identity_requirement(name)?;
        }
        _ => {}
    }
    if let ColumnChange::Type { name: column_name, column, data_type, collation, using } = change {
        let old = plan.column(column_name).ok_or_else(|| catalog::Error::UnknownAttribute(
            String::from_utf8_lossy(column_name).into_owned(), relname.into(),
        ))?;
        if using.is_some() && old.generated {
            let mut report = sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_COLUMN_DEFINITION,
                "cannot specify USING when altering type of generated column",
            );
            report.detail = Some(format!(
                r#"Column "{}" is a generated column."#,
                String::from_utf8_lossy(column_name)
            ));
            return Err(report.at_offset(column.span().start).into());
        }
        if plan.changes_type(old.storage.id) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                "cannot alter type of a column twice",
            )
            .into());
        }
        check_type(data_type)?;
        let next = bind_type(resolver, old, data_type, collation)?;
        let id = old.storage.id;
        edits.conversions.push((id, using.unwrap_or(column), using.is_some()));
        return plan.alter_type(id, next, using.is_some());
    }
    let column_name = match &change {
        ColumnChange::Add { name, .. }
        | ColumnChange::Drop { name, .. }
        | ColumnChange::Primary { column: name, .. }
        | ColumnChange::NotNull(name, _)
        | ColumnChange::Identity { name, .. }
        | ColumnChange::Storage { name, .. }
        | ColumnChange::Compression { name, .. }
        | ColumnChange::Generation { name, .. }
        | ColumnChange::Type { name, .. }
        | ColumnChange::Rename(name, _)
        | ColumnChange::Default(name, _) => *name,
    };
    if let ColumnChange::Add { name, .. } = &change {
        ::ddl::command::check_column_name(name)?;
    }
    let found = plan.column(column_name);
    if let ColumnChange::Add {
        definition,
        if_not_exists,
        ..
    } = change
    {
        if found.is_some() {
            if if_not_exists {
                notices.push((
                    sql_error::SqlState::DUPLICATE_COLUMN,
                    format!(
                        "column \"{}\" of relation \"{relname}\" already exists, skipping",
                        String::from_utf8_lossy(column_name)
                    ),
                ));
                return Ok(());
            }
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::DUPLICATE_COLUMN,
                format!(r#"column "{}" of relation "{relname}" already exists"#, String::from_utf8_lossy(column_name)),
            ).into());
        }
        let target = definition
            .as_column_definition()
            .ok_or_else(sql_error::unsupported)?;
        check_type(target.data_type)?;
        let mut fields = ::ddl::command::definition::TableElements::bind(
            relname.as_bytes(), std::slice::from_ref(definition),
        )?;
        let column = fields.columns.last_mut().ok_or_else(sql_error::unsupported)?;
        let mut per_row = crate::column_defaults::resolve_column(
            resolver, context, target, column, Some(eval),
        )?;
        fields.validate_index_types()?;
        let mut column = fields.columns.pop().ok_or_else(sql_error::unsupported)?;
        let sequence = if fields.serials.is_empty() {
            None
        } else {
            let (sequence, program) = serial(&mut column)?;
            per_row = program;
            Some(sequence)
        };
        edits.foreign_keys.extend(fields.foreign_keys);
        edits.generated.extend(fields.generated);
        edits.checks.extend(fields.checks);
        if column.identity.is_some() && locked.target.ordinary() && locked.has_descendants && !locked.target.inherited() {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_TABLE_DEFINITION,
                "cannot recursively add identity column to table that has child tables",
            ).into());
        }
        plan.add_column(ddl::ColumnAddition {
            column, sequence, per_row,
            not_null: fields.not_null,
            indexes: fields.indexes,
            primary_name: fields.primary_name,
        })?;
        return Ok(());
    }
    if matches!(change, ColumnChange::Drop { .. }) && catalog::is_system_column(column_name) {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            format!(r#"cannot drop system column "{}""#, String::from_utf8_lossy(column_name)),
        ).into());
    }
    if found.is_none()
        && matches!(
            change,
            ColumnChange::Drop {
                if_exists: true,
                ..
            }
        )
    {
        notices.push((
            sql_error::SqlState::SUCCESSFUL_COMPLETION,
            format!(
                "column \"{}\" of relation \"{relname}\" does not exist, skipping",
                String::from_utf8_lossy(column_name)
            ),
        ));
        return Ok(());
    }
    let column = found.ok_or_else(|| catalog::Error::UnknownAttribute(
        String::from_utf8_lossy(column_name).into_owned(), relname.into(),
    ))?;
    let id = column.storage.id;
    if let ColumnChange::Drop { behavior, .. } = change {
        plan.drop_column(id, behavior)?;
        return Ok(());
    }
    use ddl::AttributeChange;
    let attribute = match change {
        ColumnChange::Identity { name, change } => {
            let Some(change) = bind_identity(column, name, change, relname, notices)? else {
                return Ok(());
            };
            change
        }
        ColumnChange::Rename(..) => return Err(sql_error::syntax()),
        ColumnChange::Compression { method, .. } =>
            AttributeChange::Compression(::ddl::command::column_compression(column, method)?),
        ColumnChange::Storage { strategy, .. } =>
            AttributeChange::Storage(::ddl::command::column_storage(column, strategy)?),
        ColumnChange::NotNull(_, enabled) => {
            if !enabled && column.identity.is_some() {
                return Err(identity_error(relname, column_name, false));
            }
            if !enabled && column.key_position != 0 {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_TABLE_DEFINITION,
                    format!(r#"column "{}" is in a primary key"#, String::from_utf8_lossy(column_name)),
                ).into());
            }
            AttributeChange::NotNull(enabled)
        }
        ColumnChange::Generation {
            name,
            expression,
            if_exists,
        } => {
            if let Some(slot) = edits.generated.iter().position(|(key, _)| *key == name) {
                if let Some(value) = expression {
                    edits.generated[slot].1 = value;
                } else {
                    edits.generated.remove(slot);
                }
                return Ok(());
            }
            if !column.generated {
                let message = format!(
                    r#"column "{}" of relation "{relname}" is not a generated column"#,
                    String::from_utf8_lossy(name)
                );
                if if_exists {
                    notices.push((
                        sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        format!("{message}, skipping"),
                    ));
                    return Ok(());
                }
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    message,
                )
                .into());
            }
            if expression.is_none() && column.storage.virtual_only {
                let mut error = sql_error::Diagnostic::error(
                    sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    "ALTER TABLE / DROP EXPRESSION is not supported for virtual generated columns",
                );
                error.detail = Some(format!(
                    r#"Column "{}" of relation "{relname}" is a virtual generated column."#,
                    String::from_utf8_lossy(name)
                ));
                return Err(error.into());
            }
            if let Some(expression) = expression {
                edits.generated.push((name, expression));
            }
            AttributeChange::Generation { replace: expression.is_some() }
        }
        ColumnChange::Default(_, value) => {
            AttributeChange::Default(bind_default(column, resolver, context, relname, value)?)
        }
        ColumnChange::Drop { .. } | ColumnChange::Primary { .. }
        | ColumnChange::Type { .. } | ColumnChange::Add { .. } => unreachable!(),
    };
    plan.alter_attribute(id, attribute)
}

fn identity_error(relname: &str, column_name: &[u8], dropping: bool) -> error::Error {
    let mut report = sql_error::Diagnostic::error(
        sql_error::SqlState::SYNTAX_ERROR,
        format!(
            r#"column "{}" of relation "{relname}" is an identity column"#,
            String::from_utf8_lossy(column_name)
        ),
    );
    if dropping {
        report.hint = Some("Use ALTER TABLE ... ALTER COLUMN ... DROP IDENTITY instead.".into());
    }
    report.into()
}

pub(super) fn bind_default(
    column: &catalog_types::column_history::ColumnDefinition,
    resolver: catalog::Resolver<'_, '_>,
    context: binding::BindingContext<'_>,
    relname: &str,
    value: Option<&parser::Node>,
) -> error::Result<Option<Vec<u8>>> {
    let column_name = &column.name;
    if column.identity.is_some() {
        return Err(identity_error(relname, column_name, value.is_none()));
    }
    if column.generated {
        let mut report = sql_error::Diagnostic::error(
            sql_error::SqlState::SYNTAX_ERROR,
            format!(
                r#"column "{}" of relation "{relname}" is a generated column"#,
                String::from_utf8_lossy(column_name)
            ),
        );
        let action = if value.is_some() { "SET" } else { "DROP" };
        if !column.storage.virtual_only || value.is_some() {
            report.hint = Some(format!(
                "Use ALTER TABLE ... ALTER COLUMN ... {action} EXPRESSION instead."
            ));
        }
        return Err(report.into());
    }
    crate::column_defaults::current(resolver, context, column, value)
}

fn bind_identity(
    column: &catalog_types::column_history::ColumnDefinition,
    name: &[u8],
    change: parser::IdentityChange<'_>,
    table: &str,
    notices: &mut super::Notices,
) -> error::Result<Option<ddl::AttributeChange>> {
    use parser::IdentityChange;
    let describe = |reason: &str| {
        format!(
            r#"column "{}" of relation "{table}" {reason}"#,
            String::from_utf8_lossy(name)
        )
    };
    let invalid = |reason: &str| {
        sql_error::Diagnostic::error(
            sql_error::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            describe(reason),
        )
    };
    let mut definition = column.identity.as_deref().copied();
    let mut sequence = None;
    match change {
        IdentityChange::Add(node) => {
            if definition.is_some() {
                return Err(invalid("is already an identity column").into());
            }
            let identity = ::ddl::command::columns::bind_identity(node, column.data_type)
                .map_err(::ddl::command::column_error)?;
            if column.nullable {
                return Err(
                    invalid("must be declared NOT NULL before identity can be added").into(),
                );
            }
            if column.storage.has_current_default || column.generated {
                return Err(invalid("already has a default value").into());
            }
            definition = Some(identity);
        }
        IdentityChange::Drop { if_exists: true } if definition.is_none() => {
            notices.push((
                sql_error::SqlState::SUCCESSFUL_COMPLETION,
                describe("is not an identity column, skipping"),
            ));
            return Ok(None);
        }
        _ if definition.is_none() => return Err(invalid("is not an identity column").into()),
        IdentityChange::Drop { .. } => definition = None,
        IdentityChange::Set(node) => {
            use ::ddl::command::columns::ColumnError;
            let identity = definition.as_mut().ok_or(catalog::Error::InvalidCatalog)?;
            let mut mode = node.identity_settings().filter(|(kind, _)| *kind == parser::NodeKind::IdentityMode);
            if let Some((_, always)) = mode.next() {
                if mode.next().is_some() {
                    return Err(::ddl::command::column_error(ColumnError::ConflictingAttributes));
                }
                identity.always = always != 0;
            }
            let mut settings = node.identity_settings()
                .filter(|(kind, _)| *kind != parser::NodeKind::IdentityMode).peekable();
            if settings.peek().is_some() {
                let delta = ::ddl::command::columns::sequence_changes(settings).map_err(::ddl::command::column_error)?;
                if identity.sequence == catalog::Oid::INVALID {
                    // A sequence created by an earlier subcommand has no counter yet.
                    let kind = column.data_type;
                    identity.options = delta.apply(kind, Some((kind, identity.options)))
                        .map_err(|e| ::ddl::command::column_error(ColumnError::IdentityOptions(e)))?;
                } else {
                    sequence = Some(delta);
                }
            }
        }
    }
    Ok(Some(ddl::AttributeChange::Identity { definition, sequence }))
}

/// A generation expression is a bound row expression. Coercing its result
/// preserves its original attribute and object references across renames.
fn convert_generation(
    resolver: catalog::Resolver<'_, '_>,
    owner: catalog::Oid,
    column: &catalog_types::column_history::ColumnDefinition,
    target: sql_types::SqlType,
) -> error::Result<Vec<u8>> {
    let lookup =
        binding::state::Binder::simple(resolver);
    let storage = &column.storage;
    let expression = resolver.generation_expression(owner, &storage.current_default)?;
    let assigned = binding::assignment_expression(&lookup, expression, target.clone()).map_err(|error| {
            if !error
                .downcast_ref::<sql_error::Diagnostic>()
                .is_some_and(|d| d.state == sql_error::SqlState::DATATYPE_MISMATCH)
            {
                return error;
            }
            let source = if storage.virtual_only {
                CastSource::Virtual
            } else {
                CastSource::Stored
            };
            cast_error(&column.name, target, source)
        })?;
    let (bytes, _) =
        query::codec::encode_expressions(owner, vec![assigned], &resolver)
            .map_err(|_| sql_error::unsupported())?;
    Ok(bytes)
}

pub(super) fn check_generation(
    name: &str,
    inherited: bool,
    virtual_only: bool,
    generation: parser::ColumnGeneration,
    conflict: Option<&str>,
) -> error::Result<()> {
    use parser::ColumnGeneration;
    use sql_error::{Diagnostic, SqlState};
    let invalid = |message| Diagnostic::error(SqlState::INVALID_COLUMN_DEFINITION, message);
    if !inherited {
        if generation != ColumnGeneration::None {
            let mut error = invalid(format!(r#"child column "{name}" specifies generation expression"#));
            error.hint = Some("A child table column cannot be generated unless its parent column is.".into());
            return Err(error.into());
        }
        return Ok(());
    }
    if generation == ColumnGeneration::None {
        if let Some(conflict) = conflict {
            return Err(invalid(format!(
                r#"column "{name}" inherits from generated column but specifies {conflict}"#,
            )).into());
        }
    } else if (generation == ColumnGeneration::Virtual) != virtual_only {
        let mut error = invalid(format!(r#"column "{name}" inherits from generated column of different kind"#));
        let (parent, child) = if virtual_only { ("VIRTUAL", "STORED") } else { ("STORED", "VIRTUAL") };
        error.detail = Some(format!("Parent column is {parent}, child column is {child}."));
        return Err(error.into());
    }
    Ok(())
}

pub(super) fn check_merge(
    resolver: catalog::Resolver<'_, '_>,
    existing: &catalog_types::column_history::ColumnDefinition,
    data_type: &parser::Node,
    attributes: &[parser::Node],
) -> error::Result<()> {
    let mut local = ::ddl::command::columns::bind_column_type(existing.id, &existing.name, data_type, true, true)
        .map_err(::ddl::command::column_error)?;
    ::ddl::command::resolve_column_declaration(resolver, data_type, attributes, &mut local)?;
    check_bound_merge(resolver, existing, &local, false)
}

pub(super) fn check_bound_merge(
    resolver: catalog::Resolver<'_, '_>,
    existing: &catalog_types::column_history::ColumnDefinition,
    local: &catalog_types::column_history::ColumnDefinition,
    inherited: bool,
) -> error::Result<()> {
    use sql_error::{Diagnostic, SqlState};
    let prefix = if inherited { "inherited column" } else { "column" };
    let parent = existing.sql_type.as_ref().ok_or_else(sql_error::unsupported)?;
    let child = local.sql_type.as_ref().ok_or_else(sql_error::unsupported)?;
    let name = std::str::from_utf8(&existing.name)?;
    if parent.oid() != child.oid() || parent.typmod() != child.typmod() {
        let mut report = Diagnostic::error(SqlState::DATATYPE_MISMATCH,
            format!(r#"{prefix} "{name}" has a type conflict"#));
        report.detail = Some(format!("{} versus {}",
            resolver.format_type(parent.oid(), Some(parent.typmod()))?,
            resolver.format_type(child.oid(), Some(child.typmod()))?));
        return Err(report.into());
    }
    if parent.collation_oid() != child.collation_oid() {
        let label = |oid| sql_types::postgres::COLLATIONS.iter().find(|c| c.0 == oid)
            .map(|c| c.1).ok_or(catalog::Error::InvalidCatalog);
        let mut report = Diagnostic::error(SqlState::COLLATION_MISMATCH,
            format!(r#"{prefix} "{name}" has a collation conflict"#));
        report.detail = Some(format!(
            r#""{}" versus "{}""#,
            label(parent.collation_oid())?,
            label(child.collation_oid())?
        ));
        return Err(report.into());
    }
    if let (Some(left), Some(right)) = (existing.storage_strategy, local.storage_strategy) {
        if left != right {
            let mut report = Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                format!(r#"{prefix} "{name}" has a storage parameter conflict"#));
            report.detail = Some(format!("{} versus {}", left.name(), right.name()));
            return Err(report.into());
        }
    }
    Ok(())
}

pub(super) fn bind_type(
    resolver: catalog::Resolver<'_, '_>,
    old: &catalog_types::column_history::ColumnDefinition,
    data_type: &parser::Node,
    collation: Option<&parser::Node>,
) -> error::Result<catalog_types::column_history::ColumnDefinition> {
    let mut next = ::ddl::command::columns::bind_column_type(old.id, &old.name, data_type, true, true)
        .map_err(::ddl::command::column_error)?;
    next.storage.virtual_only = old.storage.virtual_only;
    ::ddl::command::resolve_column_declaration(
        resolver, data_type, collation.map_or(&[], std::slice::from_ref), &mut next,
    )?;
    next.identity = old.identity.clone();
    if old.data_type == next.data_type && old.sql_type == next.sql_type && old.size == next.size {
        return Ok(next);
    }
    if let Some(identity) = next.identity.as_mut() {
        use ::ddl::command::columns::ColumnError;
        if catalog_types::column_history::SequenceOptions::bounds(next.data_type).is_none() {
            return Err(::ddl::command::column_error(ColumnError::IdentityType));
        }
        identity.options = catalog_types::column_history::SequenceChanges::default()
            .apply(next.data_type, Some((old.data_type, identity.options)))
            .map_err(|e| ::ddl::command::column_error(ColumnError::IdentityOptions(e)))?;
    }
    Ok(next)
}

fn convert_default(
    resolver: catalog::Resolver<'_, '_>,
    old: &catalog_types::column_history::ColumnDefinition,
    target: sql_types::SqlType,
) -> error::Result<Vec<u8>> {
    let source = old.sql_type.as_ref().and_then(|ty| ty.builtin()).ok_or_else(sql_error::unsupported)?;
    let dest = target.builtin().ok_or_else(sql_error::unsupported)?;
    let lookup = binding::state::Binder::simple(resolver);
    if !binding::can_assign(&lookup, source, dest)? {
        return Err(cast_error(&old.name, target, CastSource::Default));
    }
    let value = query::codec::decode_default(&old.storage.current_default, &resolver)
        .map_err(|_| catalog::Error::InvalidCatalog)?;
    let assigned = binding::assignment_expression(&lookup, value, target)?;
    query::codec::encode_default(assigned, &resolver)
        .map_err(|_| sql_error::unsupported())
}

enum CastSource {
    Column,
    Using,
    Default,
    Stored,
    Virtual,
}

fn cast_error(name: &[u8], target: sql_types::SqlType, source: CastSource) -> error::Error {
    let name = String::from_utf8_lossy(name);
    let ty = target.builtin().map_or("unknown", |t| t.display_name());
    let prefix = match source {
        CastSource::Column | CastSource::Stored => "",
        CastSource::Using => "result of USING clause for ",
        CastSource::Default => "default for ",
        CastSource::Virtual => "generation expression for ",
    };
    let mut error = sql_error::Diagnostic::error(
        sql_error::SqlState::DATATYPE_MISMATCH,
        format!(r#"{prefix}column "{name}" cannot be cast automatically to type {ty}"#),
    );
    if matches!(source, CastSource::Using) {
        error.hint = Some("You might need to add an explicit cast.".into());
    } else if matches!(source, CastSource::Column) {
        error.hint = Some(format!(
            r#"You might need to specify "USING {name}::{ty}"."#
        ));
    }
    error.into()
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Arc;

    use crate::session::tests::Instance;
    use values::ScalarValue;
    use variables::instance::Config;

    use super::Session;
    use crate::session::tests::database;

    fn query(session: &mut Session, sql: &str) -> Vec<Vec<ScalarValue>> {
        let mut rows = Vec::new();
        session
            .query(sql.as_bytes(), None, false, |_, batch, _| {
                rows.extend(batch);
                Ok(())
            })
            .unwrap();
        rows
    }

    #[test]
    fn projected_history_crosses_flush_patch_delete_and_reinsert() {
        let dir = tempfile::tempdir().unwrap();
        let Instance { main, kv } = Instance::open(dir.path()).unwrap();
        let config_path = dir.path().join("etc/test.conf");
        let config = Arc::new(Config::open(&config_path, Default::default()).unwrap());
        let mut session = Session::new(main.clone(), config, || false, 1);
        query(
            &mut session,
            "CREATE TABLE people(id BIGINT PRIMARY KEY, city BIGINT, age BIGINT)",
        );
        query(&mut session, "INSERT INTO people VALUES(1, 10, 20)");
        main.engine().checkpoint().unwrap();
        let engine = main.engine();
        let snapshot = || engine.snapshot(None).unwrap();
        let tablet = database(main.engine())
            .find_table(&snapshot(), "people")
            .unwrap()
            .unwrap()
            .tablet;
        let layout = main
            .engine()
            .physical_layout(tablet, &snapshot())
            .unwrap()
            .unwrap();
        let city = layout.columns()[1].id;
        let age = layout.columns()[2].id;
        let key = (1_u64 ^ (1 << 63)).to_be_bytes();
        let read = |view: &engine::Snapshot, ids: &[u32]| {
            let read = engine.read(tablet, view, Some(ids))
                .unwrap();
            let row = read.get_many(&[&key]).unwrap().pop().unwrap()?;
            let mut values = Vec::new();
            layout
                .visit_projected(&row.value, ids, |_, value| {
                    values.push(value.map(|v| i64::from_le_bytes(v.try_into().unwrap())));
                    Some(())
                })
                .unwrap();
            Some(values)
        };
        let base = snapshot();
        query(&mut session, "UPDATE people SET city=11 WHERE id=1");
        let middle = snapshot();
        query(&mut session, "UPDATE people SET age=21 WHERE id=1");
        assert_eq!(read(&middle, &[city, age]), Some(vec![Some(11), Some(20)]));
        assert_eq!(read(&snapshot(), &[age]), Some(vec![Some(21)]));
        main.engine().checkpoint().unwrap();
        query(&mut session, "DELETE FROM people WHERE id=1");
        let deleted = snapshot();
        query(&mut session, "INSERT INTO people VALUES(1, 12, NULL)");
        main.engine().checkpoint().unwrap();
        engine::test_support::compact_history(engine, tablet);
        assert_eq!(read(&base, &[city]), Some(vec![Some(10)]));
        assert_eq!(read(&middle, &[city, age]), Some(vec![Some(11), Some(20)]));
        assert_eq!(read(&deleted, &[age]), None);
        assert_eq!(read(&snapshot(), &[city, age]), Some(vec![Some(12), None]));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for n in 0..32u8 {
                    let mut tx = kv.begin().unwrap();
                    tx.put(b"concurrent/component", &[n; 4096]).unwrap();
                    tx.commit().unwrap();
                }
            });
            for n in 0..32 {
                query(
                    &mut session,
                    &format!("UPDATE people SET city={n} WHERE id=1"),
                );
                if n % 8 == 0 {
                    main.engine().checkpoint().unwrap();
                }
            }
        });
        assert_eq!(
            kv.get(b"concurrent/component").unwrap().unwrap(),
            [31; 4096]
        );
        assert_eq!(read(&snapshot(), &[city, age]), Some(vec![Some(31), None]));
        assert_eq!(read(&middle, &[city, age]), Some(vec![Some(11), Some(20)]));
    }

    #[test]
    fn mixed_column_layouts_remain_readable_after_storage_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let instance = Instance::open(dir.path()).unwrap().main;
        let config_path = dir.path().join("etc/test.conf");
        let config = Arc::new(Config::open(&config_path, Default::default()).unwrap());
        let mut session = Session::new(instance.clone(), config, || false, 1);

        query(
            &mut session,
            "CREATE TABLE events (id BIGINT PRIMARY KEY, old_value BIGINT)",
        );
        query(&mut session, "INSERT INTO events VALUES (1, 10), (2, 20)");
        let engine = instance.engine();
        let tablet = database(instance.engine())
            .find_table(&engine.snapshot(None).unwrap(), "events")
            .unwrap()
            .unwrap()
            .tablet;
        let flush = || {
            assert!(engine::test_support::flush(engine, tablet, NonZeroUsize::new(128)) > 0);
        };
        flush();
        let pinned = engine.snapshot(None).unwrap();

        query(
            &mut session,
            "ALTER TABLE events ADD COLUMN score BIGINT NOT NULL DEFAULT 7",
        );
        let layout = instance
            .engine()
            .physical_layout(tablet, &pinned)
            .unwrap()
            .unwrap();
        assert_eq!(layout.generation(), 0);
        drop(pinned);
        query(&mut session, "INSERT INTO events VALUES (3, 30, 13)");
        flush();

        {
            let snapshot = engine.snapshot(None).unwrap();
            let layout = instance
                .engine()
                .physical_layout(tablet, &snapshot)
                .unwrap()
                .unwrap();
            let score = layout.columns()[2].id;
            let read = engine.read(tablet, &snapshot, Some(&[score])).unwrap();
            let keys = [1_u64, 3].map(|id| (id ^ (1 << 63)).to_be_bytes());
            let rows = read.get_many(&[&keys[0], &keys[1]]).unwrap();
            let mut values = Vec::new();
            for row in rows {
                let row = row.unwrap();
                assert!(layout
                    .visit(&row.value, Default::default(), |_, _| Some(()))
                    .is_none());
                layout
                    .visit_projected(&row.value, &[score], |id, bytes| {
                        values.push((id, i64::from_le_bytes(bytes?.try_into().ok()?)));
                        Some(())
                    })
                    .unwrap();
            }
            assert_eq!(values, [(score, 7), (score, 13)]);
        }

        query(&mut session, "ALTER TABLE events DROP COLUMN old_value");
        query(&mut session, "UPDATE events SET score = 9 WHERE id = 2");
        flush();

        let floor = engine.snapshot(None).unwrap().version();
        engine::test_support::advance_history_floor(engine, floor);
        assert!(engine::test_support::compact_history(engine, tablet) > 0);
        assert_eq!(
            query(&mut session, "SELECT id, score FROM events ORDER BY id"),
            [
                vec![ScalarValue::bigint(1), ScalarValue::bigint(7)],
                vec![ScalarValue::bigint(2), ScalarValue::bigint(9)],
                vec![ScalarValue::bigint(3), ScalarValue::bigint(13)],
            ]
        );
        instance.engine().checkpoint().unwrap();
        drop(session);
        drop(instance);
        let reopened = Instance::open(dir.path()).unwrap().main;
        let snapshot = reopened.engine().snapshot(None).unwrap();
        let layout = reopened
            .engine()
            .physical_layout(tablet, &snapshot)
            .unwrap()
            .unwrap();
        assert_eq!(layout.generation(), 2);
        // The original and patched rows must decode using only the recovered
        // physical layout, even after the history floor has advanced.
        let read = reopened
            .engine()
            .read(tablet, &snapshot, None)
            .unwrap();
        let keys = [1_u64, 2, 3].map(|id| (id ^ (1 << 63)).to_be_bytes());
        let rows = read.get_many(&[&keys[0], &keys[1], &keys[2]]).unwrap();
        let mut scores = Vec::new();
        for row in rows {
            layout
                .visit(&row.unwrap().value, Default::default(), |_, value| {
                    scores.push(i64::from_le_bytes(value?.try_into().ok()?));
                    Some(())
                })
                .unwrap();
        }
        assert_eq!(scores, [7, 9, 13]);
    }
}
