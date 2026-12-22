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
use catalog_types::native_table::{ColumnLifetime, VersionedColumn};
use ddl::Alteration;
use std::collections::BTreeSet;

use super::{Ddl, Session};

impl Session {
    pub(super) fn plan_alter_commands(
        &self,
        ddl: &Ddl<'_>,
        access: &crate::rows::Access<'_>,
        relation: &catalog::ResolvedRelation<'_, '_>,
        expected: catalog::RelationVersion,
        actions: crate::ddl::alter::AlterTable<'_>,
        notices: &mut super::Notices,
        settings: &super::super::functions::AttemptSettings,
    ) -> error::Result<()> {
        use crate::ddl::alter::AlterTableCmd as Cmd;
        let owner = relation.name();
        let resolver = access.resolver()?;
        let current = access.settings.map(|(_, s)| s).unwrap_or(&self.settings);
        let functions = super::super::functions::Calls::new(self, access).with_settings(settings);
        let merged = functions.evaluate(|eval| {
            let mut dropped_checks = std::collections::BTreeMap::new();
            let mut added = std::collections::BTreeMap::<&[u8], std::collections::BTreeSet<catalog::Oid>>::new();
            let mut drops = std::collections::BTreeMap::<&[u8],std::collections::BTreeSet<catalog::Oid>>::new();
            ddl.alter_table(owner, expected, actions.mode(), |locked, plan| {
                let root = locked.target.oid() == expected.oid;
                let relname = owner.table;
                let context = Self::compile_settings_for(current).binding(owner.schema.as_bytes(), false);
                let mut changed = false;
                let mut edits = ColumnEdits::default();
                let mut conversions = Vec::new();
                let mut local_notices = super::Notices::default();
                for command in &actions.commands {
                    match *command {
                        Cmd::SetSchema(_) | Cmd::OfType(_) | Cmd::Attribute(_) | Cmd::Rename { .. } | Cmd::RenameConstraint { .. } | Cmd::Exclude(_) | Cmd::ReplicaIdentity(_) | Cmd::Cluster(_) | Cmd::Owner(_) | Cmd::Partition { .. } | Cmd::Inheritance { .. } => {
                            return Err(sql_error::unsupported());
                        }
                        // Rows never have implicit OIDs. This command still requires
                        // a real relation with the definition lock held.
                        Cmd::WithoutOids => {}
                        Cmd::SetPersistence(unlogged) => {
                            if root { plan.set_persistence(locked, unlogged)?; }
                        }
                        Cmd::Options(reset, nodes) => {
                            if root {
                                plan.alter_options(&crate::ddl::bind_alter_options(nodes, reset, false)?);
                            }
                        }
                        Cmd::UsingIndex { index, name, primary, offset } => {
                            if root {
                                locked.use_index(plan, index, name, primary).map_err(|error| {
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
                                let mut index = index.clone();
                                index.only = actions.only;
                                plan.unique.push(index);
                            }
                        }
                        Cmd::AddForeignKey(ref key) => {
                            if root { plan.add_foreign_key(super::foreign_key::bind(resolver, key)?); }
                        }
                        Cmd::NotNullInheritance(name, local) => {
                            changed |= plan.set_not_null_inheritance(locked, name, local)?;
                        }
                        Cmd::LocalNotNull(column, enabled) => {
                            if root {
                                changed |= plan.local_not_null(locked, column, enabled)?;
                            }
                        }
                        Cmd::AddNotNull(column, node) => {
                            if root || !node.not_null_no_inherit() {
                                let spec = crate::ddl::definition::not_null(column, node)?;
                                changed |= plan.add_not_null(locked, spec)?;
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
                            match result {
                                ddl::ConstraintDrop::Missing if root => notices.push((
                                    sql_error::SqlState::SUCCESSFUL_COMPLETION,
                                    format!("constraint \"{}\" of relation \"{relname}\" does not exist, skipping", String::from_utf8_lossy(name)),
                                )),
                                ddl::ConstraintDrop::Columns => changed = true,
                                ddl::ConstraintDrop::Metadata | ddl::ConstraintDrop::Missing => {}
                            }
                        }
                        Cmd::Column(ColumnChange::Primary { column, name }) if relation.is_partitioned_table() => {
                            if root {
                                let mut index = crate::ddl::definition::primary(
                                    owner.table.as_bytes(), vec![column.to_vec()], Vec::new(), name.map(str::as_bytes),
                                );
                                index.only = actions.only;
                                plan.unique.push(index);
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
                                        if plan.schema.columns.iter().any(|c| c.definition.name == name
                                            && c.lifetime.contains(plan.schema.generation) && c.definition.identity.is_some()) {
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
                                    if !root && !locked.follows_add(parents)? { continue; }
                                    let prior = plan.schema.columns.iter().find(|c| c.definition.visible
                                        && c.lifetime.contains(plan.schema.generation) && c.definition.name == name);
                                    if let Some(prior) = prior {
                                        if !root {
                                            let col = definition.as_column_definition().ok_or_else(sql_error::unsupported)?;
                                            check_merge(resolver, &prior.definition, col.data_type, col.attributes)?;
                                            notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION,
                                                format!(r#"merging definition of column "{}" for child "{}""#,
                                                    std::str::from_utf8(name)?, locked.target.name())));
                                            continue;
                                        }
                                    } else {
                                        parents.insert(locked.target.oid());
                                    }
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
                                    locked.check_type_change(name).map_err(|error| {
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
                                    conversions.push((name, value, explicit));
                                }
                                _ => {}
                            }
                            changed |= apply_column(self.instance.languages, locked, plan, resolver, context, eval, action, &mut edits, relname, if root { notices } else { &mut local_notices }, |column| {
                                self.serial_column(ddl, relation.name(), locked.target.unlogged(), column, Some(eval))
                            })?;
                        }
                    }
                }
                if !conversions.is_empty() {
                    self.prepare_conversions(relation.name(), resolver, locked.target, plan, conversions, eval)?;
                    changed |= !plan.transforms.is_empty();
                }
                if !edits.typed.is_empty() || !plan.regenerated.is_empty() {
                    plan.rebind = Some(Box::new(move |table, sql, usage| {
                        let name = catalog::TableName { schema: &table.schema_name, table: &table.name };
                        let syntax = crate::statement::parse_stored_expression(sql, Self::compile_settings_for(current))?;
                        self.bind_row_expression(name, resolver, table.metadata(), syntax.root(), usage)
                    }));
                }
                // Partition checks are projected from the parent by DDL.
                if root {
                    for key in &edits.foreign_keys {
                        plan.add_foreign_key(super::foreign_key::bind(resolver, key)?);
                    }
                }
                if root || locked.target.ordinary() {
                    plan.expressions = self.table_expressions(owner, resolver, edits.generated, edits.checks)?;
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
                Ok(changed)
            })
        })?;
        super::merged_constraints(notices, merged);
        Ok(())
    }

    fn prepare_conversions<'eval>(
        &self,
        name: catalog::TableName<'_>,
        resolver: catalog::Resolver<'_, '_>,
        source_layout: catalog::ColumnTarget<'_>,
        plan: &mut Alteration<'eval>,
        conversions: Vec<(&[u8], &parser::Node, bool)>,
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
        for (column, node, explicit) in conversions {
            let target = plan
                .schema
                .columns
                .iter_mut()
                .find(|c| {
                    c.lifetime.contains(plan.schema.generation) && c.definition.name == column
                })
                .ok_or_else(crate::diagnostic::unknown_column)?;
            let ty = target
                .definition
                .sql_type.clone()
                .ok_or_else(sql_error::unsupported)?;
            let id = target.definition.storage.id;
            let old = original.columns.iter().find(|c| c.definition.storage.id == id)
                .ok_or(catalog::Error::InvalidCatalog)?;
            if !explicit && !target.definition.generated
                && old.definition.sql_type.as_ref().is_some_and(|prior| ty.widens_varchar(prior))
            {
                // A column added after existing rows may still need its
                // original missing value until the next physical rewrite.
                target.lifetime.added = old.lifetime.added;
                target.definition.storage.has_original_default = old.definition.storage.has_original_default;
                target.definition.storage.original_default.clone_from(&old.definition.storage.original_default);
                continue;
            }
            if target.definition.generated {
                if old.definition.sql_type != Some(ty.clone()) {
                    convert_generation(resolver, source_layout.oid(), &mut target.definition, ty.clone())?;
                    plan.regenerated.insert(id);
                }
                // Virtual columns have no source value to rewrite. Recheck
                // their constraints against the converted expression below.
                if target.definition.storage.virtual_only {
                    continue;
                }
            }
            let mut expr = self
                .bind_row_expression(
                    name,
                    resolver,
                    source.clone(),
                    node,
                    ddl::ExpressionUse::Assignment(ty.clone()),
                )
                .map_err(|error| {
                    if error
                            .downcast_ref::<sql_error::Diagnostic>()
                            .is_some_and(|d| d.state == sql_error::SqlState::DATATYPE_MISMATCH)
                    {
                        cast_error(column, ty.clone(), if explicit { CastSource::Using } else { CastSource::Column })
                    } else {
                        error
                    }
                })?;
            // USING binds against the original row. Only after checking its
            // result can we validate the independent default for future rows.
            let new = &mut target.definition;
            if !new.generated && new.storage.has_current_default
                && old.definition.sql_type != Some(ty.clone())
                && old.definition.storage.current_default == new.storage.current_default
            {
                convert_default(resolver, &old.definition, new, ty.clone())?;
            }
            if matches!(&expr, query::Expr::Column(query::ColumnRef::Column(v))
                        if v.identity == query::ColumnIdentity::Catalog(query::CatalogColumnId(id))
                        && v.column_type.sql_type == ty)
            {
                continue;
            }
            virtuals.expand_row(&mut expr);
            let program = crate::ddl::compile_assignment(&expr, &ids, &target.definition)?;
            plan.transforms.insert(
                id,
                crate::row_transform(program, eval),
            );
        }
        Ok(())
    }
}

#[derive(Default)]
struct ColumnEdits<'a> {
    foreign_keys: Vec<crate::ddl::definition::ForeignKey<'a>>,
    typed: BTreeSet<u64>,
    checks: Vec<parser::CheckConstraintSyntax<'a>>,
    generated: Vec<(&'a [u8], &'a parser::Node)>,
}

fn apply_column<'a, 'eval>(
    languages: crate::LanguageRegistry,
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
) -> error::Result<bool> {
    // Honor IF NOT EXISTS and name lookup before checking a proposed type.
    // Containment cycles must be diagnosed before storage or cast selection.
    let check_type = |node: &parser::Node| -> error::Result<()> {
        if let Some(oid) = crate::ddl::declared_type_oid(resolver, node)? {
            if sql_types::postgres::Oid::as_builtin(oid).is_none() {
                locked.check_attribute_type(oid)?;
            }
        }
        Ok(())
    };
    if let ColumnChange::Primary { name, column } = change {
        // Only a native integer key can replace the hidden row locator.
        // Other primary keys use the same validation and index build as
        // a multi-column primary key, including checks on existing rows.
        let key = plan.schema.columns.iter().find(|c| c.definition.visible
            && c.lifetime.contains(plan.schema.generation) && c.definition.name == column);
        if let Some(key) = key {
            if !key.definition.data_type.supports_native_index_key() {
                plan.unique.push(crate::ddl::definition::primary(
                    relname.as_bytes(), vec![column.to_vec()], Vec::new(), name.map(str::as_bytes),
                ));
                return Ok(true);
            }
        }
        plan.replace_row_id(name)?;
    }
    match &change {
        ColumnChange::NotNull(name, true) => plan.check_set_not_null(locked, name)?,
        ColumnChange::Identity { name, change: parser::IdentityChange::Add(_) } => {
            locked.check_identity_requirement(name)?;
        }
        _ => {}
    }
    let schema = &mut plan.schema;
    let generation = schema.generation;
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
        crate::ddl::check_column_name(name)?;
    }
    let found = schema.columns.iter_mut().find(|column| {
        column.definition.visible
            && column.lifetime.contains(generation)
            && catalog_types::name_matches(true, &column.definition.name, column_name)
    });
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
                return Ok(false);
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
        let mut fields = crate::ddl::definition::TableElements::bind(
            relname.as_bytes(), std::slice::from_ref(definition),
        )?;
        let mut column = fields.columns.pop().ok_or_else(sql_error::unsupported)?;
        let mut per_row = crate::ddl::definition::resolve_column(
            languages, resolver, context, target, &mut column, Some(eval),
        )?;
        if !fields.serials.is_empty() {
            let (sequence, program) = serial(&mut column)?;
            let attnum = schema.columns.iter().filter(|c| c.definition.visible).count() + 1;
            plan.serials.push((sequence, attnum as i64));
            per_row = program;
        }

        edits.foreign_keys.extend(fields.foreign_keys);
        edits.generated.extend(fields.generated);
        edits.checks.extend(fields.checks);
        plan.not_null.extend(fields.not_null);
        plan.unique.extend(fields.indexes);
        let added = if column.key_position != 0 {
            plan.replace_row_id(fields.primary_name.as_deref())?;
            0
        } else {
            generation
        };
        let identity = column.identity.is_some();
        if identity && locked.target.ordinary() && locked.has_descendants && !locked.target.inherited() {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_TABLE_DEFINITION,
                "cannot recursively add identity column to table that has child tables",
            ).into());
        }
        let id = append_column(&mut plan.schema, column, added)?;
        if identity {
            plan.identity_backfill.insert(id);
        }
        if let Some(program) = per_row {
            plan.transforms.insert(id, program);
        }
        return Ok(true);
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
        return Ok(false);
    }
    let column = found.ok_or_else(|| catalog::Error::UnknownAttribute(
        String::from_utf8_lossy(column_name).into_owned(), relname.into(),
    ))?;
    if column.definition.identity.is_some() && matches!(change, ColumnChange::NotNull(_, false)) {
        return Err(identity_error(relname, column_name, false));
    }
    match change {
        ColumnChange::Identity { name, change } => {
            return alter_identity(
                &mut column.definition,
                name,
                change,
                relname,
                notices,
                &mut plan.identity_changes,
            );
        }
        ColumnChange::Rename(..) => return Err(sql_error::syntax()),
        ColumnChange::Primary { .. } => {
            column.definition.key_position = 1;
            column.definition.nullable = false;
            column.lifetime.added = 0;
        }
        ColumnChange::Type {
            data_type,
            collation,
            using,
            ..
        } => {
            if using.is_some() && column.definition.generated {
                let mut report = sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_COLUMN_DEFINITION,
                    "cannot specify USING when altering type of generated column",
                );
                report.detail = Some(format!(
                    r#"Column "{}" is a generated column."#,
                    String::from_utf8_lossy(column_name)
                ));
                return Err(report.into());
            }
            if !edits.typed.insert(column.definition.storage.id) {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    "cannot alter type of a column twice",
                )
                .into());
            }
            check_type(data_type)?;
            return change_type(resolver, column, data_type, collation);
        }
        ColumnChange::Compression { method, .. } => {
            crate::ddl::set_column_compression(&mut column.definition, method)?;
        }
        ColumnChange::Storage { strategy, .. } => {
            crate::ddl::set_column_storage(&mut column.definition, strategy)?;
        }
        ColumnChange::NotNull(_, enabled) => {
            if !enabled && column.definition.key_position != 0 {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_TABLE_DEFINITION,
                    format!(r#"column "{}" is in a primary key"#, String::from_utf8_lossy(column_name)),
                ).into());
            }
            column.definition.nullable = !enabled;
        }
        ColumnChange::Generation {
            name,
            expression,
            if_exists,
        } => {
            if !column.definition.generated {
                let message = format!(
                    r#"column "{}" of relation "{relname}" is not a generated column"#,
                    String::from_utf8_lossy(name)
                );
                if if_exists {
                    notices.push((
                        sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        format!("{message}, skipping"),
                    ));
                    return Ok(false);
                }
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    message,
                )
                .into());
            }
            if expression.is_none() && column.definition.storage.virtual_only {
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
            column.definition.generated = false;
            crate::ddl::defaults::set(languages, resolver, context, &mut column.definition, None, None)?;
            if let Some(expression) = expression {
                plan.regenerated.insert(column.definition.storage.id);
                edits.generated.push((name, expression));
            }
        }
        ColumnChange::Default(_, value) => {
            change_default(languages, &mut column.definition, resolver, context, relname, value)?;
        }
        ColumnChange::Drop { behavior: mode, .. } => {
            if mode == ddl::DropBehavior::Cascade {
                plan.cascade.insert(column.definition.storage.id);
            }
            column.lifetime.dropped = Some(generation);
            if column.definition.key_position != 0 {
                schema.use_row_id().map_err(|_| sql_error::invalid_row())?;
            }
        }
        ColumnChange::Add { .. } => unreachable!(),
    }
    Ok(true)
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

