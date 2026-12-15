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

use executor::plan::Projection;
use scalar::{BinaryOp, Error, InputSlot, LogicalType, PhysicalExpr, PhysicalExprKind};
use values::ScalarValueView;
use charset::TextCollation;

/// Each child was already interned using its own operation and inputs.
#[derive(Eq, Hash, PartialEq)]
enum Key {
    Input(usize),
    Parameter(usize),
    Null(LogicalType),
    Signed(i64, LogicalType),
    Unsigned(u64, LogicalType),
    Bytes(Arc<[u8]>, LogicalType),
    Binary(BinaryOp, usize, usize),
    Absolute(usize, LogicalType),
    ToText(usize, TextCollation),
    ConvertCharset(usize, TextCollation),
    ToBinary(usize),
    ByteLength(usize),
    CharacterLength(usize),
    Concat(Vec<usize>, Option<TextCollation>, usize),
}

impl Key {
    fn for_node(kind: &PhysicalExprKind) -> Option<Self> {
        use PhysicalExprKind::*;

        Some(match kind {
            Input(slot) => Self::Input(slot.0),
            Parameter { slot } => Self::Parameter(*slot),
            Constant(value) => match value.view() {
                ScalarValueView::Null(t) => Self::Null(t.clone()),
                ScalarValueView::Signed { value: n, .. } => Self::Signed(n, value.to_logical_type()),
                ScalarValueView::Unsigned { value: n, .. } => Self::Unsigned(n, value.to_logical_type()),
                ScalarValueView::Binary { bytes, .. } | ScalarValueView::Text { bytes, .. } => {
                    Self::Bytes(bytes.into(), value.to_logical_type())
                }
                _ => return None,
            },
            Binary(op, left, right) => Self::Binary(op.clone(), identity(left), identity(right)),
            Absolute { input, result } => Self::Absolute(identity(input), result.clone()),
            ToText { input, target } => Self::ToText(identity(input), *target),
            // C++ shares the conversion and its warning across equal consumers of one row.
            ConvertCharset { input, target } => Self::ConvertCharset(identity(input), *target),
            ToBinary(input) => Self::ToBinary(identity(input)),
            ByteLength(input) => Self::ByteLength(identity(input)),
            CharacterLength(input) => Self::CharacterLength(identity(input)),
            Concat {
                inputs,
                text_type,
                max_bytes,
            } => Self::Concat(
                inputs.iter().map(identity).collect(),
                *text_type,
                *max_bytes,
            ),
            _ => return None,
        })
    }
}

fn identity(expression: &Arc<PhysicalExpr>) -> usize {
    Arc::as_ptr(expression) as usize
}

#[derive(Default)]
struct Sharing {
    interned: HashMap<Key, Arc<PhysicalExpr>>,
    slots: HashMap<usize, usize>,
}

impl Sharing {
    fn intern(&mut self, expression: Arc<PhysicalExpr>) -> Result<(Arc<PhysicalExpr>, bool), Error> {
        let mut eligible = true;
        let kind = expression.kind().clone().try_map_children(|child| {
            let (child, shared) = self.intern(child)?;
            eligible &= shared;
            Ok::<_, Error>(child)
        })?;
        let Some(key) = eligible.then(|| Key::for_node(&kind)).flatten() else {
            return Ok((PhysicalExpr::try_new(kind)?, false));
        };
        let computed = !matches!(kind, PhysicalExprKind::Input(_) | PhysicalExprKind::Parameter { .. } | PhysicalExprKind::Constant(_));
        let expression = match self.interned.entry(key) {
            Entry::Occupied(entry) => {
                let existing = entry.get();
                if computed {
                    let next_slot = self.slots.len();
                    self.slots.entry(identity(existing)).or_insert(next_slot);
                }
                existing.clone()
            }
            Entry::Vacant(entry) => entry.insert(PhysicalExpr::try_new(kind)?).clone(),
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
        let kind = expression.kind().clone().try_map_children(|child| self.materialize(&child, emitted))?;
        let expression = PhysicalExpr::with_projection_slot(kind, self.slots.get(&key).copied())?;
        emitted.insert(key, expression.clone());
        Ok(expression)
    }
}

pub(crate) fn share_projection(expressions: Vec<Arc<PhysicalExpr>>, columns: Vec<types::ColumnDesc>) -> Result<Projection, Error> {
    if expressions.iter().enumerate().all(|(index, expression)| expression.input_slot() == Some(InputSlot(index))) {
        return Ok(Projection::Prefix(expressions.len()));
    }
    let mut sharing = Sharing::default();
    let expressions = expressions.into_iter().map(|expr| sharing.intern(expr).map(|(expr, _)| expr))
        .collect::<Result<Vec<_>, _>>()?;
    let memo_slots = sharing.slots.len();
    if memo_slots == 0 {
        return Projection::bind(expressions, &columns, memo_slots);
    }
    let mut emitted = HashMap::new();
    let expressions = expressions.iter().map(|expr| sharing.materialize(expr, &mut emitted))
        .collect::<Result<_, _>>()?;
    Projection::bind(expressions, &columns, memo_slots)
}

#[test]
fn sharing_literals_preserves_fixed_and_varying_character_comparisons() {
    use executor::plan::ProjectionItem;
    use types::{Builtin, ColumnDesc};
    use values::{ScalarValue, Truth};

    let literal = |kind: Builtin, bytes: &[u8]| {
        let ty = kind.declared(4).unwrap();
        PhysicalExpr::constant(ScalarValue::from_bytes(&ty, bytes).unwrap())
    };
    let comparisons = [Builtin::Bpchar, Builtin::Varchar]
        .into_iter()
        .map(|kind| {
            PhysicalExpr::try_new(PhysicalExprKind::Binary(
                BinaryOp::Compare(query::Comparison::Eq),
                literal(Builtin::Bpchar, b"a"),
                literal(kind, b"a "),
            ))
            .unwrap()
        })
        .collect();
    let columns = vec![ColumnDesc::new(Builtin::Bool.logical_type(), false); 2];
    let Projection::Expressions { items, .. } = share_projection(comparisons, columns).unwrap()
    else {
        panic!("expected scalar expressions")
    };
    let results = items
        .iter()
        .map(|item| match item {
            ProjectionItem::Compute { expr, .. } => expr.evaluate(&[]).unwrap().truth().unwrap(),
            ProjectionItem::Constant(value) => value.truth().unwrap(),
            _ => panic!("comparison cannot reference an input slot"),
        })
        .collect::<Vec<_>>();
    assert_eq!(results, [Truth::True, Truth::False]);
}
