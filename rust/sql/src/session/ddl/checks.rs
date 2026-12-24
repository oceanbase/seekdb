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

use super::Session;
use binding::state::Binder;
use catalog::{Resolver, TableName};

impl Session {
    pub(in crate::session) fn bind_row_expression(
        &self,
        name: TableName<'_>,
        resolver: Resolver<'_, '_>,
        table: catalog_types::Table,
        expression: &parser::Node,
        usage: ddl::ExpressionUse,
    ) -> error::Result<query::Expr> {
        // Self-referencing regclass literals must see the class just staged
        // by CREATE TABLE, including its namespace and search path.
        let snapshot;
        let resolver = if let (Some(tx), ddl::ExpressionUse::Generated { .. } | ddl::ExpressionUse::Check | ddl::ExpressionUse::Policy | ddl::ExpressionUse::Filter | ddl::ExpressionUse::CopyWhere)
            = (&self.active, &usage)
        {
            snapshot = self.instance.engine().catalog_snapshot(tx)?;
            self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path())
        } else {
            resolver
        };
        let lookup = Binder::simple(resolver);
        let context = self
            .compile_settings()
            .binding(name.schema.as_bytes(), false);
        binding::bind_row_expression(expression, table, name.table.as_bytes(), context, &lookup, usage)
    }
}
