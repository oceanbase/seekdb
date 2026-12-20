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

//! Validate SQL functions with named result fields at creation, then execute
//! the same statement under the caller transaction and check its current shape.
use super::{Oid, Session, SqlType, Volatility};
use crate::rows::DeferredChecks;
use crate::session::{nested::NestedSql, write::WritePlan, Access, Parameters};
use values::ScalarValue;

impl Session {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::session::ddl) fn record_query(
        &self,
        access: &Access<'_>,
        source: &[u8],
        names: &[String],
        args: &[SqlType],
        outputs: &[(String, Oid)],
        volatility: Volatility,
        call: Option<(&[ScalarValue], Option<&mut DeferredChecks>)>,
    ) -> error::Result<Vec<Vec<ScalarValue>>> {
        let (parsed, slots) = self.routine_statement(source, names, args)?;
        let types = slots
            .iter()
            .map(|&slot| Some(args[slot].clone()))
            .collect::<Vec<_>>();
        let mode = Parameters::Prepared(&types);
        let statement = parsed.classify()?;
        let (columns, rows) = if let Some((args, pending)) = call {
            let values = slots
                .iter()
                .map(|&slot| args[slot].clone())
                .collect::<Vec<_>>();
            let owner = access.owner.ok_or_else(sql_error::unsupported)?;
            let probe = self.cancellation_probe();
            let control = self.nested_control(owner, &probe)?;
            let nested = NestedSql::new(self, owner, control)
                .with_snapshot((volatility != Volatility::Volatile).then_some(&access.snapshot));
            match statement {
                crate::Statement::Write(write) if volatility == Volatility::Volatile => nested
                    .write(
                        pending.ok_or_else(sql_error::unsupported)?,
                        write,
                        (mode, &values),
                    )?
                    .1
                    .ok_or_else(sql_error::unsupported)?,
                crate::Statement::Select {
                    query,
                    explain: None,
                } => {
                    let checks = pending.as_ref().map(|_| Default::default());
                    let rows = nested.query(query, (mode, &values), None, checks.as_ref())?;
                    if let (Some(checks), Some(target)) = (checks, pending) {
                        target.append(checks.into_inner());
                    }
                    rows
                }
                _ => return Err(sql_error::unsupported()),
            }
        } else {
            let columns = match statement {
                crate::Statement::Write(write) if volatility == Volatility::Volatile => {
                    WritePlan::compile(access, write, mode)?.columns().to_vec()
                }
                crate::Statement::Select {
                    query,
                    explain: None,
                } => crate::session::plan_read(
                    access,
                    query,
                    mode,
                    crate::select::ScanParameters::Describe,
                )?
                .columns()
                .to_vec(),
                _ => return Err(sql_error::unsupported()),
            };
            (columns, Vec::new())
        };
        if columns
            .iter()
            .map(|c| c.descriptor.sql_type.oid())
            .ne(outputs.iter().map(|(_, ty)| *ty))
        {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::DATATYPE_MISMATCH,
                "return type mismatch in function declared to return record",
            )
            .into());
        }
        Ok(rows)
    }
}
