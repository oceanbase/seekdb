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
use crate::catalog::{Parameters, Snapshot};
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

    fn prepare_generation<'a>(
        &'a self,
        owner: TableName<'a>,
        resolver: Resolver<'a, 'a>,
        declarations: Vec<(&'a [u8], &'a parser::Node)>,
    ) -> Vec<ddl::GeneratedColumn<'a>> {
        declarations
            .into_iter()
            .map(|(name, expression)| ddl::GeneratedColumn {
                name,
                bind: Box::new(move |table, slot| {
                    let ty = table.codec().columns()[slot].column_type.sql_type.clone();
                    let value = self.bind_row_expression(
                        owner,
                        resolver,
                        table.metadata(),
                        expression,
                        ddl::ExpressionUse::Assignment(ty),
                    )?;
                    if value
                        .exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable)
                    {
                        return Err(sql_error::Diagnostic::error(
                            sql_error::SqlState::INVALID_OBJECT_DEFINITION,
                            "generation expression is not immutable",
                        )
                        .into());
                    }
                    if table.codec().is_virtual(slot) {
                        if let Some(dependency) = value.virtual_dependency() {
                            let kind = match dependency {
                                query::VirtualDependency::Function => "function",
                                query::VirtualDependency::Type => "type",
                            };
                            let mut error = sql_error::Diagnostic::error(
                                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                                format!("generation expression uses user-defined {kind}"),
                            );
                            error.detail = Some(format!(
                                "Virtual generated columns that make use of user-defined {kind}s are not yet supported."
                            ));
                            if expression.span().start > 0 {
                                return Err(error.at_offset(expression.span().start).into());
                            }
                            return Err(error.into());
                        }
                    }
                    Ok(value)
                }),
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

    pub(super) fn bind_row_expression(
        &self,
        name: TableName<'_>,
        resolver: Resolver<'_, '_>,
        table: catalog_types::Table,
        expression: &parser::Node,
        usage: ddl::ExpressionUse,
    ) -> error::Result<query::Expr> {
        let lookup = Snapshot::new(
            |_: &catalog_types::TableName<'_>| Err(sql_error::unsupported()),
            Parameters::Simple,
            resolver,
        );
        let context = self
            .compile_settings()
            .binding(name.schema.as_bytes(), false);
        let value = binding::bind_row_expression(
            expression,
            table,
            name.table.as_bytes(),
            context,
            &lookup,
        )?;
        if value.contains_set_returning_call() {
            let location = match usage {
                ddl::ExpressionUse::Check => "check constraints",
                ddl::ExpressionUse::Policy => "policy expressions",
                ddl::ExpressionUse::Index | ddl::ExpressionUse::IndexPredicate => "index expressions",
                ddl::ExpressionUse::Statistics => "statistics expressions",
                ddl::ExpressionUse::Routine => "procedure expressions",
                ddl::ExpressionUse::Assignment(_) => "column expressions",
            };
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                format!("set-returning functions are not allowed in {location}"),
            ).into());
        }
        fn requires_session(expr: &query::Expr) -> bool {
            matches!(expr, query::Expr::Call { sql: Some(def), .. }
                if !matches!(def.body, query::FunctionBody::Expression(_)))
                || expr.any_child(requires_session)
        }
        // Constant PL predicates are folded by CREATE INDEX under the
        // owner's restricted session, before any row is processed.
        let foldable = matches!(usage, ddl::ExpressionUse::IndexPredicate)
            && !value.depends_on_row() && !value.uses_parameter();
        if !foldable && requires_session(&value) {
            return Err(sql_error::unsupported());
        }
        if let ddl::ExpressionUse::Assignment(ty) = usage {
            return binding::assignment_expression(&lookup, value, ty);
        }
        let index = matches!(usage, ddl::ExpressionUse::Index | ddl::ExpressionUse::IndexPredicate);
        let value = if index {
            resolver.prepare_index_expression(value)?
        } else {
            value
        };
        if index && value.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable)
        {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_OBJECT_DEFINITION,
                "functions in index expression must be marked IMMUTABLE",
            )
            .into());
        }
        if matches!(usage, ddl::ExpressionUse::Check | ddl::ExpressionUse::Policy)
            && !matches!(value, query::Expr::Null)
            && value.sql_type() != Some(sql_types::postgres::Oid::BOOL.sql_type())
        {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::DATATYPE_MISMATCH,
                if matches!(usage, ddl::ExpressionUse::Policy) {
                    "argument of POLICY must be type boolean"
                } else {
                    "argument of CHECK must be type boolean"
                },
            )
            .into());
        }

        Ok(value)
    }
}
