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
use crate::{TypedValue, Value, ValueRef};
use arrow_array::{Array, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use sql_types::{LogicalType, TypeTable};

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
    let input = Batch::from_arrow(&batch)
        .unwrap()
        .select(vec![1, 2, 3, 4])
        .unwrap();
    drop(batch);
    let mut out = BatchWriter::new(4, 2);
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
    let input = Batch::from_rows(vec![
        vec![Value::Signed(10)],
        vec![Value::Null],
        vec![Value::Signed(30)],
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
    let mut out = BatchWriter::new(3, 2);
    out.forward(0, &input, 0).unwrap();
    let dense = out.column(1).unwrap().i64_output().unwrap();
    dense.values.copy_from_slice(&[1, 2, 3]);
    let result = out.finish().unwrap().to_arrow(schema(&["a", "b"])).unwrap();
    let restored = Batch::from_arrow(&result).unwrap().into_rows();
    assert_eq!(
        restored,
        [
            vec![Value::Null, Value::Signed(1)],
            vec![Value::Signed(30), Value::Signed(2)],
            vec![Value::Signed(30), Value::Signed(3)]
        ]
    );
}

#[test]
fn writer_rejects_incomplete_columns_and_distinguishes_null_from_missing() {
    let input = Batch::empty_columns(2);
    assert_eq!(input.clone().into_rows(), vec![Vec::<Value>::new(); 2]);
    assert_eq!(input.select(vec![2]).unwrap_err(), Error::InvalidRow);
    let mut out = BatchWriter::new(2, 1);
    assert_eq!(out.column(0).unwrap().set_null(1), Err(Error::InvalidRow));
    out.column(0).unwrap().set_null(0).unwrap();
    assert_eq!(out.finish().unwrap_err(), Error::InvalidRow);
    let mut out = BatchWriter::new(2, 1);
    out.column(0).unwrap().set_null(0).unwrap();
    out.column(0).unwrap().set_bytes(1, b"xyz").unwrap();
    let result = out.finish().unwrap();
    let col = result.column(0).unwrap();
    assert_eq!(col.get(0), Ok(ValueRef::Null));
    assert_eq!(col.get(1), Ok(ValueRef::Binary(b"xyz")));
    assert_eq!(col.read_i64(1), Err(Error::TypeMismatch));
    assert!(col.get(2).is_err());
    let zero = Batch::empty_columns(7).to_arrow(schema(&[])).unwrap();
    assert_eq!(Batch::from_arrow(&zero).unwrap().row_count(), 7);
}

#[test]
fn a_typed_null_and_an_inline_integer_retain_their_declarations() {
    let mut types = TypeTable::default();
    let bigint = LogicalType::BIGINT;
    let id = types.intern(&bigint).unwrap();
    let value = TypedValue::new(id, Value::Signed(-7));
    assert_eq!(types.get(value.type_handle()), Some(&bigint));
    assert_eq!(value.as_ref(), ValueRef::Signed(-7));
    let null = TypedValue::new(id, Value::Null);
    assert_eq!(null.type_handle(), value.type_handle());
    assert_eq!(null.as_ref(), ValueRef::Null);
    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(size_of::<TypedValue>(), 16);
        // Adding wide coefficients and byte buffers must not enlarge simple values.
        assert!(size_of::<Value>() <= 32);
        assert!(size_of::<ValueRef<'_>>() <= 32);
        assert!(size_of::<ColumnWriter>() <= 96);
    }
}

#[test]
fn arrow_schema_preserves_integer_width_and_rejects_lossy_float_declarations() {
    use crate::{ColumnDesc, RowLayout};
    use sql_types::{FloatingType, FloatingWidth};

    let field = |logical_type| {
        RowLayout::new(vec![ColumnDesc {
            logical_type,
            nullable: false,
        }])
        .arrow_schema(&["n"])
    };
    for (logical_type, expected, bits) in [
        (LogicalType::MEDIUMINT, DataType::Int32, Some("24")),
        (LogicalType::INTEGER, DataType::Int32, None),
        (
            LogicalType::UNSIGNED_MEDIUMINT,
            DataType::UInt32,
            Some("24"),
        ),
        (LogicalType::UNSIGNED_INTEGER, DataType::UInt32, None),
        (LogicalType::FLOAT, DataType::Float32, None),
        (LogicalType::DOUBLE, DataType::Float64, None),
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
        FloatingType::computed(FloatingWidth::Double, Some(2)),
        FloatingType::declare(FloatingWidth::Single, false, 8, Some(2)).unwrap(),
        FloatingType::unscaled(FloatingWidth::Single, true),
    ] {
        assert!(field(LogicalType::floating(floating_type)).is_err());
    }
}

#[test]
fn arrow_text_metadata_accepts_aliases_and_rejects_unknown_encodings() {
    use crate::{ColumnDesc, RowLayout};
    use sql_types::{CharacterType, CollationCoercibility, TextCollation, TextType};

    for rule in [
        TextCollation::Utf8mb4GeneralCi,
        TextCollation::Utf8mb4UnicodeCi,
        TextCollation::Utf8mb4Bin,
    ] {
        let text = TextType::utf8mb4(rule, CollationCoercibility::Implicit);
        let logical_type = LogicalType::varchar(CharacterType { max_chars: 8, text });
        let schema = RowLayout::new(vec![ColumnDesc {
            logical_type,
            nullable: false,
        }])
        .arrow_schema(&["s"])
        .unwrap();
        let field = schema.field(0);
        assert_eq!(field.metadata()["seekdb.sql.charset"], "utf8mb4");
        assert_eq!(field.metadata()["seekdb.sql.collation"], rule.sql_name());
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
            Batch::from_arrow(&batch)
        };
        let alias = rule.sql_name().replacen("utf8mb4", "utf8", 1);
        assert_eq!(
            import("UTF8", &alias)
                .unwrap()
                .column(0)
                .unwrap()
                .get(0)
                .unwrap(),
            ValueRef::Text("猫😀".as_bytes(), text)
        );
        assert!(import("latin1", &alias).is_err());
        assert!(import("binary", &alias).is_err());
        assert!(import("utf8", "binary").is_err());
        assert!(import("utf8", "utf8mb4_0900_ai_ci").is_err());
    }
}

#[test]
fn arrow_binary_keeps_arbitrary_bytes_and_checks_its_sql_declaration() {
    use crate::{ColumnDesc, RowLayout};
    use sql_types::{BinaryStringType, CollationCoercibility};
    let bytes = BinaryStringType {
        max_bytes: 2,
        coercibility: CollationCoercibility::Implicit,
    };
    let layout = RowLayout::new(vec![ColumnDesc {
        logical_type: LogicalType::varbinary(bytes),
        nullable: false,
    }]);
    let schema = layout.arrow_schema(&["raw"]).unwrap();
    assert!(!schema
        .field(0)
        .metadata()
        .contains_key("seekdb.sql.charset"));
    assert!(!schema
        .field(0)
        .metadata()
        .contains_key("seekdb.sql.collation"));
    let raw = Batch::from_rows(vec![vec![Value::Binary([0xff, 0x20].as_slice().into())]]).unwrap();
    let arrow = raw.to_arrow(schema.clone()).unwrap();
    assert_eq!(
        Batch::from_arrow(&arrow)
            .unwrap()
            .column(0)
            .unwrap()
            .get(0)
            .unwrap(),
        ValueRef::Binary(&[0xff, 0x20])
    );
    for (key, value) in [
        ("seekdb.sql.max_bytes", "1"),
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
        assert!(
            Batch::from_arrow(&RecordBatch::try_new(bad, arrow.columns().to_vec()).unwrap())
                .is_err()
        );
    }
}

#[test]
fn arrow_varchar_checks_the_bound_character_limit_and_collation() {
    use crate::{ColumnDesc, RowLayout};
    use sql_types::{CharacterType, CollationCoercibility, TextCollation, TextType};
    let text = TextType::utf8mb4(TextCollation::Utf8mb4Bin, CollationCoercibility::Implicit);
    let logical_type = LogicalType::varchar(CharacterType { max_chars: 2, text });
    let schema = RowLayout::new(vec![ColumnDesc {
        logical_type,
        nullable: true,
    }])
    .arrow_schema(&["显示名"])
    .unwrap();
    assert_eq!(schema.field(0).metadata()["seekdb.sql.max_chars"], "2");
    let input = Batch::from_rows(vec![
        vec![Value::Text("你好".as_bytes().into(), text)],
        vec![Value::Null],
    ])
    .unwrap();
    let batch = input.to_arrow(schema.clone()).unwrap();
    assert_eq!(
        Batch::from_arrow(&batch).unwrap().into_rows(),
        input.into_rows()
    );
    let long = arrow_array::StringArray::from(vec!["你好啊"]);
    let batch = RecordBatch::try_new(schema, vec![Arc::new(long)]).unwrap();
    assert!(Batch::from_arrow(&batch).is_err());
}

#[test]
fn unsigned_and_floating_kernels_share_native_buffers_and_write_validity() {
    let mut out = BatchWriter::new(3, 2);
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
    let read = Batch::from_arrow(&batch).unwrap();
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
fn typed_temporal_columns_keep_zero_epoch_and_null_distinct_after_selection() {
    use crate::Temporal::*;
    use sql_types::{FractionalSecondsPrecision, TemporalType};
    let precision = FractionalSecondsPrecision::new(6).unwrap();
    let types = [
        LogicalType::DATE,
        LogicalType::temporal(TemporalType::DateTime(precision)),
        LogicalType::temporal(TemporalType::Timestamp(precision)),
        LogicalType::temporal(TemporalType::Time(precision)),
        LogicalType::YEAR,
    ];
    let mut writer = BatchWriter::with_types(4, types.iter().map(Some));
    let rows = [
        [
            Date(None),
            DateTime(None),
            Timestamp(None),
            Time(-1),
            Year(0),
        ],
        [
            Date(Some(0)),
            DateTime(Some(0)),
            Timestamp(Some(0)),
            Time(0),
            Year(1970),
        ],
        [
            Date(Some(-1)),
            DateTime(Some(-1)),
            Timestamp(Some(1)),
            Time(42),
            Year(2026),
        ],
    ];
    for slot in 0..types.len() {
        let column = writer.column(slot).unwrap();
        assert!(column.i64_output().is_none());
        column.set_null(0).unwrap();
        for (row, values) in rows.iter().enumerate() {
            column.set(row + 1, Value::Temporal(values[slot])).unwrap();
        }
    }
    let batch = writer.finish().unwrap();
    for slot in 0..types.len() {
        let column = batch.column(slot).unwrap();
        assert!(column.i64_view().is_none());
        assert!(matches!(column.data.as_ref(), ColumnData::Numeric(_)));
    }
    let selected = batch.select(vec![3, 0, 1, 2, 1]).unwrap();
    for (index, src) in [3, 0, 1, 2, 1].into_iter().enumerate() {
        let expected = if src == 0 {
            vec![Value::Null; types.len()]
        } else {
            rows[src - 1].map(Value::Temporal).to_vec()
        };
        assert_eq!(selected.row(index).unwrap(), expected);
    }
}

#[test]
fn calendar_and_out_of_range_values_survive_fallback_from_packed_columns() {
    use crate::Temporal::*;
    let dates = [
        Date(None),
        Date(Some(i32::MIN)),
        CalendarDate(crate::CalendarDate {
            year: 2026,
            month: 0,
            day: 3,
        }),
    ];
    let mut writer = BatchWriter::with_types(3, std::iter::once(Some(&LogicalType::DATE)));
    for (i, value) in dates.into_iter().enumerate() {
        writer
            .column(0)
            .unwrap()
            .set(i, Value::Temporal(value))
            .unwrap();
    }
    assert_eq!(
        writer.finish().unwrap().into_rows(),
        dates.map(|date| vec![Value::Temporal(date)])
    );
    let rows = vec![
        vec![Value::Null, Value::Temporal(Timestamp(None))],
        vec![
            Value::Temporal(DateTime(None)),
            Value::Temporal(Timestamp(Some(i64::MIN))),
        ],
        vec![Value::Temporal(DateTime(Some(i64::MIN))), Value::Signed(1)],
    ];
    assert_eq!(Batch::from_rows(rows.clone()).unwrap().into_rows(), rows);
}

#[test]
fn equal_widths_do_not_turn_bit_enum_and_set_into_integer_columns() {
    use sql_types::{BitType, EnumSetKind, EnumSetType, TextCollation};
    let labeled = |kind| {
        LogicalType::enum_set(
            EnumSetType::new(kind, vec![Arc::from(&b"x"[..])], TextCollation::DEFAULT).unwrap(),
        )
    };
    let types = [
        LogicalType::bit(BitType::declare(1).unwrap()),
        labeled(EnumSetKind::Enum),
        labeled(EnumSetKind::Set),
        LogicalType::UNSIGNED_BIGINT,
    ];
    let mut writer = BatchWriter::with_types(2, types.iter().map(Some));
    let values = [
        Value::Bit(1),
        Value::Enum(1),
        Value::Set(1),
        Value::Unsigned(u64::MAX),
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
    assert_eq!(batch.row(0).unwrap(), vec![Value::Null; 4]);
    assert_eq!(batch.row(1).unwrap(), values);
}

fn decimal_value(text: &str) -> Value {
    Value::Decimal(Arc::new(
        sql_decimal::Decimal::from_sql_text(text.as_bytes()).unwrap(),
    ))
}

fn decimal_column(precision: u8, scale: u8, values: &[Value]) -> Batch {
    let declaration = LogicalType::decimal(sql_types::DecimalType::new(precision, scale).unwrap());
    let mut output = BatchWriter::with_types(values.len(), [Some(&declaration)].into_iter());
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
            Value::Null,
            decimal_value(&format!("-{magnitude}")),
            decimal_value("0.00"),
            decimal_value(&magnitude),
            Value::Null,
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
            assert_eq!(column.get(i).unwrap(), value.as_ref());
            assert_eq!(column.get_owned(i).unwrap(), *value);
        }
        let negative = column.get(1).unwrap();
        let zero = column.get(2).unwrap();
        assert_eq!(negative.truth(), Ok(Truth::True));
        assert_eq!(zero.truth(), Ok(Truth::False));
        assert_eq!(negative.compare(zero), Ok(Ordering::Less));
        assert_eq!(
            zero.compare(decimal_value("0.0").as_ref()),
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
        &[decimal_value("-12.34"), Value::Null, decimal_value("5.60")],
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
    assert_eq!(column.get_owned(0).unwrap(), decimal_value("5.60"));
    assert_eq!(column.get_owned(1).unwrap(), Value::Null);
    assert_eq!(column.get_owned(2).unwrap(), decimal_value("-12.34"));
}

#[test]
fn packing_a_decimal_column_never_rounds_or_truncates_an_input() {
    use sql_decimal::{Decimal, DecimalDisplay};
    let displayed = Decimal::from_sql_text(b"3.50")
        .unwrap()
        .with_display(DecimalDisplay::FixedScale(1));
    for (precision, exceptional) in [
        (9, decimal_value("10000000.00")), // Fits i32 but exceeds the declaration.
        (9, decimal_value("-999999999.99")),
        (18, decimal_value("1.230")),
        (38, Value::Decimal(Arc::new(displayed))),
        (
            65,
            Value::Decimal(Arc::new(Decimal::from_storage_coefficient(&[0x7f; 29], 2))),
        ),
        (
            65,
            Value::Decimal(Arc::new(Decimal::from_storage_coefficient(&[0x7f; 33], 2))),
        ),
        (12, Value::Signed(125)),
    ] {
        let values = [
            Value::Null,
            decimal_value("-1.25"),
            exceptional,
            Value::Null,
        ];
        let batch = decimal_column(precision, 2, &values);
        assert!(batch.column(0).unwrap().decimal_view().is_none());
        for (i, value) in values.iter().enumerate() {
            assert_eq!(batch.row(i).unwrap(), std::slice::from_ref(value));
        }
    }
}

#[test]
fn byte_columns_share_offsets_and_keep_their_sql_payload_kinds() {
    use crate::{ColumnDesc, RowLayout};
    use sql_types::{
        BinaryStringType, CharacterType, CollationCoercibility, LobKind, TextCollation,
        TextLobType, TextType,
    };
    let coercibility = CollationCoercibility::Implicit;
    let text = TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, coercibility);
    let types = [
        LogicalType::char(CharacterType { max_chars: 2, text }),
        LogicalType::varbinary(BinaryStringType {
            max_bytes: 2,
            coercibility,
        }),
        LogicalType::text(TextLobType {
            kind: LobKind::Regular,
            text,
        }),
        LogicalType::blob(LobKind::Regular),
        LogicalType::JSON,
        LogicalType::GEOMETRY,
    ];
    let text_value = Value::Text("中 ".as_bytes().into(), text);
    let binary = Value::Binary(Arc::from([0xff, 0]));
    let values = [
        text_value.clone(),
        binary.clone(),
        text_value,
        binary,
        Value::Json(Arc::from([1])),
        Value::Geometry(Arc::from([2])),
    ];
    let mut writer = BatchWriter::with_types(4, types.iter().map(Some));
    for (slot, value) in values.iter().enumerate() {
        let column = writer.column(slot).unwrap();
        column.set_null(0).unwrap();
        column.set(1, value.clone()).unwrap();
        column.set(2, value.clone()).unwrap();
        column.set_null(3).unwrap();
    }
    let batch = writer.finish().unwrap();
    assert_eq!(batch.row(1).unwrap(), values);
    for (slot, len) in [4, 2, 4, 2, 1, 1].into_iter().enumerate() {
        let ColumnData::Bytes(_, data) = batch.column(slot).unwrap().data.as_ref() else {
            panic!()
        };
        assert_eq!(data.value_offsets(), &[0, 0, len, 2 * len, 2 * len]);
        assert!(data.is_null(0) && data.is_null(3));
    }

    let schema = RowLayout::new(
        types[..2]
            .iter()
            .map(|logical_type| ColumnDesc {
                logical_type: logical_type.clone(),
                nullable: true,
            })
            .collect(),
    )
    .arrow_schema(&["c", "b"])
    .unwrap();
    let batch = batch.prefix(2).unwrap().select(vec![1, 2, 3]).unwrap();
    let exported = batch.to_arrow(schema).unwrap();
    assert_eq!(exported.column(0).data_type(), &DataType::Utf8);
    assert_eq!(exported.column(1).data_type(), &DataType::Binary);
    let restored = Batch::from_arrow(&exported).unwrap();
    for slot in 0..2 {
        let column = |batch: &Batch| {
            let ColumnData::Bytes(_, a) = batch.column(slot).unwrap().data.as_ref() else {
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
    use crate::{ColumnDesc, RowLayout};
    use sql_types::{CharacterType, CollationCoercibility, TextCollation, TextType};
    let implicit = CollationCoercibility::Implicit;
    let text = TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, implicit);
    let other = TextType::utf8mb4(TextCollation::Utf8mb4Bin, implicit);
    let logical_type = LogicalType::varchar(CharacterType { max_chars: 1, text });
    let schema = RowLayout::new(vec![ColumnDesc {
        logical_type: logical_type.clone(),
        nullable: true,
    }])
    .arrow_schema(&["v"])
    .unwrap();
    for last in [
        Value::Text(Arc::from([0xff]), text),
        Value::Text(Arc::from(&b"b"[..]), other),
        Value::Binary(Arc::from([0])),
        Value::Text(Arc::from(&b"ab"[..]), text),
    ] {
        let mut writer = BatchWriter::with_types(3, [Some(&logical_type)].into_iter());
        let column = writer.column(0).unwrap();
        let first = Value::Text(Arc::from(&b"a"[..]), text);
        column.set(0, first.clone()).unwrap();
        column.set_null(1).unwrap();
        column.set(2, last.clone()).unwrap();
        let batch = writer.finish().unwrap();
        assert!(batch.to_arrow(schema.clone()).is_err());
        assert_eq!(
            batch.into_rows(),
            vec![vec![first], vec![Value::Null], vec![last]]
        );
    }
}
