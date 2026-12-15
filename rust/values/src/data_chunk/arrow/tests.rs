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
use types::ColumnDesc;

fn one_column(declaration: &LogicalType) -> SchemaRef {
    schema(
        &RowLayout::new(vec![ColumnDesc {
            logical_type: declaration.clone(),
            nullable: true,
        }]),
        &["x"],
    )
    .unwrap()
}

fn import(array: ArrayRef, field: Field) -> Result<DataChunk, ArrowError> {
    DataChunk::from_arrow(&RecordBatch::try_new(
        Arc::new(Schema::new(vec![field])),
        vec![array],
    )?)
}

#[test]
fn import_rejects_unregistered_layouts_and_type_modifiers() {
    for layout in [
        DataType::Int8,
        DataType::UInt8,
        DataType::UInt16,
        DataType::UInt32,
        DataType::UInt64,
        DataType::Date32,
        DataType::Time64(arrow_schema::TimeUnit::Microsecond),
        DataType::Timestamp(arrow_schema::TimeUnit::Microsecond, None),
    ] {
        let field = Field::new("x", layout.clone(), true);
        assert!(import(new_null_array(&layout, 1), field).is_err());
    }
    let field = Field::new("x", DataType::Int32, true);
    let numbers = Arc::new(Int32Array::from(vec![1]));
    for attribute in [
        ("seekdb.sql.integer_bits", "24"),
        ("seekdb.sql.type", "DATE"),
    ] {
        let invalid = field.clone().with_metadata([attribute]);
        assert!(import(numbers.clone(), invalid).is_err());
    }
    let other = field.with_metadata([("vendor.tag", "42")]);
    assert_eq!(
        import(numbers, other).unwrap().into_rows(),
        [[ScalarValue::integer(1)]]
    );

    let bytes = Arc::new(BinaryArray::from(vec![b"abc".as_slice()]));
    let field = Field::new("b", DataType::Binary, true);
    let chunk = import(bytes.clone(), field.clone()).unwrap();
    assert_eq!(chunk.column(0).unwrap().logical_type(), &LogicalType::BYTEA);
    let field = field.with_metadata([("seekdb.sql.type", "BINARY"), ("seekdb.sql.max_bytes", "3")]);
    assert!(import(bytes, field).is_err());
}

#[test]
fn decimal_import_checks_coefficients_and_shares_valid_buffers() {
    for p in [1, 9, 10, 18, 19, 38, 39, 65] {
        let declaration = LogicalType::decimal(p, 0).unwrap();
        let schema = one_column(&declaration);
        let value = ScalarValue::decimal_with_type(
            &declaration,
            crate::Decimal::from_sql_text(b"1").unwrap(),
        )
        .unwrap();
        let input =
            DataChunk::from_rows(vec![vec![value.clone()], vec![ScalarValue::NULL]]).unwrap();
        let selected = input.clone().select(vec![1, 0, 0]).unwrap();
        let gathered = selected.to_arrow(schema.clone()).unwrap();
        assert_eq!(
            DataChunk::from_arrow(&gathered).unwrap().into_rows(),
            selected.into_rows()
        );
        let batch = input.to_arrow(schema.clone()).unwrap();
        assert!(Arc::ptr_eq(
            input.column(0).unwrap().array().unwrap(),
            batch.column(0)
        ));
        let restored = DataChunk::from_arrow(&batch).unwrap();
        assert!(Arc::ptr_eq(
            restored.column(0).unwrap().array().unwrap(),
            batch.column(0)
        ));
        assert_eq!(restored.into_rows(), input.into_rows());
        let mut writer = DataChunkWriter::new(3, 1);
        writer.attach(0, Vector::constant(value, 3)).unwrap();
        let expanded = writer.finish().unwrap().to_arrow(schema).unwrap();
        assert_eq!(expanded.num_rows(), 3);
        let restored = DataChunk::from_arrow(&expanded).unwrap();
        assert!(matches!(
            restored.column(0).unwrap().get(2),
            Ok(ScalarValueView::Decimal { .. })
        ));
    }
    let invalid = Decimal32Array::from(vec![1_000_000_000])
        .with_precision_and_scale(9, 2)
        .unwrap();
    let field = Field::new("x", invalid.data_type().clone(), true);
    assert!(import(Arc::new(invalid), field).is_err());
}

#[test]
fn decimal_import_rejects_negative_scale_and_noncanonical_width() {
    let negative_scale = Decimal32Array::from(vec![1])
        .with_precision_and_scale(8, -1)
        .unwrap();
    let wide = Decimal64Array::from(vec![1])
        .with_precision_and_scale(9, 2)
        .unwrap();
    for array in [Arc::new(negative_scale) as ArrayRef, Arc::new(wide)] {
        let field = Field::new("d", array.data_type().clone(), true);
        assert!(import(array, field).is_err());
    }
}

