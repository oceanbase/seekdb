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

mod join;
use super::{Ddl, Session};
use crate::{
    rows::table_name,
    select::{analyze_select, SelectPurpose},
    QuerySource, TableReference,
};
use std::collections::BTreeSet;

impl Session {
    pub(super) fn create_view(
        &self,
        ddl: &Ddl<'_>,
        target: TableReference<'_>,
        columns: &[parser::Node],
        query: QuerySource<'_>,
        replace: bool,
        options: &[catalog::RelationOption<'_>],
        notices: &mut super::Notices,
    ) -> error::Result<()> {
        let access = self.access_for(Some(ddl.storage().transaction()), None)?;
        let resolver = access.resolver()?;
        let mut name = resolver.creation_target(table_name(target)?)?;
        let mut tree = analyze_select(resolver, b"", query, SelectPurpose::View, || {
            Ok(&access)
        })?
        .query;
        if let Some((schema, kind, relation)) = resolver.temporary_view_dependency(name.schema, &tree)? {
            notices.detail(
                format!(r#"view "{}" will be a temporary view"#, name.table),
                format!("It depends on temporary {kind} {relation}."),
            );
            if target.schema.is_some() {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_TABLE_DEFINITION,
                    "cannot create temporary relation in non-temporary schema").into());
            }
            name.schema = schema;
        }
        if columns.len() > tree.projection.len() {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::SYNTAX_ERROR,
                "CREATE VIEW specifies more column names than columns",
            )
            .into());
        }
        // Explicit column names replace a prefix of the SELECT target list.
        for (target, alias) in tree.projection.iter_mut().zip(columns) {
            target.display_name = alias.as_text().to_vec().into();
            target.explicit_alias = true;
        }
        let mut names = BTreeSet::new();
        for target in &tree.projection {
            if !names.insert(target.display_name.as_ref()) {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::DUPLICATE_COLUMN,
                    format!(
                        "column \"{}\" specified more than once",
                        String::from_utf8_lossy(&target.display_name)
                    ),
                )
                .into());
            }
        }
        ddl.create_view(name, tree, replace, options)
    }
}