pub(super) fn change_default(
    languages: crate::LanguageRegistry,
    column: &mut catalog_types::column_history::ColumnDefinition,
    resolver: catalog::Resolver<'_, '_>,
    context: binding::BindingContext<'_>,
    relname: &str,
    value: Option<&parser::Node>,
) -> error::Result<()> {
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
        report.hint = Some(format!(
            "Use ALTER TABLE ... ALTER COLUMN ... {action} EXPRESSION instead."
        ));
        return Err(report.into());
    }
    crate::ddl::defaults::set(languages, resolver, context, column, value, None)?;
    Ok(())
}

fn alter_identity(
    column: &mut catalog_types::column_history::ColumnDefinition,
    name: &[u8],
    change: parser::IdentityChange<'_>,
    table: &str,
    notices: &mut super::Notices,
    changes: &mut std::collections::BTreeMap<catalog::Oid, Vec<catalog_types::column_history::SequenceChanges>>,
) -> error::Result<bool> {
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
    match change {
        IdentityChange::Add(node) => {
            if column.identity.is_some() {
                return Err(invalid("is already an identity column").into());
            }
            let identity = binding::ddl::bind_identity(node, column.data_type)
                .map_err(crate::ddl::column_error)?;
            if column.nullable {
                return Err(
                    invalid("must be declared NOT NULL before identity can be added").into(),
                );
            }
            if column.storage.has_current_default || column.generated {
                return Err(invalid("already has a default value").into());
            }
            column.identity = Some(Box::new(identity));
        }
        IdentityChange::Drop { if_exists: true } if column.identity.is_none() => {
            notices.push((
                sql_error::SqlState::SUCCESSFUL_COMPLETION,
                describe("is not an identity column, skipping"),
            ));
            return Ok(false);
        }
        _ if column.identity.is_none() => return Err(invalid("is not an identity column").into()),
        IdentityChange::Drop { .. } => column.identity = None,
        IdentityChange::Set(node) => {
            use binding::ddl::ColumnError;
            let identity = column.identity.as_mut().ok_or(catalog::Error::InvalidCatalog)?;
            let mut mode = node.identity_settings().filter(|(kind, _)| *kind == parser::NodeKind::IdentityMode);
            if let Some((_, always)) = mode.next() {
                if mode.next().is_some() {
                    return Err(crate::ddl::column_error(ColumnError::ConflictingAttributes));
                }
                identity.always = always != 0;
            }
            let mut settings = node.identity_settings()
                .filter(|(kind, _)| *kind != parser::NodeKind::IdentityMode).peekable();
            if settings.peek().is_some() {
                let delta = binding::ddl::sequence_changes(settings).map_err(crate::ddl::column_error)?;
                if identity.sequence == catalog::Oid::INVALID {
                    // A sequence created by an earlier subcommand has no counter yet.
                    let kind = column.data_type;
                    identity.options = delta.apply(kind, Some((kind, identity.options)))
                        .map_err(|e| crate::ddl::column_error(ColumnError::IdentityOptions(e)))?;
                } else {
                    changes.entry(identity.sequence).or_default().push(delta);
                }
            }
        }
    }
    Ok(true)
}

