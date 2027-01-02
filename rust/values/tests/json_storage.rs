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

use json::postgres::{jsonb, jsonpath};
use sql_types::Oid;
use std::sync::Arc;
use values::ScalarValue;

#[test]
fn retained_field_charges_its_owner_and_renders_only_the_document() {
    let bytes = jsonb::encode(r#"{"a":1.20,"b":[true,null]}"#).unwrap();
    let row: Arc<[u8]> = [b"key".as_slice(), &bytes, b"tail"].concat().into();
    let field = &row[3..3 + bytes.len()];
    let value = ScalarValue::from_json_field(Oid::JSONB, field, &row).unwrap();
    let standalone = ScalarValue::from_json_storage(Oid::JSONB, field.to_vec()).unwrap();
    let charge = value.retained_payload_bytes();
    assert_eq!(
        charge,
        standalone.retained_payload_bytes() + 7 + 2 * size_of::<usize>()
    );
    drop(row);
    assert_eq!(value, standalone);
    assert_eq!(
        value.as_bytes().unwrap().unwrap(),
        br#"{"a": 1.20, "b": [true, null]}"#
    );
    assert_eq!(value.retained_payload_bytes(), charge);
}

#[test]
fn narrow_field_and_missing_default_do_not_pin_unrelated_bytes() {
    let bytes = jsonpath::parse("$.a[1 to 3]").unwrap();
    let row: Arc<[u8]> = [vec![0; 65536], bytes.clone()].concat().into();
    let field = ScalarValue::from_json_field(Oid::JSONPATH, &row[65536..], &row).unwrap();
    let other = Arc::from(&b"row"[..]);
    let default = ScalarValue::from_json_field(Oid::JSONPATH, &bytes, &other).unwrap();
    assert_eq!(field, default);
    assert_eq!(
        field.retained_payload_bytes(),
        default.retained_payload_bytes()
    );
    assert_eq!(field.as_bytes().unwrap().unwrap(), br#"$."a"[1 to 3]"#);
}

#[test]
fn copied_cells_survive_refills_with_stable_memory_charges() {
    for len in 0..=64 {
        let key = "x".repeat(len);
        let text = format!(r#"{{"{key}":1.20}}"#);
        let path = format!(r#"$."{key}""#);
        for (oid, mut bytes) in [
            (Oid::JSONB, jsonb::encode(&text).unwrap()),
            (Oid::JSONPATH, jsonpath::parse(&path).unwrap()),
        ] {
            let reference = ScalarValue::from_json_storage(oid, bytes.clone()).unwrap();
            let value = ScalarValue::copy_json_storage(oid, &bytes).unwrap();
            bytes.fill(0);
            let charge = value.retained_payload_bytes();
            assert_eq!(value.packed_json(oid), reference.packed_json(oid));
            assert_eq!(value.as_bytes().unwrap(), reference.as_bytes().unwrap());
            assert_eq!(value.retained_payload_bytes(), charge);
            assert!(charge <= reference.retained_payload_bytes());
            if len == 0 {
                assert!(charge < reference.retained_payload_bytes());
            }
        }
    }
    for oid in [Oid::JSONB, Oid::JSONPATH] {
        assert!(ScalarValue::copy_json_storage(oid, &[]).is_err());
        assert!(ScalarValue::copy_json_storage(oid, &[255; 64]).is_err());
    }
}
