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

use crate::{Column, Encoder, Layout, StorageType, Selection};

fn column(id: u32, storage_type: StorageType) -> Column {
    Column {
        id,
        storage_type,
        nullable: id != 1,
        added: 0,
        dropped: None,
        missing: None,
    }
}

#[test]
fn stored_layouts_keep_their_format_tags_and_reject_unknown_codecs() {
    // Generation zero, three columns, no defaults or dropped columns.
    let mut bytes = vec![0, 0, 0, 0, 3, 0, 0, 0];
    for (id, tag, nullable) in [(1, 2, 0), (2, 1, 1), (3, 5, 1)] {
        bytes.extend_from_slice(&[id, 0, 0, 0, tag, nullable]);
        bytes.extend_from_slice(&[0; 12]);
    }
    let layout = Layout::decode(&bytes).unwrap();
    assert_eq!(
        layout.columns(),
        &[
            column(1, StorageType::I64),
            column(2, StorageType::Bytes),
            column(3, StorageType::F64),
        ]
    );
    assert_eq!(layout.encode(), bytes);
    bytes[12] = 99;
    assert!(Layout::decode(&bytes).is_none());
}

#[test]
fn rows_validate_fixed_width_and_preserve_arbitrary_bytes() {
    let layout = Layout::new(
        0,
        vec![
            column(1, StorageType::I64),
            column(2, StorageType::I64),
            column(3, StorageType::Bytes),
        ],
    )
    .unwrap();
    let read = |integer: &[u8], payload: &[u8]| {
        let mut row = Encoder::with_capacity(64);
        row.push(2, Some(integer))?;
        row.push(3, Some(payload))?;
        let image = row.finish_image(0)?;
        let mut values = Vec::new();
        layout.visit(&image, Selection::All, |_, bytes| {
            values.push(bytes?.to_vec());
            Some(())
        })?;
        Some(values)
    };
    let n = (-7_i64).to_le_bytes();
    let payload = [0xff, 0, 0xc3];
    assert_eq!(
        read(&n, &payload),
        Some(vec![n.to_vec(), payload.to_vec()])
    );
    assert!(read(&n[..4], &payload).is_none());
}

#[test]
fn missing_byte_values_preserve_arbitrary_bytes() {
    let key = column(1, StorageType::I64);
    let payload = [0xff, 0];
    let value = Column {
        added: 1,
        missing: Some(payload.to_vec()),
        ..column(2, StorageType::Bytes)
    };
    let layout = Layout::new(1, vec![key, value]).unwrap();
    let recovered = Layout::decode(&layout.encode()).unwrap();
    let image = Encoder::with_capacity(32).finish_image(0).unwrap();
    let mut values = Vec::new();
    recovered
        .visit(&image, Selection::All, |id, bytes| {
            values.push((id, bytes?.to_vec()));
            Some(())
        })
        .unwrap();
    assert_eq!(values, vec![(2, payload.to_vec())]);
}

#[test]
fn float_columns_preserve_fractional_f64_payloads() {
    let layout = Layout::new(
        0,
        vec![column(1, StorageType::I64), column(2, StorageType::F64)],
    )
    .unwrap();
    let recovered = Layout::decode(&layout.encode()).unwrap();
    let read = |input: &[u8]| {
        let mut row = Encoder::with_capacity(32);
        row.push(2, Some(input))?;
        let mut value = None;
        recovered.visit(&row.finish_image(0)?, Selection::All, |_, bytes| {
            value = Some(f64::from_le_bytes(bytes?.try_into().ok()?));
            Some(())
        })?;
        value
    };
    assert_eq!(read(&1.5_f64.to_le_bytes()), Some(1.5));
    assert_eq!(read(&1.5_f32.to_le_bytes()), None);
}
