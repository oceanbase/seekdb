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

#[test]
fn resident_projection_tracks_variable_fields_and_generation_across_groups() {
    use std::sync::Arc;
    use storage_row::{ImageWriter, RowView};

    for width in [13, 14, 15, 16, 17, 29, 30, 31, 32, 33, 65, 257] {
        let column = |id| Column {
            id,
            storage_type: StorageType::Bytes,
            nullable: id != 1,
            added: 0,
            dropped: None,
            missing: None,
        };
        let mut columns = vec![column(1)];
        let mut encoded = Encoder::with_capacity(64);
        let mut cells = Vec::new();
        for i in 1..=width {
            let id = 2 * i + 1;
            columns.push(Column {
                dropped: (i == 4).then_some(2),
                ..column(id)
            });
            let value = match i % 11 {
                0 => None,
                1 => Some(Vec::new()),
                _ => Some(vec![i as u8; (i % 19) as usize + 1]),
            };
            cells.push((id, value));
        }
        columns.push(Column {
            added: 2,
            missing: Some(b"old".to_vec()),
            ..column(1001)
        });
        let layout = Layout::new(2, columns).unwrap();
        for (id, value) in &cells {
            encoded.push(*id, value.as_deref()).unwrap();
        }
        encoded
            .push(Layout::WRITER_XID, Some(&123u32.to_le_bytes()))
            .unwrap();
        let original: Arc<[u8]> = encoded.finish_image(1).unwrap().into();
        let mut delta = Encoder::with_capacity(128);
        for i in [0, width as usize / 2, width as usize - 1] {
            cells[i].1 = Some(vec![b'z'; 213 + i]);
            delta.push(cells[i].0, cells[i].1.as_deref()).unwrap();
        }
        let delta = delta.finish();
        let merged: Arc<[u8]> = storage_row::merge(&original, &delta).unwrap().into();
        assert_eq!(&*merged, storage_row::overlay(&original, &delta).unwrap());
        let mut rebuilt = vec![0; merged.len()];
        let mut writer = ImageWriter::new(&mut rebuilt).unwrap();
        for (id, value) in &cells {
            writer.push(*id, value.as_deref()).unwrap();
        }
        writer
            .push(Layout::WRITER_XID, Some(&123u32.to_le_bytes()))
            .unwrap();
        writer.finish_image(1).unwrap();
        assert_eq!(rebuilt, &*merged);
        let mut ids = vec![1001, Layout::WRITER_XID, Layout::GENERATION];
        for (id, value) in cells.iter().filter(|(id, _)| *id != 9) {
            let mut actual = Vec::new();
            let xid = layout.visit_with_writer(
                RowView::Unprojected(&merged).into(),
                Some(&[*id, 1001, Layout::WRITER_XID]),
                |key, data| {
                    actual.push((key, data));
                    Some(())
                },
            );
            assert_eq!(xid, Some(Some(123)));
            assert_eq!(actual, [(*id, value.as_deref()), (1001, Some(&b"old"[..]))]);
            if id % 3 != 0 {
                ids.push(*id);
            }
        }
        ids.sort_unstable();
        let projected =
            storage_row::project(&merged, std::iter::empty(), &ids, merged.len()).unwrap();
        let read = |view| {
            let mut actual = Vec::new();
            let xid = layout.visit_with_writer(view, Some(&ids), |id, v| {
                actual.push((id, v.map(<[u8]>::to_vec)));
                Some(())
            });
            assert_eq!(xid, Some(Some(123)));
            actual
        };
        assert_eq!(
            read(RowView::Unprojected(&merged).into()),
            read(RowView::Borrowed(&projected).into())
        );
    }
}

#[test]
fn corrupt_directory_never_supplies_a_projected_value() {
    use std::sync::Arc;
    use storage_row::{Fields, RowView};
    let columns = (1..=66)
        .map(|id| Column {
            id,
            storage_type: StorageType::Bytes,
            nullable: false,
            added: 0,
            dropped: None,
            missing: None,
        })
        .collect();
    let layout = Layout::new(0, columns).unwrap();
    let mut image = Encoder::with_capacity(1024);
    for id in 2u32..=66 {
        image.push(id, Some(&id.to_be_bytes())).unwrap();
    }
    let image = image.finish_image(0).unwrap();
    let plain = storage_row::IMAGE_HEADER_BYTES + 65 * 12;
    assert!(image.len() > plain);
    for byte in plain..image.len() {
        let mut bad = image.clone();
        bad[byte] ^= 1;
        let bad: Arc<[u8]> = bad.into();
        let mut out = Vec::new();
        assert!(layout
            .visit_with_writer(RowView::Unprojected(&bad).into(), Some(&[66]), |_, v| {
                out.push(v);
                Some(())
            })
            .is_none());
        assert!(out.is_empty());
        assert!(!storage_row::valid_delta(&bad));
    }
    for end in 0..image.len() {
        assert!(!storage_row::valid_delta(&image[..end]));
    }
    assert!(Fields::new(&image).is_some());
    assert_eq!(
        storage_row::image_size(storage_row::MAX_ROW_BYTES, 66),
        storage_row::MAX_ROW_BYTES
    );
}

