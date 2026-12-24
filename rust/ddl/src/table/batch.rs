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

//! Plan one ALTER batch against the locked hierarchy. Every command sees prior
//! changes in the same plan. Only the root contributes client notices.
use crate::table::alter::{AlterTable, AlterTableCmd as Cmd};
use crate::command::ColumnChange;
use crate::notices::Notices;
use crate::{Alteration, Ddl};
use catalog_types::column_history::ColumnDefinition;

pub trait Binding {
    fn addition_default(
        &self,
        attributes: &[parser::Node],
        column: &mut ColumnDefinition,
    ) -> error::Result<Option<row_store::RowTransform<'_>>>;
    fn serial_default(
        &self,
        column: &mut ColumnDefinition,
        sequence: catalog::Oid,
    ) -> error::Result<Option<row_store::RowTransform<'_>>>;
    fn current_default(
        &self,
        column: &ColumnDefinition,
        value: Option<&parser::Node>,
    ) -> error::Result<Option<Vec<u8>>>;
    fn conversions<'a>(
        &'a self,
        source: catalog::ColumnTarget<'_>,
        plan: &mut Alteration<'a>,
        conversions: Vec<(u64, &parser::Node, bool)>,
    ) -> error::Result<()>;
    fn rebind(
        &self,
        name: catalog::TableName<'_>,
        metadata: catalog_types::Table,
        sql: &str,
        usage: crate::ExpressionUse,
    ) -> error::Result<query::Expr>;
}

pub(crate) fn plan(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    runtime: &impl crate::host::Expressions,
    binding: &dyn Binding,
    resolver: catalog::Resolver<'_, '_>,
    relation: &catalog::ResolvedRelation<'_, '_>,
    expected: catalog::RelationVersion,
    actions: AlterTable<'_>,
    notices: &mut Notices,
) -> error::Result<()> {
    let owner = relation.name();
    let mut dropped_checks = std::collections::BTreeMap::new();
    let mut added = std::collections::BTreeMap::<&[u8], std::collections::BTreeSet<catalog::Oid>>::new();
    let mut drops = std::collections::BTreeMap::<&[u8], std::collections::BTreeSet<catalog::Oid>>::new();
    let outcome = ddl.alter_table(owner, expected, actions.mode(), |locked, plan| {
        let root = locked.target.oid() == expected.oid;
        let relname = owner.table;
        let mut edits = ColumnEdits::default();
        let mut local_notices = Notices::default();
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
                        plan.alter_options(&crate::table::options::bind_alter_options(nodes, reset, false)?);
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
                        let spec = crate::table::foreign_key::bind(resolver, key)?;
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
                        let spec = crate::table::definition::not_null(column, node)?;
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
                        let index = crate::table::definition::primary(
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
                                    crate::table::inheritance::check_merge(resolver, column, col.data_type, col.attributes)?;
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
                    apply_column(ddl, locked, plan, resolver, binding, action, &mut edits, owner, if root { notices } else { &mut local_notices })?;
                }
            }
        }
        if !edits.conversions.is_empty() {
            binding.conversions(locked.target, plan, edits.conversions)?;
        }
        // Partition checks are projected from the parent by DDL.
        if root {
            for key in &edits.foreign_keys {
                plan.add_foreign_key(crate::table::foreign_key::bind(resolver, key)?);
            }
        }
        let local = root || locked.target.ordinary();
        let mut expressions = crate::table::checks::table_expressions(runtime, owner, resolver, edits.generated,
            if local { edits.checks } else { Vec::new() })?;
        // The ALTER rewrite binds row definitions separately from the client
        // statement. Only the USING expression retains client offsets.
        let definition_error = |error: error::Error| match error.downcast::<sql_error::LocatedDiagnostic>() {
            Ok(located) => located.diagnostic.into(),
            Err(error) => error,
        };
        expressions.checks = expressions.checks.into_iter().map(|change| match change {
            crate::CheckChange::Add { name, state, no_inherit, bind } => crate::CheckChange::Add {
                name, state, no_inherit,
                bind: Box::new(move |table| bind(table).map_err(definition_error)),
            },
            other => other,
        }).collect();
        expressions.generated = expressions.generated.into_iter().map(|item| {
            crate::GeneratedColumn {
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
            let mut metadata = table.metadata();
            for column in &mut metadata.columns {
                column.generated |= generated.contains(&column.name.as_slice());
            }
            binding.rebind(name, metadata, sql, usage).map_err(definition_error)
        });
        if local {
            for command in &actions.commands {
                match *command {
                    Cmd::Validate(name) => plan.validate_constraint(locked, name)?,
                    Cmd::Properties(name, timing, enforced) => plan.alter_constraint(
                        locked, name, timing.map(crate::table::foreign_key::timing), enforced, actions.only,
                    )?,
                    _ => {}
                }
            }
        }
        Ok(())
    })?;
    crate::notices::report_dropped(outcome.cascaded, notices);
    crate::notices::merged_constraints(notices, outcome.merged);
    Ok(())
}

