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
use crate::session::environment::Environment;
use catalog::{Resolver, TableName};

impl Environment<'_> {
    pub(super) fn bind_row_expression(
        &self,
        name: TableName<'_>,
        resolver: Resolver<'_, '_>,
        table: catalog_types::Table,
        node: &parser::Node,
        usage: ddl::ExpressionUse,
    ) -> error::Result<query::Expr> {
        // A check or generation expression can reference the just-staged row type.
        let current;
        let resolver = if matches!(
            usage,
            ::ddl::ExpressionUse::Generated { .. }
                | ::ddl::ExpressionUse::Check
                | ::ddl::ExpressionUse::Policy
                | ::ddl::ExpressionUse::Filter
        ) {
            current = self.access()?;
            current.resolver()?
        } else {
            resolver
        };
        let context = Session::compile_settings_for(self.settings()).binding(name.schema.as_bytes(), false);
        let lookup = binding::state::Binder::simple(resolver);
        binding::bind_row_expression(node, table, name.table.as_bytes(), context, &lookup, usage)
    }
}
