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

use crate::{Column, Encoder, Layout, PhysicalType, Selection};

fn column(id: u32, physical_type: PhysicalType) -> Column {
    Column {
        id,
        physical_type,
        validate_utf8: false,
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
    for (id, tag, nullable) in [(1, 2, 0), (2, 1, 1), (3, 3, 1)] {
        bytes.extend_from_slice(&[id, 0, 0, 0, tag, nullable]);
        bytes.extend_from_slice(&[0; 12]);
    }
    let layout = Layout::decode(&bytes).unwrap();
    assert_eq!(
        layout.columns(),
        &[
            column(1, PhysicalType::I64),
            column(2, PhysicalType::Bytes),
            Column { validate_utf8: true, ..column(3, PhysicalType::Bytes) },
        ]
    );
    assert_eq!(layout.encode(), bytes);
    bytes[12] = 99;
    assert!(Layout::decode(&bytes).is_none());
    assert!(Layout::new(0, vec![column(1, PhysicalType::F64)]).is_none());
    let mut key = column(1, PhysicalType::I64);
    key.validate_utf8 = true;
    assert!(Layout::new(0, vec![key]).is_none());
}

#[test]
fn rows_validate_fixed_width_and_utf8_but_allow_arbitrary_binary() {
    let layout = Layout::new(
        0,
        vec![
            column(1, PhysicalType::I64),
            column(2, PhysicalType::I64),
            Column { validate_utf8: true, ..column(3, PhysicalType::Bytes) },
            column(4, PhysicalType::Bytes),
        ],
    )
    .unwrap();
    let read = |integer: &[u8], text: &[u8]| {
        let mut row = Encoder::with_capacity(64);
        row.push(2, Some(integer))?;
        row.push(3, Some(text))?;
        row.push(4, Some(&[0xff]))?;
        let image = row.finish_image(0)?;
        let mut values = Vec::new();
        layout.visit(&image, Selection::All, |_, bytes| {
            values.push(bytes?.to_vec());
            Some(())
        })?;
        Some(values)
    };
    let n = (-7_i64).to_le_bytes();
    let text = "中文".as_bytes();
    assert_eq!(
        read(&n, text),
        Some(vec![n.to_vec(), text.to_vec(), vec![0xff]])
    );
    assert!(read(&n[..4], text).is_none());
    assert!(read(&n, &[0xff]).is_none());
}
