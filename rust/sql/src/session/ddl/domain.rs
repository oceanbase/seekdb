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

use crate::session::environment::Environment;
use catalog::{Resolver, TableName};

impl Environment<'_> {
    pub(super) fn bind_domain_predicate(
        &self, name: TableName<'_>, resolver: Resolver<'_, '_>, ty: &sql_types::SqlType,
        expression: &parser::Node,
    ) -> error::Result<query::Expr> {
        let scope = catalog_types::Table {
            id: catalog::Oid::INVALID,
            schema: name.schema.as_bytes().to_vec(),
            version: std::num::NonZeroU64::MIN,
            columns: vec![catalog_types::Column {
                id: 1,
                name: b"value".to_vec(),
                width: catalog_types::ColumnWidth::Default,
                visibility: catalog_types::ColumnVisibility::Visible,
                not_null_for_read: false,
                generated: false,
                auto_increment: false,
                column_type: binding::column_type(ty.base_type().clone(), true)?,
            }],
        };

        self.bind_row_expression(name, resolver, scope, expression, ddl::ExpressionUse::Check)
    }
}