#[derive(Default)]
struct ColumnEdits<'a> {
    foreign_keys: Vec<crate::table::definition::ForeignKey<'a>>,
    conversions: Vec<(u64, &'a parser::Node, bool)>,
    checks: Vec<parser::CheckConstraintSyntax<'a>>,
    generated: Vec<(&'a [u8], &'a parser::Node)>,
}

fn apply_column<'a, 'eval>(
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    locked: &crate::LockedTable<'_>,
    plan: &mut Alteration<'eval>,
    resolver: catalog::Resolver<'_, '_>,
    binding: &'eval dyn Binding,
    change: ColumnChange<'a>,
    edits: &mut ColumnEdits<'a>,
    owner: catalog::TableName<'_>,
    notices: &mut Notices,
) -> error::Result<()> {
    let relname = owner.table;
    // Honor IF NOT EXISTS and name lookup before checking a proposed type.
    // Containment cycles must be diagnosed before storage or cast selection.
    let check_type = |node: &parser::Node| -> error::Result<()> {
        if let Some(oid) = crate::types::declared_type_oid(resolver, node)? {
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
        let old = plan.column(column_name).ok_or_else(|| {
            catalog::Error::UnknownAttribute(String::from_utf8_lossy(column_name).into_owned(), relname.into())
        })?;
        if using.is_some() && old.generated {
            let mut report = sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_COLUMN_DEFINITION,
                "cannot specify USING when altering type of generated column",
            );
            report.detail =
                Some(format!(r#"Column "{}" is a generated column."#, String::from_utf8_lossy(column_name)));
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
        crate::types::check_column_name(name)?;
    }
    let found = plan.column(column_name);
    if let ColumnChange::Add { definition, if_not_exists, .. } = change {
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
                format!(
                    r#"column "{}" of relation "{relname}" already exists"#,
                    String::from_utf8_lossy(column_name)
                ),
            )
            .into());
        }
        let target = definition.as_column_definition().ok_or_else(sql_error::unsupported)?;
        check_type(target.data_type)?;
        let mut fields =
            crate::table::definition::TableElements::bind(relname.as_bytes(), std::slice::from_ref(definition))?;
        let column = fields.columns.last_mut().ok_or_else(sql_error::unsupported)?;
        crate::types::resolve_column_declaration(resolver, target.data_type, target.attributes, column)?;
        let mut per_row = binding.addition_default(target.attributes, column)?;
        fields.validate_index_types()?;
        let mut column = fields.columns.pop().ok_or_else(sql_error::unsupported)?;
        let sequence = if fields.serials.is_empty() {
            None
        } else {
            let sequence = crate::table::columns::create_serial(ddl, owner, locked.target.unlogged(), &column)?;
            per_row = binding.serial_default(&mut column, sequence)?;
            Some(sequence)
        };
        edits.foreign_keys.extend(fields.foreign_keys);
        edits.generated.extend(fields.generated);
        edits.checks.extend(fields.checks);
        if column.identity.is_some()
            && locked.target.ordinary()
            && locked.has_descendants
            && !locked.target.inherited()
        {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_TABLE_DEFINITION,
                "cannot recursively add identity column to table that has child tables",
            )
            .into());
        }
        plan.add_column(crate::ColumnAddition {
            column,
            sequence,
            per_row,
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
        )
        .into());
    }
    if found.is_none() && matches!(change, ColumnChange::Drop { if_exists: true, .. }) {
        notices.push((
            sql_error::SqlState::SUCCESSFUL_COMPLETION,
            format!(
                "column \"{}\" of relation \"{relname}\" does not exist, skipping",
                String::from_utf8_lossy(column_name)
            ),
        ));
        return Ok(());
    }
    let column = found.ok_or_else(|| {
        catalog::Error::UnknownAttribute(String::from_utf8_lossy(column_name).into_owned(), relname.into())
    })?;
    let id = column.storage.id;
    if let ColumnChange::Drop { behavior, .. } = change {
        plan.drop_column(id, behavior)?;
        return Ok(());
    }
    use crate::AttributeChange;
    let attribute = match change {
        ColumnChange::Identity { name, change } => {
            let Some(change) = bind_identity(column, name, change, relname, notices)? else {
                return Ok(());
            };
            change
        }
        ColumnChange::Rename(..) => return Err(sql_error::syntax()),
        ColumnChange::Compression { method, .. } => {
            AttributeChange::Compression(crate::types::column_compression(column, method)?)
        }
        ColumnChange::Storage { strategy, .. } => {
            AttributeChange::Storage(crate::types::column_storage(column, strategy)?)
        }
        ColumnChange::NotNull(_, enabled) => {
            if !enabled && column.identity.is_some() {
                return Err(identity_error(relname, column_name, false));
            }
            if !enabled && column.key_position != 0 {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_TABLE_DEFINITION,
                    format!(r#"column "{}" is in a primary key"#, String::from_utf8_lossy(column_name)),
                )
                .into());
            }
            AttributeChange::NotNull(enabled)
        }
        ColumnChange::Generation { name, expression, if_exists } => {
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
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, format!("{message}, skipping")));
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
        ColumnChange::Default(_, value) => AttributeChange::Default(bind_default(column, relname, value, || {
            binding.current_default(column, value)
        })?),
        ColumnChange::Drop { .. }
        | ColumnChange::Primary { .. }
        | ColumnChange::Type { .. }
        | ColumnChange::Add { .. } => unreachable!(),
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

