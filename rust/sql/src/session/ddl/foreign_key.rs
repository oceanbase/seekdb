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
use ::ddl::command::definition::ForeignKey;
use catalog::{ForeignKeySpec, ReferenceAction, TableName};

fn text(bytes: &[u8]) -> error::Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| sql_error::syntax())
}

impl Session {
    pub(super) fn add_foreign_keys(
        &self,
        ddl: &Ddl<'_>,
        child: TableName<'_>,
        keys: Vec<ForeignKey<'_>>,
    ) -> error::Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let snapshot = self.instance.engine().catalog_snapshot(ddl.storage().transaction())?;
        let resolver = self
            .instance
            .catalog()?
            .resolver(&snapshot)
            .with_search_path(self.search_path());
        for key in keys {
            ddl.add_foreign_key(child, bind(resolver, &key)?)?;
        }
        Ok(())
    }
}

pub(super) use ::ddl::command::definition::key_timing as timing;

pub(super) fn bind<'a>(
    resolver: catalog::Resolver<'_, 'a>,
    ForeignKey { inline, key }: &ForeignKey<'a>,
) -> error::Result<ForeignKeySpec<'a>> {
    if let Some((offset, message)) = key.conflicting_property {
        return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
            message).at_offset(offset).into());
    }
    let name = TableName {
        schema: key
            .parent
            .schema
            .map(|n| text(n.as_text()))
            .transpose()?
            .unwrap_or(""),
        table: text(key.parent.table.as_text())?,
    };
    let parent = resolver
        .relation(name)?
        .ok_or_else(|| sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_TABLE,
            format!(r#"relation "{}" does not exist"#, name.table)))?;
    let mut delete = None;
    let mut update = None;
    let mut delete_columns = Vec::new();
    for (event, action, offset, names) in key.actions() {
        if !names.is_empty() {
            if matches!(event, parser::ReferenceEvent::Update) {
                let action = if matches!(action, parser::ReferenceAction::SetNull) { "NULL" } else { "DEFAULT" };
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                    format!("a column list with SET {action} is only supported for ON DELETE actions"))
                    .at_offset(offset).into());
            }
            for column in names {
                let name = text(column.as_text())?;
                if !delete_columns.contains(&name) { delete_columns.push(name); }
            }
        }
        let dest = match event {
            parser::ReferenceEvent::Delete => &mut delete,
            parser::ReferenceEvent::Update => &mut update,
        };
        let action = match action {
            parser::ReferenceAction::NoAction => ReferenceAction::NoAction,
            parser::ReferenceAction::Restrict => ReferenceAction::Restrict,
            parser::ReferenceAction::Cascade => ReferenceAction::Cascade,
            parser::ReferenceAction::SetNull => ReferenceAction::SetNull,
            parser::ReferenceAction::SetDefault => ReferenceAction::SetDefault,
        };
        if dest.replace(action).is_some() {
            return Err(sql_error::syntax());
        }
    }
    let columns = inline
        .as_deref()
        .into_iter()
        .chain(key.columns())
        .map(|column| text(column).map(str::to_owned))
        .collect::<error::Result<_>>()?;
    Ok(ForeignKeySpec {
        delete_columns,
        match_full: key.match_full,
        timing: timing(key.timing),
        state: if !key.enforced {
            catalog::CheckState::NotEnforced
        } else if key.not_valid {
            catalog::CheckState::NotValid
        } else {
            catalog::CheckState::Validated
        },
        name: key.name.map(text).transpose()?,
        columns,
        referenced: parent.name(),
        referenced_columns: key
            .parent_columns()
            .map(text)
            .collect::<error::Result<_>>()?,
        update: update.unwrap_or(ReferenceAction::NoAction),
        delete: delete.unwrap_or(ReferenceAction::NoAction),
    })
}
