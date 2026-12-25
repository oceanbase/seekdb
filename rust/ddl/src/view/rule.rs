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

//! Bind OLD and NEW in stored rule definitions.

mod join;
use crate::host::Execution;

use crate::Ddl;
use parser::TableReference;

/// A VALUES action may produce several target rows for each NEW image.
/// Resolve each target once and bind every row to the same leaf types.
pub fn insert_action(
    resolver: catalog::Resolver<'_, '_>,
    dest: &catalog_types::Table,
    rule: &parser::ViewRuleSyntax<'_>,
    mut bind: impl FnMut(&parser::Node, sql_types::SqlType) -> error::Result<query::Expr>,
) -> error::Result<(catalog::RuleInsert, Vec<(bool, query::Expr)>)> {
    let (_, targets) = rule.action.simple_insert_target().ok_or_else(sql_error::unsupported)?;
    let rows = rule.action.insert_value_rows().ok_or_else(sql_error::unsupported)?;
    let mut columns = Vec::new();
    let mut types = Vec::new();
    let mut seen = std::collections::HashMap::new();
    for node in targets {
        let (id, path, ty) = assignment_target(resolver, dest, node)?;
        if seen.insert(id, path.is_empty()).is_some_and(|whole| whole || path.is_empty()) {
            return Err(sql_error::syntax());
        }
        columns.push((id, path));
        types.push(ty);
    }
    let mut fields = Vec::new();
    for row in rows {
        if columns.is_empty() && targets.is_empty() {
            for column in dest.columns.iter().take(row.len()) {
                columns.push((column.id, Vec::new()));
                types.push(column.column_type.sql_type.clone());
            }
        }
        if rule.instead
            && (!fields.is_empty()
                || !rule.table_update
                    && !row.iter().any(|expr| expr.find_row_reference(b"new", |_| true).is_some()))
        {
            return Err(sql_error::unsupported());
        }
        if row.len() != types.len() || row.is_empty() {
            return Err(sql_error::syntax());
        }
        for (expr, ty) in row.iter().zip(&types) {
            fields.push((false, bind(expr, ty.clone())?));
        }
    }
    Ok((
        catalog::RuleInsert { select: rule.select, instead: rule.instead, replace: rule.replace, columns },
        fields,
    ))
}

fn assignment_target(
    resolver: catalog::Resolver<'_, '_>,
    dest: &catalog_types::Table,
    node: &parser::Node,
) -> error::Result<(u64, Vec<catalog::RuleStep>, sql_types::SqlType)> {
    let (column, tail) = node.array_assignment_target().unwrap_or((node, &[]));
    let (name, fields) =
        column.column_path().and_then(|path| path.split_first()).ok_or_else(sql_error::unsupported)?;
    let col = dest
        .columns
        .iter()
        .find(|c| c.name == name.as_text())
        .ok_or_else(|| sql_error::undefined_column(name.as_text()))?;
    let mut ty = col.column_type.sql_type.clone();
    let mut path = Vec::new();
    for part in fields.iter().chain(tail) {
        let step = if part.kind() == parser::NodeKind::Ident {
            let attr = resolver
                .composite_slots(ty.base_type().oid())?
                .iter()
                .position(|field| field.as_ref().is_some_and(|(n, _)| n.as_bytes() == part.as_text()))
                .ok_or_else(|| sql_error::undefined_column(part.as_text()))?;
            catalog::RuleStep::Field(attr)
        } else {
            let literal = part
                .literal()
                .filter(|l| l.kind == parser::LiteralKind::Integer)
                .ok_or_else(sql_error::unsupported)?;
            catalog::RuleStep::Index(literal.integer.try_into()?)
        };
        ty = resolver.resolve_rule_path(ty, std::slice::from_ref(&step))?.assignment.target;
        path.push(step);
    }
    if col.generated {
        return Err(sql_error::unsupported());
    }
    Ok((col.id, path, ty))
}

