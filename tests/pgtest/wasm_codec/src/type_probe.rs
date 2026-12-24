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

// A fixed SQL fixture for a bidirectional IPC experiment. Both sides must
// reconstruct the values, rather than relaying an unchanged Arrow buffer.
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Float64Array, Int64Array, RecordBatch, StringArray,
    StructArray, UInt32Array, UInt64Array,
};
use arrow_ipc::{
    reader::StreamReader,
    writer::{IpcWriteOptions, StreamWriter},
    MetadataVersion,
};
use arrow_schema::{Field, Schema};
use sql_types::{Oid, SqlType};
use std::sync::Arc;
use values::{Decimal, ScalarValue as Value};

pub struct Sample {
    record: Value,
    flag: Value,
    number: Value,
    float: Value,
    numeric: Value,
    bytes: Value,
}

fn bytes(v: &Value) -> Option<&[u8]> {
    v.as_bytes().unwrap()
}

// The first child stores the payload and determines parent validity.
fn structure(columns: Vec<(&str, ArrayRef)>) -> ArrayRef {
    let validity = columns[0].1.nulls().cloned();
    let fields = columns
        .iter()
        .map(|(name, a)| Field::new(*name, a.data_type().clone(), true))
        .collect::<Vec<_>>();
    Arc::new(StructArray::new(
        fields.into(),
        columns.into_iter().map(|(_, a)| a).collect(),
        validity,
    ))
}

// Restrict this fixture to one field named v with a built-in scalar type.
fn record(data: &[u8], oid: Oid) -> Value {
    let ty = SqlType::anonymous_record(vec![("v".into(), oid.sql_type())]).unwrap();
    Value::binary(data.into()).with_record_type(&ty).unwrap()
}

pub fn encode(rows: &[Sample]) -> Vec<u8> {
    let storage = structure(vec![
        (
            "data",
            Arc::new(
                rows.iter()
                    .map(|r| bytes(&r.bytes))
                    .collect::<BinaryArray>(),
            ),
        ),
        (
            "size",
            Arc::new(
                rows.iter()
                    .map(|r| r.bytes.stored_size().map(|v| v as u64))
                    .collect::<UInt64Array>(),
            ),
        ),
        (
            "pglz",
            Arc::new(
                rows.iter()
                    .map(|r| Some(r.bytes.is_pglz()))
                    .collect::<BooleanArray>(),
            ),
        ),
    ]);
    let records = structure(vec![
        (
            "data",
            Arc::new(
                rows.iter()
                    .map(|r| bytes(&r.record))
                    .collect::<BinaryArray>(),
            ),
        ),
        (
            "v_oid",
            Arc::new(
                rows.iter()
                    .map(|r| {
                        r.record
                            .record_type()
                            .map(|ty| ty.record_fields().unwrap()[0].1.oid().0)
                    })
                    .collect::<UInt32Array>(),
            ),
        ),
    ]);
    let columns: Vec<(Oid, ArrayRef)> = vec![
        (
            Oid::BOOL,
            Arc::new(
                rows.iter()
                    .map(|r| r.flag.as_i64().unwrap().map(|v| v != 0))
                    .collect::<BooleanArray>(),
            ),
        ),
        (
            Oid::INT8,
            Arc::new(
                rows.iter()
                    .map(|r| r.number.as_i64().unwrap())
                    .collect::<Int64Array>(),
            ),
        ),
        (
            Oid::FLOAT8,
            Arc::new(
                rows.iter()
                    .map(|r| r.float.as_float().unwrap())
                    .collect::<Float64Array>(),
            ),
        ),
        (
            Oid::NUMERIC,
            Arc::new(
                rows.iter()
                    .map(|r| r.numeric.as_decimal().unwrap().map(Decimal::to_sql_text))
                    .collect::<StringArray>(),
            ),
        ),
        (Oid::BYTEA, storage),
        (Oid::RECORD, records),
    ];
    let fields = columns
        .iter()
        .enumerate()
        .map(|(i, (oid, a))| {
            let mut field = Field::new(format!("c{i}"), a.data_type().clone(), true);
            field.set_metadata([("sql.oid", oid.0.to_string())]);
            field
        })
        .collect::<Vec<_>>();
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(fields)),
        columns.into_iter().map(|(_, a)| a).collect(),
    )
    .unwrap();
    let opts = IpcWriteOptions::try_new(8, false, MetadataVersion::V5).unwrap();
    let mut w = StreamWriter::try_new_with_options(Vec::new(), batch.schema_ref(), opts).unwrap();
    w.write(&batch).unwrap();
    w.into_inner().unwrap()
}

fn array<A: 'static>(a: &ArrayRef) -> &A {
    a.as_any().downcast_ref::<A>().unwrap()
}