pub(crate) fn bind_default(
    column: &catalog_types::column_history::ColumnDefinition,
    relname: &str,
    value: Option<&parser::Node>,
    bind: impl FnOnce() -> error::Result<Option<Vec<u8>>>,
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
            report.hint = Some(format!("Use ALTER TABLE ... ALTER COLUMN ... {action} EXPRESSION instead."));
        }
        return Err(report.into());
    }
    bind()
}

fn bind_identity(
    column: &catalog_types::column_history::ColumnDefinition,
    name: &[u8],
    change: parser::IdentityChange<'_>,
    table: &str,
    notices: &mut Notices,
) -> error::Result<Option<crate::AttributeChange>> {
    use parser::IdentityChange;
    let describe =
        |reason: &str| format!(r#"column "{}" of relation "{table}" {reason}"#, String::from_utf8_lossy(name));
    let invalid = |reason: &str| {
        sql_error::Diagnostic::error(sql_error::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, describe(reason))
    };
    let mut definition = column.identity.as_deref().copied();
    let mut sequence = None;
    match change {
        IdentityChange::Add(node) => {
            if definition.is_some() {
                return Err(invalid("is already an identity column").into());
            }
            let identity = crate::table::columns::bind_identity(node, column.data_type)
                .map_err(crate::types::column_error)?;
            if column.nullable {
                return Err(invalid("must be declared NOT NULL before identity can be added").into());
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
            use crate::table::columns::ColumnError;
            let identity = definition.as_mut().ok_or(catalog::Error::InvalidCatalog)?;
            let mut mode = node.identity_settings().filter(|(kind, _)| *kind == parser::NodeKind::IdentityMode);
            if let Some((_, always)) = mode.next() {
                if mode.next().is_some() {
                    return Err(crate::types::column_error(ColumnError::ConflictingAttributes));
                }
                identity.always = always != 0;
            }
            let mut settings =
                node.identity_settings().filter(|(kind, _)| *kind != parser::NodeKind::IdentityMode).peekable();
            if settings.peek().is_some() {
                let delta =
                    crate::table::columns::sequence_changes(settings).map_err(crate::types::column_error)?;
                if identity.sequence == catalog::Oid::INVALID {
                    // A sequence created by an earlier subcommand has no counter yet.
                    let kind = column.data_type;
                    identity.options = delta
                        .apply(kind, Some((kind, identity.options)))
                        .map_err(|e| crate::types::column_error(ColumnError::IdentityOptions(e)))?;
                } else {
                    sequence = Some(delta);
                }
            }
        }
    }
    Ok(Some(crate::AttributeChange::Identity { definition, sequence }))
}

/// A generation expression is a bound row expression. Coercing its result
/// preserves its original attribute and object references across renames.
pub(crate) fn bind_type(
    resolver: catalog::Resolver<'_, '_>,
    old: &catalog_types::column_history::ColumnDefinition,
    data_type: &parser::Node,
    collation: Option<&parser::Node>,
) -> error::Result<catalog_types::column_history::ColumnDefinition> {
    let mut next = crate::table::columns::bind_column_type(old.id, &old.name, data_type, true, true)
        .map_err(crate::types::column_error)?;
    next.storage.virtual_only = old.storage.virtual_only;
    crate::types::resolve_column_declaration(
        resolver,
        data_type,
        collation.map_or(&[], std::slice::from_ref),
        &mut next,
    )?;
    next.identity = old.identity.clone();
    if old.data_type == next.data_type && old.sql_type == next.sql_type && old.size == next.size {
        return Ok(next);
    }
    if let Some(identity) = next.identity.as_mut() {
        use crate::table::columns::ColumnError;
        if catalog_types::column_history::SequenceOptions::bounds(next.data_type).is_none() {
            return Err(crate::types::column_error(ColumnError::IdentityType));
        }
        identity.options = catalog_types::column_history::SequenceChanges::default()
            .apply(next.data_type, Some((old.data_type, identity.options)))
            .map_err(|e| crate::types::column_error(ColumnError::IdentityOptions(e)))?;
    }
    Ok(next)
}
