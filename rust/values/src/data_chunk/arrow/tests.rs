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
use crate::{ScalarValueView, UNIX_TO_PG_MICROS};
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

fn temporal_column(declaration: &LogicalType, rows: &[Option<Temporal>]) -> DataChunk {
    let mut out = DataChunkWriter::with_types(rows.len(), std::iter::once(Some(declaration)));
    let writer = out.column(0).unwrap();
    for (row_index, time) in rows.iter().enumerate() {
        if let Some(time) = time {
            writer.set(row_index, ScalarValue::temporal(*time)).unwrap();
        } else {
            writer.set_null(row_index).unwrap();
        }
    }
    out.finish().unwrap()
}

fn import(array: ArrayRef, field: Field) -> Result<DataChunk, ArrowError> {
    DataChunk::from_arrow(&RecordBatch::try_new(
        Arc::new(Schema::new(vec![field])),
        vec![array],
    )?)
}

#[test]
fn date32_round_trips_the_visible_range_and_preserves_bitmap_offsets() {
    let declaration = LogicalType::DATE;
    let schema = one_column(&declaration);
    let dates = temporal_column(
        &declaration,
        &[
            Some(Temporal::infinity(ValueKind::Date, true).unwrap()),
            None,
            Some(Temporal::date(-10957).unwrap()),
            Some(Temporal::date(0).unwrap()),
            Some(Temporal::infinity(ValueKind::Date, false).unwrap()),
        ],
    );
    assert!(dates.to_arrow(schema.clone()).is_err());
    let visible = dates.select(vec![1, 2, 3]).unwrap();
    let batch = visible.to_arrow(schema).unwrap();
    let array = concrete::<Date32Array>(batch.column(0)).unwrap();
    assert_eq!(
        array.iter().collect::<Vec<_>>(),
        [None, Some(0), Some(10957)]
    );
    assert_eq!(array.nulls().unwrap().offset(), 1);
    let restored = DataChunk::from_arrow(&batch).unwrap();
    assert_eq!(
        restored
            .column(0)
            .unwrap()
            .array()
            .unwrap()
            .nulls()
            .unwrap()
            .offset(),
        1
    );
    assert_eq!(restored.into_rows(), visible.into_rows());
    let invalid = Arc::new(Date32Array::from(vec![i32::MIN]));
    assert!(import(invalid, Field::new("x", DataType::Date32, true)).is_err());
}

#[test]
fn unix_conversion_checks_only_selected_non_null_timestamps() {
    const LIMIT: i64 = 9_222_425_352_054_775_807;
    assert_eq!(LIMIT + UNIX_TO_PG_MICROS, i64::MAX);
    for declaration in [
        LogicalType::datetime(6).unwrap(),
        LogicalType::timestamp(6).unwrap(),
    ] {
        let schema = one_column(&declaration);
        let kind = declaration.value_kind();
        let zone = (kind == ValueKind::Timestamp).then(|| "UTC".into());
        assert_eq!(
            schema.field(0).data_type(),
            &DataType::Timestamp(TimeUnit::Microsecond, zone)
        );
        let input = temporal_column(
            &declaration,
            &[
                Some(Temporal::infinity(kind, false).unwrap()),
                Some(Temporal::finite(kind, LIMIT + 1).unwrap()),
                Some(Temporal::finite(kind, LIMIT).unwrap()),
                None,
                Some(Temporal::finite(kind, -1).unwrap()),
            ],
        );
        for row in [0, 1] {
            assert!(input
                .clone()
                .select(vec![row])
                .unwrap()
                .to_arrow(schema.clone())
                .is_err());
        }
        let nulls = input
            .clone()
            .select(vec![3, 3])
            .unwrap()
            .to_arrow(schema.clone())
            .unwrap();
        assert_eq!(nulls.column(0).null_count(), 2);
        let visible = input
            .select(vec![0, 4, 2, 3, 4, 1])
            .unwrap()
            .select(vec![1, 2, 3, 4])
            .unwrap();
        let batch = visible.to_arrow(schema).unwrap();
        let array = concrete::<TimestampMicrosecondArray>(batch.column(0)).unwrap();
        assert_eq!(
            array.iter().collect::<Vec<_>>(),
            [
                Some(UNIX_TO_PG_MICROS - 1),
                Some(i64::MAX),
                None,
                Some(UNIX_TO_PG_MICROS - 1)
            ]
        );
        assert_eq!(
            DataChunk::from_arrow(&batch).unwrap().into_rows(),
            visible.into_rows()
        );
    }
}

