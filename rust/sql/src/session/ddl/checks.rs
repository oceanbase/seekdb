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
use ddl::CheckChange;

impl Session {
    pub(super) fn table_expressions<'a>(
        &'a self,
        owner: TableName<'a>,
        resolver: Resolver<'a, 'a>,
        generated: Vec<(&'a [u8], &'a parser::Node)>,
        checks: Vec<parser::CheckConstraintSyntax<'a>>,
    ) -> error::Result<ddl::TableExpressions<'a>> {
        Ok(ddl::TableExpressions {
            generated: self.prepare_generation(owner, resolver, generated),
            checks: checks
                .into_iter()
                .map(|check| self.prepare_check(owner, resolver, check))
                .collect::<error::Result<_>>()?,
        })
    }

    pub(super) fn prepare_generation<'a>(
        &'a self,
        owner: TableName<'a>,
        resolver: Resolver<'a, 'a>,
        declarations: Vec<(&'a [u8], &'a parser::Node)>,
    ) -> Vec<ddl::GeneratedColumn<'a>> {
        let generated = std::sync::Arc::new(
            declarations.iter().map(|(name, _)| *name).collect::<std::collections::BTreeSet<_>>(),
        );
        declarations
            .into_iter()
            .map(|(name, expression)| {
                let generated = generated.clone();
                ddl::GeneratedColumn {
                    name,
                    bind: Box::new(move |table, slot| {
                        let ty = table.codec().columns()[slot].column_type.sql_type.clone();
                        let mut metadata = table.metadata();
                        // A sibling declared in this statement is not in pg_attrdef yet.
                        for column in &mut metadata.columns {
                            column.generated |= generated.contains(column.name.as_slice());
                        }
                        self.bind_row_expression(
                            owner, resolver, metadata, expression,
                            ddl::ExpressionUse::Generated { ty, virtual_column: table.codec().is_virtual(slot) },
                        )
                    }),
                }
            })
            .collect()
    }

    pub(super) fn prepare_check<'a>(
        &'a self,
        name: TableName<'a>,
        resolver: Resolver<'a, 'a>,
        check: parser::CheckConstraintSyntax<'a>,
    ) -> error::Result<CheckChange<'a>> {
        if let Some(offset) = check.duplicate_enforcement {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::SYNTAX_ERROR,
                "multiple ENFORCED/NOT ENFORCED clauses not allowed",
            ).at_offset(offset).into());
        }
        let constraint = check
            .name
            .map(std::str::from_utf8)
            .transpose()
            .map_err(|_| sql_error::syntax())?;
        Ok(CheckChange::Add {
            name: constraint,
            state: if !check.enforced {
                catalog::CheckState::NotEnforced
            } else if check.not_valid {
                catalog::CheckState::NotValid
            } else {
                catalog::CheckState::Validated
            },
            no_inherit: check.no_inherit,
            bind: Box::new(move |table| {
                self.bind_row_expression(
                    name,
                    resolver,
                    table.metadata(),
                    check.expression,
                    ddl::ExpressionUse::Check,
                )
            }),
        })
    }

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
        let index = matches!(usage, ddl::ExpressionUse::Index | ddl::ExpressionUse::IndexPredicate);
        let value = binding::bind_row_expression(expression, table, name.table.as_bytes(), context, &lookup, usage)?;
        if index { Ok(resolver.prepare_index_expression(value)?) } else { Ok(value) }
    }
}
