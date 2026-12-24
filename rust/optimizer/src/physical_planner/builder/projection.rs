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


use std::collections::{HashMap, hash_map::Entry};
use std::sync::Arc;

use physical_plan::Projection;
use charset::TextCollation;
use physical_plan::expression::{Error, InputSlot, PhysicalExpr, PhysicalExprKind};
use sql_types::{ColumnDesc, SqlType};
use values::ScalarValueView;

/// ProjectSet evaluates sibling sets together. Pull innermost calls
/// into a lower ProjectSet until only top-level set calls remain. Raw
/// input references must survive each expansion for the outer expressions.
pub(super) fn expand_sets<T, I>(
    mut root: physical_plan::Operator<T, I>,
    mut targets: Vec<Arc<PhysicalExpr>>,
    output: &[ColumnDesc],
) -> Result<physical_plan::Operator<T, I>, Error> {
    use physical_plan::Operator;
    fn extract(
        expr: Arc<PhysicalExpr>,
        lower: &mut Vec<Arc<PhysicalExpr>>,
    ) -> Result<Arc<PhysicalExpr>, Error> {
        if let Some(input) = expr.input_slot() {
            if let Some(slot) = lower.iter().position(|v| v.input_slot() == Some(input)) {
                return Ok(PhysicalExpr::input(InputSlot(slot), expr.result_type().clone()));
            }
        } else if !expr.returns_set() || expr.has_set_argument() {
            let (kind, ty) = expr.into_parts();
            let kind = kind.try_map_children(|child| extract(child, lower))?;
            return PhysicalExpr::try_new(kind, ty);
        }
        let slot = lower.len();
        let ty = expr.result_type().clone();
        lower.push(expr);
        Ok(PhysicalExpr::input(InputSlot(slot), ty))
    }
    // The expansion level emits set calls in evaluation order followed
    // by carried inputs. The upper scalar projection retains SQL order.
    fn rebind(expr: Arc<PhysicalExpr>, positions: &[usize]) -> Result<Arc<PhysicalExpr>, Error> {
        if let Some(slot) = expr.input_slot() {
            return Ok(PhysicalExpr::input(InputSlot(positions[slot.0]), expr.result_type().clone()));
        }
        let (kind, ty) = expr.into_parts();
        let kind = kind.try_map_children(|child| rebind(child, positions))?;
        PhysicalExpr::try_new(kind, ty)
    }
    while targets.iter().any(|e| e.has_set_argument()) {
        let mut lower = Vec::new();
        targets = targets.into_iter().map(|e| extract(e, &mut lower)).collect::<Result<_, _>>()?;
        if !lower.is_sorted_by_key(|e| !e.returns_set()) {
            let mut order: Vec<_> = (0..lower.len()).collect();
            order.sort_by_key(|&i| !lower[i].returns_set());
            // Rebinding uses the inverse mapping, from original slot to output.
            let mut positions = vec![0; lower.len()];
            for (new, &old) in order.iter().enumerate() {
                positions[old] = new;
            }
            query::permutation::apply(order, |a, b| lower.swap(a, b));
            targets = targets.into_iter().map(|e| rebind(e, &positions)).collect::<Result<_, _>>()?;
        }
        root = Operator::ProjectSet { input: Box::new(root), targets: lower };
    }
    Ok(if targets.iter().any(|e| e.returns_set()) {
        Operator::ProjectSet { input: Box::new(root), targets }
    } else {
        Operator::Projection { input: Box::new(root), expressions: share_projection(targets, output)? }
    })
}

/// Keep the source columns in the sort tuple and evaluate the expression
/// later using its new input positions.
pub(super) fn rebase(
    expression: Arc<PhysicalExpr>,
    slots: &mut Vec<Arc<PhysicalExpr>>,
    columns: &mut Vec<ColumnDesc>,
) -> Result<Arc<PhysicalExpr>, Error> {
    if let Some(input) = expression.input_slot() {
        let result = expression.result_type().clone();
        let slot = slots.iter().position(|slot| slot.input_slot() == Some(input)).unwrap_or_else(|| {
            slots.push(expression);
            columns.push(ColumnDesc::new(result.clone(), true));
            slots.len() - 1
        });
        return Ok(PhysicalExpr::input(InputSlot(slot), result));
    }
    let (kind, result) = expression.into_parts();
    let kind = kind.try_map_children(|child| rebase(child, slots, columns))?;
    PhysicalExpr::try_new(kind, result)
}

