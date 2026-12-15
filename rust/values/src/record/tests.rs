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

use super::*;
use crate::{DataChunkWriter, Vector};
use types::postgres::{Builtin, Oid};
use types::RecordField;

fn column_batch(column: Vector) -> DataChunk {
    let mut output = DataChunkWriter::new(column.row_count(), 1);
    output.attach(0, column).unwrap();
    output.finish().unwrap()
}

#[test]
fn record_layout_belongs_to_fields_even_for_a_null_parent() {
    use types::PhysicalType;

    let row = LogicalType::row([LogicalType::I32, LogicalType::row([])]);
    let empty = ScalarValue::record(&LogicalType::row([]), vec![]).unwrap();
    let record = ScalarValue::record(&row, vec![ScalarValue::integer(42), empty]).unwrap();
    let absent = ScalarValue::null(row);
    assert_eq!(record.physical_type(), None);
    assert_eq!(absent.physical_type(), None);
    assert_eq!(ScalarValue::NULL.physical_type(), Some(PhysicalType::Null));

    let batch = DataChunk::from_rows(vec![vec![record], vec![absent]]).unwrap();
    let column = batch.column(0).unwrap();
    assert_eq!(column.physical_type(), None);
    for index in 0..2 {
        let value = column.get(index).unwrap();
        assert_eq!(value.is_null(), index == 1);
        assert_eq!(value.physical_type(), None);
        let number = value.field(0).unwrap();
        assert_eq!(number.physical_type(), Some(PhysicalType::I64));
        assert_eq!(number.as_i64().unwrap(), (index == 0).then_some(42));
        assert_eq!(value.field(1).unwrap().physical_type(), None);
    }
}

#[test]
fn opaque_fields_cannot_be_hidden_inside_a_present_record() {
    let opaque = LogicalType::opaque(Oid(16001), -1, Oid::INVALID).unwrap();
    let inner = LogicalType::row([opaque]);
    let outer = LogicalType::row([inner.clone()]);
    let child = ScalarValue::null(inner);
    assert_eq!(
        ScalarValue::record(&outer, vec![child.clone()]),
        Err(Error::TypeMismatch)
    );
    let fields = column_batch(Vector::constant(child, 1));
    assert!(matches!(
        Vector::record(&outer, fields, None),
        Err(Error::TypeMismatch)
    ));
}

#[test]
fn present_null_fields_and_null_parents_are_distinct_after_selection() {
    let t = LogicalType::row([LogicalType::I32]);
    let fields = DataChunk::from_rows(
        [Some(99), None, Some(77), Some(5)]
            .map(|n| vec![n.map_or(ScalarValue::NULL, ScalarValue::integer)])
            .into(),
    )
    .unwrap();
    let record = Vector::record(
        &t,
        fields,
        Some(NullBuffer::from(vec![true, true, false, true])),
    )
    .unwrap();
    let batch = column_batch(record)
        .select(vec![1, 2, 3])
        .unwrap()
        .select(vec![2, 1, 0, 2])
        .unwrap()
        .select(vec![1, 2, 3])
        .unwrap();
    let col = batch.column(0).unwrap();
    let null_parent = col.get(0).unwrap();
    assert!(null_parent.is_null());
    assert_eq!(null_parent.field(0).unwrap().as_i64(), Ok(None));
    let present = col.get(1).unwrap();
    assert!(!present.is_null());
    assert_eq!(present.field(0).unwrap().as_i64(), Ok(None));
    assert_ne!(null_parent, present);
    assert_eq!(present.field(1), Err(Error::MissingInput));
    assert_eq!(col.get(2).unwrap().field(0).unwrap().as_i64(), Ok(Some(5)));
    let materialized = col.get_value(1).unwrap();
    let joined = DataChunk::concat(vec![batch.clone(), batch]).unwrap();
    for i in [0, 3] {
        let col = joined.column(0).unwrap();
        assert!(col.is_null(i).unwrap());
        assert_eq!(col.get_value(i + 1).unwrap(), materialized);
        assert_eq!(
            col.get(i + 2).unwrap().field(0).unwrap().as_i64(),
            Ok(Some(5))
        );
    }
    drop(joined);
    assert_eq!(
        materialized,
        ScalarValue::record(&t, vec![ScalarValue::NULL]).unwrap()
    );
}