#[test]
fn temporal_metadata_and_unrepresentable_values_fail_closed() {
    let time = LogicalType::time(3).unwrap();
    let field = one_column(&time).field(0).clone();
    for value in [-1, 1, 86_400_000_000] {
        assert!(import(
            Arc::new(Time64MicrosecondArray::from(vec![value])),
            field.clone()
        )
        .is_err());
    }
    let valid = temporal_column(&time, &[None, Some(Temporal::time(1000).unwrap())]);
    let external = valid.to_arrow(one_column(&time)).unwrap();
    assert_eq!(
        DataChunk::from_arrow(&external).unwrap().into_rows(),
        valid.into_rows()
    );
    let end = temporal_column(&time, &[Some(Temporal::time(86_400_000_000).unwrap())]);
    assert!(end.to_arrow(one_column(&time)).is_err());
    assert!(end.to_arrow(one_column(&LogicalType::I64)).is_err());
    let datetime = LogicalType::datetime(3).unwrap();
    let field = one_column(&datetime).field(0).clone();
    let null = temporal_column(&datetime, &[None]);
    assert!(null.to_arrow(one_column(&LogicalType::NULL)).is_err());
    let restored =
        DataChunk::from_arrow(&null.to_arrow(one_column(&datetime)).unwrap()).unwrap();
    assert_eq!(restored.column(0).unwrap().logical_type(), &datetime);
    for value in [i64::MIN, UNIX_TO_PG_MICROS + 1] {
        assert!(import(
            Arc::new(TimestampMicrosecondArray::from(vec![value])),
            field.clone()
        )
        .is_err());
    }
    let mut metadata = field.metadata().clone();
    metadata.insert(FRACTIONAL_SECONDS, "7");
    assert!(import(
        Arc::new(TimestampMicrosecondArray::from(vec![0])),
        field.with_metadata(metadata)
    )
    .is_err());
    let bad_zone = TimestampMicrosecondArray::from(vec![0]).with_timezone("Asia/Shanghai");
    let bad_unit = arrow_array::TimestampMillisecondArray::from(vec![0]);
    for array in [Arc::new(bad_zone) as ArrayRef, Arc::new(bad_unit)] {
        let field = Field::new("x", array.data_type().clone(), true);
        assert!(import(array, field).is_err());
    }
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
    let text = Builtin::Text.logical_type();
    let varchar = Builtin::Varchar.declared(2).unwrap();
    for t in [
        text.clone(),
        text.with_collation_oid(Oid::INVALID).unwrap(),
        text.with_collation_oid(Oid::C_COLLATION).unwrap(),
        varchar.clone(),
        varchar.with_collation_oid(Oid::C_COLLATION).unwrap(),
        Builtin::Bpchar.declared(2).unwrap(),
        Builtin::Bytea.logical_type(),
        Builtin::Bool.logical_type(),
        Builtin::Regproc.logical_type(),
        Builtin::Regtype.logical_type(),
        Builtin::Oid.logical_type(),
        LogicalType::numeric(9, 2).unwrap(),
    ] {
        let schema = one_column(&t);
        let payload = if t.value_kind().is_text() {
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
    let field = one_column(&Builtin::Bool.logical_type()).field(0).clone();
    assert!(import(Arc::new(Int8Array::from(vec![2])), field.clone()).is_err());
    let native = DataChunk::from_rows(vec![vec![ScalarValue::bigint(1)]]).unwrap();
    assert!(native.to_arrow(Arc::new(Schema::new(vec![field]))).is_err());
    let oid = one_column(&Builtin::Oid.logical_type()).field(0).clone();
    assert!(import(Arc::new(Int64Array::from(vec![-1])), oid).is_err());
    let field = one_column(&Builtin::Varchar.declared(2).unwrap())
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
        Builtin::Numeric.logical_type(),
        LogicalType::numeric(5, -1).unwrap(),
        LogicalType::numeric(90, 2).unwrap(),
        LogicalType::text(ValueKind::TinyText, TextCollation::C)
            .unwrap()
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
