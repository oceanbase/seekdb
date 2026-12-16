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

impl Session {
    /// Run data-modifying definitions once, even when nobody consumes their
    /// output. Siblings communicate through RETURNING, never a fresh snapshot.
    pub(in crate::session) fn execute_writable_query(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut DeferredChecks,
        query: QuerySource<'_>,
        params: (Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<QueryRows> {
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
            let node = definition.query;
            let (mut columns, rows) = if node.as_query().is_some() {
                self.collect_common_rows(
                    &scope,
                    control,
                    pending,
                    QuerySource { node, ..query },
                    params,
                )?
            } else {
                let write = WriteSource {
                    node,
                    source: query.source,
                    settings: query.settings,
                };
                let result = self.execute_write(
                    &scope,
                    &mut writer.nested(),
                    control,
                    pending,
                    write,
                    params,
                )?;
                if result.settings.is_some() {
                    return Err(sql_error::unsupported());
                }
                result.returned.unwrap_or_default()
            };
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
        let body = query.node.without_with_clause();
        self.collect_common_rows(
            &access.with_common(&common),
            control,
            pending,
            QuerySource {
                node: &body,
                ..query
            },
            params,
        )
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
