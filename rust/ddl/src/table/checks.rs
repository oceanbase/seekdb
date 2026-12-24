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

use crate::host::Expressions;
use crate::CheckChange;
use catalog::{Resolver, TableName};

pub(crate) fn table_expressions<'a>(
    runtime: &'a impl Expressions,
    owner: TableName<'a>,
    resolver: Resolver<'a, 'a>,
    generated: Vec<(&'a [u8], &'a parser::Node)>,
    checks: Vec<parser::CheckConstraintSyntax<'a>>,
) -> error::Result<crate::TableExpressions<'a>> {
    Ok(crate::TableExpressions {
        generated: prepare_generation(runtime, owner, resolver, generated),
        checks: checks
            .into_iter()
            .map(|check| prepare_check(runtime, owner, resolver, check))
            .collect::<error::Result<_>>()?,
    })
}

pub(crate) fn prepare_generation<'a>(
    runtime: &'a impl Expressions,
    owner: TableName<'a>,
    resolver: Resolver<'a, 'a>,
    declarations: Vec<(&'a [u8], &'a parser::Node)>,
) -> Vec<crate::GeneratedColumn<'a>> {
    let generated = std::sync::Arc::new(
        declarations
            .iter()
            .map(|(name, _)| *name)
            .collect::<std::collections::BTreeSet<_>>(),
    );
    declarations
        .into_iter()
        .map(|(name, expression)| {
            let generated = generated.clone();
            crate::GeneratedColumn {
                name,
                bind: Box::new(move |table, slot| {
                    let ty = table.codec().columns()[slot].column_type.sql_type.clone();
                    let mut metadata = table.metadata();
                    // A sibling declared in this statement is not in pg_attrdef yet.
                    for column in &mut metadata.columns {
                        column.generated |= generated.contains(column.name.as_slice());
                    }
                    crate::expressions::bind_row(
                        runtime,
                        owner,
                        resolver,
                        metadata,
                        expression,
                        crate::ExpressionUse::Generated {
                            ty,
                            virtual_column: table.codec().is_virtual(slot),
                        },
                    )
                }),
            }
        })
        .collect()
}

pub(crate) fn prepare_check<'a>(
    runtime: &'a impl Expressions,
    name: TableName<'a>,
    resolver: Resolver<'a, 'a>,
    check: parser::CheckConstraintSyntax<'a>,
) -> error::Result<CheckChange<'a>> {
    if let Some(offset) = check.duplicate_enforcement {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::SYNTAX_ERROR,
            "multiple ENFORCED/NOT ENFORCED clauses not allowed",
        )
        .at_offset(offset)
        .into());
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
            crate::expressions::bind_row(
                runtime,
                name,
                resolver,
                table.metadata(),
                check.expression,
                crate::ExpressionUse::Check,
            )
        }),
    })
}
