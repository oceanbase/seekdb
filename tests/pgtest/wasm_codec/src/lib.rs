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

#![cfg(target_arch = "wasm32")]
mod arrow_read;
mod common;
mod ipc_view;
mod type_probe;
use common::{bytes_score, fb, score};
use sql_spi::wire;
use values::ScalarValue as Value;

wit_bindgen::generate!({
    inline: "package bench:codec; world codec {
        export roundtrip: func(data: list<u8>) -> list<u8>;
        export inspect: func(data: list<u8>, sample: bool) -> tuple<u32, u32>;
        export start-stream: func(data: list<u8>);
        export end-stream: func(data: list<u8>);
        export consume: func(data: list<u8>, mode: u32, single: bool, take: u32) -> s64;
    }",
});

struct Reader;
impl Guest for Reader {
    fn roundtrip(data: Vec<u8>) -> Vec<u8> {
        type_probe::encode(&type_probe::decode(&data))
    }
    fn inspect(data: Vec<u8>, sample: bool) -> (u32, u32) {
        arrow_read::inspect(data, sample)
    }
    fn start_stream(data: Vec<u8>) {
        arrow_read::open(data)
    }
    fn end_stream(data: Vec<u8>) {
        arrow_read::close(data)
    }
    fn consume(data: Vec<u8>, mode: u32, single: bool, take: u32) -> i64 {
        match mode {
            0 => read_message(&data, single, take as usize),
            1 | 2 => read_flat(&data, take as usize, mode == 1),
            3 | 4 => read_columns(&data, take as usize, mode == 3),
            5..=9 => arrow_read::consume(data, take as usize, matches!(mode, 5 | 7), mode >= 7),
            10..=11 => arrow_read::view(&data, mode == 11).unwrap_or(i64::MIN),
            _ => unreachable!(),
        }
    }
}
export!(Reader);

fn read_message(data: &[u8], single: bool, take: usize) -> i64 {
    if single {
        return score(&wire::decode(data).unwrap(), take);
    }
    let mut sum = 0;
    wire::decode::<wire::Batch>(data)
        .unwrap()
        .receive(|row| {
            sum += score(&row, take);
            Ok(true)
        })
        .unwrap();
    sum
}

fn read_flat(data: &[u8], take: usize, owned: bool) -> i64 {
    let frame = fb::root_as_frame(data).unwrap();
    let width = frame.columns() as usize;
    let cells = frame.cells();
    assert!(take <= width && width > 0 && cells.len() % width == 0);
    let mut sum = 0;
    for base in (0..cells.len()).step_by(width) {
        if owned {
            let row = (base..base + width)
                .map(|i| {
                    let v = cells.get(i);
                    match v.kind() {
                        fb::Kind::Null => Value::NULL,
                        fb::Kind::Signed => Value::bigint(v.signed()),
                        fb::Kind::Bytes => Value::binary(v.data().unwrap().bytes().into()),
                        _ => panic!("unknown kind"),
                    }
                })
                .collect();
            sum += score(&row, take);
        } else {
            for i in base..base + take {
                let v = cells.get(i);
                sum += match v.kind() {
                    fb::Kind::Null => -1,
                    fb::Kind::Signed => v.signed(),
                    fb::Kind::Bytes => bytes_score(v.data().unwrap().bytes()),
                    _ => panic!("unknown kind"),
                };
            }
        }
    }
    sum
}

enum Values<'a> {
    Signed(flatbuffers::Vector<'a, i64>),
    Bytes(flatbuffers::Vector<'a, u32>, &'a [u8]),
}

fn read_columns(data: &[u8], take: usize, owned: bool) -> i64 {
    let frame = flatbuffers::root::<fb::Columns>(data).unwrap();
    let count = frame.row_count() as usize;
    assert!((1..=256).contains(&count) && take <= frame.fields().len());
    // The generated verifier checks buffer bounds. Validate SQL batch shape
    // and offsets even for columns outside the projection.
    let fields: Vec<_> = frame
        .fields()
        .iter()
        .map(|field| {
            let nulls = field.nulls().bytes();
            assert_eq!(nulls.len(), count.div_ceil(8));
            let values = match field.kind() {
                fb::Kind::Signed => {
                    let ints = field.integers().unwrap();
                    assert_eq!(ints.len(), count);
                    Values::Signed(ints)
                }
                fb::Kind::Bytes => {
                    let offsets = field.offsets().unwrap();
                    let bytes = field.data().unwrap().bytes();
                    assert_eq!(offsets.len(), count + 1);
                    assert_eq!(offsets.get(0), 0);
                    assert_eq!(offsets.get(count) as usize, bytes.len());
                    assert!(offsets.iter().is_sorted());
                    Values::Bytes(offsets, bytes)
                }
                _ => panic!("unknown column kind"),
            };
            (nulls, values)
        })
        .collect();
    let mut sum = 0;
    let width = if owned { fields.len() } else { take };
    for i in 0..count {
        let mut row = if owned {
            Vec::with_capacity(width)
        } else {
            Vec::new()
        };
        for (nulls, values) in &fields[..width] {
            if nulls[i / 8] & (1 << (i % 8)) != 0 {
                if owned {
                    row.push(Value::NULL)
                } else {
                    sum -= 1
                }
                continue;
            }
            match values {
                Values::Signed(ints) => {
                    let v = ints.get(i);
                    if owned {
                        row.push(Value::bigint(v))
                    } else {
                        sum += v
                    }
                }
                Values::Bytes(offsets, bytes) => {
                    let v = &bytes[offsets.get(i) as usize..offsets.get(i + 1) as usize];
                    if owned {
                        row.push(Value::binary(v.into()))
                    } else {
                        sum += bytes_score(v)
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
