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
use sql_function::{
    JsonDocuments, JsonTableArray, JsonTableItem, JsonTablePath, JsonTableRow, JsonVariables,
};
use sql_types::postgres::sql_json::Options;
use std::borrow::Cow;

// Each row path owns a fixed slice of the output. Build the layout
// breadth first, so the child index and column slots survive every rescan.
struct Level {
    slots: std::ops::Range<usize>,
    columns: Vec<Column>,
    branches: Vec<Branch>,
}

struct Column {
    expr: Expr,
    projection: Option<JsonTablePath>,
}

struct Branch {
    path: Expr,
    projection: Option<JsonTablePath>,
    level: usize,
}

impl Branch {
    fn array<'a>(&self, doc: JsonTableRow<'a>, budget: usize) -> Option<JsonTableArray<'a>> {
        self.projection.as_ref()?.array(doc, budget)
    }
}

impl Level {
    fn prepare(columns: &[Expr], width: usize, vars: &JsonVariables) -> Result<Vec<Self>, Error> {
        let mut pending = vec![(columns, 0..width)];
        let mut levels = Vec::new();
        while levels.len() < pending.len() {
            let (columns, slots) = pending[levels.len()].clone();
            let mut offset = slots.start;
            let mut level = Level {
                slots,
                columns: Vec::new(),
                branches: Vec::new(),
            };
            for expr in columns {
                let (opt, args) = operation(expr)?;
                let projection = match args.first().map(|path| path.kind()) {
                    Some(PhysicalExprKind::Constant(value)) => {
                        JsonTablePath::prepare(value, vars, opt, expr.result_type())
                    }
                    _ => None,
                };
                if opt.op == Operation::Nested {
                    let (path, children) = args.split_first().ok_or(Error::InvalidProgram)?;
                    let width = expr
                        .result_type()
                        .record_fields()
                        .ok_or(Error::InvalidProgram)?
                        .len();
                    level.branches.push(Branch {
                        path: path.clone(),
                        projection,
                        level: pending.len(),
                    });
                    pending.push((children, offset..offset + width));
                    offset += width;
                } else {
                    if !level.branches.is_empty() {
                        return Err(Error::InvalidProgram);
                    }
                    level.columns.push(Column {
                        expr: expr.clone(),
                        projection,
                    });
                    offset += 1;
                }
            }
            if offset != level.slots.end {
                return Err(Error::InvalidProgram);
            }
            levels.push(level);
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
    ordinal: usize,
    current: Option<JsonTableItem>,
    next_branch: usize,
    matched: bool,
}

impl Frame {
    fn new(items: JsonDocuments, level: usize) -> Self {
        Self {
            items,
            level,
            ordinal: 0,
            current: None,
            next_branch: 0,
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

/// A direct lateral binding with a constant root path and no PASSING
/// expressions. No input, variable or result survives the current row.
pub struct RootProjection {
    slot: usize,
    path: JsonTablePath,
    columns: Vec<JsonTablePath>,
}

impl RootProjection {
    pub fn document_slot(&self) -> usize {
        self.slot
    }

    /// A miss leaves the destination unchanged. All paths here are pure
    /// lookups, so a miss can use the normal cursor including ON ERROR.
    pub fn project(
        &self,
        left: &[ScalarValue],
        budget: usize,
        output: &mut Vec<ScalarValue>,
    ) -> bool {
        let Some(data) = left.get(self.slot).and_then(|doc| doc.packed_json(sql_types::Oid::JSONB)) else {
            return false;
        };
        self.project_bytes(data, budget, output)
    }

    pub fn project_bytes(&self, data: &[u8], budget: usize, output: &mut Vec<ScalarValue>) -> bool {
        let Some(row) = self.path.root_field(data, budget) else {
            return false;
        };
        let start = output.len();
        for col in &self.columns {
            let Some(value) = col.field_column(row, budget) else {
                output.truncate(start);
                return false;
            };
            output.push(value);
        }
        true
    }
}

impl PhysicalExpr {
    pub fn root_projection(&self) -> Option<RootProjection> {
        let (opt, args) = operation(self).ok()?;
        if opt.op != Operation::Table || requires_completion(self) {
            return None;
        }
        let [doc, path, vars, columns @ ..] = args else {
            return None;
        };
        // Longer projections use the cursor's periodic interrupt checks.
        if columns.len() > 64 || columns.len() != self.result_type().record_fields()?.len() {
            return None;
        }
        let slot = match doc.kind() {
            PhysicalExprKind::Input(slot) | PhysicalExprKind::OuterInput(slot) => slot.0,
            _ => return None,
        };
        let PhysicalExprKind::Constant(vars) = vars.kind() else {
            return None;
        };
        let PhysicalExprKind::Constant(path) = path.kind() else {
            return None;
        };
        let vars = JsonVariables::packed(vars.clone());
        let path = JsonTablePath::prepare(path, &vars, opt, self.result_type())?;
        let columns = columns
            .iter()
            .map(|expr| {
                let (opt, args) = operation(expr).ok()?;
                if !matches!(opt.op, Operation::Value | Operation::Exists) {
                    return None;
                }
                let PhysicalExprKind::Constant(path) = args.first()?.kind() else {
                    return None;
                };
                JsonTablePath::prepare(path, &vars, opt, expr.result_type())
            })
            .collect::<Option<_>>()?;
        Some(RootProjection {
            slot,
            path,
            columns,
        })
    }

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
            levels: Level::prepare(columns, width, &vars)?,
            vars,
            error_on_error,
            frames: vec![Frame::new(items, 0)],
            row: vec![ScalarValue::NULL; width],
        }))
    }
}

impl JsonTableRows {
    /// Visit at most limit rows, returning true only on exhaustion. A pull
    /// may suspend at any nesting level. Ancestor slots stay live until
    /// all their branches finish, including across batch boundaries.
    pub fn visit_rows(
        &mut self,
        limit: std::num::NonZeroUsize,
        params: &[ScalarValue],
        ctx: EvalContext<'_>,
        visit: &mut dyn FnMut(&[ScalarValue]) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let mut remaining = limit.get();
        let mut emit = |row: &[ScalarValue]| -> Result<bool, Error> {
            visit(row)?;
            remaining -= 1;
            Ok(remaining == 0)
        };
        let eval =
            |expr: &Expr| expr.evaluate_with_values(ctx.outer.unwrap_or_default(), params, ctx);
        let budget = ctx.functions.control.memory_budget_bytes();
        let open = |branch: &Branch,
                    doc: JsonTableRow<'_>,
                    array: Option<JsonTableArray<'_>>|
         -> Result<Frame, Error> {
            let items = match array {
                Some(array) => array.elements()?,
                None => JsonDocuments::open(
                    doc.input(&self.vars, path_value(&branch.path, &eval)?.as_ref())?,
                    self.error_on_error,
                    ctx.functions,
                )?,
            };
            Ok(Frame::new(items, branch.level))
        };
        let project = |level: &Level,
                       doc: JsonTableRow<'_>,
                       ordinal: usize,
                       row: &mut Row|
         -> Result<(), Error> {
            for (slot, column) in level.columns.iter().enumerate() {
                let index = level.slots.start + slot;
                if slot != 0 && slot.is_multiple_of(64) {
                    ctx.functions.control.check()?;
                }
                if let Some(value) = column
                    .projection
                    .as_ref()
                    .and_then(|p| p.column(doc, budget))
                {
                    row[index] = value;
                    continue;
                }
                let (opt, args) = operation(&column.expr)?;
                match opt.op {
                    Operation::Ordinality => {
                        let ordinal =
                            i32::try_from(ordinal).map_err(|_| Error::SignedOutOfRange {
                                width: sql_types::IntegerWidth::I32,
                                value: ordinal as i128,
                            })?;
                        row[index] = ScalarValue::integer(ordinal);
                    }
                    _ => {
                        let ty = column.expr.result_type();
                        let (path, defaults) = args.split_first().ok_or(Error::InvalidProgram)?;
                        let (name, _) = self
                            .layout
                            .record_fields()
                            .and_then(|fields| fields.get(index))
                            .ok_or(Error::InvalidProgram)?;
                        row[index] = result(
                            opt,
                            Some(name),
                            doc.input(&self.vars, path_value(path, &eval)?.as_ref())?,
                            defaults,
                            ty,
                            ctx,
                            &eval,
                        )?;
                    }
                }
            }
            Ok(())
        };
        // Count empty branches as well as emitted rows towards cancellation.
        let mut steps = 0u32;
        let mut advance = || -> Result<(), Error> {
            if steps.is_multiple_of(64) {
                ctx.functions.control.check()?;
            }
            steps = steps.wrapping_add(1);
            Ok(())
        };
        'frames: while let Some(frame) = self.frames.last_mut() {
            advance()?;
            let level = &self.levels[frame.level];
            if let Some(doc) = &frame.current {
                // Pop clears the whole descendant slice before another
                // sibling starts from this same parent.
                if let Some(branch) = level.branches.get(frame.next_branch) {
                    let doc = doc.view()?;
                    let child = open(branch, doc, branch.array(doc, budget))?;
                    frame.next_branch += 1;
                    self.frames.push(child);
                    continue;
                }
                frame.current = None;
                if !frame.matched && emit(&self.row)? {
                    return Ok(false);
                }
            }

            let mut batch = frame.items.batch(ctx.functions)?;
            while let Some(doc) = batch.next_document(&self.vars, ctx.functions)? {
                advance()?;
                frame.ordinal += 1;
                project(level, doc, frame.ordinal, &mut self.row)?;
                if let Some(branch) = level.branches.first() {
                    let array = branch.array(doc, budget);
                    let child = &self.levels[branch.level];
                    match (level.branches.len(), array) {
                        (1, Some(items)) if items.count() == 0 => {
                            self.row[child.slots.clone()].fill(ScalarValue::NULL);
                        }
                        (1, Some(items)) if items.count() == 1 && child.branches.is_empty() => {
                            project(child, items.first()?, 1, &mut self.row)?;
                        }
                        _ => {
                            let child = open(branch, doc, array)?;
                            if level.branches.len() > 1 {
                                frame.matched = false;
                                frame.next_branch = 1;
                                frame.current = Some(doc.retain()?);
                            }
                            self.frames.push(child);
                            continue 'frames;
                        }
                    }
                }
                if emit(&self.row)? {
                    return Ok(false);
                }
            }

            self.row[level.slots.clone()].fill(ScalarValue::NULL);
            // A filtered branch can be empty even for a nonempty array.
            // Only suppress the parent fallback after a real match.
            let matched = frame.ordinal != 0;
            self.frames.pop();
            if let Some(parent) = self.frames.last_mut() {
                if parent.current.is_some() {
                    parent.matched |= matched;
                } else if !matched && emit(&self.row)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}
