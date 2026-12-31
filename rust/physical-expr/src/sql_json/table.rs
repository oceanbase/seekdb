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
use sql_function::{JsonDocuments, JsonTableItem, JsonTablePath, JsonVariables};
use sql_types::postgres::sql_json::Options;
use std::borrow::Cow;

// One immutable descriptor per row path. Children occupy consecutive
// slots in the next level, even when a sibling has no matches.
struct Level {
    columns: Vec<Expr>,
    paths: Vec<Option<JsonTablePath>>,
    first_child: usize,
}

impl Level {
    fn prepare(columns: &[Expr], vars: &JsonVariables) -> Result<Vec<Self>, Error> {
        let mut pending = vec![columns];
        let mut levels = Vec::new();
        while levels.len() < pending.len() {
            let columns = pending[levels.len()];
            let first_child = pending.len();
            let mut paths = Vec::with_capacity(columns.len());
            for column in columns {
                let (opt, args) = operation(column)?;
                if opt.op == Operation::Nested {
                    pending.push(args.get(1..).ok_or(Error::InvalidProgram)?);
                }
                paths.push(match args.first().map(|path| path.kind()) {
                    Some(PhysicalExprKind::Constant(value)) => {
                        JsonTablePath::prepare(value, vars, opt.op, column.result_type())
                    }
                    _ => None,
                });
            }
            levels.push(Self {
                columns: columns.to_vec(),
                paths,
                first_child,
            });
        }
        Ok(levels)
    }
}

fn path_value<'a>(
    path: &'a Expr,
    eval: &super::Eval<'a, '_>,
) -> Result<Cow<'a, ScalarValue>, Error> {
    match path.kind() {
        PhysicalExprKind::Constant(value) => Ok(Cow::Borrowed(value)),
        _ => eval(path).map(Cow::Owned),
    }
}

struct Frame {
    items: JsonDocuments,
    level: usize,
    start: usize,
    width: usize,
    ordinal: usize,
    current: Option<JsonTableItem>,
    next_branch: usize,
    next_child: usize,
    next_slot: usize,
    matched: bool,
}

impl Frame {
    fn new(items: JsonDocuments, level: usize, start: usize, width: usize) -> Self {
        Self {
            items,
            level,
            start,
            width,
            ordinal: 0,
            current: None,
            next_branch: 0,
            next_child: 0,
            next_slot: start,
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
    levels: Vec<Level>,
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
            levels: Level::prepare(columns, &vars)?,
            vars,
            error_on_error,
            frames: vec![Frame::new(items, 0, 0, width)],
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
        let budget = ctx.functions.control.memory_budget_bytes();
        while let Some(frame) = self.frames.last_mut() {
            ctx.functions.control.check()?;
            let level = &self.levels[frame.level];
            let columns = &level.columns;
            if let Some(doc) = &frame.current {
                // Each branch starts from the same parent. Pop clears the
                // complete descendant range before the next sibling runs.
                if let Some(branch) = columns.get(frame.next_branch) {
                    let (opt, args) = operation(branch)?;
                    if opt.op != Operation::Nested {
                        return Err(Error::InvalidProgram);
                    }
                    let path = args.first().ok_or(Error::InvalidProgram)?;
                    let width = branch
                        .result_type()
                        .record_fields()
                        .ok_or(Error::InvalidProgram)?
                        .len();
                    let items = match level.paths[frame.next_branch]
                        .as_ref()
                        .and_then(|p| p.elements(doc, budget))
                    {
                        Some(items) => items,
                        None => JsonDocuments::open(
                            doc.input(&self.vars, path_value(path, &eval)?.as_ref()),
                            self.error_on_error,
                            ctx.functions,
                        )?,
                    };
                    let child = Frame::new(items, frame.next_child, frame.next_slot, width);
                    frame.next_branch += 1;
                    frame.next_child += 1;
                    frame.next_slot += width;
                    self.frames.push(child);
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
            // The parser orders ordinary columns before all NESTED groups.
            // The remaining suffix is the ordered list of sibling branches.
            for (column, prepared) in columns.iter().zip(&level.paths) {
                let (opt, args) = operation(column)?;
                let ty = column.result_type();
                match opt.op {
                    Operation::Ordinality => {
                        let ordinal =
                            i32::try_from(frame.ordinal).map_err(|_| Error::SignedOutOfRange {
                                width: sql_types::IntegerWidth::I32,
                                value: frame.ordinal as i128,
                            })?;
                        self.row[index] = ScalarValue::integer(ordinal);
                    }
                    Operation::Nested => break,
                    _ => {
                        if let Some(value) = prepared.as_ref().and_then(|p| p.integer(&doc, budget))
                        {
                            self.row[index] = value;
                            index += 1;
                            continue;
                        }
                        let (path, defaults) = args.split_first().ok_or(Error::InvalidProgram)?;
                        let (name, _) = self
                            .layout
                            .record_fields()
                            .and_then(|fields| fields.get(index))
                            .ok_or(Error::InvalidProgram)?;
                        self.row[index] = result(
                            opt,
                            Some(name),
                            doc.input(&self.vars, path_value(path, &eval)?.as_ref()),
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
            frame.next_branch = index - frame.start;
            if frame.next_branch == columns.len() {
                output.extend_from_slice(&self.row);
                return Ok(true);
            }
            frame.next_slot = index;
            frame.next_child = level.first_child;
            frame.current = Some(doc);
        }
        Ok(false)
    }
}