impl Session {
    pub(super) fn create_statement_rule(&self, ddl: &Ddl<'_>, rule: parser::StatementRuleSyntax<'_>, sql: &[u8]) -> error::Result<()> {
        use catalog::{StatementAction, TriggerEvent};
        use parser::NodeKind;
        let tx = ddl.storage().transaction();
        let access = self.access_for(Some(tx), None)?;
        let resolver = access.resolver()?;
        fn reference(t: parser::TableNameSyntax<'_>) -> TableReference<'_> {
            TableReference { schema: t.schema.map(parser::Node::as_text), name: t.table.as_text() }
        }
        let owner = self.lookup_name(tx, TableReference { schema: rule.relation.schema.map(parser::Node::as_text), name: rule.relation.table.as_text() })?;
        let relation = resolver.relation(owner)?.ok_or(catalog::Error::TableNotFound)?;
        if rule.name == b"_RETURN" {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_OBJECT_DEFINITION,
                "the _RETURN rule is reserved for the view definition").into());
        }
        // Keep whole-row view redirects on the native view path. They can
        // make even an otherwise read-only view insertable.
        if relation.is_view() && rule.event == NodeKind::Insert && rule.instead
            && !rule.replace && rule.condition.is_none() && rule.bound_actions
        {
            if let [action] = rule.actions {
                let projected = action.insert_projection_row();
                let action = projected.as_ref().unwrap_or(action);
                if let Some((dest, [])) = action.plain_values_target() {
                    if action.insert_value_rows().is_some_and(|mut rows| rows.len() == 1
                        && matches!(rows.next(), Some([e]) if matches!(e.wildcard_path(), Some([name]) if name.as_text() == b"new")))
                    {
                        let target = self.lookup_name(tx, (&dest).into())?;
                        return ddl.create_insert_rule(owner, std::str::from_utf8(rule.name)?, target, false, vec![], vec![]);
                    }
                }
            }
        }
        if rule.bound_actions || rule.actions.is_empty() && (relation.is_view() || relation.has_write_rules()?) {
            return self.create_dml_rule(ddl, rule, sql);
        }
        let source = relation.open()?;
        let event = match rule.event {
            NodeKind::Insert => TriggerEvent::Insert,
            NodeKind::Delete => TriggerEvent::Delete,
            NodeKind::Update => TriggerEvent::Update,
            _ => return Err(sql_error::syntax()),
        };
        let condition = if let Some(filter) = rule.condition {
            let old = event == TriggerEvent::Delete ||
                event == TriggerEvent::Update && filter.find_row_reference(b"old", |_| true).is_some();
            let image = catalog::TableName { schema: owner.schema, table: if old { "old" } else { "new" } };
            Some((old, self.bind_row_expression(image, resolver, source.metadata(), filter, ::ddl::ExpressionUse::Filter)?))
        } else { None };
        let mut actions = Vec::new();
        for action in rule.actions {
            let dest = || self.lookup_name(tx, reference(action.rule_action_target().ok_or_else(sql_error::syntax)?));
            actions.push(match action.kind() {
                NodeKind::Delete => StatementAction::DeleteAll(dest()?),
                NodeKind::Insert => StatementAction::InsertDefault(dest()?),
                NodeKind::Select => {
                    if event != TriggerEvent::Insert || !rule.instead || rule.actions.len() != 1 {
                        return Err(sql_error::unsupported());
                    }
                    let table = dest()?;
                    StatementAction::SelectColumn(table, resolver.rule_column_number(table, action.as_text())?,
                        std::str::from_utf8(action.as_text())?.to_owned())
                }
                _ => StatementAction::Notify(std::str::from_utf8(action.as_text())?.to_owned()),
            });
        }
        ddl.create_statement_rule(owner, std::str::from_utf8(rule.name)?, rule.replace, catalog::StatementRule {
            event, condition, instead: rule.instead, actions,
        })
    }

    pub(super) fn create_view_rule(&self, ddl: &Ddl<'_>, rule: parser::ViewRuleSyntax<'_>, sql: &[u8]) -> error::Result<()> {
        use catalog::{RuleOutput, TriggerEvent as Event};
        use crate::WriteKind;
        let tx = ddl.storage().transaction();
        let access = self.access_for(Some(ddl.storage().transaction()), None)?;
        let resolver = access.resolver()?;
        let view = self.lookup_name(tx, TableReference {
            schema: rule.view.schema.map(parser::Node::as_text), name: rule.view.table.as_text(),
        })?;
        let owner = resolver.relation(view)?.ok_or(catalog::Error::TableNotFound)?;
        let event = rule.action.kind();
        let bound = match event {
            parser::NodeKind::Insert if owner.is_view() => rule.select && rule.instead,
            // Keep projections of NEW without a target list on the row
            // path, which can consume the output of a writable CTE.
            parser::NodeKind::Insert => rule.condition.is_some() || rule.instead
                && (rule.action.insert_value_rows().is_some_and(|rows|
                    rows.flatten().any(|value| !value.references_rule_image(b"new")))
                    || rule.action.simple_insert_target()
                        .is_some_and(|(_, fields)| !fields.is_empty() && fields.iter().all(|f| f.column_path().is_some()))),
            // The action key can match more rows than the view predicate.
            parser::NodeKind::Delete => owner.is_view() && rule.instead && rule.condition.is_none()
                && rule.action.write_sources().is_empty(),
            _ => false,
        };
        if bound && rule.output.is_empty() && !rule.table_update {
            return self.create_dml_rule(ddl, parser::StatementRuleSyntax {
                replace: rule.replace, name: rule.name, relation: rule.view, event,
                instead: rule.instead, condition: rule.condition, actions: std::slice::from_ref(rule.action), bound_actions: true,
            }, sql);
        }
        let action = rule.action;
        for image in ["old", "new"] {
            let references = |node: &parser::Node| node.with_clause().definitions()
                .any(|cte| cte.query.references_rule_image(image.as_bytes()));
            if references(action) || action.insert_select().is_some_and(references) {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    format!("cannot refer to {} within WITH query", image.to_ascii_uppercase())).into());
            }
        }
        if let Some((target, None)) = action.default_insert() {
            if !owner.is_view() && !rule.table_update && rule.instead && rule.condition.is_none()
                && !action.with_clause().is_recursive() {
                let [output] = rule.output else { return Err(sql_error::unsupported()) };
                let [name] = output.column_path().ok_or_else(sql_error::unsupported)? else {
                    return Err(sql_error::unsupported());
                };
                let dest = self.lookup_name(tx, (&target).into())?;
                let table = resolver.relation(dest)?.ok_or(catalog::Error::TableNotFound)?;
                let columns = if table.is_view() { crate::rows::view_metadata(&table)? } else { table.open()?.metadata() };
                let output = resolver.rule_column_number(dest, name.as_text())?;
                let source = owner.open()?.metadata();
                let [only] = source.columns.as_slice() else { return Err(sql_error::unsupported()) };
                let field = columns.columns.iter().find(|c| c.name == name.as_text()).ok_or(catalog::Error::MissingColumn)?;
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
                    let name = self.lookup_name(tx, (&target).into())?;
                    let num = resolver.rule_column_number(name, col.as_text())?;
                    definitions.push((std::str::from_utf8(cte.name.as_text())?.to_owned(), name, num));
                }
                return ddl.create_statement_rule(view, std::str::from_utf8(rule.name)?, rule.replace, catalog::StatementRule {
                    event: Event::Insert, condition: None, instead: true,
                    actions: vec![catalog::StatementAction::InsertDefaults { definitions, target: dest, output }],
                });
            }
        }
        if !action.write_sources().is_empty() { return self.create_join_rule(ddl, rule, view); }
        let target = binding::write_target(action).ok_or_else(sql_error::unsupported)?;
        let dest = self.lookup_name(tx, (&target.source).into())?;
        let table = resolver.relation(dest)?.ok_or(catalog::Error::TableNotFound)?;
        let relation = (!table.is_view()).then(|| table.open()).transpose()?;
        let columns = match &relation {
            Some(table) => table.metadata(),
            None => crate::rows::view_metadata(&table)?,
        };
        if rule.table_update && matches!(target.kind, WriteKind::Insert) {
            if owner.is_view() || owner.oid() != table.oid()
                || !matches!(rule.output, [star] if matches!(star.wildcard_path(), Some([])))
            {
                return Err(sql_error::unsupported());
            }
            let (insert, fields) = super::rule::insert_action(resolver, &columns, &rule, |node, ty| {
                if node.find_column_reference(|_| true).is_some() { return Err(sql_error::unsupported()); }
                self.bind_row_expression(dest, resolver, columns.clone(), node, ::ddl::ExpressionUse::Assignment(ty))
            })?;
            let values = resolver.rule_update(table.oid(), insert.columns, fields.into_iter().map(|(_, value)| value).collect())?;
            return ddl.create_statement_rule(view, std::str::from_utf8(rule.name)?, rule.replace, catalog::StatementRule {
                event: Event::Delete, condition: None, instead: true,
                actions: vec![catalog::StatementAction::InsertReturning(dest, values)],
            });
        }
        if !owner.is_view() && !rule.table_update && rule.condition.is_none()
            && rule.output.is_empty() && matches!(target.kind, WriteKind::Insert)
        {
            let source = owner.open()?.metadata();
            let image = catalog::TableName { schema: view.schema, table: "new" };
            let (insert, fields) = super::rule::insert_action(resolver, &columns, &rule, |node, ty| {
                self.bind_row_expression(image, resolver, source.clone(), node, ::ddl::ExpressionUse::Assignment(ty))
            })?;
            return ddl.create_row_rule(view, std::str::from_utf8(rule.name)?, Some(dest), false,
                None, fields, Some(insert));
        }
        if owner.is_view() == rule.table_update { return Err(sql_error::unsupported()); }
        let schema = if rule.table_update { columns.clone() } else { crate::rows::view_metadata(&owner)? };
        let event = match target.kind {
            WriteKind::Insert => Event::Insert,
            WriteKind::Update => Event::Update,
            WriteKind::Delete => Event::Delete,
        };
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
                            if path.len() > 1 && !matches!(path, [table, _] if table.as_text() == dest.table.as_bytes()) {
                                return Err(sql_error::unsupported());
                            }
                            let name = path.last().ok_or_else(sql_error::unsupported)?.as_text();
                            fields.push(columns.columns.iter().find(|col| col.name == name)
                                .ok_or_else(|| sql_error::undefined_column(name))?);
                        }
                    }
                }
                for (i, (field, column)) in fields.iter().zip(&schema.columns).enumerate() {
                    let actual = &field.column_type.sql_type;
                    let required = &column.column_type.sql_type;
                    if actual.oid() != required.oid() {
                        let mut report = Diagnostic::error(SqlState::INVALID_OBJECT_DEFINITION,
                            format!(r#"RETURNING list's entry {} has different type from column "{}""#,
                                i + 1, std::str::from_utf8(&column.name)?));
                        report.detail = Some(format!("RETURNING list entry has type {}, but column has type {}.",
                            resolver.format_type(actual.oid(), None)?, resolver.format_type(required.oid(), None)?));
                        return Err(report.into());
                    }
                }
                if fields.len() != schema.columns.len() {
                    let count = if fields.len() > schema.columns.len() { "many" } else { "few" };
                    return Err(Diagnostic::error(SqlState::INVALID_OBJECT_DEFINITION,
                        format!("RETURNING list has too {count} entries")).into());
                }
                RuleOutput::Columns(fields.into_iter().map(|column| column.id).collect())
            }
        };
        let bind = |old: bool, expr: &parser::Node, usage| self.bind_row_expression(
            catalog::TableName { schema: view.schema, table: if old { "old" } else { "new" } },
            resolver, schema.clone(), expr, usage);
        if rule.table_update && rule.instead && !rule.replace && rule.condition.is_none()
            && rule.output.is_empty() && event == Event::Update
            && action.find_row_reference(b"old", |_| true).is_none()
            && action.find_row_reference(b"new", |_| true).is_none()
        {
            let update = super::rule::update_action(resolver, &columns, action, |expr, usage| {
                self.bind_row_expression(dest, resolver, columns.clone(), expr, usage)
            })?;
            return ddl.create_statement_rule(view, std::str::from_utf8(rule.name)?, rule.replace, catalog::StatementRule {
                event: Event::Delete, condition: None, instead: true,
                actions: vec![catalog::StatementAction::Update(dest, update)],
            });
        }
        let insert = rule.table_update && rule.condition.is_some();
        let (key, new_keys, assignments) = crate::rows::bind_view_action(
            action, event, if insert { b"new" } else { b"old" }, &schema, &columns,
            |expr, usage| bind(rule.table_update && !insert, expr, usage))?;
        if !new_keys.is_empty() && (rule.table_update || !rule.instead || rule.condition.is_some()
            || output != RuleOutput::None) {
            return Err(sql_error::unsupported());
        }
        if rule.table_update {
            let relation = relation.ok_or_else(sql_error::unsupported)?;
            // The EXISTS test and the UPDATE must identify the very same
            // row. Otherwise a single primary-key lookup is not equivalent.
            let (id, source) = key.ok_or_else(sql_error::unsupported)?;
            let field = columns.columns.iter().find(|c| c.id == id).ok_or_else(sql_error::unsupported)?;
            if id != source || owner.oid() != table.oid()
                // DELETE matches the original row image. INSERT's EXISTS
                // rewrite still relies on an unchanged lookup key.
                || insert && assignments.iter().any(|(dest, _)| *dest == id)
                || !field.column_type.sql_type.is_signed_integer() || relation.has_descendants()
                || if insert { (crate::write::PrimaryKeyLookup { column: id, value: 0 }).index(&relation).is_none() }
                    else { !crate::write::unique_rule_key(&relation, id) } {
                return Err(sql_error::unsupported());
            }
            let exists_alias = if let Some(condition) = rule.condition {
                let query = condition.exists_query().and_then(|q| q.as_query())
                    .filter(|q| q.has_only_projection_source_filter()).ok_or_else(sql_error::unsupported)?;
                let [src] = query.sources() else { return Err(sql_error::unsupported()) };
                let src = src.as_named_query_table().ok_or_else(sql_error::unsupported)?;
                let name = self.lookup_name(tx, TableReference {
                    schema: src.schema.map(parser::Node::as_text), name: src.name.as_text(),
                })?;
                let alias = src.alias.unwrap_or(src.name).as_text();
                let Some((parser::BinaryOperator::Equal, l, r)) = query.filter().and_then(|f| f.as_node().binary_expression())
                    else { return Err(sql_error::unsupported()) };
                let same = |node: &parser::Node, image: &[u8]| matches!(node.column_path(),
                    Some([row, col]) if row.as_text() == image && col.as_text() == field.name);
                if resolver.relation(name)?.is_none_or(|s| s.oid() != table.oid()) || alias == b"new"
                    || !same(l, alias) || !same(r, b"new") || src.sampling.is_some() || src.snapshot.is_some() {
                    return Err(sql_error::unsupported());
                }
                Some(std::str::from_utf8(alias)?.to_owned())
            } else { None };
            return ddl.create_view_rule(view, std::str::from_utf8(rule.name)?, dest, rule.replace, catalog::ViewRule {
                event: if insert { Event::Insert } else { Event::Delete }, target: table.oid(),
                instead: true, key, new_keys, assignments, condition: None, output, exists_alias,
            });
        }
        let condition = rule.condition.map(|expr| bind(!matches!(event, Event::Insert),
            expr, ::ddl::ExpressionUse::Filter)).transpose()?;
        ddl.create_view_rule(view, std::str::from_utf8(rule.name)?, dest, rule.replace, catalog::ViewRule {
            event, target: table.oid(), instead: rule.instead, key, new_keys, assignments, condition, output, exists_alias: None,
        })
    }
}