#[test]
fn sparse_projection_fills_gaps_from_older_images_without_overwriting_nulls() {
    use storage_row::{Fields, ProjectedRow};
    let mut older = Encoder::with_capacity(4096);
    let mut newer = Encoder::with_capacity(4096);
    for id in 1u32..=320 {
        older.push(id, Some(b"old")).unwrap();
        if id % 2 == 0 {
            newer.push(id, (id != 258).then_some(b"new")).unwrap();
        }
    }
    let older = older.finish_image(0).unwrap();
    let newer = newer.finish_image(1).unwrap();
    let mut row = ProjectedRow::new(&[1, 2, 3, 129, 130, 257, 258, 319, 320, Layout::GENERATION]);
    row.fill_row(&newer).unwrap();
    assert!(!row.is_complete());
    row.fill_row(&older).unwrap();
    assert!(row.is_complete());
    let result = row.encode().unwrap();
    let mut fields = Fields::new(&result).unwrap();
    for (id, expected) in [
        (1, Some(&b"old"[..])),
        (2, Some(b"new")),
        (3, Some(b"old")),
        (129, Some(b"old")),
        (130, Some(b"new")),
        (257, Some(b"old")),
        (258, None),
        (319, Some(b"old")),
        (320, Some(b"new")),
        (Layout::GENERATION, Some(&1u32.to_le_bytes())),
    ] {
        assert_eq!(fields.next_value(), Some(Some((id, expected))));
    }
    assert_eq!(fields.next_value(), Some(None));
}

#[test]
fn wide_images_can_cross_the_directory_size_limit_in_both_directions() {
    use storage_row::{Fields, IMAGE_HEADER_BYTES, MAX_ROW_BYTES, field_size};

    // Leave exactly enough room for the header, 16 columns and generation.
    let padding = vec![0x5a; MAX_ROW_BYTES - IMAGE_HEADER_BYTES - 16 * field_size(None)];
    let mut image = Encoder::with_capacity(MAX_ROW_BYTES);
    image.push(1, Some(&padding)).unwrap();
    for id in 2..=16 {
        image.push(id, None).unwrap();
    }
    let full = image.finish_image(42).unwrap();
    assert_eq!(full.len(), MAX_ROW_BYTES);
    let replace = |value: &[u8]| {
        let mut delta = Encoder::with_capacity(field_size(Some(value)) + 8);
        delta.push(1, Some(value)).unwrap();
        delta.finish()
    };
    let smaller = storage_row::merge(&full, &replace(b"short")).unwrap();
    let projected = storage_row::project(
        &smaller,
        std::iter::empty(),
        &[1, 16, Layout::GENERATION],
        smaller.len(),
    )
    .unwrap();
    let mut fields = Fields::new(&projected).unwrap();
    assert_eq!(fields.next_value(), Some(Some((1, Some(&b"short"[..])))));
    assert_eq!(fields.next_value(), Some(Some((16, None))));
    assert_eq!(
        fields.next_value(),
        Some(Some((Layout::GENERATION, Some(&42u32.to_le_bytes()[..]))))
    );
    assert_eq!(fields.next_value(), Some(None));
    let restored = storage_row::merge(&smaller, &replace(&padding)).unwrap();
    assert_eq!(restored.len(), MAX_ROW_BYTES);
    assert!(restored == full);
}

#[test]
fn narrow_resident_projection_validates_unselected_columns_and_trailer() {
    use std::sync::Arc;
    use storage_row::RowView;

    let column = |id, storage_type| Column {
        id,
        storage_type,
        nullable: false,
        added: 0,
        dropped: None,
        missing: None,
    };
    let layout = Layout::new(0, vec![
        column(1, StorageType::I64),
        column(3, StorageType::Bytes),
        column(5, StorageType::I64),
    ]).unwrap();
    let read = |id, unused: Option<&[u8]>, generation| {
        let mut image = Encoder::with_capacity(80);
        image.push(3, Some(b"doc")).unwrap();
        image.push(id, unused).unwrap();
        image.push(Layout::WRITER_XID, Some(&77u32.to_le_bytes())).unwrap();
        let image: Arc<[u8]> = image.finish_image(generation).unwrap().into();
        let mut fields = Vec::new();
        let writer = layout.visit_with_writer(
            RowView::Unprojected(&image).into(),
            Some(&[Layout::WRITER_XID, 3, 3]),
            |id, bytes| {
                fields.push((id, bytes?.to_vec()));
                Some(())
            },
        )?;
        Some((writer, fields))
    };
    let integer = 42i64.to_le_bytes();
    assert_eq!(read(5, Some(&integer), 0), Some((Some(77), vec![(3, b"doc".to_vec())])));
    assert_eq!(read(5, None, 0), None);
    assert_eq!(read(5, Some(&integer[..4]), 0), None);
    assert_eq!(read(6, Some(&integer), 0), None);
    assert_eq!(read(5, Some(&integer), 1), None);
}