#[test]
fn nested_record_carries_numeric_text_and_enum_declarations() {
    let amount = LogicalType::numeric(9, 2).unwrap();
    let label = Builtin::Varchar
        .declared(20)
        .unwrap()
        .with_collation_oid(Oid::C_COLLATION)
        .unwrap();
    let state = LogicalType::named_enum(Oid(13070), [(Oid(13075), "running".into())]).unwrap();
    let item = LogicalType::row([amount.clone(), label.clone(), state.clone()]);
    let total = LogicalType::numeric(10, 2).unwrap();
    let outer = LogicalType::record([
        RecordField::new("item", item.clone()),
        RecordField::new("total", total.clone()),
    ]);
    let value = ScalarValue::record(
        &item,
        vec![
            ScalarValue::decimal_with_type(
                &amount,
                crate::Decimal::from_sql_text(b"123.45").unwrap(),
            )
            .unwrap(),
            ScalarValue::from_bytes(&label, b"A").unwrap(),
            ScalarValue::named_enum(&state, Oid(13075)).unwrap(),
        ],
    )
    .unwrap();
    let valid = ScalarValue::record(
        &outer,
        vec![
            value,
            ScalarValue::decimal_with_type(
                &total,
                crate::Decimal::from_sql_text(b"246.90").unwrap(),
            )
            .unwrap(),
        ],
    )
    .unwrap();
    let nested_null =
        ScalarValue::record(&outer, vec![ScalarValue::NULL, ScalarValue::NULL]).unwrap();
    let empty = ScalarValue::null(outer.clone());
    let rows = vec![vec![valid], vec![nested_null], vec![empty]];
    let batch = DataChunk::from_rows(rows.clone()).unwrap();
    let records = batch.column(0).unwrap();
    let (index, bound) = outer.bind_field("item").unwrap();
    let selected = records.get(0).unwrap().field(index).unwrap();
    assert_eq!(selected.to_logical_type(), *bound);
    assert_eq!(selected.field(0).unwrap().to_logical_type(), amount);
    assert_eq!(selected.field(1).unwrap().to_logical_type(), label);
    assert_eq!(selected.field(2).unwrap().named_enum_label(), Ok("running"));
    assert_eq!(
        records.get(0).unwrap().field(1).unwrap().to_logical_type(),
        total
    );
    for i in [1, 2] {
        let child = records
            .get(i)
            .unwrap()
            .field(index)
            .unwrap()
            .field(1)
            .unwrap();
        assert!(child.is_null());
        assert_eq!(child.to_logical_type(), label);
    }
    assert_eq!(batch.into_rows(), rows);
}

#[test]
fn empty_record_shape_and_child_validation_are_explicit() {
    let empty = LogicalType::row([]);
    for n in [0, 3] {
        let fields = DataChunk::empty_columns(n);
        let column = Vector::record(&empty, fields, None).unwrap();
        assert_eq!(column.row_count(), n);
        for i in 0..n {
            let ScalarValueView::Record { value, .. } = column.get(i).unwrap() else {
                panic!()
            };
            assert!(value.is_empty());
            assert_eq!(
                column.get_value(i).unwrap(),
                ScalarValue::record(&empty, vec![]).unwrap()
            );
        }
    }
    let empty_fields = DataChunk::empty_columns(1);
    assert!(Vector::record(&empty, empty_fields.clone(), Some(NullBuffer::new_null(2))).is_err());
    let one = LogicalType::row([LogicalType::I32]);
    assert!(Vector::record(&one, empty_fields, None).is_err());
    let wrong_type = DataChunk::from_rows(vec![vec![ScalarValue::bigint(1)]]).unwrap();
    assert!(Vector::record(&one, wrong_type, None).is_err());
    assert!(ScalarValue::record(&one, vec![ScalarValue::bigint(1)]).is_err());
    let nested = LogicalType::row([one.clone()]);
    let wrong_shape = ScalarValue::record(&empty, vec![]).unwrap();
    assert!(ScalarValue::record(&nested, vec![wrong_shape]).is_err());
    let present = ScalarValue::record(&one, vec![ScalarValue::NULL]).unwrap();
    assert!(present.with_type(&empty).is_err());
}