/// Pass the raw input columns of a delayed output through the sort. Other
/// targets and sort keys retain their original slot numbers.
pub(super) fn defer_outputs(
    slots: &mut Vec<Arc<PhysicalExpr>>,
    columns: &mut Vec<ColumnDesc>,
    output: &[ColumnDesc],
    delayed: Vec<usize>,
) -> Result<Vec<Arc<PhysicalExpr>>, Error> {
    let mut targets: Vec<_> = output.iter().enumerate()
        .map(|(index, column)| PhysicalExpr::input(InputSlot(index), column.sql_type.clone()))
        .collect();
    for index in delayed {
        columns[index].nullable = true;
        let placeholder = PhysicalExpr::constant(values::ScalarValue::NULL, columns[index].sql_type.clone());
        let expression = std::mem::replace(&mut slots[index], placeholder);
        targets[index] = rebase(expression, slots, columns)?;
    }
    Ok(targets)
}

/// Each child was already interned using its own operation and inputs.
#[derive(Eq, Hash, PartialEq)]
enum Key {
    Input(usize),
    Parameter(usize),
    Null,
    Signed(i64),
    Bytes(Arc<[u8]>),
    Call(Arc<sql_function::FunctionInfo>, usize, usize),
    NativeCompare(query::Comparison, Option<TextCollation>, usize, usize),
    ConvertCharset(usize, TextCollation),
    ToBinary(usize),
}

impl Key {
    fn for_node(kind: &PhysicalExprKind, result_type: &SqlType) -> Option<Self> {
        use PhysicalExprKind::*;

        Some(match kind {
            Input(slot) => Self::Input(slot.0),
            Parameter { slot } => Self::Parameter(*slot),
            Constant(value) => match value.view(result_type).ok()? {
                ScalarValueView::Null(_) => Self::Null,
                ScalarValueView::Signed { value: n, .. } => Self::Signed(n),
                ScalarValueView::Binary { bytes, .. } | ScalarValueView::Text { bytes, .. } => {
                    Self::Bytes(bytes.into())
                }
                _ => return None,
            },
            // Only share immutable calls with eligible inputs. Materialization
            // remains lazy, so an unreachable branch never computes a value.
            Call { function, arguments, volatility: sql_types::postgres::routines::Volatility::Immutable, .. } => {
                let [left, right] = arguments.as_ref() else { return None };
                Self::Call(function.clone(), identity(left), identity(right))
            }
            NativeCompare(operation, collation, left, right) => Self::NativeCompare(*operation, *collation, identity(left), identity(right)),
            // C++ shares the conversion and its warning across equal consumers of one row.
            ConvertCharset { input, target } => Self::ConvertCharset(identity(input), *target),
            ToBinary(input) => Self::ToBinary(identity(input)),
            _ => return None,
        })
    }
}

fn identity(expression: &Arc<PhysicalExpr>) -> usize {
    Arc::as_ptr(expression) as usize
}

#[derive(Default)]
struct Sharing {
    // Equal payloads can have different SQL semantics, as in CHAR and VARCHAR literals.
    interned: HashMap<(Key, SqlType), Arc<PhysicalExpr>>,
    slots: HashMap<usize, usize>,
}