/// An independent UPDATE has its own target namespace. OLD and NEW
/// references instead need the row-correlated rule machinery.
pub fn update_action(
    resolver: catalog::Resolver<'_, '_>,
    dest: &catalog_types::Table,
    action: &parser::Node,
    mut bind: impl FnMut(&parser::Node, crate::ExpressionUse) -> error::Result<query::Expr>,
) -> error::Result<catalog::RuleUpdate> {
    let update = action.as_update().ok_or_else(sql_error::unsupported)?;
    let mut seen = std::collections::HashMap::new();
    let mut columns = Vec::new();
    let mut expressions = Vec::new();
    for (node, value) in update.assignments() {
        let (id, path, ty) = assignment_target(resolver, dest, node)?;
        if seen.insert(id, path.is_empty()).is_some_and(|whole| whole || path.is_empty()) {
            return Err(sql_error::syntax());
        }
        columns.push((id, path));
        expressions.push(bind(value, crate::ExpressionUse::Assignment(ty))?);
    }
    if let Some(filter) = update.filter() {
        expressions.push(bind(filter.as_node(), crate::ExpressionUse::Filter)?);
    }
    Ok(resolver.rule_update(dest.id, columns, expressions)?)
}

pub(crate) fn create_statement_rule(
    runtime: &impl Execution,
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    resolver: catalog::Resolver<'_, '_>,
    rule: parser::StatementRuleSyntax<'_>,
) -> error::Result<()> {
    use catalog::{StatementAction, TriggerEvent};
    use parser::NodeKind;
    fn reference(t: parser::TableNameSyntax<'_>) -> TableReference<'_> {
        TableReference { schema: t.schema.map(parser::Node::as_text), name: t.table.as_text() }
    }
    let owner = ddl.lookup_name(reference(rule.relation))?;
    let source = resolver.relation(owner)?.ok_or(catalog::Error::TableNotFound)?.open()?;
    let event = match rule.event {
        NodeKind::Insert => TriggerEvent::Insert,
        NodeKind::Delete => TriggerEvent::Delete,
        NodeKind::Update => TriggerEvent::Update,
        _ => return Err(sql_error::syntax()),
    };
    let condition = if let Some(filter) = rule.condition {
        let old = event == TriggerEvent::Delete
            || event == TriggerEvent::Update && filter.find_row_reference(b"old", |_| true).is_some();
        let image = catalog::TableName { schema: owner.schema, table: if old { "old" } else { "new" } };
        Some((
            old,
            crate::expressions::bind_row(
                runtime,
                image,
                resolver,
                source.metadata(),
                filter,
                crate::ExpressionUse::Filter,
            )?,
        ))
    } else {
        None
    };
    let mut actions = Vec::new();
    for action in rule.actions {
        let dest = || ddl.lookup_name(reference(action.rule_action_target().ok_or_else(sql_error::syntax)?));
        actions.push(match action.kind() {
            NodeKind::Delete => StatementAction::DeleteAll(dest()?),
            NodeKind::Insert => StatementAction::InsertDefault(dest()?),
            NodeKind::Select => {
                if event != TriggerEvent::Insert || !rule.instead || rule.actions.len() != 1 {
                    return Err(sql_error::unsupported());
                }
                let table = dest()?;
                StatementAction::SelectColumn(
                    table,
                    resolver.rule_column_number(table, action.as_text())?,
                    std::str::from_utf8(action.as_text())?.to_owned(),
                )
            }
            _ => StatementAction::Notify(std::str::from_utf8(action.as_text())?.to_owned()),
        });
    }
    ddl.create_statement_rule(
        owner,
        std::str::from_utf8(rule.name)?,
        rule.replace,
        catalog::StatementRule { event, condition, instead: rule.instead, actions },
    )
}

pub(crate) fn create_view_rule(
    runtime: &impl Execution,
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    resolver: catalog::Resolver<'_, '_>,
    rule: parser::ViewRuleSyntax<'_>,
) -> error::Result<()> {
    use catalog::{RuleOutput, TriggerEvent as Event};
    let view = ddl.lookup_name(TableReference {
        schema: rule.view.schema.map(parser::Node::as_text),
        name: rule.view.table.as_text(),
    })?;
    let owner = resolver.relation(view)?.ok_or(catalog::Error::TableNotFound)?;
    let action = rule.action;
    for image in ["old", "new"] {
        let references = |node: &parser::Node| {
            node.with_clause().definitions().any(|cte| cte.query.references_rule_image(image.as_bytes()))
        };
        if references(action) || action.insert_select().is_some_and(references) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                format!("cannot refer to {} within WITH query", image.to_ascii_uppercase()),
            )
            .into());
        }
    }
    if let Some((target, None)) = action.default_insert() {
        if !owner.is_view()
            && !rule.table_update
            && rule.instead
            && rule.condition.is_none()
            && !action.with_clause().is_recursive()
        {
            let [output] = rule.output else { return Err(sql_error::unsupported()) };
            let [name] = output.column_path().ok_or_else(sql_error::unsupported)? else {
                return Err(sql_error::unsupported());
            };
            let dest = ddl.lookup_name((&target).into())?;
            let table = resolver.relation(dest)?.ok_or(catalog::Error::TableNotFound)?;
            let columns = if table.is_view() { binding::catalog::view_metadata(&table)? } else { table.open()?.metadata() };
            let output = resolver.rule_column_number(dest, name.as_text())?;
            let source = owner.open()?.metadata();
            let [only] = source.columns.as_slice() else { return Err(sql_error::unsupported()) };
            let field =
                columns.columns.iter().find(|c| c.name == name.as_text()).ok_or(catalog::Error::MissingColumn)?;
            if only.column_type.sql_type.oid() != field.column_type.sql_type.oid() {
                return Err(sql_error::unsupported());
            }
            let mut definitions = Vec::new();
            for cte in action.with_clause().definitions() {
                let Some((target, Some(expr))) = cte.query.default_insert() else {
                    return Err(sql_error::unsupported());
                };
                if cte.query.has_command_with() || cte.search.is_some() || cte.cycle.is_some() {
                    return Err(sql_error::unsupported());
                }
                let [col] = expr.column_path().ok_or_else(sql_error::unsupported)? else {
                    return Err(sql_error::unsupported());
                };
                let name = ddl.lookup_name((&target).into())?;
                let num = resolver.rule_column_number(name, col.as_text())?;
                definitions.push((std::str::from_utf8(cte.name.as_text())?.to_owned(), name, num));
            }
            return ddl.create_statement_rule(
                view,
                std::str::from_utf8(rule.name)?,
                rule.replace,
                catalog::StatementRule {
                    event: Event::Insert,
                    condition: None,
                    instead: true,
                    actions: vec![catalog::StatementAction::InsertDefaults { definitions, target: dest, output }],
                },
            );
        }
    }
    if !action.write_sources().is_empty() {
        return join::create_join_rule(runtime, ddl, resolver, rule, view);
    }
    let target = binding::write_target(action).ok_or_else(sql_error::unsupported)?;
    let event = match target.kind {
        binding::WriteKind::Insert => Event::Insert,
        binding::WriteKind::Update => Event::Update,
        binding::WriteKind::Delete => Event::Delete,
    };
    let dest = ddl.lookup_name((&target.source).into())?;
    let table = resolver.relation(dest)?.ok_or(catalog::Error::TableNotFound)?;
    let relation = (!table.is_view()).then(|| table.open()).transpose()?;
    let columns = match &relation {
        Some(table) => table.metadata(),
        None => binding::catalog::view_metadata(&table)?,
    };
    if rule.table_update && matches!(event, Event::Insert) {
        if owner.is_view()
            || owner.oid() != table.oid()
            || !matches!(rule.output, [star] if matches!(star.wildcard_path(), Some([])))
        {
            return Err(sql_error::unsupported());
        }
        let (insert, fields) = insert_action(resolver, &columns, &rule, |node, ty| {
            if node.find_column_reference(|_| true).is_some() {
                return Err(sql_error::unsupported());
            }
            crate::expressions::bind_row(
                runtime,
                dest,
                resolver,
                columns.clone(),
                node,
                crate::ExpressionUse::Assignment(ty),
            )
        })?;
        let values = resolver.rule_update(
            table.oid(),
            insert.columns,
            fields.into_iter().map(|(_, value)| value).collect(),
        )?;
        return ddl.create_statement_rule(
            view,
            std::str::from_utf8(rule.name)?,
            rule.replace,
            catalog::StatementRule {
                event: Event::Delete,
                condition: None,
                instead: true,
                actions: vec![catalog::StatementAction::InsertReturning(dest, values)],
            },
        );
    }
    if !owner.is_view()
        && !rule.table_update
        && rule.condition.is_none()
        && rule.output.is_empty()
        && matches!(event, Event::Insert)
    {
        let source = owner.open()?.metadata();
        let image = catalog::TableName { schema: view.schema, table: "new" };
        let (insert, fields) = insert_action(resolver, &columns, &rule, |node, ty| {
            crate::expressions::bind_row(
                runtime,
                image,
                resolver,
                source.clone(),
                node,
                crate::ExpressionUse::Assignment(ty),
            )
        })?;
        return ddl.create_row_rule(
            view,
            std::str::from_utf8(rule.name)?,
            Some(dest),
            false,
            None,
            fields,
            Some(insert),
        );
    }
    if owner.is_view() == rule.table_update {
        return Err(sql_error::unsupported());
    }
    let schema = if rule.table_update { columns.clone() } else { binding::catalog::view_metadata(&owner)? };
    let image = match rule.output {
        [node] => node.wildcard_path(),
        _ => None,
    };
    let output = match image {
        _ if rule.output.is_empty() => RuleOutput::None,
        Some([]) if rule.table_update => RuleOutput::Row,
        _ if rule.table_update => return Err(sql_error::unsupported()),
        Some([name]) if name.as_text() == b"old" => RuleOutput::Old,
        Some([name]) if name.as_text() == b"new" => RuleOutput::New,
        _ => {
            use sql_error::{Diagnostic, SqlState};
            let mut fields = Vec::new();
            for node in rule.output {
                match node.wildcard_path() {
                    Some([]) => fields.extend(&columns.columns),
                    Some([name]) if name.as_text() == dest.table.as_bytes() => fields.extend(&columns.columns),
                    Some(_) => return Err(sql_error::unsupported()),
                    None => {
                        let path = node.column_path().ok_or_else(sql_error::unsupported)?;
                        if path.len() > 1
                            && !matches!(path, [table, _] if table.as_text() == dest.table.as_bytes())
                        {
                            return Err(sql_error::unsupported());
                        }
                        let name = path.last().ok_or_else(sql_error::unsupported)?.as_text();
                        fields.push(
                            columns
                                .columns
                                .iter()
                                .find(|col| col.name == name)
                                .ok_or_else(|| sql_error::undefined_column(name))?,
                        );
                    }
                }
            }
            for (i, (field, column)) in fields.iter().zip(&schema.columns).enumerate() {
                let actual = &field.column_type.sql_type;
                let required = &column.column_type.sql_type;
                if actual.oid() != required.oid() {
                    let mut report = Diagnostic::error(
                        SqlState::INVALID_OBJECT_DEFINITION,
                        format!(
                            r#"RETURNING list's entry {} has different type from column "{}""#,
                            i + 1,
                            std::str::from_utf8(&column.name)?
                        ),
                    );
                    report.detail = Some(format!(
                        "RETURNING list entry has type {}, but column has type {}.",
                        resolver.format_type(actual.oid(), None)?,
                        resolver.format_type(required.oid(), None)?
                    ));
                    return Err(report.into());
                }
            }
            if fields.len() != schema.columns.len() {
                let count = if fields.len() > schema.columns.len() { "many" } else { "few" };
                return Err(Diagnostic::error(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    format!("RETURNING list has too {count} entries"),
                )
                .into());
            }
            RuleOutput::Columns(fields.into_iter().map(|column| column.id).collect())
        }
    };
    let bind = |old: bool, expr: &parser::Node, usage| {
        crate::expressions::bind_row(
            runtime,
            catalog::TableName { schema: view.schema, table: if old { "old" } else { "new" } },
            resolver,
            schema.clone(),
            expr,
            usage,
        )
    };
    if rule.table_update
        && rule.instead
        && !rule.replace
        && rule.condition.is_none()
        && rule.output.is_empty()
        && event == Event::Update
        && action.find_row_reference(b"old", |_| true).is_none()
        && action.find_row_reference(b"new", |_| true).is_none()
    {
        let update = update_action(resolver, &columns, action, |expr, usage| {
            crate::expressions::bind_row(runtime, dest, resolver, columns.clone(), expr, usage)
        })?;
        return ddl.create_statement_rule(
            view,
            std::str::from_utf8(rule.name)?,
            rule.replace,
            catalog::StatementRule {
                event: Event::Delete,
                condition: None,
                instead: true,
                actions: vec![catalog::StatementAction::Update(dest, update)],
            },
        );
    }
    let insert = rule.table_update && rule.condition.is_some();
    let (key, new_keys, assignments) = bind_view_action(
        action,
        event,
        if insert { b"new" } else { b"old" },
        &schema,
        &columns,
        |expr, usage| bind(rule.table_update && !insert, expr, usage),
    )?;
    if !new_keys.is_empty()
        && (rule.table_update || !rule.instead || rule.condition.is_some() || output != RuleOutput::None)
    {
        return Err(sql_error::unsupported());
    }
    if rule.table_update {
        let relation = relation.ok_or_else(sql_error::unsupported)?;
        // The EXISTS test and the UPDATE must identify the very same
        // row. Otherwise a single primary-key lookup is not equivalent.
        let (id, source) = key.ok_or_else(sql_error::unsupported)?;
        let field = columns.columns.iter().find(|c| c.id == id).ok_or_else(sql_error::unsupported)?;
        let probe = if insert { relation.primary_probe(id) } else { relation.immediate_unique_probe(id) };
        if id != source || owner.oid() != table.oid()
            // DELETE matches the original row image. INSERT's EXISTS
            // rewrite still relies on an unchanged lookup key.
            || insert && assignments.iter().any(|(dest, _)| *dest == id)
            || !field.column_type.sql_type.is_signed_integer() || relation.has_descendants()
            || probe.is_none()
        {
            return Err(sql_error::unsupported());
        }
        let exists_alias = if let Some(condition) = rule.condition {
            let query = condition
                .exists_query()
                .and_then(|q| q.as_query())
                .filter(|q| q.has_only_projection_source_filter())
                .ok_or_else(sql_error::unsupported)?;
            let [src] = query.sources() else { return Err(sql_error::unsupported()) };
            let src = src.as_named_query_table().ok_or_else(sql_error::unsupported)?;
            let name = ddl.lookup_name(TableReference {
                schema: src.schema.map(parser::Node::as_text),
                name: src.name.as_text(),
            })?;
            let alias = src.alias.unwrap_or(src.name).as_text();
            let Some((parser::BinaryOperator::Equal, l, r)) =
                query.filter().and_then(|f| f.as_node().binary_expression())
            else {
                return Err(sql_error::unsupported());
            };
            let same = |node: &parser::Node, image: &[u8]| {
                matches!(node.column_path(),
                Some([row, col]) if row.as_text() == image && col.as_text() == field.name)
            };
            if resolver.relation(name)?.is_none_or(|s| s.oid() != table.oid())
                || alias == b"new"
                || !same(l, alias)
                || !same(r, b"new")
                || src.sampling.is_some()
                || src.snapshot.is_some()
            {
                return Err(sql_error::unsupported());
            }
            Some(std::str::from_utf8(alias)?.to_owned())
        } else {
            None
        };
        return ddl.create_view_rule(
            view,
            std::str::from_utf8(rule.name)?,
            dest,
            rule.replace,
            catalog::ViewRule {
                event: if insert { Event::Insert } else { Event::Delete },
                target: table.oid(),
                instead: true,
                key,
                new_keys,
                assignments,
                condition: None,
                output,
                exists_alias,
            },
        );
    }
    let condition = rule
        .condition
        .map(|expr| bind(!matches!(event, Event::Insert), expr, crate::ExpressionUse::Filter))
        .transpose()?;
    ddl.create_view_rule(
        view,
        std::str::from_utf8(rule.name)?,
        dest,
        rule.replace,
        catalog::ViewRule {
            event,
            target: table.oid(),
            instead: rule.instead,
            key,
            new_keys,
            assignments,
            condition,
            output,
            exists_alias: None,
        },
    )
}

