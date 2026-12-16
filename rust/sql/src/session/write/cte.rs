// Copyright (c) 2025 OceanBase.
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

use super::{Access, ExecContext, ScalarValue, Session, Writer};
use crate::catalog::Parameters;
use crate::rows::{CommonRows, DeferredChecks};
use crate::session::{QueryRows, compile_read, functions};
use crate::{QuerySource, WriteSource};
use sql_error::{Diagnostic, SqlState};
use std::num::NonZeroUsize;

impl<'a> From<WriteSource<'a>> for QuerySource<'a> {
    fn from(write: WriteSource<'a>) -> Self {
        Self { node: write.node, source: write.source, settings: write.settings }
    }
}

impl Session {
    pub(in crate::session) fn execute_writable_query(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        query: QuerySource<'_>,
        params: (Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<QueryRows> {
        let common = self.execute_definitions(access, writer, control, pending, query, params)?;
        let body = query.node.without_with_clause();
        self.collect_common_rows(&access.with_common(&common), control, pending,
            QuerySource { node: &body, ..query }, params)
    }

    /// Run data-modifying definitions once, even when nobody consumes their
    /// output. Siblings communicate through RETURNING, never a fresh snapshot.
    pub(super) fn execute_definitions(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        query: QuerySource<'_>,
        params: (Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<Vec<CommonRows>> {
        walk_definitions(access, query, |scope, part| {
            if part.node.as_query().is_some() {
                return self.collect_common_rows(scope, control, pending, part, params);
            }
            let write = WriteSource {
                node: part.node,
                source: part.source,
                settings: part.settings,
            };
            let result =
                self.execute_write(scope, &mut writer.nested(), control, pending, write, params)?;
            if result.settings.is_some() {
                return Err(sql_error::unsupported());
            }
            Ok(result.returned.unwrap_or_default())
        })
    }

    pub(in crate::session) fn describe_writable_query(
        &self,
        query: QuerySource<'_>,
        hints: Parameters<'_>,
        count: usize,
    ) -> error::Result<(Vec<Option<sql_types::SqlType>>, Vec<crate::SelectColumn>)> {
        let mut types = vec![None; count];
        let (columns, _) = walk_query(&self.read_access()?, query, |scope, part| {
            let (inputs, output) = if part.node.as_query().is_some() {
                let plan = compile_read(scope, part, hints)?;
                (plan.parameter_types(count), plan.columns().to_vec())
            } else {
                let write = WriteSource {
                    node: part.node,
                    source: part.source,
                    settings: part.settings,
                };
                let plan = super::WritePlan::compile(scope, write, hints)?;
                (plan.parameter_types(count), plan.columns().to_vec())
            };
            for (i, (slot, input)) in types.iter_mut().zip(inputs).enumerate() {
                if let Some(input) = input {
                    if slot.as_ref().is_some_and(|old| old != &input) {
                        return Err(Diagnostic::error(
                            SqlState::AMBIGUOUS_PARAMETER,
                            format!("inconsistent types deduced for parameter ${}", i + 1),
                        )
                        .into());
                    }
                    *slot = Some(input);
                }
            }
            Ok((output, Vec::new()))
        })?;
        Ok((types, columns))
    }

    fn collect_common_rows(
        &self,
        access: &Access<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        query: QuerySource<'_>,
        (types, parameters): (Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<QueryRows> {
        let plan = compile_read(access, query, types)?;
        let checks = Default::default();
        let functions = functions::Calls::new(self, access).with_checks(&checks);
        let mut rows = Vec::new();
        functions.evaluate(|eval| {
            plan.execute(parameters, access, control, eval, |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::new(64).unwrap())? {
                    rows.extend(batch);
                }
                Ok(())
            })
        })?;
        pending.append(checks.into_inner());
        Ok((plan.columns().to_vec(), rows))
    }
}

// Describe walks the same namespaces with empty rows. It must never run a
// modifying definition just to obtain the next definition's column types.
fn walk_query(
    access: &Access<'_>,
    query: QuerySource<'_>,
    mut visit: impl FnMut(&Access<'_>, QuerySource<'_>) -> error::Result<QueryRows>,
) -> error::Result<QueryRows> {
    let common = walk_definitions(access, query, &mut visit)?;
    let body = query.node.without_with_clause();
    visit(&access.with_common(&common), QuerySource { node: &body, ..query })
}

fn walk_definitions(
    access: &Access<'_>,
    query: QuerySource<'_>,
    mut visit: impl FnMut(&Access<'_>, QuerySource<'_>) -> error::Result<QueryRows>,
) -> error::Result<Vec<CommonRows>> {
    let mut common: Vec<CommonRows> = Vec::new();
    for definition in query.node.with_clause().definitions() {
        let name = definition.name.as_text();
        if common.iter().any(|entry| entry.name == name) {
            return Err(Diagnostic::error(
                SqlState::DUPLICATE_ALIAS,
                format!(
                    "WITH query name \"{}\" specified more than once",
                    String::from_utf8_lossy(name)
                ),
            )
            .into());
        }
        let scope = access.with_common(&common);
        let (mut columns, rows) = visit(
            &scope,
            QuerySource {
                node: definition.query,
                ..query
            },
        )?;
        if definition.columns.len() > columns.len() {
            return Err(Diagnostic::error(
                SqlState::INVALID_COLUMN_REFERENCE,
                "WITH query has more column names than columns",
            )
            .into());
        }
        for (column, alias) in columns.iter_mut().zip(definition.columns) {
            column.name = alias.as_text().to_vec();
        }
        common.push(CommonRows {
            name: name.to_vec(),
            columns,
            rows,
        });
    }
    Ok(common)
}
