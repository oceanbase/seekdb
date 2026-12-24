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
mod common;
use common::{bytes_score, fb, score};
use sql_spi::wire;
use values::ScalarValue as Value;

wit_bindgen::generate!({
    inline: "package bench:codec; world codec {
        export consume: func(data: list<u8>, mode: u32, single: bool, take: u32) -> s64;
    }",
});

struct Reader;
impl Guest for Reader {
    fn consume(data: Vec<u8>, mode: u32, single: bool, take: u32) -> i64 {
        match mode {
            0 => read_message(&data, single, take as usize),
            1 | 2 => read_flat(&data, take as usize, mode == 1),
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
