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
use crate::{ScalarValue, ScalarValueView};
use arrow_array::{Array, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use types::{IntegerWidth, LobSize, LogicalType};

fn schema(names: &[&str]) -> Arc<Schema> {
    Arc::new(Schema::new(
        names
            .iter()
            .map(|&n| Field::new(n, DataType::Int64, true))
            .collect::<Vec<_>>(),
    ))
}

#[test]
fn slices_forward_the_same_arrow_allocation_and_keep_validity_offsets() {
    let source = Int64Array::from(vec![Some(99), None, Some(20), Some(30), None, Some(50)]);
    let start = source.values()[1..].as_ptr();
    let batch = RecordBatch::try_new(schema(&["original"]), vec![Arc::new(source)]).unwrap();
    let input = DataChunk::from_arrow(&batch)
        .unwrap()
        .select(vec![1, 2, 3, 4])
        .unwrap();
    drop(batch);
    let mut out = DataChunkWriter::new(4, 2);
    out.forward(0, &input, 0).unwrap();
    out.forward(1, &input, 0).unwrap();
    drop(input);
    let result = out.finish().unwrap().to_arrow(schema(&["x", "x"])).unwrap();
    for column in result.columns() {
        let a = column.as_any().downcast_ref::<Int64Array>().unwrap();
        assert_eq!(a.values().as_ptr(), start);
        assert_eq!(
            a.iter().collect::<Vec<_>>(),
            [None, Some(20), Some(30), None]
        );
    }
}

#[test]
fn compose_selections_and_align_a_new_dense_column_by_logical_row() {
    let input = DataChunk::from_rows(vec![
        vec![ScalarValue::bigint(10)],
        vec![ScalarValue::NULL],
        vec![ScalarValue::bigint(30)],
    ])
    .unwrap()
    .select(vec![2, 0, 1, 2])
    .unwrap()
    .select(vec![2, 0, 0])
    .unwrap();
    let I64View::Indexed { indices, .. } = input.column(0).unwrap().i64_view().unwrap() else {
        panic!()
    };
    assert_eq!(indices, [1, 2, 2]);
    let mut out = DataChunkWriter::new(3, 2);
    out.forward(0, &input, 0).unwrap();
    let dense = out.column(1).unwrap().i64_output().unwrap();
    dense.values.copy_from_slice(&[1, 2, 3]);
    let result = out.finish().unwrap().to_arrow(schema(&["a", "b"])).unwrap();
    let restored = DataChunk::from_arrow(&result).unwrap().into_rows();
    assert_eq!(
        restored,
        [
            vec![ScalarValue::null(LogicalType::I64), ScalarValue::bigint(1)],
            vec![ScalarValue::bigint(30), ScalarValue::bigint(2)],
            vec![ScalarValue::bigint(30), ScalarValue::bigint(3)]
        ]
    );
}

#[test]
fn writer_rejects_incomplete_columns_and_distinguishes_null_from_missing() {
    let input = DataChunk::empty_columns(2);
    assert_eq!(
        input.clone().into_rows(),
        vec![Vec::<ScalarValue>::new(); 2]
    );
    assert_eq!(input.select(vec![2]).unwrap_err(), Error::InvalidRow);
    let mut out = DataChunkWriter::new(2, 1);
    assert_eq!(out.column(0).unwrap().set_null(1), Err(Error::InvalidRow));
    out.column(0).unwrap().set_null(0).unwrap();
    assert_eq!(out.finish().unwrap_err(), Error::InvalidRow);
    let mut out = DataChunkWriter::new(2, 1);
    out.column(0).unwrap().set_null(0).unwrap();
    out.column(0).unwrap().set_bytes(1, b"xyz").unwrap();
    let result = out.finish().unwrap();
    let col = result.column(0).unwrap();
    assert_eq!(col.is_null(0), Ok(true));
    assert_eq!(col.read_bytes(1), Ok(Some(b"xyz".as_slice())));
    assert_eq!(col.read_i64(1), Err(Error::TypeMismatch));
    assert!(col.get(2).is_err());
    let zero = DataChunk::empty_columns(7)
        .to_arrow(schema(&[]))
        .unwrap();
    assert_eq!(DataChunk::from_arrow(&zero).unwrap().row_count(), 7);
}

#[test]
fn a_typed_null_and_an_inline_integer_retain_their_declarations() {
    let value = ScalarValue::bigint(-7);
    assert_eq!(value.to_logical_type(), LogicalType::I64);
    assert_eq!(value.as_i64(), Ok(Some(-7)));
    let null = ScalarValue::null(LogicalType::I64);
    assert_eq!(null.to_logical_type(), value.to_logical_type());
    assert_eq!(null.as_i64(), Ok(None));
    #[cfg(target_pointer_width = "64")]
    {
        // A typed NULL retains the full declaration without a separate allocation.
        assert!(size_of::<ScalarValue>() <= 24);
        assert!(size_of::<Option<ScalarValue>>() <= 24);
        assert!(size_of::<ScalarValueView<'_>>() <= 32);
        assert!(size_of::<VectorWriter>() <= 96);
    }
}

#[test]
fn arrow_schema_preserves_integer_width_and_rejects_lossy_float_declarations() {
    use types::{ColumnDesc, RowLayout};

    let field = |logical_type| {
        arrow::schema(
            &RowLayout::new(vec![ColumnDesc {
                logical_type,
                nullable: false,
            }]),
            &["n"],
        )
    };
    for (logical_type, expected, bits) in [
        (LogicalType::I24, DataType::Int32, Some("24")),
        (LogicalType::I32, DataType::Int32, None),
        (LogicalType::U24, DataType::UInt32, Some("24")),
        (LogicalType::U32, DataType::UInt32, None),
        (LogicalType::F32, DataType::Float32, None),
        (LogicalType::F64, DataType::Float64, None),
    ] {
        let schema = field(logical_type).unwrap();
        let column = schema.field(0);
        assert_eq!(column.data_type(), &expected);
        assert_eq!(
            column
                .metadata()
                .get("seekdb.sql.integer_bits")
                .map(String::as_str),
            bits
        );
    }
    for floating_type in [
        LogicalType::computed_floating(LogicalType::F64, Some(2)).unwrap(),
        LogicalType::declare_floating(LogicalType::F32, 8, Some(2)).unwrap(),
        LogicalType::UNSIGNED_F32,
    ] {
        assert!(field(floating_type).is_err());
    }
}

#[test]
fn arrow_text_metadata_accepts_charset_aliases_and_requires_canonical_collation() {
    use charset::TextCollation;
    use types::{ColumnDesc, RowLayout};

    let text = TextCollation::C;
    let logical_type = LogicalType::varchar(8, text);
    let schema = arrow::schema(
        &RowLayout::new(vec![ColumnDesc {
            logical_type,
            nullable: false,
        }]),
        &["s"],
    )
    .unwrap();
    let field = schema.field(0);
    assert_eq!(field.metadata()["seekdb.sql.charset"], "utf8mb4");
    assert_eq!(field.metadata()["seekdb.sql.collation"], "C");
    let import = |charset: &str, collation: &str| {
        let mut metadata = field.metadata().clone();
        metadata.insert("seekdb.sql.charset", charset);
        metadata.insert("seekdb.sql.collation", collation);
        let schema = Arc::new(Schema::new(vec![field.clone().with_metadata(metadata)]));
        let batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(arrow_array::StringArray::from(vec!["猫😀"]))],
        )
        .unwrap();
        DataChunk::from_arrow(&batch)
    };
    assert_eq!(
        import("UTF8", "C")
            .unwrap()
            .column(0)
            .unwrap()
            .get(0)
            .unwrap(),
        ScalarValueView::try_bytes(&LogicalType::varchar(8, text), "猫😀".as_bytes()).unwrap()
    );
    assert!(import("latin1", "C").is_err());
    assert!(import("binary", "C").is_err());
    assert!(import("utf8", "binary").is_err());
    for old in [
        "c",
        "utf8mb4_0900_ai_ci",
        "utf8mb4_general_ci",
        "utf8mb4_bin",
        "utf8mb4_unicode_ci",
        "45",
        "46",
        "224",
        "63",
    ] {
        assert!(import("utf8", old).is_err());
    }
}

