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

use query::Literal;
use sql_types::Oid;

#[test]
fn read_q9_enum_array_literal() {
    // Pin the Q9 payload independently of the current writer.
    let stored = serde_json::json!({
        "bytes": b"{16388,NULL}",
        "return_type": {
            "oid": 16387, "typmod": -1, "collation": 0,
            "enum_element": [16386, [[16388, "low", 1]]]
        },
        "form": "EnumArray"
    });
    let literal: Literal = serde_json::from_value(stored).unwrap();
    let ty = literal.return_type;
    assert_eq!(ty.array_element_oid(), Some(Oid(16386)));
    let ids = std::str::from_utf8(&literal.bytes).unwrap();
    assert_eq!(ty.enum_array_text(ids).as_deref(), Some("{low,NULL}"));
}