impl Sharing {
    fn intern(&mut self, expression: Arc<PhysicalExpr>) -> Result<(Arc<PhysicalExpr>, bool), Error> {
        let mut eligible = true;
        let (kind, result_type) = expression.into_parts();
        let kind = kind.try_map_children(|child| {
            let (child, shared) = self.intern(child)?;
            eligible &= shared;
            Ok::<_, Error>(child)
        })?;
        let Some(key) = eligible.then(|| Key::for_node(&kind, &result_type)).flatten() else {
            return Ok((PhysicalExpr::try_new(kind, result_type)?, false));
        };
        let computed = !matches!(kind, PhysicalExprKind::Input(_) | PhysicalExprKind::Parameter { .. } | PhysicalExprKind::Constant(_));
        let expression = match self.interned.entry((key, result_type.clone())) {
            Entry::Occupied(entry) => {
                let existing = entry.get();
                if computed {
                    let next_slot = self.slots.len();
                    self.slots.entry(identity(existing)).or_insert(next_slot);
                }
                existing.clone()
            }
            Entry::Vacant(entry) => entry.insert(PhysicalExpr::try_new(kind, result_type)?).clone(),
        };
        Ok((expression, true))
    }

    fn materialize(
        &self, expression: &Arc<PhysicalExpr>, emitted: &mut HashMap<usize, Arc<PhysicalExpr>>,
    ) -> Result<Arc<PhysicalExpr>, Error> {
        let key = identity(expression);
        if let Some(existing) = emitted.get(&key) {
            return Ok(existing.clone());
        }
        let kind = expression.try_map_children(|child| self.materialize(&child, emitted))?;
        let expression = PhysicalExpr::with_projection_slot(
            kind,
            expression.result_type().clone(),
            self.slots.get(&key).copied(),
        )?;
        emitted.insert(key, expression.clone());
        Ok(expression)
    }
}

pub(crate) fn share_projection(expressions: Vec<Arc<PhysicalExpr>>, columns: &[ColumnDesc]) -> Result<Projection, Error> {
    if expressions.len() != columns.len() {
        return Err(Error::InvalidRow);
    }
    if expressions.iter().zip(columns).enumerate().all(|(index, (expression, column))| {
        expression.input_slot() == Some(InputSlot(index)) && expression.result_type() == &column.sql_type
    }) {
        return Ok(Projection::Prefix(expressions.len()));
    }
    let mut sharing = Sharing::default();
    let expressions = expressions.into_iter().map(|expr| sharing.intern(expr).map(|(expr, _)| expr))
        .collect::<Result<Vec<_>, _>>()?;
    let memo_slots = sharing.slots.len();
    if memo_slots == 0 {
        return Projection::bind(expressions, columns, memo_slots);
    }
    let mut emitted = HashMap::new();
    let expressions = expressions.iter().map(|expr| sharing.materialize(expr, &mut emitted))
        .collect::<Result<_, _>>()?;
    Projection::bind(expressions, columns, memo_slots)
}

#[test]
fn sharing_literals_preserves_fixed_and_varying_character_comparisons() {
    physical_plan::expression::with_test_context(|context| {
        use physical_plan::ProjectionItem;
        use sql_types::{Oid, ColumnDesc};
        use values::{ScalarValue, Truth};

        let literal = |kind: Oid, bytes: &[u8]| {
            let ty = kind.declared(4).unwrap();
            PhysicalExpr::constant(ScalarValue::from_bytes(&ty, bytes).unwrap(), ty)
        };
        let comparisons = [Oid::BPCHAR, Oid::VARCHAR]
            .into_iter()
            .map(|kind| {
                PhysicalExpr::try_new(
                    PhysicalExprKind::NativeCompare(
                        query::Comparison::Eq, None,
                        literal(Oid::BPCHAR, b"a"),
                        literal(kind, b"a "),
                    ),
                    Oid::BOOL.sql_type(),
                )
                .unwrap()
            })
            .collect();
        let columns = vec![ColumnDesc::new(Oid::BOOL.sql_type(), false); 2];
        let Projection::Expressions { items, .. } = share_projection(comparisons, &columns).unwrap()
        else {
            panic!("expected scalar expressions")
        };
        let results = items
            .iter()
            .map(|item| match item {
                ProjectionItem::Compute { expr, .. } => expr.evaluate_with_context(&[], context).unwrap().truth().unwrap(),
                ProjectionItem::Constant(value) => value.truth().unwrap(),
                _ => panic!("comparison cannot reference an input slot"),
            })
            .collect::<Vec<_>>();
        assert_eq!(results, [Truth::True, Truth::False]);
    })
}