/// Bind a key-preserving rule action against the view's NEW tuple.
fn bind_view_action(
    action: &parser::Node,
    event: catalog::TriggerEvent,
    key_image: &[u8],
    schema: &catalog_types::Table,
    columns: &catalog_types::Table,
    bind: impl Fn(&parser::Node, crate::ExpressionUse) -> error::Result<query::Expr>,
) -> error::Result<(Option<(u64, u64)>, Vec<(u64, u64)>, Vec<(u64, query::Expr)>)> {
    use catalog::TriggerEvent as Event;
    let column = |field: &parser::Node| -> error::Result<&catalog_types::Column> {
        let name = field.column_path().and_then(|p| p.last()).ok_or_else(sql_error::unsupported)?.as_text();
        columns.columns.iter().find(|col| col.name == name).ok_or_else(|| sql_error::undefined_column(name))
    };
    let mut assignments = Vec::new();
    let mut assign = |dest: &catalog_types::Column, expr: &parser::Node| -> error::Result<()> {
        if dest.generated || assignments.iter().any(|(id, _)| *id == dest.id) {
            return Err(sql_error::unsupported());
        }
        let expr = bind(expr, crate::ExpressionUse::Assignment(dest.column_type.sql_type.clone()))?;
        assignments.push((dest.id, expr));
        Ok(())
    };
    let filter = match event {
        Event::Insert => {
            let (_, names) = action.plain_values_target().ok_or_else(sql_error::unsupported)?;
            let mut rows = action.insert_value_rows().ok_or_else(sql_error::unsupported)?;
            let row = rows.next().ok_or_else(sql_error::unsupported)?;
            if rows.next().is_some() {
                return Err(sql_error::unsupported());
            }
            let mut index = 0;
            let mut append = |expr: &parser::Node| -> error::Result<()> {
                let dest = if names.is_empty() {
                    columns.columns.get(index).ok_or_else(sql_error::unsupported)?
                } else {
                    column(names.get(index).ok_or_else(sql_error::unsupported)?)?
                };
                index += 1;
                assign(dest, expr)
            };
            for expr in row {
                if matches!(expr.wildcard_path(), Some([name]) if name.as_text() == b"new") {
                    for source in &schema.columns {
                        let field = expr
                            .wildcard_field(std::str::from_utf8(&source.name)?)
                            .ok_or_else(sql_error::unsupported)?;
                        append(&field)?;
                    }
                } else {
                    append(expr)?;
                }
            }
            if !names.is_empty() && names.len() != index {
                return Err(sql_error::unsupported());
            }
            None
        }
        Event::Update => {
            let update = action.as_update().ok_or_else(sql_error::unsupported)?;
            for (name, expr) in update.assignments() {
                assign(column(name)?, expr)?;
            }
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
                pending.extend([right, left]);
                continue;
            }
            if !matches!(op, parser::BinaryOperator::Equal) {
                return Err(sql_error::unsupported());
            }
            let Some([image, name]) = right.column_path() else { return Err(sql_error::unsupported()) };
            let id = schema
                .columns
                .iter()
                .find(|c| c.name == name.as_text())
                .ok_or_else(|| sql_error::undefined_column(name.as_text()))?
                .id;
            let pair = (column(left)?.id, id);
            if image.as_text() == key_image && key.is_none() && new_keys.is_empty() {
                key = Some(pair);
            } else if image.as_text() == b"new"
                && key_image == b"old"
                && key.is_none()
                && event == Event::Update
                && matches!(left.column_path(), Some([_]))
                && !new_keys.iter().any(|&(_, field)| field == id)
            {
                new_keys.push(pair);
            } else {
                return Err(sql_error::unsupported());
            }
        }
    }
    Ok((key, new_keys, assignments))
}

