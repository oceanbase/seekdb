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

//! Execute a JSON_TABLE row pattern, including implicit outer joins to
//! nested paths and union joins between sibling paths. Only columns on
//! the active branch are populated in a row.
use super::{
    diagnostic, Error, EvalContext, PhysicalExpr, PhysicalExprKind, ScalarValue, SetRows,
};
use sql_types::postgres::sql_json::{Behavior, SqlJson, TableOp};

use sql_types::{Oid, SqlType, postgres::routines::SessionFunction};
use std::sync::Arc;

type Expr = Arc<PhysicalExpr>;
pub(super) fn plan(expr: &PhysicalExpr) -> Option<(TableOp, &[Expr])> {
    match expr.kind() {
        PhysicalExprKind::SessionCall {
            function: SessionFunction::SqlJson(SqlJson::Table(op), _),
            arguments,
            ..
        } => Some((*op, arguments)),
        _ => None,
    }
}

struct Scan<'a, 'b> {
    context: EvalContext<'a>,
    inputs: &'a [ScalarValue],
    parameters: &'a [ScalarValue],
    passing: Vec<(ScalarValue, Oid)>,
    raise: bool,
    reserve: &'b mut dyn FnMut(usize) -> bool,
    fields: &'a [(String, SqlType)],
    current: Vec<ScalarValue>,
    rows: Vec<Vec<ScalarValue>>,
}

impl Scan<'_, '_> {
    fn eval(&self, expr: &PhysicalExpr) -> Result<ScalarValue, Error> {
        expr.evaluate_with_values(self.inputs, self.parameters, self.context)
    }
    fn expand(
        &mut self,
        doc: &ScalarValue,
        path: &ScalarValue,
        cols: &[Expr],
        start: usize,
    ) -> Result<(), Error> {
        let seq = sql_function::json_table_items(
            doc,
            path,
            &self.passing,
            self.context.functions,
            self.raise,
        )?;
        for (n, item) in seq.into_iter().enumerate() {
            self.context.check_iteration(n)?;
            let mut slot = start;
            let mut nested = Vec::new();
            for col in cols {
                let (op, args) = plan(col).ok_or(Error::InvalidProgram)?;
                let value = match op {
                    TableOp::Ordinality => ScalarValue::integer(
                        i32::try_from(n + 1).map_err(|_| Error::InputOutOfRange)?,
                    ),
                    TableOp::Nested => {
                        nested.push(args);
                        continue;
                    }
                    TableOp::Root { .. } => return Err(Error::InvalidProgram),
                    TableOp::Column(mut spec) => {
                        spec.passing = u16::try_from(self.passing.len() / 2)
                            .map_err(|_| Error::InvalidProgram)?;
                        let mut values = vec![
                            (item.clone(), Oid::JSONB),
                            (self.eval(&args[1])?, Oid::JSONPATH),
                        ];
                        values.extend_from_slice(&self.passing);
                        let svc = self.context.functions.services;
                        let ty = col.result_type();
                        let name = self
                            .fields
                            .get(slot)
                            .ok_or(Error::InvalidProgram)?
                            .0
                            .as_str();
                        match svc.json_path(
                            spec,
                            &values,
                            ty,
                            self.context.functions,
                            Some(name),
                        )? {
                            sql_function::JsonPathOutput::Value(value) => value,
                            sql_function::JsonPathOutput::Default(i) => {
                                let default = args
                                    .get(i - self.passing.len())
                                    .ok_or(Error::InvalidProgram)?;
                                let value = self.eval(default).map_err(diagnostic::diagnostic);
                                svc.json_default(spec, i, value, default.result_type(), ty)?
                            }
                        }
                    }
                };
                *self.current.get_mut(slot).ok_or(Error::InvalidProgram)? = value;
                slot += 1;
            }
            let before = self.rows.len();
            for child in nested {
                let path = self.eval(&child[1])?;
                self.expand(&item, &path, &child[2..], slot)?;
                slot += width(&child[2..])?;
            }
            if before == self.rows.len() {
                if !(self.reserve)(self.current.len() * std::mem::size_of::<ScalarValue>()) {
                    return Err(Error::SpillMemory);
                }
                self.rows.push(self.current.clone());
            }
            self.current
                .get_mut(start..slot)
                .ok_or(Error::InvalidProgram)?
                .fill(ScalarValue::NULL);
        }
        Ok(())
    }
}
fn width(columns: &[Expr]) -> Result<usize, Error> {
    let mut count = 0;
    for column in columns {
        count += match plan(column).ok_or(Error::InvalidProgram)? {
            (TableOp::Nested, args) => width(args.get(2..).ok_or(Error::InvalidProgram)?)?,
            _ => 1,
        };
    }
    Ok(count)
}
pub(super) fn evaluate(
    op: TableOp,
    args: &[Expr],
    result: &SqlType,
    inputs: &[ScalarValue],
    parameters: &[ScalarValue],
    context: EvalContext<'_>,
    reserve: &mut dyn FnMut(usize) -> bool,
) -> Result<SetRows, Error> {
    let TableOp::Root { error, .. } = op else {
        return Err(Error::InvalidProgram);
    };
    if args.len() <= op.inputs() {
        return Err(Error::InvalidProgram);
    }
    let fields = result.record_fields().ok_or(Error::InvalidProgram)?;
    let mut scan = Scan {
        context,
        inputs,
        parameters,
        passing: vec![],
        raise: error == Behavior::Error,
        reserve,
        fields,
        current: vec![ScalarValue::NULL; fields.len()],
        rows: vec![],
    };
    let doc = scan.eval(&args[2])?;
    let path = scan.eval(&args[1])?;
    for arg in &args[3..op.inputs()] {
        scan.passing
            .push((scan.eval(arg)?, arg.result_type().base_type().oid()));
    }
    scan.expand(&doc, &path, &args[op.inputs()..], 0)?;
    Ok(Box::new(scan.rows.into_iter().map(Ok)))
}
