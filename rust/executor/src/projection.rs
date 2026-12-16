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

use crate::plan::{Projection, ProjectionItem};
use values::{ScalarValue, Truth};
use scalar::{BinaryOp, Error, EvalContext, PhysicalExpr, PhysicalExprKind};
use std::sync::Arc;
#[cfg(test)]
mod tests;

// Two diagnostic-producing stages must finish the first row before starting
// the second. In particular a later input error must not hide an earlier
// projection error, or emit warnings past that error.
pub(super) fn needs_row_order<T, I>(mut node: &crate::plan::PhysicalNode<T, I>) -> bool {
    use crate::plan::PhysicalNode::*;
    let mut earlier = false;
    loop {
        let may_report = match node {
            Projection {
                expressions: crate::plan::Projection::Expressions { items, .. },
                ..
            } => items
                .iter()
                .any(|item| matches!(item, ProjectionItem::Compute { .. })),
            Filter { predicates, .. } => predicates.iter().any(|expr| !simple_predicate(expr)),
            Values { rows } => {
                return earlier
                    && rows
                        .iter()
                        .flatten()
                        .any(|expr| !matches!(expr.kind(), PhysicalExprKind::Constant(_)))
            }
            IndexNestedLoopJoin(join) => return needs_row_order(&join.outer),
            NestedLoop { outer, .. } => return needs_row_order(outer),
            SubqueryFilter { outer, .. } => return earlier || needs_row_order(outer),
            Projection { .. } => false,
            _ => {
                earlier = false;
                false
            }
        };
        if earlier && may_report {
            return true;
        }
        earlier |= may_report;
        let Some(child) = node.unary_input() else {
            return false;
        };
        node = child;
    }
}

// Only the projection nearest the scan and filters below it name table slots.
// A blocking operator or join in between needs the complete input layout.
pub(super) fn scan_slots<T, I>(mut node: &crate::plan::PhysicalNode<T, I>) -> Option<Vec<usize>> {
    use crate::plan::PhysicalNode;
    let mut selected = None;
    loop {
        match node {
            PhysicalNode::Projection { expressions, .. } => {
                let mut slots = Vec::new();
                match expressions {
                    Projection::Prefix(width) => slots.extend(0..*width),
                    Projection::AssembleRecords(_) => {
                        // The child projection maps record fields to input slots.
                        node = node.unary_input()?;
                        continue;
                    }
                    Projection::Expressions { items, .. } => {
                        for item in items {
                            match item {
                                ProjectionItem::Forward { slot, .. }
                                | ProjectionItem::Collate { slot, .. } => slots.push(slot.0),
                                ProjectionItem::Constant(_) => (),
                                ProjectionItem::Compute { expr, .. } => {
                                    expr.visit_inputs(&mut |slot| slots.push(slot.0));
                                }
                            }
                        }
                    }
                }
                selected = Some(slots);
            }
            PhysicalNode::Filter { predicates, .. } => {
                if let Some(slots) = &mut selected {
                    for expr in predicates {
                        expr.visit_inputs(&mut |slot| slots.push(slot.0));
                    }
                }
            }
            PhysicalNode::Scan { .. } => {
                let mut slots = selected?;
                slots.sort_unstable();
                slots.dedup();
                return Some(slots);
            }
            PhysicalNode::IndexNestedLoopJoin(join) => return scan_slots(&join.outer),
            _ => selected = None,
        }
        node = node.unary_input()?;
    }
}

pub(crate) fn simple_predicate(expr: &PhysicalExpr) -> bool {
    use PhysicalExprKind::*;
    let operand = |e: &PhysicalExpr| matches!(e.kind(), Input(_) | Constant(_));
    match expr.kind() {
        Input(_) | Constant(_) => true,
        Binary(BinaryOp::Compare(_), l, r) => operand(l) && operand(r),
        IsNull(e) | IsNotNull(e) => operand(e),
        Truth(e) | Not(e) => simple_predicate(e),
        And(args) | Or(args) => args.iter().all(|arg| simple_predicate(arg)),
        _ => false,
    }
}

pub(super) struct Project<'a> {
    projection: &'a Projection,
    computed: Vec<(usize, &'a PhysicalExpr)>,
}