fn image_expression(node: &parser::Node) -> Option<catalog::ImageExpression> {
    use parser::BinaryOperator::*;
    use sql_types::postgres::Comparison;
    let image = |value: &parser::Node| match value.column_path()? {
        [name] if name.as_text() == b"old" => Some(true),
        [name] if name.as_text() == b"new" => Some(false),
        _ => None,
    };
    if let Some(old) = image(node) {
        return Some(catalog::ImageExpression::Row { old });
    }
    let (op, left, right) = node.binary_expression()?;
    let op = match op {
        Equal => Comparison::Eq,
        NotEqual => Comparison::Ne,
        Less => Comparison::Lt,
        LessEqual => Comparison::Le,
        Greater => Comparison::Gt,
        GreaterEqual => Comparison::Ge,
        _ => return None,
    };
    let (a, b) = (left.row_expression()?, right.row_expression()?);
    if a.len() != b.len() || a.is_empty() {
        return None;
    }
    let pairs = a.iter().zip(b).map(|(x, y)| Some((image(x)?, image(y)?))).collect::<Option<_>>()?;
    Some(catalog::ImageExpression::Compare { op, pairs })
}

pub(crate) fn row(
    runtime: &impl Execution,
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    rule: RowRule<'_>,
    notices: &mut crate::notices::Notices,
) -> error::Result<&'static str> {
    use crate::notices::member_owner;
