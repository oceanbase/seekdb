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
        call: Option<(&[ScalarValue], Option<&mut DeferredChecks>, bool)>,
    ) -> error::Result<(Vec<SqlType>, Vec<Vec<ScalarValue>>)> {
        let (parsed, slots) =
            self.routine_statement(source, names, args, access.resolver()?, "")?;
        let types = slots
            .iter()
            .map(|&slot| Some(args[slot].clone()))
            .collect::<Vec<_>>();
        let mode = Parameters::Prepared(&types);
        let statement = parsed.classify()?;
        let executing = call.is_some();
        let mut tail_validation = Ok(());
        let (columns, rows) = if let Some((args, pending, returns_set)) = call {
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
                    let mut check_tail = |columns: &[crate::SelectColumn], chunk: &column_batch::DataChunk,
                                          layout: &sql_types::RowLayout, first: usize| {
                        if tail_validation.is_ok() {
                            tail_validation = self.check_record_tail(
                                access, outputs, columns, chunk, layout, first,
                            );
                        }
                    };
                    let rows = nested.collect_query(
                        query, (mode, &values), None, checks.as_ref(),
                        if returns_set { None } else { Some(&mut check_tail) },
                    )?;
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
        // The statement has drained. Its retained result must be checked
        // before propagating a conversion error from a discarded row.
        let result = self.record_result(access, outputs, &columns, rows, executing)?;
        tail_validation?;
        Ok(result)
    }

    // Tail fields are checked only when conversion or record expansion
    // needs their values. A wide unchanged neighbour stays in its array.
    fn check_record_tail(
        &self,
        access: &Access<'_>,
        outputs: &[(String, Oid)],
        columns: &[crate::SelectColumn],
        chunk: &column_batch::DataChunk,
        layout: &sql_types::RowLayout,
        first: usize,
    ) -> error::Result<()> {
        if outputs.is_empty() {
            return Ok(());
        }
        if columns.len() != outputs.len() {
            // A single record may expand to several output fields.
            let reader = chunk.materializer(layout).map_err(physical_expr::Error::from)?;
            for position in chunk.rows().iter(chunk.physical_len()).skip(first) {
                let row = reader.retain(position).map_err(physical_expr::Error::from)?;
                self.record_result(access, outputs, columns, vec![row], true)?;
            }
            return Ok(());
        }
        for (slot, (column, output)) in columns.iter().zip(outputs).enumerate() {
            if column.descriptor.sql_type.oid() == output.1 {
                continue;
            }
            // Do not expand repeated projections into several
            // owned copies of the same wide value.
            for position in chunk.rows().iter(chunk.physical_len()).skip(first) {
                let value = chunk.value(layout, position, slot)
                    .map_err(physical_expr::Error::from)?;
                self.record_result(access, std::slice::from_ref(output),
                    std::slice::from_ref(column), vec![vec![value]], true)?;
            }
        }
        Ok(())
    }

    fn record_result(
        &self,
        access: &Access<'_>,
        outputs: &[(String, Oid)],
        columns: &[crate::SelectColumn],
        mut rows: Vec<Vec<ScalarValue>>,
        executing: bool,
    ) -> error::Result<(Vec<SqlType>, Vec<Vec<ScalarValue>>)> {
        if outputs.is_empty() {
            let types = columns
                .iter()
                .map(|column| column.descriptor.sql_type.clone())
                .collect();
            return Ok((types, rows));
        }
        if let [column] = columns {
            if let Some(fields) = column
                .descriptor
                .sql_type
                .record_fields()
                .filter(|_| outputs.len() > 1)
            {
                let resolver = access.resolver()?;
                if executing {
                    binding::srf::check_record_shape(
                        fields,
                        outputs.iter().map(|(_, oid)| *oid),
                        |oid| Ok(resolver.format_type(oid, None)?),
                    )?;
                }
                let types = fields.iter().map(|(_, ty)| ty.clone()).collect::<Vec<_>>();
                for row in &mut rows {
                    let value = row.pop().ok_or_else(sql_error::invalid_row)?;
                    *row = physical_expr::record::expand(&value, types.clone())?;
                }
                return Ok((types, rows));
            }
        }
        let mismatch = || sql_error::Diagnostic::error(
            sql_error::SqlState::DATATYPE_MISMATCH,
            "return type mismatch in function declared to return record",
        );
        if columns.len() != outputs.len() {
            return Err(mismatch().into());
        }
        // A RETURNS TABLE column is an assignment destination. In particular
        // the wider accumulator of sum(int) can feed an integer field, with
        // overflow checked on the actual result after the window is complete.
        let mut assignments = Vec::new();
        for (index, (column, (_, oid))) in columns.iter().zip(outputs).enumerate() {
            let source = &column.descriptor.sql_type;
            if source.oid() == *oid { continue; }
            let resolver = access.resolver()?;
            if source.oid() == Oid::RECORD && !oid.is_builtin() {
                let fields = resolver
                    .composite_fields(*oid)?
                    .into_iter()
                    .map(|(_, ty)| ty)
                    .collect::<Vec<_>>();
                for row in &mut rows {
                    row[index] = physical_expr::record::normalize(
                        &row[index],
                        &fields,
                        |oid, value| -> error::Result<()> {
                            for check in resolver.domain_input_checks(oid)? {
                                check.verify("", std::slice::from_ref(value), None)?;
                            }
                            Ok(())
                        },
                    )?;
                }
                continue;
            }
            if !binding::can_assign(
                &binding::state::Binder::simple(resolver),
                source.oid(),
                *oid,
            )? {
                return Err(mismatch().into());
            }
            let input = physical_expr::PhysicalExpr::input(physical_expr::InputSlot(index), source.clone());
            let target = oid.sql_type();
            let kind = physical_expr::PhysicalExprKind::assignment(input, &target, values::OverflowPolicy::Error)
                .ok_or_else(mismatch)?;
            assignments.push((index, physical_expr::PhysicalExpr::try_new(kind, target)?));
        }
        if !assignments.is_empty() && !rows.is_empty() {
            crate::session::functions::Calls::new(self, access).evaluate(|eval| {
                for row in &mut rows {
                    for (index, expr) in &assignments {
                        let value = physical_expr::ColumnEvaluation::values(row, &[], eval).value(expr)?;
                        row[*index] = value;
                    }
                }
                Ok(())
            })?;
        }
        let resolver = access.resolver()?;
        let types = outputs
            .iter()
            .map(|(_, oid)| resolver.function_type(*oid))
            .collect::<Result<_, _>>()?;
        Ok((types, rows))
    }
}
