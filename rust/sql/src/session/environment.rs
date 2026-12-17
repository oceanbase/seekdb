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

use super::{system_view, QueryRows, Session};
use crate::{rows::table_name, TableReference};
use sql_session::{SessionState, SettingScope};

pub(crate) fn search_path(state: &SessionState) -> catalog::SearchPath<'_> {
    catalog::SearchPath::new(state.path_names(), "root")
}

impl Session {
    pub(super) fn show_search_path(&self) -> QueryRows {
        let value = system_view::text(self.state.path_setting());
        (
            vec![system_view::column(b"search_path", sql_types::Oid::TEXT)],
            vec![vec![value]],
        )
    }

    pub(super) fn set_search_path(
        &mut self,
        names: &[parser::Node],
        local: bool,
    ) -> error::Result<()> {
        let mut path = Vec::with_capacity(names.len());
        for node in names {
            let value = std::str::from_utf8(node.as_text()).map_err(|_| sql_error::syntax())?;
            if value.contains('\0') {
                return Err(sql_error::syntax());
            }
            path.push(value.to_owned());
        }
        let scope = if local {
            SettingScope::Local
        } else {
            SettingScope::Session
        };
        self.state
            .set_search_path(path, scope, self.active.is_some());
        Ok(())
    }

    pub(super) fn existing_name<'a>(
        &'a self,
        source: TableReference<'a>,
    ) -> error::Result<catalog::TableName<'a>> {
        let name = table_name(source)?;
        let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self.instance.catalog()?.resolver(&snapshot);
        let relation = resolver
            .with_search_path(search_path(&self.state))
            .relation(name)?;
        relation
            .map(|r| r.name())
            .ok_or_else(|| catalog::Error::TableNotFound.into())
    }
}
