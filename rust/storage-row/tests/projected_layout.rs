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

use storage_row::{Column, Encoder, Layout, RowInput, StorageType};

#[test]
fn sparse_reads_resolve_schema_history_in_physical_order() {
    let column = |id| Column {
        id,
        storage_type: StorageType::Bytes,
        nullable: false,
        added: 0,
        dropped: None,
        missing: None,
    };
    let layout = Layout::new(
        2,
        vec![
            column(1),
            column(3),
            Column {
                dropped: Some(1),
                ..column(5)
            },
            column(100),
            Column {
                added: 2,
                missing: Some(b"default".to_vec()),
                ..column(101)
            },
        ],
    )
    .unwrap();
    // The old row has a now-dropped column and predates the new default.
    // The first live payload (3) was excluded by the projection.
    let fields = [(5, Some(&b"old"[..])), (100, Some(&b"doc"[..]))];
    let mut image = Encoder::with_capacity(64);
    for (id, bytes) in fields {
        image.push(id, bytes).unwrap();
    }
    image
        .push(Layout::WRITER_XID, Some(&42u32.to_le_bytes()))
        .unwrap();
    let image = image.finish_image(0).unwrap();
    for ids in [
        [5, 77, 100, 100, 101, Layout::WRITER_XID],
        [101, 100, 77, Layout::WRITER_XID, 5, 100],
    ] {
        for row in [
            RowInput::Columns {
                generation: 0,
                writer: Some(42),
                fields: &fields,
            },
            storage_row::RowView::Borrowed(&image).into(),
        ] {
            let mut values = Vec::new();
            let writer = layout.visit_with_writer(row, Some(&ids), |id, bytes| {
                values.push((id, bytes?));
                Some(())
            });
            assert_eq!(writer, Some(Some(42)));
            assert_eq!(values, [(100, &b"doc"[..]), (101, &b"default"[..])]);
        }
    }
    // Truncation, unexpected IDs and trailing fields must still fail.
    for (ids, invalid) in [
        (&[5, 100][..], &fields[..1]),
        (&[100][..], &fields[..1]),
        (&[5][..], &fields[..]),
    ] {
        let row = RowInput::Columns {
            generation: 0,
            writer: None,
            fields: invalid,
        };
        assert_eq!(
            layout.visit_with_writer(row, Some(ids), |_, _| Some(())),
            None
        );
    }
}
