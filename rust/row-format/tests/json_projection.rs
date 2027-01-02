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

use catalog_types::column_history::{ColumnDefinition, ColumnKind};
use catalog_types::native_table::VersionedColumns;
use row_format::{key, RowCodec};
use sql_types::{IntegerWidth, Oid};
use std::sync::Arc;
use storage_row::RowView;
use values::{JsonFields, ScalarValue};

#[test]
fn projected_document_still_requires_a_valid_smallint_key() {
    let codec = RowCodec::new(VersionedColumns::initial(vec![
        ColumnDefinition::for_create(
            16,
            b"id".to_vec(),
            ColumnKind::Signed(IntegerWidth::I16),
            2,
            1,
            false,
        ),
        ColumnDefinition::for_create(
            17,
            b"doc".to_vec(),
            ColumnKind::CatalogScalar(Oid::JSONB),
            0,
            0,
            false,
        ),
    ]))
    .unwrap();
    let doc = ScalarValue::from_jsonb_text(r#"{"n":42}"#).unwrap();
    let row: Arc<[u8]> = codec
        .encode(&[ScalarValue::smallint(1), doc], None, 1)
        .unwrap()
        .into();
    let selected = Some([17u32].as_slice());
    let fields = codec
        .json_projection(
            selected,
            JsonFields {
                document: 1,
                path: None,
            },
        )
        .unwrap();
    let read =
        |key: &[u8]| codec.borrowed_json(key, RowView::Unprojected(&row).into(), selected, fields);
    for id in [-32768, 1, 32767] {
        let field = read(&key(id)).unwrap().unwrap();
        let node = json::postgres::jsonb::Node::root(field.document).unwrap();
        assert_eq!(
            node.member(b"n").unwrap().unwrap().scalar().unwrap(),
            Some("42")
        );
    }
    assert!(read(&key(32768)).is_err());
    assert!(read(&key(-32769)).is_err());
    assert!(read(&key(1)[..7]).is_err());
}