#[test]
fn arrow_binary_keeps_arbitrary_bytes_and_checks_its_sql_declaration() {
    use types::{ColumnDesc, RowLayout};
    let bytes = 2;
    let layout = RowLayout::new(vec![ColumnDesc {
        logical_type: LogicalType::varbinary(bytes),
        nullable: false,
    }]);
    let schema = arrow::schema(&layout, &["raw"]).unwrap();
    assert!(!schema
        .field(0)
        .metadata()
        .contains_key("seekdb.sql.charset"));
    assert!(!schema
        .field(0)
        .metadata()
        .contains_key("seekdb.sql.collation"));
    let raw = DataChunk::from_rows(vec![vec![ScalarValue::binary(
        [0xff, 0x20].as_slice().into(),
    )]])
    .unwrap();
    let arrow = raw.to_arrow(schema.clone()).unwrap();
    assert_eq!(
        DataChunk::from_arrow(&arrow)
            .unwrap()
            .column(0)
            .unwrap()
            .get(0)
            .unwrap(),
        ScalarValueView::try_bytes(&LogicalType::varbinary(bytes), &[0xff, 0x20]).unwrap()
    );
    for (key, value) in [
        ("seekdb.sql.max_bytes", "1"),
        ("seekdb.sql.max_chars", "2"),
        ("seekdb.sql.charset", "utf8"),
        ("seekdb.sql.charset", "binary"),
        ("seekdb.sql.collation", "utf8_bin"),
    ] {
        let mut meta = schema.field(0).metadata().clone();
        meta.insert(key, value);
        let bad = Arc::new(Schema::new(vec![schema
            .field(0)
            .clone()
            .with_metadata(meta)]));
        assert!(raw.to_arrow(bad.clone()).is_err());
        assert!(DataChunk::from_arrow(
            &RecordBatch::try_new(bad, arrow.columns().to_vec()).unwrap()
        )
        .is_err());
    }
}

#[test]
fn arrow_varchar_checks_the_bound_character_limit_and_collation() {
    use charset::TextCollation;
    use types::{ColumnDesc, RowLayout};
    let text = TextCollation::C;
    let logical_type = LogicalType::varchar(2, text);
    let schema = arrow::schema(
        &RowLayout::new(vec![ColumnDesc {
            logical_type,
            nullable: true,
        }]),
        &["显示名"],
    )
    .unwrap();
    assert_eq!(schema.field(0).metadata()["seekdb.sql.max_chars"], "2");
    let input = DataChunk::from_rows(vec![
        vec![ScalarValue::from_bytes(&LogicalType::varchar(2, text), "你好".as_bytes()).unwrap()],
        vec![ScalarValue::NULL],
    ])
    .unwrap();
    let batch = input.to_arrow(schema.clone()).unwrap();
    assert_eq!(
        DataChunk::from_arrow(&batch).unwrap().into_rows(),
        input.into_rows()
    );
    for (key, value) in [
        ("seekdb.sql.type", "VARBINARY"),
        ("seekdb.sql.max_chars", "NaN"),
        ("seekdb.sql.max_bytes", "8"),
    ] {
        let mut metadata = schema.field(0).metadata().clone();
        metadata.insert(key, value);
        let bad = Arc::new(Schema::new(vec![schema.field(0).clone().with_metadata(metadata)]));
        let bad = RecordBatch::try_new(bad, batch.columns().to_vec()).unwrap();
        assert!(DataChunk::from_arrow(&bad).is_err());
    }
    let long = arrow_array::StringArray::from(vec!["你好啊"]);
    let batch = RecordBatch::try_new(schema, vec![Arc::new(long)]).unwrap();
    assert!(DataChunk::from_arrow(&batch).is_err());
}

#[test]
fn unsigned_and_floating_kernels_share_native_buffers_and_write_validity() {
    let mut out = DataChunkWriter::new(3, 2);
    let mut first = out.column(0).unwrap().u64_output().unwrap();
    first.values.copy_from_slice(&[u64::MAX, 9, 3]);
    first.set_valid(1, false).unwrap();
    assert!(first.set_valid(3, false).is_err());
    let second = out.column(1).unwrap().f64_output().unwrap();
    second.values.copy_from_slice(&[1.5, -0.0, 4.0]);
    let result = out.finish().unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("u", DataType::UInt64, true),
        Field::new("f", DataType::Float64, false),
    ]));
    let batch = result.to_arrow(schema).unwrap();
    let read = DataChunk::from_arrow(&batch).unwrap();
    let NumericView::Dense { values, validity } = read.column(0).unwrap().u64_view().unwrap()
    else {
        panic!()
    };
    assert_eq!(values[0], u64::MAX);
    assert!(!validity.unwrap().is_valid(1));
    let NumericView::Dense { values: f, .. } = read.column(1).unwrap().f64_view().unwrap() else {
        panic!()
    };
    let NumericView::Dense {
        values: original, ..
    } = result.column(1).unwrap().f64_view().unwrap()
    else {
        panic!()
    };
    assert_eq!(f.as_ptr(), original.as_ptr());
    assert!(f[1].is_sign_negative());
}