/// A generation expression is a bound row expression. Coercing its result
/// preserves its original attribute and object references across renames.
fn convert_generation(
    resolver: catalog::Resolver<'_, '_>,
    owner: catalog::Oid,
    column: &mut catalog_types::column_history::ColumnDefinition,
    target: sql_types::SqlType,
) -> error::Result<()> {
    let lookup =
        crate::catalog::Snapshot::new((), crate::catalog::Parameters::Simple, resolver);
    let storage = &mut column.storage;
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
    (storage.current_default, _) =
        query::codec::encode_expressions(owner, vec![assigned], &resolver)
            .map_err(|_| sql_error::unsupported())?;
    Ok(())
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
    let mut local = binding::ddl::bind_column_type(existing.id, &existing.name, data_type, true, true)
        .map_err(crate::ddl::column_error)?;
    crate::ddl::resolve_column_declaration(resolver, data_type, attributes, &mut local)?;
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

pub(super) fn change_type(
    resolver: catalog::Resolver<'_, '_>,
    column: &mut VersionedColumn,
    data_type: &parser::Node,
    collation: Option<&parser::Node>,
) -> error::Result<bool> {
    let old = &mut column.definition;
    let mut next = binding::ddl::bind_column_type(old.id, &old.name, data_type, true, true)
        .map_err(crate::ddl::column_error)?;
    next.storage.virtual_only = old.storage.virtual_only;
    crate::ddl::resolve_column_declaration(
        resolver, data_type, collation.map_or(&[], std::slice::from_ref), &mut next,
    )?;
    if old.data_type == next.data_type
        && old.sql_type == next.sql_type
        && old.size == next.size
    {
        return Ok(false);
    }
    if let Some(identity) = old.identity.as_mut() {
        use binding::ddl::ColumnError;
        if catalog_types::column_history::SequenceOptions::bounds(next.data_type).is_none() {
            return Err(crate::ddl::column_error(ColumnError::IdentityType));
        }
        identity.options = catalog_types::column_history::SequenceChanges::default()
            .apply(next.data_type, Some((old.data_type, identity.options)))
            .map_err(|e| crate::ddl::column_error(ColumnError::IdentityOptions(e)))?;
    }
    column.lifetime.added = 0;
    old.storage.original_default.clear();
    old.storage.has_original_default = false;
    old.storage_strategy = None;
    old.compression = None;
    old.data_type = next.data_type;
    old.sql_type = next.sql_type;
    old.size = next.size;
    old.storage.scale = next.storage.scale;
    old.storage.precision = next.storage.precision;
    Ok(true)
}

fn convert_default(
    resolver: catalog::Resolver<'_, '_>,
    old: &catalog_types::column_history::ColumnDefinition,
    new: &mut catalog_types::column_history::ColumnDefinition,
    target: sql_types::SqlType,
) -> error::Result<()> {
    let source = old.sql_type.as_ref().and_then(|ty| ty.builtin()).ok_or_else(sql_error::unsupported)?;
    let dest = target.builtin().ok_or_else(sql_error::unsupported)?;
    let lookup = crate::catalog::Snapshot::new((), crate::catalog::Parameters::Simple, resolver);
    if !binding::can_assign(&lookup, source, dest)? {
        return Err(cast_error(&old.name, target, CastSource::Default));
    }
    let value = query::codec::decode_default(&old.storage.current_default, &resolver)
        .map_err(|_| catalog::Error::InvalidCatalog)?;
    let assigned = binding::assignment_expression(&lookup, value, target)?;
    new.storage.current_default = query::codec::encode_default(assigned, &resolver)
        .map_err(|_| sql_error::unsupported())?;
    Ok(())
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

pub(super) fn append_column(
    schema: &mut catalog_types::native_table::VersionedColumns,
    mut column: catalog_types::column_history::ColumnDefinition,
    generation: u32,
) -> error::Result<u64> {
    column.id = schema
        .columns
        .last()
        .map_or(0, |c| c.definition.id)
        .checked_add(1)
        .ok_or_else(sql_error::unsupported)?
        .max(catalog_types::change::FIRST_USER_COLUMN_ID);
    let id = column.id as u64;
    column.storage.id = id;
    schema.columns.push(VersionedColumn {
        definition: column,
        lifetime: ColumnLifetime {
            added: generation,
            dropped: None,
        },
    });
    Ok(id)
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