#[test]
fn catalog_type_and_collation_survive_empty_all_null_and_populated_batches() {
    let text = Oid::TEXT.logical_type();
    let varchar = Oid::VARCHAR.declared(2).unwrap();
    for t in [
        text.clone(),
        text.with_collation_oid(Oid::INVALID).unwrap(),
        text.with_collation_oid(Oid::C_COLLATION).unwrap(),
        varchar.clone(),
        varchar.with_collation_oid(Oid::C_COLLATION).unwrap(),
        Oid::BPCHAR.declared(2).unwrap(),
        Oid::BYTEA.logical_type(),
        Oid::BOOL.logical_type(),
        Oid::REGPROC.logical_type(),
        Oid::REGTYPE.logical_type(),
        Oid::OID.logical_type(),
        LogicalType::numeric(9, 2).unwrap(),
    ] {
        let schema = one_column(&t);
        let payload = if t.is_text() {
            ScalarValue::from_bytes(&t, "中🙂".as_bytes()).unwrap()
        } else if t.is_binary_string() {
            ScalarValue::from_bytes(&t, &[0, 255]).unwrap()
        } else if t.decimal_parts().is_some() {
            ScalarValue::decimal_with_type(&t, crate::Decimal::from_sql_text(b"3.50").unwrap())
                .unwrap()
        } else {
            ScalarValue::bigint(1).with_type(&t).unwrap()
        };
        for values in [
            vec![],
            vec![ScalarValue::null(t.clone())],
            vec![payload.clone(), ScalarValue::NULL],
        ] {
            let mut writer = DataChunkWriter::with_types(values.len(), [Some(&t)].into_iter());
            for (row, value) in values.into_iter().enumerate() {
                writer.column(0).unwrap().set(row, value).unwrap();
            }
            let source = writer.finish().unwrap();
            let batch = source.to_arrow(schema.clone()).unwrap();
            let restored = DataChunk::from_arrow(&batch).unwrap();
            assert_eq!(restored.column(0).unwrap().logical_type(), &t);
            assert_eq!(restored.into_rows(), source.into_rows());
        }
    }
}

#[test]
fn catalog_import_rejects_invalid_payloads_and_inconsistent_metadata() {
    let field = one_column(&Oid::BOOL.logical_type()).field(0).clone();
    assert!(import(Arc::new(Int8Array::from(vec![2])), field.clone()).is_err());
    let integers = DataChunk::from_rows(vec![vec![ScalarValue::bigint(1)]]).unwrap();
    assert!(integers
        .to_arrow(Arc::new(Schema::new(vec![field])))
        .is_err());
    let oid = one_column(&Oid::OID.logical_type()).field(0).clone();
    assert!(import(Arc::new(Int64Array::from(vec![-1])), oid).is_err());
    let field = one_column(&Oid::VARCHAR.declared(2).unwrap())
        .field(0)
        .clone();
    assert!(import(Arc::new(StringArray::from(vec!["abc"])), field.clone()).is_err());
    for (key, value) in [
        (TYPE_OID, "0"),
        (TYPE_OID, "16"),
        (TYPMOD, "0"),
        (COLLATION_OID, "9999999"),
        ("seekdb.sql.max_chars", "500"),
    ] {
        let mut metadata = field.metadata().clone();
        metadata.insert(key, value);
        let wrong = field.clone().with_metadata(metadata);
        assert!(import(Arc::new(StringArray::from(vec!["x"])), wrong).is_err());
    }
}

#[test]
fn arrow_rejects_declarations_without_a_lossless_mapping() {
    for logical_type in [
        Oid::NUMERIC.logical_type(),
        LogicalType::numeric(5, -1).unwrap(),
        LogicalType::numeric(90, 2).unwrap(),
        LogicalType::varchar(0, TextCollation::C)
            .with_collation_oid(Oid::DEFAULT_COLLATION)
            .unwrap(),
        LogicalType::text(::types::LobSize::Tiny, TextCollation::C)
            .with_collation_oid(Oid::DEFAULT_COLLATION)
            .unwrap(),
        LogicalType::row([LogicalType::I32]),
        LogicalType::opaque(Oid(16001), 47, Oid::INVALID).unwrap(),
        LogicalType::named_enum(Oid(16002), [(Oid(16003), "label".into())]).unwrap(),
    ] {
        let layout = RowLayout::new(vec![ColumnDesc {
            logical_type,
            nullable: true,
        }]);
        assert!(schema(&layout, &["x"]).is_err());
    }
}