#[test]
fn typed_temporal_columns_keep_infinity_epoch_and_null_distinct_after_selection() {
    use crate::Temporal;

    let precision = types::LogicalType::check_fractional_seconds(6).unwrap();
    let types = [
        LogicalType::DATE,
        types::LogicalType::datetime(u64::from(precision)).unwrap(),
        types::LogicalType::timestamp(u64::from(precision)).unwrap(),
        types::LogicalType::time(u64::from(precision)).unwrap(),
        LogicalType::YEAR,
    ];
    let mut writer = DataChunkWriter::with_types(4, types.iter().map(Some));
    let rows = [
        [
            Temporal::infinity(&types[0], true).unwrap(),
            Temporal::infinity(&types[1], true).unwrap(),
            Temporal::infinity(&types[2], false).unwrap(),
            Temporal::time(86_400_000_000).unwrap(),
            Temporal::year(0),
        ],
        [
            Temporal::date(0).unwrap(),
            Temporal::datetime(0).unwrap(),
            Temporal::timestamp(0).unwrap(),
            Temporal::time(0).unwrap(),
            Temporal::year(1970),
        ],
        [
            Temporal::date(-1).unwrap(),
            Temporal::datetime(-1).unwrap(),
            Temporal::timestamp(1).unwrap(),
            Temporal::time(42).unwrap(),
            Temporal::year(2026),
        ],
    ];
    for slot in 0..types.len() {
        let column = writer.column(slot).unwrap();
        assert!(column.i64_output().is_none());
        column.set_null(0).unwrap();
        for (row, values) in rows.iter().enumerate() {
            column
                .set(row + 1, ScalarValue::temporal(values[slot]))
                .unwrap();
        }
    }
    let batch = writer.finish().unwrap();
    for slot in 0..types.len() {
        let column = batch.column(slot).unwrap();
        assert!(column.i64_view().is_none());
        assert!(matches!(column.repr(), VectorRepr::Flat(_)));
        assert_eq!(
            column.array().unwrap().data_type(),
            &match column.logical_type() {
                declaration if declaration.is_year() => DataType::UInt16,
                declaration if declaration.is_date() => DataType::Int32,
                _ => DataType::Int64,
            }
        );
    }
    let selected = batch.select(vec![3, 0, 1, 2, 1]).unwrap();
    for (index, src) in [3, 0, 1, 2, 1].into_iter().enumerate() {
        let expected = if src == 0 {
            types.iter().cloned().map(ScalarValue::null).collect()
        } else {
            rows[src - 1]
                .into_iter()
                .zip(&types)
                .map(|(v, t)| ScalarValue::temporal(v).with_type(t).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            selected
                .row(index)
                .unwrap()
                .to_owned_row()
                .unwrap()
                .into_values(),
            expected
        );
    }
}

#[test]
fn invalid_last_datetime_is_rejected_without_rebuilding_the_prefix() {
    use crate::Temporal;
    let t = LogicalType::datetime(3).unwrap();
    let mut batch = DataChunkWriter::with_types(1024, [Some(&t)].into_iter());
    let out = batch.column(0).unwrap();
    for i in 0..1023 {
        if i == 1 {
            out.set_null(i).unwrap();
        } else {
            out.set(
                i,
                ScalarValue::temporal_at(Temporal::datetime(i as i64 * 1000).unwrap(), 3).unwrap(),
            )
            .unwrap();
        }
    }
    assert!(out
        .set(1023, ScalarValue::temporal(Temporal::datetime(1).unwrap()))
        .is_err());
    let prefix = batch.finish_rows(1023).unwrap();
    let v = prefix.column(0).unwrap();
    assert_eq!(v.row_count(), 1023);
    assert!(v.is_null(1).unwrap());
    for i in [0, 1022] {
        assert_eq!(
            v.get_value(i)
                .unwrap()
                .as_temporal()
                .unwrap()
                .unwrap()
                .encoded(),
            i as i64 * 1000
        );
    }
}

#[test]
fn equal_widths_do_not_turn_bit_enum_and_set_into_integer_columns() {
    use charset::TextCollation;
    let labeled = |kind| {
        (if kind {
            LogicalType::enumeration
        } else {
            LogicalType::set
        })(vec![Arc::from(&b"x"[..])], TextCollation::DEFAULT)
        .unwrap()
    };
    let types = [
        LogicalType::bit(1).unwrap(),
        labeled(true),
        labeled(false),
        LogicalType::U64,
    ];
    let mut writer = DataChunkWriter::with_types(2, types.iter().map(Some));
    let values = [
        ScalarValue::bit_value(types[0].bit_width().unwrap(), 1).unwrap(),
        ScalarValue::enumeration(&types[1], 1).unwrap(),
        ScalarValue::set(&types[2], 1).unwrap(),
        ScalarValue::unsigned(u64::MAX),
    ];
    for (slot, value) in values.iter().enumerate() {
        let column = writer.column(slot).unwrap();
        if slot < 3 {
            assert!(column.u64_output().is_none());
        }
        column.set_null(0).unwrap();
        column.set(1, value.clone()).unwrap();
    }
    let batch = writer.finish().unwrap();
    assert!(batch.column(3).unwrap().u64_view().is_some());
    for slot in 0..3 {
        assert!(batch.column(slot).unwrap().u64_view().is_none());
    }
    assert_eq!(
        batch.row(0).unwrap().to_owned_row().unwrap().into_values(),
        types.clone().map(ScalarValue::null)
    );
    for (slot, v) in values.iter().enumerate() {
        assert_eq!(
            batch.row(1).unwrap().value(slot).unwrap().into_owned(),
            v.clone().with_type(&types[slot]).unwrap()
        );
    }
}

fn decimal_value(text: &str) -> ScalarValue {
    ScalarValue::decimal(crate::decimal::Decimal::from_sql_text(text.as_bytes()).unwrap()).unwrap()
}

fn decimal_column(precision: u8, scale: u8, values: &[ScalarValue]) -> DataChunk {
    let declaration = LogicalType::decimal(precision, scale).unwrap();
    let mut output =
        DataChunkWriter::with_types(values.len(), [Some(&declaration)].into_iter());
    let column = output.column(0).unwrap();
    assert!(column.i64_output().is_none());
    for (row, value) in values.iter().enumerate() {
        column.set(row, value.clone()).unwrap();
    }
    output.finish().unwrap()
}

#[test]
fn decimal_columns_store_signed_coefficients_and_a_shared_scale() {
    use crate::Truth;
    use std::cmp::Ordering;
    for precision in [9, 10, 18, 19, 38, 39, 65] {
        let magnitude = format!("{}.99", "9".repeat(precision - 2));
        let values = [
            ScalarValue::NULL,
            decimal_value(&format!("-{magnitude}")),
            decimal_value("0.00"),
            decimal_value(&magnitude),
            ScalarValue::NULL,
        ];
        let batch = decimal_column(precision as u8, 2, &values);
        let column = batch.column(0).unwrap();
        assert!(column.i64_view().is_none());
        assert_eq!(column.read_i64(1), Err(Error::TypeMismatch));
        let width = match column.decimal_view().unwrap() {
            DecimalView::I32(NumericView::Dense { values, .. }, 2) => size_of_val(values),
            DecimalView::I64(NumericView::Dense { values, .. }, 2) => size_of_val(values),
            DecimalView::I128(NumericView::Dense { values, .. }, 2) => size_of_val(values),
            DecimalView::I256(NumericView::Dense { values, .. }, 2) => size_of_val(values),
            _ => panic!("expected dense coefficients at scale 2"),
        };
        let stride = match precision {
            9 => 4,
            10 | 18 => 8,
            19 | 38 => 16,
            _ => 32,
        };
        assert_eq!(width, values.len() * stride);
        for (i, value) in values.iter().enumerate() {
            let expected = value.clone().with_type(column.logical_type()).unwrap();
            assert_eq!(column.get(i).unwrap(), expected.view());
            assert_eq!(column.get_value(i).unwrap(), expected);
        }
        let negative = column.get(1).unwrap();
        let zero = column.get(2).unwrap();
        assert_eq!(negative.truth(), Ok(Truth::True));
        assert_eq!(zero.truth(), Ok(Truth::False));
        assert_eq!(negative.compare(zero), Ok(Ordering::Less));
        assert_eq!(
            zero.compare(decimal_value("0.0").view()),
            Ok(Ordering::Equal)
        );
        assert_eq!(zero.to_double(), Ok(0.0));
    }
}

#[test]
fn decimal_selection_preserves_the_buffer_and_logical_row_order() {
    let original = decimal_column(
        12,
        2,
        &[
            decimal_value("-12.34"),
            ScalarValue::NULL,
            decimal_value("5.60"),
        ],
    );
    let Some(DecimalView::I64(NumericView::Dense { values, .. }, 2)) =
        original.column(0).unwrap().decimal_view()
    else {
        panic!()
    };
    assert_eq!(values, &[-1234, 0, 560]);
    let selected = original.clone().select(vec![2, 1, 0, 2]).unwrap();
    let column = selected.column(0).unwrap();
    let Some(DecimalView::I64(
        NumericView::Indexed {
            values: backing,
            validity: Some(validity),
            indices,
        },
        2,
    )) = column.decimal_view()
    else {
        panic!()
    };
    assert_eq!(backing.as_ptr(), values.as_ptr());
    assert_eq!(indices, &[2, 1, 0, 2]);
    assert!(!validity.is_valid(1));
    assert_eq!(
        column.get_value(0).unwrap(),
        decimal_value("5.60")
            .with_type(column.logical_type())
            .unwrap()
    );
    assert_eq!(
        column.get_value(1).unwrap(),
        ScalarValue::null(column.logical_type().clone())
    );
    assert_eq!(
        column.get_value(2).unwrap(),
        decimal_value("-12.34")
            .with_type(column.logical_type())
            .unwrap()
    );
}

#[test]
fn packing_a_decimal_column_never_rounds_or_truncates_an_input() {
    use crate::decimal::Decimal;
    // Coefficients too wide for any SQL declaration fail before column packing.
    for bytes in [29, 33, 120] {
        assert!(
            ScalarValue::decimal(Decimal::from_storage_coefficient(&vec![0x7f; bytes], 2)).is_err()
        );
    }
    let declaration = LogicalType::decimal(9, 2).unwrap();
    let valid = decimal_value("3.50").with_type(&declaration).unwrap();
    for invalid in [
        decimal_value("10000000.00"),
        decimal_value("-999999999.99"),
        decimal_value("1.230"),
        ScalarValue::bigint(125),
    ] {
        let mut batch = DataChunkWriter::with_types(1024, std::iter::once(Some(&declaration)));
        let writer = batch.column(0).unwrap();
        for row_index in 0..1023 {
            if row_index == 1 {
                writer.set_null(row_index).unwrap();
            } else {
                writer.set_view(row_index, valid.view()).unwrap();
            }
        }
        assert_eq!(writer.set(1023, invalid), Err(Error::TypeMismatch));
        let prefix = batch.finish_rows(1023).unwrap();
        let column = prefix.column(0).unwrap();
        let Some(DecimalView::I32(
            NumericView::Dense {
                values,
                validity: Some(mask),
            },
            2,
        )) = column.decimal_view()
        else {
            panic!("expected a fixed-width decimal prefix")
        };
        assert_eq!(values.len(), 1023);
        assert_eq!(mask.null_count(), 1);
        assert!(!mask.is_valid(1));
        assert_eq!((values[0], values[1022]), (350, 350));
    }
}

#[test]
fn extreme_decimal_coefficients_use_the_declared_scale() {
    for precision in [1u8, 9, 10, 18, 19, 38, 39, 65] {
        for scale in [0, precision.min(30)] {
            let mut magnitude = "9".repeat(usize::from(precision));
            if scale > 0 {
                magnitude.insert(usize::from(precision - scale), '.');
                if precision == scale {
                    magnitude.insert(0, '0');
                }
            }
            let zero = magnitude.replace('9', "0");
            let values = [
                decimal_value(&format!("-{magnitude}")),
                decimal_value(&zero),
                decimal_value(&magnitude),
            ];
            let batch = decimal_column(precision, scale, &values);
            let column = batch.column(0).unwrap();
            assert!(column.decimal_view().is_some());
            for (row_index, value) in values.into_iter().enumerate() {
                assert_eq!(
                    column.get_value(row_index).unwrap(),
                    value.with_type(column.logical_type()).unwrap()
                );
            }
        }
    }
}

#[test]
fn byte_columns_share_offsets_and_keep_their_sql_payload_kinds() {
    use charset::TextCollation;
    use types::{ColumnDesc, RowLayout};
    let text = TextCollation::C;
    let types = [
        LogicalType::char(2, text),
        LogicalType::varbinary(2),
        LogicalType::text(LobSize::Normal, text),
        LogicalType::blob(LobSize::Normal),
        LogicalType::JSON,
        LogicalType::GEOMETRY,
    ];
    let text_value = ScalarValue::text("中 ".as_bytes().into(), text).unwrap();
    let binary = ScalarValue::binary(Arc::from([0xff, 0]));
    let values = [
        text_value.clone(),
        binary.clone(),
        text_value,
        binary,
        ScalarValue::json(Arc::from([1])),
        ScalarValue::geometry(Arc::from([2])),
    ];
    let mut writer = DataChunkWriter::with_types(4, types.iter().map(Some));
    for (slot, value) in values.iter().enumerate() {
        let column = writer.column(slot).unwrap();
        column.set_null(0).unwrap();
        column.set(1, value.clone()).unwrap();
        column.set(2, value.clone()).unwrap();
        column.set_null(3).unwrap();
    }
    let batch = writer.finish().unwrap();
    for (slot, v) in values.iter().enumerate() {
        assert_eq!(
            batch.row(1).unwrap().value(slot).unwrap().into_owned(),
            v.clone().with_type(&types[slot]).unwrap()
        );
    }
    for (slot, len) in [4, 2, 4, 2, 1, 1].into_iter().enumerate() {
        let Some(data) = batch
            .column(slot)
            .unwrap()
            .typed_array::<arrow_array::BinaryArray>()
        else {
            panic!()
        };
        assert_eq!(data.value_offsets(), &[0, 0, len, 2 * len, 2 * len]);
        assert!(data.is_null(0) && data.is_null(3));
    }

    let schema = arrow::schema(
        &RowLayout::new(
            types[..2]
                .iter()
                .map(|logical_type| ColumnDesc {
                    logical_type: logical_type.clone(),
                    nullable: true,
                })
                .collect(),
        ),
        &["c", "b"],
    )
    .unwrap();
    let batch = batch.prefix(2).unwrap().select(vec![1, 2, 3]).unwrap();
    let exported = batch.to_arrow(schema).unwrap();
    assert_eq!(exported.column(0).data_type(), &DataType::Utf8);
    assert_eq!(exported.column(1).data_type(), &DataType::Binary);
    let restored = DataChunk::from_arrow(&exported).unwrap();
    for slot in 0..2 {
        let column = |batch: &DataChunk| {
            let Some(a) = batch
                .column(slot)
                .unwrap()
                .typed_array::<arrow_array::BinaryArray>()
            else {
                panic!()
            };
            a.value_data().as_ptr()
        };
        assert_eq!(column(&batch), column(&restored));
    }
    assert_eq!(restored.into_rows(), batch.into_rows());
}

#[test]
fn byte_packing_never_relabels_mixed_values_or_bypasses_utf8_checks() {
    use charset::TextCollation;
    use types::{ColumnDesc, RowLayout};
    let text = TextCollation::C;
    let logical_type = LogicalType::varchar(1, text);
    let schema = arrow::schema(
        &RowLayout::new(vec![ColumnDesc {
            logical_type: logical_type.clone(),
            nullable: true,
        }]),
        &["v"],
    )
    .unwrap();
    assert!(ScalarValue::text(Arc::from([0xff]), text).is_err());
    for row_count in [1, 3] {
        let mut out = DataChunkWriter::with_types(row_count, [Some(&logical_type)].into_iter());
        let column = out.column(0).unwrap();
        for i in 0..row_count {
            for bad in [&b"\xff"[..], b"ab", b"\xed\xa0\x80"] {
                assert_eq!(column.set_bytes(i, bad), Err(Error::TypeMismatch));
            }
            column.set_bytes(i, "😀".as_bytes()).unwrap();
        }
        let chunk = out.finish_rows(row_count).unwrap();
        assert!(chunk.to_arrow(schema.clone()).is_ok());
    }
    for last in [
        ScalarValue::binary(Arc::from([0])),
        ScalarValue::text(Arc::from(&b"ab"[..]), text).unwrap(),
    ] {
        let mut writer = DataChunkWriter::with_types(3, [Some(&logical_type)].into_iter());
        let column = writer.column(0).unwrap();
        let first = ScalarValue::text(Arc::from(&b"a"[..]), text).unwrap();
        column.set(0, first.clone()).unwrap();
        column.set_null(1).unwrap();
        assert_eq!(column.set(2, last), Err(Error::TypeMismatch));
        let batch = writer.finish_rows(2).unwrap();
        assert!(batch.to_arrow(schema.clone()).is_ok());
        assert_eq!(
            batch.into_rows(),
            vec![vec![first], vec![ScalarValue::null(logical_type.clone())]]
        );
    }
}

#[test]
fn declarations_and_cells_survive_the_original_batch() {
    use charset::TextCollation;
    let text = TextCollation::C;
    let row = {
        let labels = vec![
            Arc::from(b"first".as_slice()),
            Arc::from(b"second".as_slice()),
        ];
        let domain = LogicalType::enumeration(labels, TextCollation::DEFAULT).unwrap();
        let varchar = LogicalType::varchar(20, text);
        let mut out = DataChunkWriter::with_types(
            2,
            [&LogicalType::I32, &varchar, &domain, &varchar]
                .into_iter()
                .map(Some),
        );
        for i in 0..2 {
            out.column(0).unwrap().set_i64(i, 42).unwrap();
            out.column(1)
                .unwrap()
                .set_bytes(
                    i,
                    if i == 0 {
                        b"short"
                    } else {
                        b"longer than inline"
                    },
                )
                .unwrap();
            out.column(2)
                .unwrap()
                .set(i, ScalarValue::enumeration(&domain, 2).unwrap())
                .unwrap();
            out.column(3).unwrap().set_null(i).unwrap();
        }
        let batch = out.finish().unwrap().select(vec![1, 0, 1]).unwrap();
        let view = batch.row(0).unwrap();
        assert_eq!(
            view.value(1).unwrap().as_bytes(),
            Ok(Some(b"longer than inline".as_slice()))
        );
        assert!(batch.row(3).is_err());
        assert!(view.value(4).is_err());
        view.to_owned_row().unwrap()
    };
    let values = row.values();
    assert_eq!(values[0], ScalarValue::integer(42));
    assert_eq!(
        values[1].as_bytes(),
        Ok(Some(b"longer than inline".as_slice()))
    );
    assert_eq!(values[1].to_logical_type(), LogicalType::varchar(20, text));
    assert_eq!(
        values[2].to_logical_type().labels().unwrap()[1].as_ref(),
        b"second"
    );
    assert!(values[3].is_null());
    assert_eq!(values[3].to_logical_type(), values[1].to_logical_type());
}

#[test]
fn empty_and_null_vectors_check_their_declared_types() {
    let empty = |t: &LogicalType| {
        DataChunkWriter::with_types(0, std::iter::once(Some(t)))
            .finish()
            .unwrap()
    };
    let ints = empty(&LogicalType::I32);
    assert_eq!(ints.column(0).unwrap().logical_type(), &LogicalType::I32);
    assert!(DataChunk::concat(vec![ints, empty(&LogicalType::I64)]).is_err());
    let mut out = DataChunkWriter::with_types(1, std::iter::once(Some(&LogicalType::I8)));
    assert!(out
        .attach(0, Vector::constant(ScalarValue::null(LogicalType::I64), 1))
        .is_err());
    assert_eq!(
        out.column(0).unwrap().set_i64(0, 128),
        Err(Error::TypeMismatch)
    );
    out.column(0).unwrap().set_null(0).unwrap();
    let batch = out.finish().unwrap();
    let column = batch.column(0).unwrap();
    assert_eq!(column.read_i64(0), Ok(None));
    assert_eq!(column.read_bytes(0), Err(Error::TypeMismatch));
    assert_eq!(
        column.get_value(0).unwrap().to_logical_type(),
        LogicalType::I8
    );
}

#[test]
fn concatenation_preserves_constants_signed_zero_and_sparse_validity() {
    fn batch(n: usize, sign: f64) -> DataChunk {
        let mut out = DataChunkWriter::new(n, 3);
        out.attach(0, Vector::constant(ScalarValue::bigint(100), n))
            .unwrap();
        out.attach(1, Vector::constant(ScalarValue::double(sign), n))
            .unwrap();
        let mut dst = out.column(2).unwrap().i64_output().unwrap();
        for i in 0..n {
            dst.values[i] = i as i64;
            if i % 7 == 3 {
                dst.set_valid(i, false).unwrap();
            }
        }
        out.finish().unwrap()
    }
    for n in [0, 1, 63, 64, 65, 1024, 1025] {
        let first = batch(n + 4, -0.0).select((3..n + 3).collect()).unwrap();
        let second = batch(1, 0.0);
        let joined = DataChunk::concat(vec![first, second]).unwrap();
        assert!(matches!(
            joined.column(0).unwrap().i64_view(),
            Some(I64View::Constant(Some(100)))
        ));
        let Some(NumericView::Dense { values, .. }) = joined.column(1).unwrap().f64_view() else {
            panic!()
        };
        assert!(values[..n].iter().all(|x| x.is_sign_negative()));
        assert!(values[n].is_sign_positive());
        for i in 0..n {
            assert_eq!(
                joined.column(2).unwrap().read_i64(i),
                Ok((i % 7 != 0).then_some((i + 3) as i64))
            );
        }
    }
}

#[test]
fn checked_construction_rejects_wrong_ranges_and_label_domains() {
    use charset::TextCollation;
    let domain = |labels: [&[u8]; 2]| {
        LogicalType::enumeration(
            labels.into_iter().map(Arc::from).collect(),
            TextCollation::DEFAULT,
        )
        .unwrap()
    };
    let first = domain([b"a", b"b"]);
    let reverse = domain([b"b", b"a"]);
    let value = ScalarValue::enumeration(&first, 2).unwrap();
    assert_ne!(value, ScalarValue::enumeration(&reverse, 2).unwrap());
    assert_eq!(value.with_type(&reverse), Err(Error::TypeMismatch));
    assert!(ScalarValue::enumeration(&first, 3).is_err());
    assert!(
        ScalarValue::bit_value(LogicalType::declare_bit(3).unwrap().bit_width().unwrap(), 8)
            .is_err()
    );
    assert!(ScalarValue::unsigned_integer(types::IntegerWidth::U8, 256).is_err());
    assert_eq!(
        ScalarValue::unsigned(u64::MAX).view().integer_bits(),
        Ok(u64::MAX)
    );
    assert_ne!(ScalarValue::integer(7), ScalarValue::bigint(7));
    let mut out = DataChunkWriter::with_types(1, std::iter::once(Some(&LogicalType::I8)));
    assert!(out.column(0).unwrap().i64_output().is_none());
}

#[test]
fn byte_boundary_roundtrips_keep_limits_and_collation() {
    use charset::TextCollation;
    let text = TextCollation::C;
    for (t, limit) in [
        (LogicalType::varchar(20, text), 8),
        (LogicalType::varbinary(32), 10),
        (LogicalType::blob(LobSize::Normal), 12),
    ] {
        for len in [limit - 1, limit, limit + 1] {
            let bytes = vec![b'x'; len];
            let v = ScalarValue::from_bytes(&t, &bytes).unwrap();
            assert_eq!(v.to_logical_type(), t);
            assert_eq!(v.as_bytes(), Ok(Some(bytes.as_slice())));
            assert_eq!(v.retained_payload_bytes() == 0, len <= limit);
            assert_eq!(v.view().into_owned(), v);
        }
    }
}

#[test]
fn arrow_collation_ranks_follow_projected_fields_not_values() {
    use crate::field_coercibility;
    use charset::TextCollation;
    use types::CollationCoercibility::{Coercible, Explicit, Implicit};
    use types::{ColumnDesc, RowLayout};
    let t = LogicalType::varchar(20, TextCollation::DEFAULT);
    let col = ColumnDesc {
        logical_type: t.clone(),
        nullable: true,
    };
    let layout = RowLayout::new(vec![col.clone(), col]);
    let names = ["column", "literal"];
    assert!(arrow::schema_with_coercibility(&layout, &names, &[Explicit]).is_err());
    let schema = arrow::schema_with_coercibility(&layout, &names, &[Implicit, Coercible]).unwrap();
    let empty = DataChunkWriter::with_types(0, [Some(&t), Some(&t)].into_iter())
        .finish()
        .unwrap();
    let batch = empty.to_arrow(schema.clone()).unwrap();
    let projected = batch.project(&[1, 0]).unwrap();
    assert_eq!(
        field_coercibility(projected.schema_ref().field(0)).unwrap(),
        Coercible
    );
    assert_eq!(
        field_coercibility(projected.schema_ref().field(1)).unwrap(),
        Implicit
    );
    let restored = DataChunk::from_arrow(&projected).unwrap();
    assert_eq!(restored.column(0).unwrap().logical_type(), &t);
    let field = schema.field(0);
    for bad in [None, Some("99")] {
        let mut metadata = field.metadata().clone();
        metadata.remove("seekdb.sql.coercibility");
        if let Some(value) = bad {
            metadata.insert("seekdb.sql.coercibility", value);
        }
        let invalid = field.clone().with_metadata(metadata);
        assert!(field_coercibility(&invalid).is_err());
        let batch = RecordBatch::new_empty(Arc::new(Schema::new(vec![invalid])));
        assert!(DataChunk::from_arrow(&batch).is_err());
    }
    assert_eq!(
        field_coercibility(&Field::new("bytes", DataType::Binary, true)).unwrap(),
        Coercible
    );
}

#[test]
fn owned_borrowed_and_column_types_agree_even_after_the_column_is_dropped() {
    use crate::Temporal;
    use charset::TextCollation;

    fn check(declared: LogicalType, value: ScalarValue) {
        for sample in [value, ScalarValue::null(declared.clone())] {
            assert_eq!(sample.to_logical_type(), declared);
            assert_eq!(Some(sample.physical_type()), declared.physical_type());
            assert_eq!(sample.to_logical_type(), declared);
            let was_null = sample.is_null();
            let owned = {
                let column = Vector::constant(sample, 3);
                let view = column.get(2).unwrap();
                assert_eq!(column.logical_type(), &declared);
                assert_eq!(view.to_logical_type(), declared);
                assert_eq!(Some(view.physical_type()), declared.physical_type());
                assert!(view.matches_declaration(&declared));
                assert_eq!(view.to_logical_type(), declared);
                view.into_owned()
            };
            assert_eq!(owned.is_null(), was_null);
            assert_eq!(owned.to_logical_type(), declared);
        }
    }

    check(LogicalType::NULL, ScalarValue::NULL);
    for id in [
        IntegerWidth::I8,
        IntegerWidth::I16,
        IntegerWidth::I24,
        IntegerWidth::I32,
        IntegerWidth::I64,
    ] {
        check(
            LogicalType::integer(id),
            ScalarValue::signed_integer(id, -1).unwrap(),
        );
    }
    for id in [
        IntegerWidth::U8,
        IntegerWidth::U16,
        IntegerWidth::U24,
        IntegerWidth::U32,
        IntegerWidth::U64,
    ] {
        check(
            LogicalType::integer(id),
            ScalarValue::unsigned_integer(id, 1).unwrap(),
        );
    }
    for (declaration, value) in [
        (LogicalType::F32, ScalarValue::float(-1.0)),
        (LogicalType::F64, ScalarValue::double(-1.0)),
        (LogicalType::UNSIGNED_F32, ScalarValue::float(1.0)),
        (LogicalType::UNSIGNED_F64, ScalarValue::double(1.0)),
    ] {
        let value = value.with_type(&declaration).unwrap();
        check(declaration, value);
    }
    for (declaration, value) in [
        (LogicalType::YEAR, Temporal::year(2020)),
        (LogicalType::DATE, Temporal::date(0).unwrap()),
        (
            LogicalType::datetime(3).unwrap(),
            Temporal::datetime(0).unwrap(),
        ),
        (
            LogicalType::timestamp(3).unwrap(),
            Temporal::timestamp(0).unwrap(),
        ),
        (LogicalType::time(3).unwrap(), Temporal::time(0).unwrap()),
    ] {
        check(declaration, ScalarValue::temporal_at(value, 3).unwrap());
    }
    let rule = TextCollation::DEFAULT;
    for declaration in [
        LogicalType::char(1, rule),
        LogicalType::varchar(20, rule),
        LogicalType::binary(1),
        LogicalType::varbinary(32),
        LogicalType::JSON,
        LogicalType::GEOMETRY,
    ]
    .into_iter()
    .chain(
        [
            LobSize::Tiny,
            LobSize::Normal,
            LobSize::Medium,
            LobSize::Long,
        ]
        .map(LogicalType::blob),
    )
    .chain(
        [
            LobSize::Tiny,
            LobSize::Normal,
            LobSize::Medium,
            LobSize::Long,
        ]
        .map(|id| LogicalType::text(id, rule)),
    ) {
        let value = ScalarValue::from_bytes(&declaration, b"x").unwrap();
        check(declaration, value);
    }
    let bits = ScalarValue::bit_value(3, 1).unwrap();
    assert!(!bits
        .view()
        .matches_declaration(&LogicalType::bit(4).unwrap()));
    check(LogicalType::bit(3).unwrap(), bits);
    for precision in [9, 10, 18, 19, 38, 39, 65] {
        let declaration = LogicalType::decimal(precision, 2).unwrap();
        let amount = ScalarValue::decimal_with_type(
            &declaration,
            crate::decimal::Decimal::from_sql_text(b"1.23").unwrap(),
        )
        .unwrap();
        let other = LogicalType::decimal(precision - 1, 2).unwrap();
        assert!(!amount.view().matches_declaration(&other));
        check(declaration, amount);
    }
    let a = Arc::<[u8]>::from(&b"a"[..]);
    let b = Arc::<[u8]>::from(&b"b"[..]);
    let domain = LogicalType::enumeration(vec![a.clone(), b.clone()], rule).unwrap();
    let label = ScalarValue::enumeration(&domain, 1).unwrap();
    let reversed = LogicalType::enumeration(vec![b.clone(), a.clone()], rule).unwrap();
    assert!(!label.view().matches_declaration(&reversed));
    check(domain, label);
    let domain = LogicalType::set(vec![a, b], rule).unwrap();
    let mask = ScalarValue::set(&domain, 3).unwrap();
    check(domain, mask);
}

#[test]
fn failed_row_assignments_preserve_the_original_value_and_declared_limit() {
    use crate::Row;
    use types::{ColumnDesc, RowLayout};
    let text = LogicalType::varchar(20, charset::TextCollation::DEFAULT);
    let layout = RowLayout::new(vec![ColumnDesc::new(text.clone(), true)]);
    let wider = LogicalType::varchar(80, charset::TextCollation::DEFAULT);
    let short = ScalarValue::from_bytes(&wider, b"ok").unwrap();
    assert!(!short.view().matches_declaration(&text));
    assert!(!short
        .view()
        .matches_declaration(&LogicalType::varbinary(80)));
    let mut row = Row::nulls(&layout);
    row.set_with_layout(&layout, 0, short).unwrap();
    let original = row.clone();
    let long = ScalarValue::from_bytes(&wider, &[b'x'; 21]).unwrap();
    assert_eq!(
        row.set_with_layout(&layout, 0, long.clone()),
        Err(Error::TypeMismatch)
    );
    assert_eq!(row.set(0, long), Err(Error::TypeMismatch));
    assert_eq!(
        row.set_with_layout(&layout, 1, ScalarValue::NULL),
        Err(Error::MissingInput)
    );
    assert_eq!(row, original);
    assert_eq!(row.values()[0].to_logical_type(), text);
    row.set_with_layout(&layout, 0, ScalarValue::NULL).unwrap();
    assert_eq!(row.values()[0].to_logical_type(), text);
}

#[test]
fn c_keys_and_nulls_survive_arrow_and_selection() {
    use charset::TextCollation;
    use types::{ColumnDesc, RowLayout};

    let ordered = ["A", "Z", "a", "a ", "e\u{301}", "é", "中", "😀"];
    let declaration = LogicalType::varchar(8, TextCollation::C);
    let layout = RowLayout::new(vec![ColumnDesc::new(declaration.clone(), true)]);
    let schema = arrow::schema(&layout, &["label"]).unwrap();
    let mut writer = DataChunkWriter::with_types(17, [Some(&declaration)].into_iter());
    let column = writer.column(0).unwrap();
    for (row, sample) in ordered.iter().cycle().take(16).enumerate() {
        column.set_bytes(row, sample.as_bytes()).unwrap();
    }
    column.set_null(16).unwrap();
    let selected = writer
        .finish()
        .unwrap()
        .select((0..17).rev().collect())
        .unwrap();
    let arrow_batch = selected.to_arrow(schema).unwrap();
    let imported = DataChunk::from_arrow(&arrow_batch).unwrap();
    drop(arrow_batch);
    let reader = imported.column(0).unwrap();
    assert!(reader.get(0).unwrap().is_null());
    for (index, sample) in ordered.iter().rev().enumerate() {
        let current = reader.get(index + 1).unwrap();
        assert_eq!(current.as_bytes().unwrap(), Some(sample.as_bytes()));
        assert!(current
            .compare(reader.get(index + 9).unwrap())
            .unwrap()
            .is_eq());
        if index > 0 {
            assert!(current.compare(reader.get(index).unwrap()).unwrap().is_lt());
        }
    }
}

#[test]
fn forward_and_finish_rows_slice_without_expanding_constants() {
    let input = DataChunk::from_rows((0..1024).map(|n| vec![ScalarValue::bigint(n)]).collect())
        .unwrap();
    let mut out = DataChunkWriter::new(1024, 3);
    out.forward(0, &input, 0).unwrap();
    out.attach(1, Vector::constant(ScalarValue::bigint(9), 1024))
        .unwrap();
    out.column(2).unwrap().i64_output().unwrap().values.fill(7);
    let batch = out.finish_rows(3).unwrap();
    let NumericView::Dense { values, .. } = batch.column(0).unwrap().i64_view().unwrap() else {
        panic!()
    };
    let NumericView::Dense { values: source, .. } = input.column(0).unwrap().i64_view().unwrap()
    else {
        panic!()
    };
    assert_eq!(values.as_ptr(), source.as_ptr());
    let selected = batch
        .select(vec![2, 2, 0])
        .unwrap()
        .select(vec![1, 2])
        .unwrap();
    assert!(matches!(
        selected.column(1).unwrap().repr(),
        VectorRepr::Constant(_)
    ));
    assert_eq!(
        selected.column(0).unwrap().selection(),
        Some([2, 0].as_slice())
    );
    assert_eq!(selected.column(2).unwrap().read_i64(1), Ok(Some(7)));
    assert_eq!(selected.column(1).unwrap().get(2), Err(Error::InvalidRow));
    let huge = Vector::constant(ScalarValue::bigint(42), usize::MAX);
    assert_eq!(huge.read_i64(usize::MAX - 1), Ok(Some(42)));
    assert!(matches!(huge.repr(), VectorRepr::Constant(_)));
}

#[test]
fn a_flat_array_must_match_the_declared_physical_payload() {
    let data = Arc::new(Int64Array::from(vec![1, 2]));
    assert!(Vector::flat(LogicalType::I64, data.clone(), 1).is_err());
    assert!(Vector::flat(LogicalType::decimal(18, 2).unwrap(), data.clone(), 2).is_err());
    assert!(Vector::flat(LogicalType::DATE, data, 2).is_err());
}

#[test]
fn invalid_calendar_input_does_not_mutate_a_date_prefix() {
    use crate::Temporal;
    let declaration = LogicalType::DATE;
    let mut out = DataChunkWriter::with_types(1024, std::iter::once(Some(&declaration)));
    let writer = out.column(0).unwrap();
    let mut append = |row_index, text: &[u8]| {
        let date = Temporal::parse_canonical_literal(text, &LogicalType::DATE)?;
        writer.set(row_index, ScalarValue::temporal(date))
    };
    for row_index in 0..1023 {
        append(
            row_index,
            if row_index == 0 {
                b"1970-01-01"
            } else {
                b"2000-01-01"
            },
        )
        .unwrap();
    }
    assert_eq!(append(1023, b"2026-02-30"), Err(Error::TemporalOutOfRange));
    let batch = out.finish_rows(1023).unwrap();
    let array = batch
        .column(0)
        .unwrap()
        .typed_array::<arrow_array::Int32Array>()
        .unwrap();
    assert_eq!((array.len(), array.null_count()), (1023, 0));
    assert_eq!((array.value(0), array.value(1022)), (-10_957, 0));
}

#[test]
fn decimal_repacking_checks_scale_and_precision_across_widths() {
    for source in [9, 18, 38, 65] {
        let input = decimal_column(source, 2, &[decimal_value("3.50"), decimal_value("-1.23")]);
        for target in [9, 18, 38, 65] {
            let t = LogicalType::decimal(target, 2).unwrap();
            let mut batch = DataChunkWriter::with_types(2, std::iter::once(Some(&t)));
            for i in 0..2 {
                batch
                    .column(0)
                    .unwrap()
                    .set_view(i, input.column(0).unwrap().get(i).unwrap())
                    .unwrap();
            }
            let batch = batch.finish().unwrap();
            let value = batch.column(0).unwrap().get_value(0).unwrap();
            assert_eq!(value.to_logical_type(), t);
            assert_eq!(value.as_decimal().unwrap().unwrap().to_sql_text(), "3.50");
        }
    }
}

#[test]
fn long_values_retain_their_sql_attributes_and_share_only_the_bytes() {
    use charset::TextCollation;
    use std::sync::Arc;

    let payload: Arc<[u8]> = Arc::from("A中🙂 repeated   ".as_bytes());
    let len = payload.len() as u32;
    for declaration in [
        LogicalType::char(30, TextCollation::C),
        LogicalType::varchar(40, TextCollation::C),
        LogicalType::text(LobSize::Long, TextCollation::C),
        LogicalType::binary(len),
        LogicalType::varbinary(u32::MAX),
        LogicalType::blob(LobSize::Medium),
    ] {
        let value = ScalarValue::bytes(&declaration, payload.clone()).unwrap();
        assert_eq!(value.view().to_logical_type(), declaration);
        assert_eq!(value.view().into_owned(), value);
        let rebound = value.clone().with_type(&declaration).unwrap();
        assert!(Arc::ptr_eq(&rebound.into_bytes().unwrap(), &payload));
        assert!(Arc::ptr_eq(&value.into_bytes().unwrap(), &payload));
    }
    assert_eq!(Arc::strong_count(&payload), 1);
}

#[test]
fn unmodified_numeric_keeps_each_rows_scale_across_selection_and_concat() {
    use types::postgres::Builtin;

    let numeric = Builtin::Numeric.logical_type();
    let values = [
        ScalarValue::null(numeric.clone()),
        decimal_value("-123.450"),
        decimal_value("0.00"),
        decimal_value("0"),
        decimal_value(&"9".repeat(65)),
        decimal_value("2.5"),
    ];
    for rows in [1, 8, 1024] {
        let mut out = DataChunkWriter::with_types(rows, [Some(&numeric)].into_iter());
        let dst = out.column(0).unwrap();
        assert_eq!(dst.set_bytes(0, b"bad numeric"), Err(Error::TypeMismatch));
        for row in 0..rows {
            dst.set_view(row, values[row % values.len()].view())
                .unwrap();
        }
        let batch = out.finish().unwrap();
        let col = batch.column(0).unwrap();
        assert!(col.logical_type().is_dynamic_numeric());
        assert_eq!(col.logical_type().typmod(), -1);
        assert!(col.decimal_view().is_none());
        for row in 0..rows {
            assert_eq!(col.get_value(row).unwrap(), values[row % values.len()]);
        }
        if rows > 1 {
            assert_eq!(
                col.get(2).unwrap().compare(col.get(3).unwrap()),
                Ok(std::cmp::Ordering::Equal)
            );
            assert_ne!(col.get(2).unwrap(), col.get(3).unwrap());
            let selected = batch.select(vec![5, 0, 1, 5, 4]).unwrap();
            let combined = DataChunk::concat(vec![selected.clone(), selected]).unwrap();
            let actual = combined.into_rows();
            for (i, original) in [5, 0, 1, 5, 4].into_iter().cycle().take(10).enumerate() {
                assert_eq!(actual[i][0], values[original]);
            }
        }
    }
    let fixed = LogicalType::numeric(9, 2).unwrap();
    let source = decimal_column(9, 2, &[decimal_value("123.45")]);
    let mut output = DataChunkWriter::with_types(1, [Some(&numeric)].into_iter());
    output
        .column(0)
        .unwrap()
        .set_view(0, source.column(0).unwrap().get(0).unwrap())
        .unwrap();
    let dynamic = output.finish().unwrap();
    assert_eq!(
        dynamic.column(0).unwrap().get_value(0).unwrap(),
        decimal_value("123.45")
    );
    let mut output = DataChunkWriter::with_types(1, [Some(&fixed)].into_iter());
    output
        .column(0)
        .unwrap()
        .set_view(0, dynamic.column(0).unwrap().get(0).unwrap())
        .unwrap();
    assert_eq!(output.finish().unwrap().into_rows(), source.into_rows());
}

#[test]
fn catalog_identity_survives_owned_and_borrowed_scalar_reads() {
    use types::postgres::Builtin;

    for (builtin, n) in [
        (Builtin::Bool, 1),
        (Builtin::Oid, i64::from(u32::MAX)),
        (Builtin::Regtype, 23),
        (Builtin::Regproc, 100),
        (Builtin::Int4, -1),
    ] {
        let t = builtin.logical_type();
        let view = ScalarValueView::signed_with_type(&t, n).unwrap();
        let owned = ScalarValue::bigint(n).with_type(&t).unwrap();
        assert_eq!(view.into_owned(), owned);
        assert_eq!(owned.to_logical_type(), t);
        let batch =
            DataChunk::from_rows(vec![vec![owned.clone()], vec![ScalarValue::NULL]]).unwrap();
        let col = batch.column(0).unwrap();
        assert_eq!(col.get_value(0).unwrap(), owned);
        assert_eq!(col.get_value(1).unwrap().to_logical_type(), t);
    }
    for (builtin, n) in [
        (Builtin::Bool, 2),
        (Builtin::Oid, -1),
        (Builtin::Regproc, i64::MAX),
    ] {
        let t = builtin.logical_type();
        let mut out = DataChunkWriter::with_types(1, [Some(&t)].into_iter());
        assert_eq!(
            out.column(0).unwrap().set_i64(0, n),
            Err(Error::TypeMismatch)
        );
    }
    for t in [
        Builtin::Text.logical_type(),
        Builtin::Name.logical_type(),
        Builtin::Varchar.logical_type(),
        Builtin::Bpchar.declared(20).unwrap(),
        Builtin::Varchar.declared(20).unwrap(),
        Builtin::Bytea.logical_type(),
    ] {
        for bytes in [b"A".as_slice(), "A中🙂 repeated".as_bytes()] {
            let value = ScalarValue::from_bytes(&t, bytes).unwrap();
            assert_eq!(value.to_logical_type(), t);
            let batch =
                DataChunk::from_rows(vec![vec![value.clone()], vec![ScalarValue::NULL]]).unwrap();
            let col = batch.column(0).unwrap();
            assert_eq!(col.get(0).unwrap().to_logical_type(), t);
            assert_eq!(col.get_value(0).unwrap(), value);
            assert_eq!(col.read_bytes(1), Ok(None));
        }
    }
}

#[test]
fn collation_forwarding_shares_selected_bytes_without_relabeling_the_input() {
    use types::postgres::{Builtin, Oid};
    let t = Builtin::Varchar.declared(20).unwrap();
    let c = t.with_collation_oid(Oid::C_COLLATION).unwrap();
    let mut out = DataChunkWriter::with_types(3, [Some(&t)].into_iter());
    let writer = out.column(0).unwrap();
    writer.set_bytes(0, b"first").unwrap();
    writer.set_null(1).unwrap();
    writer.set_bytes(2, b"last").unwrap();
    let selected = out.finish().unwrap().select(vec![2, 1, 0]).unwrap();
    let input = selected.column(0).unwrap();
    let output = input.with_collation(&c).unwrap();
    assert_eq!(input.logical_type().collation_oid(), Oid::DEFAULT_COLLATION);
    assert_eq!(output.logical_type(), &c);
    assert_eq!(output.logical_type().typmod(), 24);
    assert_eq!(output.read_bytes(0), Ok(Some(b"last".as_slice())));
    assert_eq!(
        output.read_bytes(0).unwrap().unwrap().as_ptr(),
        input.read_bytes(0).unwrap().unwrap().as_ptr()
    );
    assert_eq!(output.get(1).unwrap().to_logical_type(), c);
    assert_eq!(output.get_value(2).unwrap().to_logical_type(), c);
    let constant = Vector::constant(input.get_value(0).unwrap(), 1024);
    assert_eq!(
        constant
            .with_collation(&c)
            .unwrap()
            .get(1023)
            .unwrap()
            .to_logical_type(),
        c
    );
    assert!(input
        .with_collation(&Builtin::Varchar.declared(19).unwrap())
        .is_err());
    assert!(input.with_collation(&Builtin::Text.logical_type()).is_err());
}

#[test]
fn typed_nulls_are_allowed_when_a_payload_is_unsupported_or_mismatched() {
    use types::postgres::Oid;
    for t in [
        LogicalType::opaque(Oid(16001), 0, Oid::INVALID).unwrap(),
        LogicalType::row([LogicalType::I32]),
        LogicalType::named_enum(Oid(16002), [(Oid(16003), "done".into())]).unwrap(),
        LogicalType::numeric(100, 2).unwrap(),
        LogicalType::numeric(5, -2).unwrap(),
        LogicalType::numeric(3, 5).unwrap(),
    ] {
        let mut out = DataChunkWriter::with_types(1, [Some(&t)].into_iter());
        let writer = out.column(0).unwrap();
        assert_eq!(writer.set_i64(0, 1), Err(Error::TypeMismatch));
        assert_eq!(writer.set_bytes(0, b"1"), Err(Error::TypeMismatch));
        assert_eq!(writer.set(0, decimal_value("1")), Err(Error::TypeMismatch));
        writer.set_null(0).unwrap();
        let batch = out.finish().unwrap();
        let col = batch.column(0).unwrap();
        assert_eq!(col.logical_type(), &t);
        assert_eq!(col.get_value(0).unwrap(), ScalarValue::null(t.clone()));
        assert_eq!(
            col.physical_type(),
            t.physical_type().unwrap_or(types::PhysicalType::Null)
        );
    }
}

#[test]
fn changing_a_text_collation_keeps_the_native_byte_limit() {
    use types::postgres::Oid;

    for tier in [
        LobSize::Tiny,
        LobSize::Normal,
        LobSize::Medium,
        LobSize::Long,
    ] {
        let c = LogicalType::text(tier, charset::TextCollation::C);
        let default = c.with_collation_oid(Oid::DEFAULT_COLLATION).unwrap();
        for bytes in [b"x".as_slice(), b"longer than inline"] {
            let original = ScalarValue::from_bytes(&c, bytes).unwrap();
            let retagged = original.clone().with_type(&default).unwrap();
            assert_eq!(retagged.to_logical_type(), default);
            assert_eq!(retagged.view().into_owned().to_logical_type(), default);
            let batch =
                DataChunk::from_rows(vec![vec![original], vec![ScalarValue::NULL]]).unwrap();
            let output = batch.column(0).unwrap().with_collation(&default).unwrap();
            assert_eq!(output.get_value(0).unwrap(), retagged);
            assert_eq!(output.get(1).unwrap().to_logical_type(), default);
            assert_eq!(output.logical_type().max_bytes(), c.max_bytes());
        }
        if tier == LobSize::Tiny {
            assert_eq!(
                ScalarValue::from_bytes(&default, &[b'x'; 256]),
                Err(Error::TypeMismatch)
            );
        }
    }
}

#[test]
fn named_enums_compare_by_rank_and_hash_by_member_identity() {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use types::postgres::Oid;

    let declaration = |oid| {
        LogicalType::named_enum(
            oid,
            [
                (Oid(13072), "queued".into()),
                (Oid(13075), "running".into()),
                (Oid(13074), "done".into()),
            ],
        )
        .unwrap()
    };
    let state = declaration(Oid(13070));
    let other = declaration(Oid(14070));
    let running = ScalarValue::named_enum(&state, Oid(13075)).unwrap();
    let done = ScalarValue::named_enum(&state, Oid(13074)).unwrap();
    let foreign = ScalarValue::named_enum(&other, Oid(13075)).unwrap();
    assert!(ScalarValue::named_enum(&state, Oid(13073)).is_err());
    assert_eq!(
        running.view().compare(done.view()),
        Ok(std::cmp::Ordering::Less)
    );
    assert_eq!(
        running.view().compare(foreign.view()),
        Err(Error::TypeMismatch)
    );
    assert_eq!(running.clone().with_type(&other), Err(Error::TypeMismatch));
    let mut wanted = DefaultHasher::new();
    (state.oid(), Oid(13075)).hash(&mut wanted);
    for n in [1, 8, 1024] {
        let mut output = DataChunkWriter::with_types(n, [Some(&state)].into_iter());
        let dst = output.column(0).unwrap();
        assert!(dst.u64_output().is_none());
        assert_eq!(dst.set_view(0, foreign.view()), Err(Error::TypeMismatch));
        assert_eq!(dst.set_named_enum(0, Oid(0)), Err(Error::TypeMismatch));
        for i in 0..n {
            match i % 4 {
                0 => dst.set_named_enum(i, Oid(13075)).unwrap(),
                1 => dst.set_view(i, done.view()).unwrap(),
                2 => dst.set_named_enum(i, Oid(13072)).unwrap(),
                _ => dst.set_null(i).unwrap(),
            }
        }
        let batch = output.finish().unwrap();
        let col = batch.column(0).unwrap();
        let Some(NumericView::Dense { values, .. }) = col.named_enum_view() else {
            panic!("missing U32 members");
        };
        assert_eq!(size_of_val(values), n * 4);
        for i in (0..n).step_by(4) {
            let view = col.get(i).unwrap();
            let ScalarValueView::NamedEnum {
                declaration,
                member,
                ..
            } = view
            else {
                panic!("missing enum declaration");
            };
            assert!(std::ptr::eq(declaration, col.logical_type()));
            assert_eq!(member, Oid(13075));
            assert_eq!(view.named_enum_label(), Ok("running"));
            let mut actual = DefaultHasher::new();
            view.hash_named_enum(&mut actual).unwrap();
            assert_eq!(actual.finish(), wanted.finish());
        }
        if n > 1 {
            let selected = batch.select(vec![3, 0, 1, 0]).unwrap();
            let col = selected.column(0).unwrap();
            assert!(matches!(
                col.named_enum_view(),
                Some(NumericView::Indexed { .. })
            ));
            assert!(col.get(0).unwrap().is_null());
            assert_eq!(col.get_value(1).unwrap(), running);
            assert_eq!(col.get_value(2).unwrap(), done);
            assert_eq!(
                col.get(1).unwrap().compare(col.get(2).unwrap()),
                Ok(std::cmp::Ordering::Less)
            );
        }
    }
}

#[test]
fn integer_access_rejects_non_integer_i64_columns() {
    use crate::Temporal;
    let timestamp = Temporal::timestamp(123_456).unwrap();
    let value = ScalarValue::temporal(timestamp);
    let declaration = value.to_logical_type();
    assert_eq!(
        declaration.physical_type(),
        LogicalType::I64.physical_type()
    );
    let constant = Vector::constant(value.clone(), 3);
    let flat = DataChunk::from_rows(vec![
        vec![ScalarValue::temporal(Temporal::timestamp(0).unwrap())],
        vec![value],
    ])
    .unwrap();
    let selected = flat.clone().select(vec![1, 0, 1]).unwrap();
    for column in [&constant, flat.column(0).unwrap(), selected.column(0).unwrap()] {
        assert!(column.i64_view().is_none());
        assert_eq!(column.read_i64(1), Err(crate::Error::TypeMismatch));
        assert_eq!(column.get(1).unwrap().to_logical_type(), declaration);
    }
    assert!(Temporal::from_pg_encoded(&LogicalType::I64, 123_456).is_err());
    let rounded = timestamp
        .assign(&LogicalType::timestamp(3).unwrap(), Default::default())
        .unwrap()
        .unwrap();
    assert_eq!(rounded.encoded(), 123_000);
}