impl<'a> Project<'a> {
    pub(super) fn new(projection: &'a Projection) -> Self {
        let computed = match projection {
            Projection::Expressions { items, .. } => items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    if let ProjectionItem::Compute { expr, .. } = item {
                        Some((index, expr.as_ref()))
                    } else {
                        None
                    }
                })
                .collect(),
            Projection::Prefix(_) | Projection::AssembleRecords(_) => Vec::new(),
        };
        Self {
            projection,
            computed,
        }
    }

    pub(super) fn apply(
        &self,
        rows: Vec<Vec<ScalarValue>>,
        params: &[ScalarValue],
        eval: EvalContext<'_>,
    ) -> Result<Vec<Vec<ScalarValue>>, Error> {
        rows.into_iter()
            .enumerate()
            .map(|(index, row)| {
                eval.check_iteration(index)?;
                self.project_row(row, params, eval)
            })
            .collect()
    }

    fn project_row(
        &self,
        mut row: Vec<ScalarValue>,
        params: &[ScalarValue],
        eval: EvalContext<'_>,
    ) -> Result<Vec<ScalarValue>, Error> {
        let (items, memo) = match self.projection {
            Projection::Prefix(width) => {
                if *width > row.len() {
                    return Err(Error::InvalidRow);
                }
                row.truncate(*width);
                return Ok(row);
            }
            Projection::AssembleRecords(columns) => {
                let mut fields = row.into_iter();
                let result = columns
                    .iter()
                    .map(|declaration| assemble(&mut fields, declaration))
                    .collect::<Result<_, _>>()?;
                if fields.next().is_some() {
                    return Err(Error::InvalidRow);
                }
                return Ok(result);
            }
            Projection::Expressions { items, memo_slots } => (items, *memo_slots),
        };
        let mut result = Vec::with_capacity(items.len());
        for item in items {
            let value = match item {
                ProjectionItem::Forward { slot, result_type } => {
                    let value = row.get(slot.0).ok_or(Error::MissingInput)?;
                    let source = value.to_logical_type();
                    if source.is_null() {
                        ScalarValue::null(result_type.clone())
                    } else if &source == result_type {
                        value.clone()
                    } else {
                        return Err(Error::TypeMismatch);
                    }
                }
                ProjectionItem::Collate { slot, result_type } => {
                    let value = row.get(slot.0).ok_or(Error::MissingInput)?;
                    let source = value.to_logical_type();
                    if !result_type.is_text()
                        || (!source.is_null()
                            && (source.text_collation() != result_type.text_collation()
                                || source
                                    .with_collation_oid(result_type.collation_oid())
                                    .as_ref()
                                    != Some(result_type)))
                    {
                        return Err(Error::TypeMismatch);
                    }
                    value.clone().with_type(result_type)?
                }
                ProjectionItem::Constant(value) => value.clone(),
                ProjectionItem::Compute { .. } => ScalarValue::NULL,
            };
            result.push(value);
        }
        PhysicalExpr::evaluate_projection_into(
            self.computed.iter().copied(),
            memo,
            |slot| row.get(slot.0).map(ScalarValue::view).ok_or(Error::MissingInput),
            params,
            eval,
            |slot, value| {
                let ProjectionItem::Compute { result_type, .. } = &items[slot] else {
                    return Err(Error::InvalidRow);
                };
                result[slot] = value.with_type(result_type)?;
                Ok(())
            },
        )?;
        Ok(result)
    }
}

// Read leaves in projection order. A ROW of NULL fields is still present.
fn assemble(
    input: &mut impl Iterator<Item = ScalarValue>,
    declaration: &scalar::SqlType,
) -> Result<ScalarValue, Error> {
    if let Some(fields) = declaration.fields() {
        let values = fields
            .iter()
            .map(|field| assemble(input, &field.logical_type))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(ScalarValue::record(declaration, values)?);
    }
    let value = input.next().ok_or(Error::MissingInput)?;
    if &value.to_logical_type() != declaration {
        return Err(Error::TypeMismatch);
    }
    Ok(value)
}

pub(super) fn filter(
    rows: Vec<Vec<ScalarValue>>,
    predicates: &[Arc<PhysicalExpr>],
    params: &[ScalarValue],
    eval: EvalContext<'_>,
) -> Result<Vec<Vec<ScalarValue>>, Error> {
    let mut selected = Vec::new();
    'rows: for (index, row) in rows.into_iter().enumerate() {
        eval.check_iteration(index)?;
        for predicate in predicates {
            if predicate
                .evaluate_with_values(&row, params, eval)?
                .truth()?
                != Truth::True
            {
                continue 'rows;
            }
        }
        selected.push(row);
    }
    Ok(selected)
}
