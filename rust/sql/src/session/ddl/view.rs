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