pub fn decode(input: &[u8]) -> Vec<Sample> {
    let mut reader = StreamReader::try_new(input, None).unwrap();
    let b = reader.next().unwrap().unwrap();
    assert!(reader.next().is_none());
    let expected = [
        Oid::BOOL,
        Oid::INT8,
        Oid::FLOAT8,
        Oid::NUMERIC,
        Oid::BYTEA,
        Oid::RECORD,
    ];
    assert_eq!(b.num_columns(), expected.len());
    for (f, oid) in b.schema_ref().fields().iter().zip(expected) {
        assert_eq!(f.metadata()["sql.oid"], oid.0.to_string());
    }
    let storage = array::<StructArray>(b.column(4));
    let records = array::<StructArray>(b.column(5));
    let sizes = array::<UInt64Array>(storage.column(1));
    (0..b.num_rows())
        .map(|i| Sample {
            record: if records.is_null(i) {
                Value::NULL
            } else {
                record(
                    array::<BinaryArray>(records.column(0)).value(i),
                    Oid(array::<UInt32Array>(records.column(1)).value(i)),
                )
            },
            flag: if b.column(0).is_null(i) {
                Value::NULL
            } else {
                Value::boolean(array::<BooleanArray>(b.column(0)).value(i))
            },
            number: if b.column(1).is_null(i) {
                Value::NULL
            } else {
                Value::bigint(array::<Int64Array>(b.column(1)).value(i))
            },
            float: if b.column(2).is_null(i) {
                Value::NULL
            } else {
                Value::double(array::<Float64Array>(b.column(2)).value(i))
            },
            numeric: if b.column(3).is_null(i) {
                Value::NULL
            } else {
                let text = array::<StringArray>(b.column(3)).value(i);
                Value::decimal(Decimal::postgres_input(text).unwrap()).unwrap()
            },
            bytes: if storage.is_null(i) {
                Value::NULL
            } else {
                let data = array::<BinaryArray>(storage.column(0)).value(i).into();
                if sizes.is_valid(i) {
                    Value::stored_bytes(
                        &Oid::BYTEA.sql_type(),
                        data,
                        usize::try_from(sizes.value(i)).unwrap(),
                        array::<BooleanArray>(storage.column(2)).value(i),
                    )
                    .unwrap()
                } else {
                    Value::binary(data)
                }
            },
        })
        .collect()
}

#[cfg(not(target_arch = "wasm32"))]
pub fn verify(mut roundtrip: impl FnMut(&[u8]) -> Vec<u8>) {
    let large = "9".repeat(100);
    let tiny = format!("0.{}1", "0".repeat(99));
    let literals = [
        "1.2300",
        "-0.004",
        "NaN",
        "Infinity",
        "-Infinity",
        &large,
        &tiny,
    ];
    let floats = [
        -0.0,
        0.0,
        f64::from_bits(0x7ff8_0000_0000_0042),
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::MIN_POSITIVE,
        f64::from_bits(1),
    ];
    let mut rows: Vec<_> = literals
        .iter()
        .enumerate()
        .map(|(i, text)| Sample {
            record: record(b"(1)", if i % 2 == 0 { Oid::INT4 } else { Oid::TEXT }),
            flag: Value::boolean(i % 2 == 0),
            number: Value::bigint(if i % 2 == 0 { i64::MIN } else { i64::MAX }),
            float: Value::double(floats[i]),
            numeric: Value::decimal(Decimal::postgres_input(text).unwrap()).unwrap(),
            bytes: match i {
                0 => Value::binary(Arc::from([])),
                1 => Value::binary(Arc::from([0xff, 0, 1])),
                2 | 3 => Value::stored_bytes(
                    &Oid::BYTEA.sql_type(),
                    Arc::from([0xff, 0, 1]),
                    5000,
                    i == 2,
                )
                .unwrap(),
                _ => Value::binary("中文".repeat(8).into_bytes().into()),
            },
        })
        .collect();
    rows.push(Sample {
        record: Value::NULL,
        flag: Value::NULL,
        number: Value::NULL,
        float: Value::NULL,
        numeric: Value::NULL,
        bytes: Value::NULL,
    });
    for block in [&rows[..0], &rows[7..], &rows[..1], &rows[..]] {
        let input = encode(block);
        let output = roundtrip(&input);
        let actual = decode(&output);
        assert_eq!(actual.len(), block.len());
        for (before, after) in block.iter().zip(actual) {
            assert_eq!(before.record.record_type(), after.record.record_type());
            assert_eq!(bytes(&before.record), bytes(&after.record));
            assert_eq!(before.flag, after.flag);
            assert_eq!(before.number, after.number);
            assert_eq!(
                before.float.as_float().unwrap().map(f64::to_bits),
                after.float.as_float().unwrap().map(f64::to_bits)
            );
            let numeric = |s: &Sample| {
                s.numeric
                    .as_decimal()
                    .unwrap()
                    .map(|d| (d.to_sql_text(), d.scale()))
            };
            assert_eq!(numeric(before), numeric(&after));
            assert_eq!(bytes(&before.bytes), bytes(&after.bytes));
            assert_eq!(before.bytes.is_pglz(), after.bytes.is_pglz());
            assert_eq!(before.bytes.stored_size(), after.bytes.stored_size());
        }
        println!(
            "rows={} request={} response={}",
            block.len(),
            input.len(),
            output.len()
        );
    }
    for (sample, literal) in rows.iter().zip(literals) {
        assert_eq!(
            sample.numeric.as_decimal().unwrap().unwrap().to_sql_text(),
            literal
        );
    }
    // Equal physical bytes are insufficient for decoding these values.
    let vector = Value::empty_vector();
    let array = Value::polymorphic_array(Arc::from(&b"{}"[..]), Oid::INT4_ARRAY);
    assert_eq!(bytes(&vector), bytes(&array));
    assert_ne!(vector.is_empty_vector(), array.is_empty_vector());
    let (a, b) = (&rows[0].record, &rows[1].record);
    assert_eq!(bytes(a), bytes(b));
    assert_ne!(a.record_type(), b.record_type());
    println!("verified record layouts and array byte collision");
}
