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

use crate::{Error, SqlType, Value, ValueRef};

/// Logical metadata for one slot, independent of how its value is stored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ColumnDesc {
    pub ty: SqlType,
    pub nullable: bool,
}

/// Columns in the slot order expected by a bound expression or its consumer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RowLayout {
    columns: Vec<ColumnDesc>,
}

impl RowLayout {
    pub fn new(columns: Vec<ColumnDesc>) -> Self {
        Self { columns }
    }

    pub fn len(&self) -> usize {
        self.columns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    pub fn column(&self, slot: usize) -> Option<&ColumnDesc> {
        self.columns.get(slot)
    }
}

/// A read-only row. Borrowed values stay valid for the borrow of this row.
/// A missing slot or failed read is distinct from a SQL NULL.
pub trait Row {
    fn layout(&self) -> &RowLayout;
    fn value(&self, slot: usize) -> Result<ValueRef<'_>, Error>;
}

/// Owns the values, shares the layout, and can outlive its source row or cursor.
/// Assignment coercion and nullability checks belong to the caller's write path.
#[derive(Clone)]
pub struct OwnedRow<'layout> {
    layout: &'layout RowLayout,
    values: Vec<Value>,
}

impl<'layout> OwnedRow<'layout> {
    pub fn new(layout: &'layout RowLayout, values: Vec<Value>) -> Result<Self, Error> {
        if values.len() != layout.len() {
            return Err(Error::InvalidRow);
        }
        Ok(Self { layout, values })
    }

    /// Work buffer for a row under construction, prior to write validation.
    pub fn nulls(layout: &'layout RowLayout) -> Self {
        Self {
            layout,
            values: vec![Value::Null; layout.len()],
        }
    }

    pub fn materialize(layout: &'layout RowLayout, row: &impl Row) -> Result<Self, Error> {
        let source = row.layout();
        if !std::ptr::eq(layout, source) && layout != source {
            return Err(Error::InvalidRow);
        }
        let values = (0..layout.len())
            .map(|slot| row.value(slot).map(ValueRef::into_owned))
            .collect::<Result<_, _>>()?;
        Ok(Self { layout, values })
    }

    pub fn values(&self) -> &[Value] {
        &self.values
    }

    pub fn set(&mut self, slot: usize, value: Value) -> Result<(), Error> {
        *self.values.get_mut(slot).ok_or(Error::MissingInput)? = value;
        Ok(())
    }
}

impl Row for OwnedRow<'_> {
    fn layout(&self) -> &RowLayout {
        self.layout
    }

    fn value(&self, slot: usize) -> Result<ValueRef<'_>, Error> {
        self.values
            .get(slot)
            .map(Value::as_ref)
            .ok_or(Error::MissingInput)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use crate::{
        BinaryOp, BinaryStringType, CollationCoercibility, IntegerType, IntegerWidth, Node, Program,
    };

    use super::*;

    struct BorrowedRow<'row> {
        row: &'row OwnedRow<'row>,
        reads: &'row Cell<[usize; 2]>,
    }

    impl Row for BorrowedRow<'_> {
        fn layout(&self) -> &RowLayout {
            self.row.layout()
        }

        fn value(&self, slot: usize) -> Result<ValueRef<'_>, Error> {
            let mut reads = self.reads.get();
            *reads.get_mut(slot).ok_or(Error::MissingInput)? += 1;
            self.reads.set(reads);
            self.row.value(slot)
        }
    }

    #[test]
    fn bound_input_reads_only_referenced_slots() {
        let layout = RowLayout::new(vec![
            ColumnDesc {
                ty: SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits16)),
                nullable: true,
            },
            ColumnDesc {
                ty: SqlType::Varbinary(BinaryStringType {
                    max_bytes: 32768,
                    coercibility: CollationCoercibility::Implicit,
                }),
                nullable: true,
            },
        ]);
        let payload = vec![b'x'; 32768];
        let mut row = OwnedRow::new(
            &layout,
            vec![Value::Signed(7), Value::Binary(payload.into())],
        )
        .unwrap();
        let expr = Program::prepare(vec![
            Node::Input(0),
            Node::Constant(Value::Signed(1)),
            Node::Binary(BinaryOp::AddSigned, 0, 1),
            Node::Input(1),
        ])
        .unwrap();
        let reads = Cell::new([0, 0]);
        let borrowed = BorrowedRow {
            row: &row,
            reads: &reads,
        };
        assert_eq!(expr.evaluate_row(2, &borrowed), Ok(Value::Signed(8)));
        assert_eq!(reads.get(), [1, 0]);
        assert_eq!(expr.evaluate_row(2, &row), Ok(Value::Signed(8)));
        assert_eq!(expr.evaluate_row(3, &borrowed), Ok(row.values()[1].clone()));
        assert_eq!(reads.get(), [1, 1]);

        row.set(0, Value::Null).unwrap();
        assert_eq!(expr.evaluate_row(2, &row), Ok(Value::Null));
        assert_eq!(row.value(2), Err(Error::MissingInput));
        assert!(matches!(
            OwnedRow::new(&layout, vec![Value::Null]),
            Err(Error::InvalidRow)
        ));
    }
}
