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

use crate::common::{bytes_score, score};
use arrow_array::{Array, BinaryArray, Int64Array, RecordBatch};
use arrow_buffer::Buffer;
use arrow_ipc::reader::StreamDecoder;
use std::cell::RefCell;
use values::ScalarValue;

// One stream per benchmark instance. The host explicitly opens and closes
// it for each schema. This is not a cache shared by SQL sessions.
thread_local! {
    static STREAM: RefCell<Option<StreamDecoder>> = const { RefCell::new(None) };
}

pub fn open(data: Vec<u8>) {
    let mut decoder = StreamDecoder::new();
    let mut buf = Buffer::from_vec(data);
    assert!(decoder.decode(&mut buf).unwrap().is_none());
    assert!(buf.is_empty() && decoder.schema().is_some());
    STREAM.with_borrow_mut(|slot| assert!(slot.replace(decoder).is_none()));
}
pub fn close(data: Vec<u8>) {
    let mut decoder = STREAM.take().unwrap();
    finish(&mut decoder, &mut Buffer::from_vec(data));
}

fn finish(decoder: &mut StreamDecoder, buf: &mut Buffer) {
    assert!(decoder.decode(buf).unwrap().is_none() && buf.is_empty());
    decoder.finish().unwrap();
}

pub fn standalone(data: Vec<u8>) -> RecordBatch {
    let mut decoder = StreamDecoder::new();
    let mut buf = Buffer::from_vec(data);
    let batch = decoder.decode(&mut buf).unwrap().unwrap();
    finish(&mut decoder, &mut buf);
    batch
}

enum Column<'a> {
    Signed(&'a Int64Array),
    Binary(&'a BinaryArray),
}

pub fn consume(data: Vec<u8>, take: usize, owned: bool, stream: bool) -> i64 {
    let batch = if stream {
        let mut buf = Buffer::from_vec(data);
        let batch = STREAM
            .with_borrow_mut(|slot| slot.as_mut().unwrap().decode(&mut buf).unwrap().unwrap());
        assert!(buf.is_empty());
        batch
    } else {
        standalone(data)
    };
    assert!(take <= batch.num_columns());
    let width = if owned { batch.num_columns() } else { take };
    let fields: Vec<_> = batch.columns()[..width]
        .iter()
        .map(|a| {
            if let Some(ints) = a.as_any().downcast_ref::<Int64Array>() {
                Column::Signed(ints)
            } else {
                Column::Binary(a.as_any().downcast_ref::<BinaryArray>().unwrap())
            }
        })
        .collect();
    let mut sum = 0;
    for i in 0..batch.num_rows() {
        let mut row = if owned {
            Vec::with_capacity(width)
        } else {
            Vec::new()
        };
        for field in &fields {
            match field {
                Column::Signed(a) if a.is_valid(i) => {
                    if owned {
                        row.push(ScalarValue::bigint(a.value(i)))
                    } else {
                        sum += a.value(i)
                    }
                }
                Column::Binary(a) if a.is_valid(i) => {
                    if owned {
                        row.push(ScalarValue::binary(a.value(i).into()))
                    } else {
                        sum += bytes_score(a.value(i))
                    }
                }
                _ => {
                    if owned {
                        row.push(ScalarValue::NULL)
                    } else {
                        sum -= 1
                    }
                }
            }
        }
        if owned {
            sum += score(&row, take);
        }
    }
    sum
}

// Count data and offset buffers still pointing into the WIT input after decoding.
// Null bitmaps, metadata and nested child arrays are outside this measurement.
pub fn inspect(data: Vec<u8>, sample: bool) -> (u32, u32) {
    let range = data.as_ptr_range();
    let mut decoder = StreamDecoder::new();
    let mut buf = Buffer::from_vec(data);
    let Ok(Some(batch)) = decoder.decode(&mut buf) else {
        return (0, 0);
    };
    if !matches!(decoder.decode(&mut buf), Ok(None)) || !buf.is_empty() || decoder.finish().is_err()
    {
        return (0, 0);
    }
    if sample {
        use arrow_array::{
            BooleanArray, Decimal128Array, Int32Array, ListArray, StringArray,
            TimestampMicrosecondArray,
        };
        use arrow_schema::{DataType, TimeUnit};
        assert_eq!(batch.num_rows(), 2);
        for a in batch.columns() {
            assert!(a.is_valid(0) && a.is_null(1));
        }
        assert!(!batch
            .column(0)
            .as_any()
            .downcast_ref::<BooleanArray>()
            .unwrap()
            .value(0));
        assert_eq!(
            batch
                .column(1)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
                .value(0),
            "中文"
        );
        let decimal = batch
            .column(2)
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .unwrap();
        assert_eq!(decimal.data_type(), &DataType::Decimal128(38, 9));
        assert_eq!(decimal.value(0), -123456789012345678901i128);
        let timestamp = batch
            .column(3)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .unwrap();
        assert_eq!(
            timestamp.data_type(),
            &DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
        );
        assert_eq!(timestamp.value(0), -1234567);
        let list = batch
            .column(4)
            .as_any()
            .downcast_ref::<ListArray>()
            .unwrap()
            .value(0);
        let ints = list.as_any().downcast_ref::<Int32Array>().unwrap();
        assert_eq!(ints.value(0), 9);
        assert!(ints.is_null(1));
        assert_eq!(
            batch
                .column(5)
                .as_any()
                .downcast_ref::<BinaryArray>()
                .unwrap()
                .value(0),
            &[0xff, 0, 7]
        );
        assert_eq!(
            batch
                .schema_ref()
                .field(5)
                .metadata()
                .get("sql.oid")
                .unwrap(),
            "42001"
        );
    }
    let (mut borrowed, mut total) = (0, 0);
    for a in batch.columns() {
        for b in a.to_data().buffers() {
            if b.is_empty() {
                continue;
            }
            let slice = b.as_slice().as_ptr_range();
            total += 1;
            if range.start <= slice.start && slice.end <= range.end {
                borrowed += 1;
            }
        }
    }
    (borrowed, total)
}

pub fn view(data: &[u8], owned: bool) -> Option<i64> {
    STREAM.with_borrow(|slot| crate::ipc_view::read(data, slot.as_ref()?.schema()?.as_ref(), owned))
}
