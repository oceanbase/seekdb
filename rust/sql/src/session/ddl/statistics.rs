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

use super::{Ddl, Notices, Session, table_name};
use parser::{StatisticsCommand, TableNameSyntax};
use sql_error::SqlState;

fn reference(name: TableNameSyntax<'_>) -> crate::TableReference<'_> {
    crate::TableReference {
        schema: name.schema.map(parser::Node::as_text),
        name: name.table.as_text(),
    }
}

fn string(bytes: &[u8]) -> error::Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| sql_error::syntax())
}

impl Session {
    pub(super) fn statistics(
        &self,
        ddl: &Ddl<'_>,
        cmd: StatisticsCommand<'_>,
        notices: &mut Notices,
    ) -> error::Result<&'static str> {
        let access = self.read_access()?;
        let resolver = access.resolver()?;
        let resolve = |syntax: TableNameSyntax<'_>| -> error::Result<catalog::Oid> {
            let name = table_name(reference(syntax))?;
            Ok(resolver.statistics_oid(name)?.ok_or_else(|| {
                catalog::Error::MissingMember("statistics object", name.table.into())
            })?)
        };
        match cmd {
            StatisticsCommand::Create {
                table,
                name,
                kinds,
                items,
                if_absent,
            } => {
                let table = access.table(reference(table))?;
                let target = catalog::TableName {
                    schema: &table.schema_name,
                    table: &table.name,
                };
                let name = match name {
                    Some(n) => Some(resolver.creation_target(table_name(reference(n))?)?),
                    None => None,
                };
                let kinds = kinds
                    .iter()
                    .map(|k| string(k.as_text()))
                    .collect::<error::Result<Vec<_>>>()?;
                let items = items
                    .iter()
                    .map(|item| {
                        self.bind_row_expression(
                            target,
                            resolver,
                            table.metadata(),
                            item,
                            ::ddl::ExpressionUse::Statistics,
                        )
                    })
                    .collect::<error::Result<Vec<_>>>()?;
                let definition = catalog::StatisticsDefinition {
                    name,
                    if_absent,
                    items,
                    kinds: &kinds,
                };
                if !ddl.create_statistics(target, table.version(), definition)? {
                    let label = name.ok_or(catalog::Error::InvalidCatalog)?.table;
                    notices.push((
                        SqlState::DUPLICATE_OBJECT,
                        format!(r#"statistics object "{label}" already exists, skipping"#),
                    ));
                }
                Ok("CREATE STATISTICS")
            }
            StatisticsCommand::Drop {
                names,
                if_exists,
                cascade,
            } => {
                let mut ids = Vec::new();
                for node in names {
                    let name = table_name(reference(TableNameSyntax::from_relation(node)))?;
                    match resolver.statistics_oid(name)? {
                        Some(id) => ids.push(id),
                        None if if_exists => notices.push((
                            SqlState::SUCCESSFUL_COMPLETION,
                            format!(
                                r#"statistics object "{}" does not exist, skipping"#,
                                name.table
                            ),
                        )),
                        None => {
                            return Err(catalog::Error::MissingMember(
                                "statistics object",
                                name.table.into(),
                            )
                            .into());
                        }
                    }
                }
                let behavior = if cascade {
                    catalog::DropBehavior::Cascade
                } else {
                    catalog::DropBehavior::Restrict
                };
                ddl.drop_statistics(&ids, behavior)?;
                Ok("DROP STATISTICS")
            }
            StatisticsCommand::Comment(name, comment) => {
                ddl.comment_statistics(resolve(name)?, comment.map(string).transpose()?)?;
                Ok("COMMENT")
            }
            StatisticsCommand::Target(name, target) => {
                if target < -1 {
                    return Err(sql_error::Diagnostic::error(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("statistics target {target} is too low"),
                    )
                    .into());
                }
                ddl.statistics_target(resolve(name)?, target)?;
                if target > 10000 {
                    notices.warning(
                        SqlState::INVALID_PARAMETER_VALUE,
                        "lowering statistics target to 10000".into(),
                    );
                }
                Ok("ALTER STATISTICS")
            }
        }
    }
}
