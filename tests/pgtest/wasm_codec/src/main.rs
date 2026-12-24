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

use sql_spi::{wire, Row};
use std::{hint::black_box, time::Instant};
use values::ScalarValue as Value;

mod arrow_write;
mod common;
mod type_probe;
use common::{fb, score};
use wasmtime::{
    component::{Component, Linker},
    Config, Engine, Store,
};

fn message(rows: &[Row]) -> Vec<u8> {
    if rows.len() == 1 {
        return wire::encode(&rows[0]).unwrap();
    }
    batch_message(rows)
}

fn batch_message(rows: &[Row]) -> Vec<u8> {
    let mut batch = wire::Batch::default();
    let mut frame = None;
    let mut send = |batch| {
        assert!(frame.replace(batch).is_none());
        Ok(true)
    };
    for row in rows {
        batch.push(row, &mut send).unwrap();
    }
    batch.flush(send).unwrap();
    wire::encode(&frame.unwrap()).unwrap()
}

fn flat(rows: &[Row]) -> (Vec<u8>, usize) {
    let mut b = flatbuffers::FlatBufferBuilder::new();
    let columns = rows[0].len();
    let mut offsets = Vec::with_capacity(rows.len() * columns);
    for v in rows.iter().flatten() {
        let args = match v.as_i64() {
            Ok(None) => fb::CellArgs::default(),
            Ok(Some(signed)) => fb::CellArgs {
                kind: fb::Kind::Signed,
                signed,
                data: None,
            },
            Err(_) => fb::CellArgs {
                kind: fb::Kind::Bytes,
                signed: 0,
                data: Some(b.create_vector(v.as_bytes().unwrap().unwrap())),
            },
        };
        offsets.push(fb::Cell::create(&mut b, &args));
    }
    let cells = b.create_vector(&offsets);
    let root = fb::Frame::create(
        &mut b,
        &fb::FrameArgs {
            columns: columns as u32,
            cells: Some(cells),
        },
    );
    b.finish(root, None);
    b.collapse()
}

// Column types are known from the input schema, including all-NULL columns.
fn columnar(rows: &[Row], kinds: &[fb::Kind]) -> (Vec<u8>, usize) {
    let mut b = flatbuffers::FlatBufferBuilder::new();
    let mut fields = Vec::with_capacity(kinds.len());
    let mut nulls = vec![0u8; rows.len().div_ceil(8)];
    let mut integers = Vec::new();
    let mut offsets = Vec::new();
    let mut data = Vec::new();
    for (index, &kind) in kinds.iter().enumerate() {
        nulls.fill(0);
        integers.clear();
        offsets.clear();
        data.clear();
        offsets.push(0u32);
        for (i, row) in rows.iter().enumerate() {
            let v = &row[index];
            if v.is_null() {
                nulls[i / 8] |= 1 << (i % 8);
            }
            match kind {
                fb::Kind::Signed => integers.push(v.as_i64().unwrap().unwrap_or_default()),
                fb::Kind::Bytes => {
                    data.extend_from_slice(v.as_bytes().unwrap().unwrap_or_default());
                    offsets.push(u32::try_from(data.len()).unwrap());
                }
                _ => unreachable!(),
            }
        }
        let mut args = fb::ColumnArgs {
            kind,
            nulls: Some(b.create_vector(&nulls)),
            ..Default::default()
        };
        if kind == fb::Kind::Signed {
            args.integers = Some(b.create_vector(&integers));
        } else {
            args.offsets = Some(b.create_vector(&offsets));
            args.data = Some(b.create_vector(&data));
        }
        fields.push(fb::Column::create(&mut b, &args));
    }
    let fields = b.create_vector(&fields);
    let root = fb::Columns::create(
        &mut b,
        &fb::ColumnsArgs {
            row_count: rows.len() as u32,
            fields: Some(fields),
        },
    );
    b.finish(root, None);
    b.collapse()
}

fn medians<const MODES: usize>(mut call: impl FnMut(usize) -> i64, expected: i64) -> [f64; MODES] {
    let mut samples = [[0.; 10]; MODES];
    let mut runs = [1; MODES];
    for mode in 0..MODES {
        assert_eq!(call(mode), expected);
    }
    for round in 0..10 {
        for j in 0..MODES {
            let mode = (round + j) % MODES;
            loop {
                let n = runs[mode];
                let start = Instant::now();
                for _ in 0..n {
                    black_box(call(mode));
                }
                let ns = start.elapsed().as_nanos();
                if ns >= 5_000_000 {
                    samples[mode][round] = ns as f64 / n as f64;
                    break;
                }
                runs[mode] *= 2;
            }
        }
    }
    samples.map(|mut s| {
        s.sort_by(f64::total_cmp);
        (s[4] + s[5]) / 2.0
    })
}