use binding::declaration::table_name;
    let RowRule { update, view, name, target, if_exists, values, row_rule, delete_column, cascade } = rule;
    let snapshot = ddl.storage.view()?;
    let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
    if let Some(owner) = member_owner(resolver, table_name(view)?, if_exists, notices)? {
        if row_rule && update && target.is_some() && resolver.relation(owner)?.is_some_and(|r| r.is_view()) {
            let target = target.map(|table| ddl.lookup_name(table)).transpose()?;
            let images = values
                .iter()
                .map(|node| image_expression(node))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(sql_error::unsupported)?;
            ddl.create_insert_rule(owner, name, target.ok_or_else(sql_error::invalid_row)?, true, vec![], images)?;
        } else if row_rule {
            let relation = resolver.relation(owner)?.ok_or(catalog::Error::TableNotFound)?;
            let source = if relation.is_view() {
                binding::catalog::view_metadata(&relation)?
            } else {
                runtime.table(view)?.metadata()
            };
            let dest = target.map(|t| runtime.table(t)).transpose()?;
            let columns = dest.as_ref().map(|relation| relation.metadata());
            let mut fields = Vec::new();
            let mut bind = |expr: &parser::Node| -> error::Result<()> {
                let idx = fields.len();
                let old = delete_column.is_some() || update && expr.find_row_reference(b"old", |_| true).is_some();
                let image = catalog::TableName { schema: owner.schema, table: if old { "old" } else { "new" } };
                let usage = if let Some(columns) = &columns {
                    let column = if let Some(field) = delete_column {
                        let col = columns
                            .columns
                            .iter()
                            .find(|c| c.name == field.as_bytes())
                            .ok_or_else(|| sql_error::undefined_column(field.as_bytes()))?;
                        if !col.column_type.sql_type.is_signed_integer() {
                            return Err(sql_error::unsupported());
                        }
                        col
                    } else {
                        columns.columns.get(idx).ok_or_else(sql_error::unsupported)?
                    };
                    crate::ExpressionUse::Assignment(column.column_type.sql_type.clone())
                } else {
                    crate::ExpressionUse::Filter
                };
                let value = crate::expressions::bind_row(runtime, image, resolver, source.clone(), expr, usage)?;
                fields.push((old, value));
                Ok(())
            };
            for expr in values {
                if matches!(expr.wildcard_path(), Some([name]) if name.as_text()==b"new" || update && name.as_text()==b"old")
                {
                    for field in &source.columns {
                        let node = expr
                            .wildcard_field(std::str::from_utf8(&field.name)?)
                            .ok_or_else(sql_error::unsupported)?;
                        bind(&node)?;
                    }
                } else {
                    bind(expr)?;
                }
            }
            let dest = dest.as_ref().map(|t| catalog::TableName { schema: &t.schema_name, table: &t.name });
            if relation.is_view() && !update && delete_column.is_none() {
                let table = dest.ok_or_else(sql_error::unsupported)?;
                let columns = columns.ok_or_else(sql_error::unsupported)?;
                let assignments =
                    columns.columns.iter().zip(fields).map(|(column, (_, value))| (column.id, value)).collect();
                ddl.create_view_rule(
                    owner,
                    name,
                    table,
                    false,
                    catalog::ViewRule {
                        exists_alias: None,
                        event: catalog::TriggerEvent::Insert,
                        instead: false,
                        target: resolver.relation(table)?.ok_or(catalog::Error::TableNotFound)?.oid(),
                        key: None,
                        new_keys: Vec::new(),
                        assignments,
                        condition: None,
                        output: catalog::RuleOutput::None,
                    },
                )?;
            } else {
                ddl.create_row_rule(owner, name, dest, update, delete_column, fields, None)?;
            }
        } else {
            let target = target.map(|table| ddl.lookup_name(table)).transpose()?;
            let mut expressions = Vec::new();
            if !values.is_empty() {
                let table = runtime.table(view)?;
                let metadata = table.metadata();
                let new = catalog::TableName { schema: owner.schema, table: "new" };
                for (idx, expr) in values.iter().enumerate() {
                    let column = metadata.columns.get(idx).ok_or_else(sql_error::unsupported)?;
                    expressions.push(crate::expressions::bind_row(
                        runtime,
                        new,
                        resolver,
                        metadata.clone(),
                        expr,
                        crate::ExpressionUse::Assignment(column.column_type.sql_type.clone()),
                    )?);
                }
            }
            let result = match target {
                Some(dest) => ddl.create_insert_rule(owner, name, dest, update, expressions, vec![]),
                None => ddl.drop_rule(
                    owner,
                    name,
                    if cascade { catalog::DropBehavior::Cascade } else { catalog::DropBehavior::Restrict },
                ),
            };
            if let Err(error) = result {
                if let (Some(e @ catalog::Error::MissingRule(..)), true) = (error.downcast_ref(), if_exists) {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, format!("{e}, skipping")));
                } else {
                    return Err(error);
                }
            }
        }
    }
    Ok(if row_rule || target.is_some() { "CREATE RULE" } else { "DROP RULE" })
}

pub(crate) struct RowRule<'sql> {
    pub(crate) cascade: bool,
    pub(crate) row_rule: bool,
    pub(crate) delete_column: Option<&'sql str>,
    pub(crate) values: &'sql [parser::Node],
    pub(crate) if_exists: bool,
    pub(crate) update: bool,
    pub(crate) view: TableReference<'sql>,
    pub(crate) name: &'sql str,
    pub(crate) target: Option<TableReference<'sql>>,
}
