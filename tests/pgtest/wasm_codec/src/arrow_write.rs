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

use crate::common::fb;
use arrow_array::{ArrayRef, BinaryArray, Int64Array, RecordBatch};
use arrow_ipc::{
    writer::{IpcWriteOptions, StreamWriter},
    MetadataVersion,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use sql_spi::Row;
use std::sync::Arc;

pub fn schema(kinds: &[fb::Kind]) -> SchemaRef {
    let fields = kinds
        .iter()
        .enumerate()
        .map(|(i, kind)| {
            let ty = match *kind {
                fb::Kind::Signed => DataType::Int64,
                fb::Kind::Bytes => DataType::Binary,
                _ => unreachable!(),
            };
            Field::new(format!("c{i}"), ty, true)
        })
        .collect::<Vec<_>>();
    Arc::new(Schema::new(fields))
}

pub fn batch(rows: &[Row], schema: &SchemaRef) -> RecordBatch {
    let columns = schema
        .fields()
        .iter()
        .enumerate()
        .map(|(i, field)| -> ArrayRef {
            match field.data_type() {
                DataType::Int64 => Arc::new(
                    rows.iter()
                        .map(|row| row[i].as_i64().unwrap())
                        .collect::<Int64Array>(),
                ),
                DataType::Binary => Arc::new(
                    rows.iter()
                        .map(|row| row[i].as_bytes().unwrap())
                        .collect::<BinaryArray>(),
                ),
                _ => unreachable!(),
            }
        })
        .collect();
    RecordBatch::try_new(schema.clone(), columns).unwrap()
}

pub fn writer(schema: &Schema) -> StreamWriter<Vec<u8>> {
    let opts = IpcWriteOptions::try_new(8, false, MetadataVersion::V5).unwrap();
    StreamWriter::try_new_with_options(Vec::new(), schema, opts).unwrap()
}

pub fn standalone(batch: &RecordBatch) -> Vec<u8> {
    let mut writer = writer(batch.schema_ref());
    writer.write(batch).unwrap();
    writer.into_inner().unwrap()
}

pub fn next(writer: &mut StreamWriter<Vec<u8>>, batch: &RecordBatch) -> Vec<u8> {
    writer.write(batch).unwrap();
    std::mem::take(writer.get_mut())
}

// Exercise Arrow types outside the timed, homogeneous comparison.
pub fn sample() -> Vec<u8> {
    use arrow_array::{
        types::Int32Type, BooleanArray, Decimal128Array, ListArray, StringArray,
        TimestampMicrosecondArray,
    };
    let columns: Vec<ArrayRef> = vec![
        Arc::new(BooleanArray::from(vec![Some(false), None])),
        Arc::new(StringArray::from(vec![Some("中文"), None])),
        Arc::new(
            Decimal128Array::from(vec![Some(-123456789012345678901i128), None])
                .with_precision_and_scale(38, 9)
                .unwrap(),
        ),
        Arc::new(TimestampMicrosecondArray::from(vec![Some(-1234567), None]).with_timezone("UTC")),
        Arc::new(ListArray::from_iter_primitive::<Int32Type, _, _>([
            Some(vec![Some(9), None]),
            None,
        ])),
        Arc::new(BinaryArray::from(vec![Some(&[0xffu8, 0, 7][..]), None])),
    ];
    let mut fields: Vec<_> = columns
        .iter()
        .enumerate()
        .map(|(i, a)| Field::new(format!("c{i}"), a.data_type().clone(), true))
        .collect();
    fields[5].set_metadata([("sql.oid", "42001")]);
    standalone(&RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap())
}