fn main() {
    let mut config = Config::new();
    config.wasm_component_model(true).epoch_interruption(true);
    let engine = Engine::new(&config).unwrap();
    let bytes = std::fs::read(std::env::args_os().nth(1).expect("guest component path")).unwrap();
    let component = Component::from_binary(&engine, &bytes).unwrap();
    let mut linker = Linker::new(&engine);
    // The Guest's schema metadata maps request a WASI hash seed. Use a
    // reproducible seed only for this isolated benchmark with trusted inputs.
    for (name, _) in component.component_type().imports(&engine) {
        if name.starts_with("wasi:random/insecure-seed@0.2.") {
            linker
                .instance(name)
                .unwrap()
                .func_wrap("insecure-seed", |_, (): ()| Ok(((42u64, 17u64),)))
                .unwrap();
        }
    }
    linker.define_unknown_imports_as_traps(&component).unwrap();
    let mut store = Store::new(&engine, ());
    store.set_epoch_deadline(1);
    let instance = linker.instantiate(&mut store, &component).unwrap();
    if std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new("--types")) {
        let roundtrip = instance
            .get_typed_func::<(&[u8],), (Vec<u8>,)>(&mut store, "roundtrip")
            .unwrap();
        type_probe::verify(|input| roundtrip.call(&mut store, (input,)).unwrap().0);
        return;
    }
    let inspect = instance
        .get_typed_func::<(&[u8], bool), ((u32, u32),)>(&mut store, "inspect")
        .unwrap();
    let sample = arrow_write::sample();
    let ((_, buffers),) = inspect.call(&mut store, (&sample, true)).unwrap();
    assert!(buffers > 0);
    assert_eq!(
        inspect
            .call(&mut store, (&sample[..sample.len() / 2], false))
            .unwrap(),
        ((0, 0),)
    );
    let consume = instance
        .get_typed_func::<(&[u8], u32, bool, u32), (i64,)>(&mut store, "consume")
        .unwrap();
    let open = instance
        .get_typed_func::<(&[u8],), ()>(&mut store, "start-stream")
        .unwrap();
    let close = instance
        .get_typed_func::<(&[u8],), ()>(&mut store, "end-stream")
        .unwrap();
    let small = std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new("--small"));
    let cases: &[(&str, usize, usize, usize)] = if small {
        println!("case,rows,mp_bytes,frame_bytes,mp_ns,full_ns,stream_ns,recycle_ns,owned_ns,preencoded_ns,mp_batch_ns,mp_preencoded_ns,view_ns,view_owned_ns,view_preencoded_ns");
        &[
            ("int", 1, 1, 0),
            ("int", 2, 1, 0),
            ("int", 4, 1, 0),
            ("int", 8, 1, 0),
            ("int", 16, 1, 0),
            ("int", 32, 1, 0),
            ("four", 1, 4, 0),
            ("four", 4, 4, 0),
            ("four", 8, 4, 0),
            ("four", 16, 4, 0),
            ("four", 32, 4, 0),
            ("binary", 1, 2, 128),
            ("binary", 4, 2, 128),
            ("binary", 16, 2, 128),
            ("binary", 32, 2, 128),
        ]
    } else {
        println!(
            "case,mp_bytes,fb_bytes,col_bytes,mp_ns,fb_owned_ns,fb_view_ns,col_owned_ns,col_view_ns,schema_bytes,stream_bytes,batch_bytes,ipc_owned_ns,ipc_view_ns,reuse_owned_ns,reuse_view_ns,ready_view_ns"
        );
        &[
            ("pair", 1, 2, 0),
            ("ints8", 8, 4, 0),
            ("ints64", 64, 4, 0),
            ("ints", 256, 4, 0),
            ("mixed", 64, 100, 32),
            ("text", 64, 4, 1024),
            ("blob", 64, 4, 1024),
        ]
    };
    for &(name, count, width, size) in cases {
        let rows: Vec<Row> = (0..count)
            .map(|r| {
                (0..width)
                    .map(|c| {
                        let i = r * width + c;
                        if i % 17 == 16 {
                            Value::NULL
                        } else if size > 0 && c % 2 == 1 {
                            Value::binary(
                                vec![
                                    if name == "blob" {
                                        0xff
                                    } else {
                                        b'a' + (i % 26) as u8
                                    };
                                    size
                                ]
                                .into(),
                            )
                        } else {
                            Value::bigint(i as i64 + 1000)
                        }
                    })
                    .collect()
            })
            .collect();
        let kinds: Vec<_> = (0..width)
            .map(|i| {
                if size > 0 && i % 2 == 1 {
                    fb::Kind::Bytes
                } else {
                    fb::Kind::Signed
                }
            })
            .collect();
        let (columns, start) = columnar(&rows, &kinds);
        let columns = &columns[start..];
        assert!(columns.len() <= 256 * 1024);
        assert!(flatbuffers::root::<fb::Columns>(&columns[..columns.len() / 2]).is_err());
        let mp = message(&rows);
        let (buf, off) = flat(&rows);
        let fb = &buf[off..];
        assert!(fb.len() <= 256 * 1024 && mp.len() <= 256 * 1024);
        assert!(fb::root_as_frame(&fb[..fb.len() / 2]).is_err());

        let schema = arrow_write::schema(&kinds);
        let batch = arrow_write::batch(&rows, &schema);
        let full = arrow_write::standalone(&batch);
        let ((borrowed, total),) = inspect.call(&mut store, (&full, false)).unwrap();
        assert!(total > 0);
        eprintln!("{name}: {borrowed}/{total} Arrow buffers inside WIT input");
        let mut writer = arrow_write::writer(&schema);
        let header = std::mem::take(writer.get_mut());
        open.call(&mut store, (&header,)).unwrap();
        let frame = arrow_write::next(&mut writer, &batch);
        assert!(full.len() <= 256 * 1024);
        if small {
            for short in [0, 7, frame.len() / 2, frame.len() - 1] {
                assert_eq!(
                    consume
                        .call(&mut store, (&frame[..short], 10, false, width as u32))
                        .unwrap()
                        .0,
                    i64::MIN
                );
            }
            let expected = rows.iter().map(|r| score(r, width)).sum();
            let [mp_ns, full_ns, stream_ns, recycle_ns, owned_ns, preencoded_ns, mp_batch_ns, mp_preencoded_ns, view_ns, view_owned_ns, view_preencoded_ns] =
                medians(
                    |mode| {
                        let buf;
                        let (data, codec): (&[u8], u32) = match mode {
                            0 => {
                                buf = message(&rows);
                                (&buf, 0)
                            }
                            1 => {
                                buf = arrow_write::standalone(&arrow_write::batch(&rows, &schema));
                                (&buf, 6)
                            }
                            2 => {
                                buf = arrow_write::next(
                                    &mut writer,
                                    &arrow_write::batch(&rows, &schema),
                                );
                                (&buf, 8)
                            }
                            3 | 4 | 8 | 9 => {
                                writer.write(&arrow_write::batch(&rows, &schema)).unwrap();
                                (
                                    writer.get_ref(),
                                    match mode {
                                        3 => 8,
                                        4 => 7,
                                        8 => 10,
                                        _ => 11,
                                    },
                                )
                            }
                            // Replay a valid message to isolate the boundary and Guest decoder.
                            5 => (&frame, 8),
                            6 => {
                                buf = batch_message(&rows);
                                (&buf, 0)
                            }
                            7 => (&mp, 0),
                            10 => (&frame, 10),
                            _ => unreachable!(),
                        };
                        let sum = consume
                            .call(
                                &mut store,
                                (data, codec, count == 1 && mode != 6, width as u32),
                            )
                            .unwrap()
                            .0;
                        if matches!(mode, 3 | 4 | 8 | 9) {
                            writer.get_mut().clear();
                        }
                        sum
                    },
                    expected,
                );
            println!(
                "{name},{count},{},{},{mp_ns:.1},{full_ns:.1},{stream_ns:.1},{recycle_ns:.1},\
                 {owned_ns:.1},{preencoded_ns:.1},{mp_batch_ns:.1},{mp_preencoded_ns:.1},{view_ns:.1},{view_owned_ns:.1},{view_preencoded_ns:.1}",
                mp.len(),
                frame.len()
            );
            close
                .call(&mut store, (&writer.into_inner().unwrap(),))
                .unwrap();
            continue;
        }

        assert_eq!(full.len(), header.len() + frame.len() + 8);
        // Send the first batch after the schema before timing steady state.
        assert_eq!(
            consume
                .call(&mut store, (&frame, 8, false, width as u32))
                .unwrap()
                .0,
            rows.iter().map(|r| score(r, width)).sum::<i64>()
        );
        for take in [width, 2] {
            let expected = rows.iter().map(|row| score(row, take)).sum();
            let [m, o, v, co, cv, ao, av, so, sv, ready] = medians(
                |mode| {
                    let (buf, start) = if mode == 0 {
                        (message(&rows), 0)
                    } else if mode <= 2 {
                        flat(&rows)
                    } else if mode <= 4 {
                        columnar(&rows, &kinds)
                    } else if mode <= 6 {
                        (
                            arrow_write::standalone(&arrow_write::batch(&rows, &schema)),
                            0,
                        )
                    } else if mode <= 8 {
                        (
                            arrow_write::next(&mut writer, &arrow_write::batch(&rows, &schema)),
                            0,
                        )
                    } else {
                        (arrow_write::next(&mut writer, &batch), 0)
                    };
                    consume
                        .call(
                            &mut store,
                            (&buf[start..], mode as u32, count == 1, take as u32),
                        )
                        .unwrap()
                        .0
                },
                expected,
            );
            println!(
                "{name}-{take},{},{},{},{m:.1},{o:.1},{v:.1},{co:.1},{cv:.1},{},{},{},{ao:.1},{av:.1},{so:.1},{sv:.1},{ready:.1}",
                mp.len(),
                fb.len(),
                columns.len(),header.len(),full.len(),frame.len()
            );
            if width != 100 {
                break;
            }
        }
        let eos = writer.into_inner().unwrap();
        close.call(&mut store, (&eos,)).unwrap();
    }
}
