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

//! CPU cost of constructing and recovering physical keys, excluding SQL,
//! MVCC and persistence. The same secondary benchmark can run against
//! the integer-only baseline by adapting the KeyPart constructor.
use catalog_types::column_history::{ColumnDefinition, ColumnKind};
use catalog_types::native_table::VersionedColumns;
use row_format::{row_key, IndexEncoding, IndexTarget, KeyFormat, KeyOrder, KeyPart, RowCodec};
use sql_types::{IntegerWidth, Oid};
use std::hint::black_box;
use std::time::Instant;
use values::ScalarValue;

const COUNT: usize = 50_000;

// Linux schedstat measures scheduled CPU nanoseconds, avoiding wall clock
// jumps when a busy CI host preempts this single-threaded benchmark.
fn runtime() -> Option<u64> {
    std::fs::read_to_string("/proc/thread-self/schedstat")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn median<T>(run: impl Fn() -> T) -> u64 {
    let mut samples = [0u64; 7];
    for _ in 0..1000 {
        black_box(run());
    }
    for sample in &mut samples {
        let start = Instant::now();
        let cpu = runtime();
        for _ in 0..COUNT {
            black_box(run());
        }
        let elapsed = cpu
            .and_then(|cpu| runtime()?.checked_sub(cpu))
            .filter(|&time| time != 0)
            .unwrap_or_else(|| start.elapsed().as_nanos() as u64);
        *sample = elapsed / COUNT as u64;
    }
    samples.sort_unstable();
    samples[3]
}

const INT: ColumnKind = ColumnKind::Signed(IntegerWidth::I64);

fn field(slot: i64, kind: ColumnKind, position: i64) -> ColumnDefinition {
    ColumnDefinition::for_create(
        16 + slot,
        format!("c{slot}").into_bytes(),
        kind,
        8,
        position,
        false,
    )
}

fn cases() -> impl Iterator<Item = (&'static str, ColumnKind, ScalarValue)> {
    [
        ("bigint", INT, ScalarValue::bigint(-100)),
        (
            "text",
            ColumnKind::CatalogScalar(Oid::TEXT),
            ScalarValue::binary(b"abcd123456".as_slice().into()),
        ),
        (
            "numeric",
            ColumnKind::CatalogScalar(Oid::NUMERIC),
            ScalarValue::decimal(values::Decimal::from_sql_text(b"12.50").unwrap()).unwrap(),
        ),
        (
            "char",
            ColumnKind::Char(charset::TextCollation::C),
            ScalarValue::binary(b"ab  ".as_slice().into()),
        ),
        ("float", ColumnKind::Float8, ScalarValue::double(1.5)),
        (
            "uuid",
            ColumnKind::CatalogScalar(Oid::UUID),
            ScalarValue::binary([7; 16].as_slice().into()),
        ),
    ]
    .into_iter()
}

fn secondary() {
    for (name, kind, value) in cases() {
        let codec = RowCodec::new(VersionedColumns::initial(vec![
            field(0, INT, 1),
            field(1, kind, 0),
        ]))
        .unwrap();
        let ty = &codec.layout().column(1).unwrap().sql_type;
        let parts = if name == "bigint" {
            vec![]
        } else {
            vec![KeyPart::Column(1, KeyFormat::new(ty, KeyOrder::default()))]
        };
        let mut index = IndexTarget {
            tablet: storage_row::TabletId(123),
            column: 17,
            encoding: if parts.is_empty() {
                IndexEncoding::Signed
            } else {
                IndexEncoding::Tuple
            },
            parts,
            unique: true,
            nulls_not_distinct: false,
            building: false,
            predicate: None,
        };
        let row = [ScalarValue::bigint(1), value];
        let primary = row_key(&codec, &row).unwrap();
        for (label, unique) in [("secondary", true), ("nonunique", false)] {
            index.unique = unique;
            let entry = index
                .entries(&codec, &primary, &row)
                .unwrap()
                .pop()
                .unwrap();
            let size = entry.key.len() + entry.value_or(&primary).len();
            let ns = median(|| {
                index
                    .entries(black_box(&codec), black_box(&primary), black_box(&row))
                    .unwrap()
            });
            assert_eq!(
                codec
                    .index_locator(&entry.key, entry.value_or(&primary))
                    .unwrap(),
                primary.as_slice()
            );
            println!("{label} {name} {ns}ns {size}B");
        }
    }
}

fn primary(name: &str, kinds: &[ColumnKind], row: &[ScalarValue]) {
    let columns = kinds
        .iter()
        .enumerate()
        .map(|(slot, &kind)| field(slot as i64, kind, slot as i64 + 1))
        .collect();
    let codec = RowCodec::new(VersionedColumns::initial(columns)).unwrap();
    let key = row_key(&codec, row).unwrap();
    let image = codec.encode(row, None, 1).unwrap();
    assert_eq!(codec.decode(&key, &image, None).unwrap().values(), row);
    let encode = median(|| row_key(black_box(&codec), black_box(row)).unwrap());
    let decode = median(|| {
        codec
            .decode(black_box(&key), black_box(&image), None)
            .unwrap()
    });
    println!(
        "primary {name} {encode}ns {decode}ns {}B {}B",
        key.len(),
        image.len()
    );
}

fn main() {
    println!(
        "timing {}",
        if runtime().is_some() {
            "schedstat"
        } else {
            "wall"
        }
    );
    secondary();
    for (name, kind, value) in cases() {
        primary(name, &[kind], &[value]);
    }
    primary(
        "tenant_text",
        &[INT, ColumnKind::CatalogScalar(Oid::TEXT)],
        &[
            ScalarValue::bigint(42),
            ScalarValue::binary(b"abcd123456".as_slice().into()),
        ],
    );
}
