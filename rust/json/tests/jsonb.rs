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

use json::postgres::{jsonb, quote};

#[test]
fn text_reservation_matches_canonical_jsonb_output() {
    let key = (1..=31).map(char::from).collect::<String>() + "\"\\中文🚀";
    let escaped = quote(&key);
    for input in [
        r#"null"#,
        r#"true"#,
        r#"false"#,
        r#"-0.1200e+4"#,
        r#""\uD83D\uDE80\n\"""#,
        r#"[{}, [], [null, false, true], 1.00, "x"]"#,
        r#"{"a":[{"":{}},2],"dup":1,"dup":{"b":false}}"#,
        &format!("{{{escaped}:[{escaped},{{{escaped}:0}}]}}"),
        &format!(r#"{{"large":"{}"}}"#, "x".repeat(65536)),
    ] {
        let bytes = jsonb::encode(input).unwrap();
        let node = jsonb::Node::root(&bytes).unwrap();
        assert_eq!(node.text_len().unwrap(), node.text().unwrap().len());
    }
}
