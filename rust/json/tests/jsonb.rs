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

#[test]
fn wide_container_reservations_include_escaped_keys_and_only_live_values() {
    for count in [31, 32, 33, 1024] {
        let children = (0..count)
            .map(|i| format!(r#"{{"i":{i},"v":[1.2300,false,true,null]}}"#))
            .collect::<Vec<_>>();
        let fields = children
            .iter()
            .enumerate()
            .map(|(i, child)| format!("{}:{child}", quote(&format!("key\n{i}\\雪"))))
            .collect::<Vec<_>>();
        let input = format!(
            r#"[{} ,{{"key\n0\\雪":0,{}}}]"#,
            children.join(","),
            fields.join(",")
        );
        let data = jsonb::encode(&input).unwrap();
        let root = jsonb::Node::root(&data).unwrap();
        let array = jsonb::encode(&format!("[{}]", children.join(","))).unwrap();
        for doc in [
            jsonb::Node::root(&array).unwrap(),
            root.child(count).unwrap(),
        ] {
            assert_eq!(doc.count(), count);
            let text = doc.text().unwrap();
            assert_eq!(doc.text_len().unwrap(), text.len());
            assert_eq!(doc.to_bytes(), jsonb::encode(&text).unwrap());
            let child = doc.child(count - 1).unwrap();
            assert_eq!(
                child.text().unwrap(),
                format!(
                    r#"{{"i": {}, "v": [1.2300, false, true, null]}}"#,
                    count - 1
                )
            );
        }
        assert_eq!(root.text_len().unwrap(), root.text().unwrap().len());
    }
}

#[test]
fn reject_truncated_wide_arrays_and_impossible_text_sizes() {
    let mut image = jsonb::encode(&format!("[{}]", ["null"; 32].join(","))).unwrap();
    for end in 0..image.len() {
        assert!(jsonb::Node::root(&image[..end]).is_err());
    }
    // The last 32 bytes are the null tags, preceded by the length word.
    let offset = image.len() - 32 - 4;
    for len in [0, u32::MAX] {
        image[offset..offset + 4].copy_from_slice(&len.to_le_bytes());
        assert!(jsonb::Node::root(&image).is_err());
    }
}

#[test]
fn member_search_uses_utf8_byte_length_then_bytes() {
    let keys = ["", "z", "aa", "é", "aaa", "雪", "雪a", "雪b", "🚀"];
    let fields = keys
        .iter()
        .rev()
        .map(|key| format!("{}:{}", quote(key), quote(key)))
        .collect::<Vec<_>>();
    let data = jsonb::encode(&format!("{{{}}}", fields.join(","))).unwrap();
    let doc = jsonb::Node::root(&data).unwrap();
    for (index, key) in keys.into_iter().enumerate() {
        assert_eq!(doc.key(index).unwrap(), key);
        assert_eq!(
            doc.at(key)
                .unwrap()
                .unwrap()
                .extract_text()
                .unwrap()
                .as_deref(),
            Some(key)
        );
    }
    assert!(doc.at("雪c").unwrap().is_none());
}

#[test]
fn gin_numeric_candidates_respect_explicit_members_and_wildcards() {
    use json::postgres::gin::{Class, Key, Query};
    use json::postgres::jsonpath;

    fn candidate(query: &Query, entries: &[Key]) -> bool {
        match query {
            Query::Term(term) => entries.contains(term),
            Query::Range(lo, hi) => entries.iter().any(|key| {
                matches!(key, Key::Token(value) if lo <= value && value <= hi)
            }),
            Query::All(items) => items.iter().all(|item| candidate(item, entries)),
            Query::Any(items) => items.iter().any(|item| candidate(item, entries)),
        }
    }

    let documents = [
        r#"{"id":7.00,"status":0}"#,
        r#"{"id":0,"status":7}"#,
        r#"{"id":[7],"status":1}"#,
        r#"{"id":0,"status":70}"#,
    ];
    for (path, expected) in [
        ("$.id == 7", [true, false, true, false]),
        ("$.* == 7", [true, true, true, false]),
        ("$.** == 7", [true, true, true, false]),
    ] {
        let query = Class::Ops.path(&jsonpath::parse(path).unwrap(), false).unwrap();
        for (doc, wanted) in documents.iter().zip(expected) {
            let entries = Class::Ops.entries(&jsonb::encode(doc).unwrap()).unwrap();
            assert_eq!(candidate(&query, &entries), wanted, "{doc} {path}");
        }
    }
}
