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
        ddl: Ddl<'_>,
        target: TableReference<'_>,
        columns: &[parser::Node],
        query: QuerySource<'_>,
        replace: bool,
        options: &[catalog::RelationOption<'_>],
        notices: &mut super::Notices,
    ) -> error::Result<()> {
        let access = self.read_access()?;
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
    pub(super) fn create_view_rule(&self, ddl: Ddl<'_>, rule: parser::ViewRuleSyntax<'_>) -> error::Result<()> {
        use catalog::{RuleOutput, TriggerEvent as Event};
        use crate::WriteKind;
        let tx = ddl.storage().transaction();
        let access = self.read_access()?;
        let resolver = access.resolver()?;
        let view = self.lookup_name(tx, TableReference {
            schema: rule.view.schema.map(parser::Node::as_text), name: rule.view.table.as_text(),
        })?;
        let owner = resolver.relation(view)?.ok_or(catalog::Error::TableNotFound)?;
        let schema = crate::rows::view_metadata(&owner)?;
        let action = rule.action;
        let target = binding::write_target(action).ok_or_else(sql_error::unsupported)?;
        let dest = self.lookup_name(tx, (&target.source).into())?;
        let table = resolver.relation(dest)?.ok_or(catalog::Error::TableNotFound)?;
        let columns = table.open()?.metadata();
        let event = match target.kind {
            WriteKind::Insert => Event::Insert,
            WriteKind::Update => Event::Update,
            WriteKind::Delete => Event::Delete,
        };
        let output = match rule.output {
            None => RuleOutput::None,
            Some(node) => match node.wildcard_path() {
                Some([]) => RuleOutput::Row,
                Some([name]) if name.as_text() == b"old" => RuleOutput::Old,
                Some([name]) if name.as_text() == b"new" => RuleOutput::New,
                _ => return Err(sql_error::unsupported()),
            },
        };
        let bind = |old: bool, expr: &parser::Node, usage| self.bind_row_expression(
            catalog::TableName { schema: view.schema, table: if old { "old" } else { "new" } },
            resolver, schema.clone(), expr, usage);
        let condition = rule.condition.map(|expr| bind(!matches!(event, Event::Insert),
            expr, ::ddl::ExpressionUse::Check)).transpose()?;
        let (key, assignments) = crate::rows::bind_view_action(
            action, event, &schema, &columns, |expr, usage| bind(false, expr, usage))?;
        ddl.create_view_rule(view, std::str::from_utf8(rule.name)?, dest, catalog::ViewRule {
            event, target: table.oid(), instead: rule.instead, key, assignments, condition, output,
        })
    }
}
