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

use super::{
    result, Behavior, Error, EvalContext, Expr, Operation, PhysicalExpr, PhysicalExprKind, Row,
    ScalarValue, SessionFunction,
};
use sql_function::{JsonDocuments, JsonTableItem};
use sql_types::postgres::sql_json::Options;

struct Frame {
    items: JsonDocuments,
    columns: Vec<Expr>,
    start: usize,
    width: usize,
    ordinal: usize,
    current: Option<JsonTableItem>,
    branches: Vec<(usize, Expr)>,
    matched: bool,
}

impl Frame {
    fn new(items: JsonDocuments, columns: &[Expr], start: usize, width: usize) -> Self {
        Self {
            items,
            columns: columns.to_vec(),
            start,
            width,
            ordinal: 0,
            current: None,
            branches: Vec::new(),
            matched: false,
        }
    }
}

fn operation(column: &PhysicalExpr) -> Result<(Options, &[Expr]), Error> {
    match column.kind() {
        PhysicalExprKind::SessionCall {
            function: SessionFunction::SqlJson(opt),
            arguments,
            ..
        } => Ok((*opt, arguments)),
        _ => Err(Error::InvalidProgram),
    }
}

/// An open scan retains only its path cursors and the current ancestor
/// values. Statement services are borrowed anew for every pull.
pub(crate) struct JsonTableRows {
    layout: sql_types::SqlType,
    vars: sql_function::JsonVariables,
    error_on_error: bool,
    frames: Vec<Frame>,
    row: Row,
}

// Explicit error policies and defaults may fail even in rows beyond a
// LIMIT. PostgreSQL finishes those checks before returning the first row.
fn requires_completion(expr: &PhysicalExpr) -> bool {
    let Ok((opt, args)) = operation(expr) else {
        return true;
    };
    if expr.result_type().is_domain()
        || matches!(opt.error, Behavior::Error | Behavior::Default)
        || matches!(opt.empty, Behavior::Error | Behavior::Default)
    {
        return true;
    }
    match opt.op {
        Operation::Table => args.iter().skip(3).any(|e| requires_completion(e)),
        Operation::Nested => args.iter().skip(1).any(|e| requires_completion(e)),
        _ => false,
    }
}

impl PhysicalExpr {
    pub(super) fn stream_json_table(
        &self,
        params: &[ScalarValue],
        ctx: EvalContext<'_>,
    ) -> Result<Option<JsonTableRows>, Error> {
        if requires_completion(self) {
            return Ok(None);
        }
        self.open_json_table(params, ctx)
    }

    pub(crate) fn open_json_table(
        &self,
        params: &[ScalarValue],
        ctx: EvalContext<'_>,
    ) -> Result<Option<JsonTableRows>, Error> {
        let Ok((opt, args)) = operation(self) else {
            return Ok(None);
        };
        if opt.op != Operation::Table {
            return Ok(None);
        }
        let [doc, path, vars, columns @ ..] = args else {
            return Err(Error::InvalidProgram);
        };
        let width = self
            .result_type()
            .record_fields()
            .ok_or(Error::InvalidProgram)?
            .len();
        let eval =
            |expr: &Expr| expr.evaluate_with_values(ctx.outer.unwrap_or_default(), params, ctx);
        let vars = super::passing(vars, ctx, &eval)?;
        let error_on_error = opt.error == Behavior::Error;
        let items = JsonDocuments::open(
            vars.input(&eval(doc)?, &eval(path)?),
            error_on_error,
            ctx.functions,
        )?;
        Ok(Some(JsonTableRows {
            layout: self.result_type().clone(),
            vars,
            error_on_error,
            frames: vec![Frame::new(items, columns, 0, width)],
            row: vec![ScalarValue::NULL; width],
        }))
    }
}

impl JsonTableRows {
    pub fn append_next(
        &mut self,
        output: &mut Row,
        params: &[ScalarValue],
        ctx: EvalContext<'_>,
    ) -> Result<bool, Error> {
        let eval =
            |expr: &Expr| expr.evaluate_with_values(ctx.outer.unwrap_or_default(), params, ctx);
        while let Some(frame) = self.frames.last_mut() {
            ctx.functions.control.check()?;
            if let Some(doc) = &frame.current {
                // Each branch starts from the same parent. Pop clears the
                // complete descendant range before the next sibling runs.
                if let Some((start, branch)) = frame.branches.pop() {
                    let (_, args) = operation(&branch)?;
                    let (path, columns) = args.split_first().ok_or(Error::InvalidProgram)?;
                    let width = branch
                        .result_type()
                        .record_fields()
                        .ok_or(Error::InvalidProgram)?
                        .len();
                    let items = JsonDocuments::open(
                        doc.input(&self.vars, &eval(path)?),
                        self.error_on_error,
                        ctx.functions,
                    )?;
                    self.frames.push(Frame::new(items, columns, start, width));
                    continue;
                }
                frame.current = None;
                if !frame.matched {
                    output.extend_from_slice(&self.row);
                    return Ok(true);
                }
                continue;
            }
            let Some(doc) = frame.items.next_document(&self.vars, ctx.functions)? else {
                self.row[frame.start..frame.start + frame.width].fill(ScalarValue::NULL);
                // A filtered branch can be empty even for a nonempty array.
                // Only suppress the parent fallback after a real match.
                let matched = frame.ordinal != 0;
                self.frames.pop();
                if let Some(parent) = self.frames.last_mut() {
                    parent.matched |= matched;
                }
                continue;
            };
            frame.ordinal += 1;
            frame.matched = false;
            let mut index = frame.start;
            for column in &frame.columns {
                let (opt, args) = operation(column)?;
                let ty = column.result_type();
                match opt.op {
                    Operation::Ordinality => {
                        self.row[index] = ScalarValue::bigint(frame.ordinal as i64)
                    }
                    Operation::Nested => {
                        frame.branches.push((index, column.clone()));
                        index += ty.record_fields().ok_or(Error::InvalidProgram)?.len();
                        continue;
                    }
                    _ => {
                        let (path, defaults) = args.split_first().ok_or(Error::InvalidProgram)?;
                        let (name, _) = self
                            .layout
                            .record_fields()
                            .and_then(|fields| fields.get(index))
                            .ok_or(Error::InvalidProgram)?;
                        self.row[index] = result(
                            opt,
                            Some(name),
                            doc.input(&self.vars, &eval(path)?),
                            defaults,
                            ty,
                            ctx,
                            &eval,
                        )?;
                    }
                }
                index += 1;
            }
            // Only a parent needs its context again. A leaf can publish
            // its columns into the caller's row immediately.
            if frame.branches.is_empty() {
                output.extend_from_slice(&self.row);
                return Ok(true);
            }
            frame.branches.reverse();
            frame.current = Some(doc);
        }
        Ok(false)
    }
}
