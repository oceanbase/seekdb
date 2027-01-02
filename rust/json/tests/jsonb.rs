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
            Query::Range(lo, hi) => entries
                .iter()
                .any(|key| matches!(key, Key::Token(value) if lo <= value && value <= hi)),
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
        let query = Class::Ops
            .path(&jsonpath::parse(path).unwrap(), false)
            .unwrap();
        for (doc, wanted) in documents.iter().zip(expected) {
            let entries = Class::Ops.entries(&jsonb::encode(doc).unwrap()).unwrap();
            assert_eq!(candidate(&query, &entries), wanted, "{doc} {path}");
        }
    }
}

#[test]
fn gin_witness_proves_a_whole_scalar_predicate_only() {
    use json::postgres::gin::{Class, Key, Query};
    use json::postgres::jsonpath;
    let witness = |path: &str, exists| {
        Class::Path
            .path_proof(&jsonpath::parse(path).unwrap(), exists)
            .map(|proof| proof.witness.to_vec())
    };
    let doc =
        jsonb::encode(r#"{"a":{"b":7.00},"a.b":8,"id":7,"arr":[{"id":7}],"z":false}"#).unwrap();
    for class in [Class::Ops, Class::Path] {
        let mut postings = Vec::new();
        class
            .visit(&doc, true, |k, w| postings.push((k, w.map(<[u8]>::to_vec))))
            .unwrap();
        let proven =
            |value: Option<Vec<u8>>| value.is_some() && postings.iter().any(|p| p.1 == value);
        assert!(proven(witness("strict $.a.b == 7", false)));
        assert!(proven(witness("7 == $.id", false)));
        assert!(proven(witness("$.z ? (@ == false)", true)));
        for path in ["strict $.a.b == 7", "7 == $.id", "$.z ? (@ == false)"] {
            let proof = class
                .path_proof(&jsonpath::parse(path).unwrap(), path.contains('?'))
                .unwrap();
            assert!(postings
                .iter()
                .any(|(key, bytes)| *key == proof.key && bytes.as_deref() == Some(&proof.witness)));
        }
        let query = jsonb::encode(r#"{"a":{"b":7},"id":7.0,"z":false}"#).unwrap();
        let proofs = class.containment_proofs(&query, 3).unwrap();
        assert_eq!(proofs.len(), 3);
        for proof in proofs {
            assert!(postings
                .iter()
                .any(|(key, bytes)| *key == proof.key && bytes.as_deref() == Some(&proof.witness)));
        }
        assert!(class.containment_proofs(&query, 2).is_none());
        assert!(!proven(witness("$.arr.id == 7", false)));
        assert!(!proven(witness(r#"$."a.b" == 7"#, false)));
        assert!(!proven(witness("$.z == null", false)));
        let mut keys: Vec<Key> = postings.into_iter().map(|p| p.0).collect();
        keys.sort_unstable();
        keys.dedup();
        assert!(keys == class.entries(&doc).unwrap());
    }
    let term = |path| match Class::Ops
        .path(&jsonpath::parse(path).unwrap(), false)
        .unwrap()
    {
        Query::Term(k) => k,
        _ => panic!("expected a single posting"),
    };
    assert!(term("$.id == 7") == term("$.f24582 == 7"));
    assert_ne!(witness("$.id == 7", false), witness("$.f24582 == 7", false));
    for path in [
        "$.a[*] == 7",
        "$.a == 7 && $.b == 8",
        "$.* == 7",
        "$.a.abs() == 7",
    ] {
        assert!(witness(path, false).is_none());
    }
    for path in ["$.a == 7", "$.a ? (@ == 7).b", "$.a ? (@ == 7 && @ == 8)"] {
        assert!(witness(path, true).is_none());
    }
    assert!(witness(&format!("$.{} == 7", "x".repeat(63)), false).is_none());
    assert!(witness(&format!("$.{} == 7", "x".repeat(62)), false).is_some());
    for doc in [
        r#"{"a":1,"b":{}}"#,
        r#"{"a":1,"b":[]}"#,
        r#"{"a":[{"b":2}]}"#,
        "{}",
        r#"{"a":[]}"#,
        r#"{"a":[7]}"#,
        "null",
    ] {
        for class in [Class::Path, Class::Ops] {
            assert!(class
                .containment_proofs(&jsonb::encode(doc).unwrap(), 8)
                .is_none());
        }
    }
}

#[test]
fn gin_nested_evidence_preserves_complete_field_boundaries_and_size_limits() {
    use json::postgres::gin::{contains_field, proves, RootFields};
    let mut fields = RootFields::default();
    fields.record(b"kind\0\"item\"");
    fields.record(b"active\0true");
    fields.record(b"child\0field\x007");
    let mut long = vec![b'a'; 60];
    long[1..4].copy_from_slice(b"\0b\0");
    fields.attach(&mut long);
    assert_eq!(long.len(), 60);
    let mut leaf = b"child\0n\x0012".to_vec();
    fields.attach(&mut leaf);
    assert!(proves(&leaf, b"child\0n\x0012"));
    assert!(proves(&leaf, b"kind\0\"item\""));
    assert!(proves(&leaf, b"active\0true"));
    assert!(!proves(&leaf, b"child\0n\x001"));
    assert!(!proves(&leaf, b"n\x0012"));
    assert!(!proves(&leaf, b"child\0field\x007"));
    assert_eq!(contains_field(&leaf, b"active\0true"), Some(true));
    assert_eq!(contains_field(&leaf, b"active\0false"), Some(false));
    assert_eq!(contains_field(&leaf, b"child\0n\x001"), Some(false));
    assert_eq!(contains_field(&leaf, b"child\0null"), None);
    assert_eq!(contains_field(&leaf, b"n\x0012"), None);
    assert_eq!(contains_field(&leaf, b"active\0nested\0true"), None);
    let mut other = b"sibling\0n\x0012".to_vec();
    fields.attach(&mut other);
    assert!(proves(&other, b"sibling\0n\x0012"));
    assert!(!proves(&other, b"active\0true"));
}

#[test]
fn numeric_expansion_preserves_scale_and_both_precision_limits() {
    let text = |input: &str| {
        let bytes = jsonb::encode(input)?;
        jsonb::Node::root(&bytes)?.text()
    };
    let input = "[-0,-0.000,0.000E1,0.000e-2,123.4500e1,1.23e-1,-0.004500e4,9007199254740993,1e4]";
    assert_eq!(
        text(input).unwrap(),
        "[0, 0.000, 0.00, 0.00000, 1234.500, 0.123, -45.00, 9007199254740993, 10000]"
    );
    for len in [20, 21] {
        let digits = "9".repeat(len);
        for integer in [digits.clone(), format!("-{digits}")] {
            assert_eq!(text(&integer).unwrap(), integer);
        }
    }
    for invalid in ["-", "01", "-00", "+0", "1.", "1e-"] {
        assert!(text(invalid).is_err(), "{invalid}");
    }
    let largest = "9".repeat(131_072);
    assert_eq!(text(&largest).unwrap(), largest);
    assert_eq!(
        text("1e-16383").unwrap(),
        format!("0.{}1", "0".repeat(16_382))
    );
    for raw in [
        largest + "0",
        "1e-16384".to_string(),
        "0.0e-16383".to_string(),
    ] {
        assert!(matches!(
            text(&raw),
            Err(json::postgres::Error::NumberRange)
        ));
    }
}

#[test]
fn member_lookup_distinguishes_equal_length_keys_and_missing_values() {
    for n in [0, 1, 2, 3, 4, 5, 31, 32, 33] {
        let keys = ["", "a", "b", "é", "zz", "名", "same1234", "same1235"];
        let entries: Vec<_> = (0..n)
            .map(|i| {
                let key = keys
                    .get(i)
                    .map_or_else(|| format!("field{i}"), |s| s.to_string());
                (key, i.to_string())
            })
            .collect();
        let raw = entries
            .iter()
            .rev()
            .map(|(k, v)| format!("{}:{v}", quote(k)))
            .collect::<Vec<_>>()
            .join(",");
        let data = jsonb::encode(&format!("{{{raw}}}")).unwrap();
        let node = jsonb::Node::root(&data).unwrap();
        for (key, expected) in &entries {
            let member = node.member(key.as_bytes()).unwrap().unwrap();
            assert_eq!(member.scalar().unwrap(), Some(expected.as_str()));
        }
        for missing in ["c", "ê", "zy", "same1236", "field99"] {
            assert!(node.member(missing.as_bytes()).unwrap().is_none());
        }
    }
}

#[test]
fn binary_order_resumes_after_equal_nested_children() {
    let compare = |a: &str, b: &str| {
        let a = jsonb::encode(a).unwrap();
        let b = jsonb::encode(b).unwrap();
        jsonb::Node::root(&a)
            .unwrap()
            .compare(jsonb::Node::root(&b).unwrap())
            .unwrap()
    };
    for size in [0, 31, 32, 4096, 8192] {
        let prefix = format!(r#"{{"k":["{}",1.00,true,null]}}"#, "x".repeat(size));
        let left = format!(r#"[{prefix},{{"k":[-11.30,"a"]}}]"#);
        let right = format!(r#"[{prefix},{{"k":[-11.3,"A"]}}]"#);
        assert_eq!(compare(&left, &right), 32);
        assert_eq!(compare(&right, &left), -32);
        assert_eq!(compare(&left, &left.replace("-11.30", "-11.3000")), 0);
    }
    assert_eq!(compare("[]", "null"), -1);
    assert_eq!(compare("[[]]", "[null]"), 1);
    assert_eq!(compare("[999]", "[0,0]"), -1);
    assert_eq!(compare(r#"{"z":0}"#, r#"{"aa":0}"#), 25);
    assert_eq!(compare("-0.00000000000000000001", "-0.00000000000000000002"), 1);
}

#[test]
fn equality_keys_match_jsonb_comparison_across_scales_and_container_boundaries() {
    let documents = [
        "null",
        "false",
        "true",
        "0",
        "-0.000",
        "1.0",
        "1.00",
        "1e0",
        "100",
        "100.00",
        r#""1""#,
        r#""1.00""#,
        r#""\u0031""#,
        "[]",
        "[null]",
        "{}",
        "[1,2]",
        "[12]",
        "[1.00,2]",
        r#"["a","bc"]"#,
        r#"["ab","c"]"#,
        r#"{"ab":"c"}"#,
        r#"{"a":"bc"}"#,
        r#"{"x":[10,{"y":-0.0300}],"k":1}"#,
        r#"{"k":1.00,"x":[10.0,{"y":-3e-2}]}"#,
    ]
    .map(|s| jsonb::encode(s).unwrap());
    let keys = documents.each_ref().map(|bytes| {
        let mut key = Vec::new();
        jsonb::Node::root(bytes)
            .unwrap()
            .append_equality_key(&mut key)
            .unwrap();
        key
    });
    for (i, a) in documents.iter().enumerate() {
        for (j, b) in documents.iter().enumerate() {
            let a = jsonb::Node::root(a).unwrap();
            let b = jsonb::Node::root(b).unwrap();
            assert_eq!(keys[i] == keys[j], a.compare(b).unwrap() == 0, "{i} vs {j}");
        }
    }
}

#[test]
fn sql_scalars_and_parsed_json_share_a_canonical_binary_image() {
    use jsonb::{Scalar, ScalarBuilder};
    for n in [0, 1, 2, 3, 4, 5, 31, 32, 33, 300] {
        let keys: Vec<_> = (0..n).map(|i| format!("雪\n{i}")).collect();
        let mut fields = Vec::new();
        let mut builder = ScalarBuilder::default();
        for (i, key) in keys.iter().rev().enumerate() {
            builder.push(Some(key), Scalar::Boolean(false)).unwrap();
            let value = i64::MIN + i as i64;
            builder.push(Some(key), Scalar::Integer(value)).unwrap();
            fields.push(format!("{}:{value}", quote(key)));
        }
        let expected = format!("{{{}}}", fields.join(","));
        assert_eq!(builder.finish(true).unwrap(), jsonb::encode(&expected).unwrap());
    }
    let mut array = ScalarBuilder::default();
    for value in [
        Scalar::Null,
        Scalar::Boolean(true),
        Scalar::Boolean(false),
        Scalar::Text("雪\n\t\"\\"),
        Scalar::Integer(i64::MAX),
    ] {
        array.push(None, value).unwrap();
    }
    let expected = r#"[null,true,false,"雪\n\t\"\\",9223372036854775807]"#;
    assert_eq!(array.finish(false).unwrap(), jsonb::encode(expected).unwrap());
    let mut invalid = ScalarBuilder::default();
    assert!(invalid.push(Some("\0"), Scalar::Null).is_err());
    assert!(invalid.push(None, Scalar::Text("\0")).is_err());
}

#[test]
fn scalar_containers_preserve_strings_and_lengths_across_directory_boundary() {
    use jsonb::{Scalar, ScalarBuilder};
    let special = (1..=31).map(char::from).collect::<String>() + "\"\\雪🚀";
    let plain = "αβ".repeat(128);
    for n in [0, 1, 4, 5, 31, 32, 33, 128] {
        let keys: Vec<_> = (0..n).map(|i| format!("雪\n{}", n - i)).collect();
        for object in [false, true] {
            let mut b = ScalarBuilder::default();
            let mut parts = Vec::new();
            for (i, key) in keys.iter().enumerate() {
                let key = object.then_some(key.as_str());
                let (value, text) = match i % 6 {
                    0 => (Scalar::Text(&plain), quote(&plain)),
                    1 => (Scalar::Text(&special), quote(&special)),
                    2 => (Scalar::Null, "null".to_string()),
                    3 => (Scalar::Boolean(false), "false".to_string()),
                    4 => (Scalar::Integer(i64::MIN), i64::MIN.to_string()),
                    _ => (Scalar::Text(""), quote("")),
                };
                b.push(key, value).unwrap();
                parts.push(match key {
                    Some(k) => format!("{}:{text}", quote(k)),
                    None => text,
                });
            }
            let body = parts.join(",");
            let json = if object { format!("{{{body}}}") } else { format!("[{body}]") };
            let data = b.finish(object).unwrap();
            assert_eq!(data, jsonb::encode(&json).unwrap());
            let node = jsonb::Node::root(&data).unwrap();
            assert_eq!(node.text_len().unwrap(), node.text().unwrap().len());
        }
    }
}

#[test]
fn selected_elements_preserve_order_duplicates_and_numeric_scale() {
    let values = [r#"{"é":["\n",true]}"#, "-0.00100", "null", "[]", "false"];
    let bytes = jsonb::encode(&format!("[{}]", values.join(","))).unwrap();
    let input = jsonb::Node::root(&bytes).unwrap();
    for n in [0, 1, 31, 32, 33, 512] {
        let indices: Vec<_> = [2, 1, 1, 0, 4, 3].into_iter().cycle().take(n).collect();
        let expected = indices.iter().map(|&i| values[i as usize]).collect::<Vec<_>>().join(",");
        let expected = jsonb::encode(&format!("[{expected}]")).unwrap();
        let limit = expected.len().max(jsonb::Node::root(&expected).unwrap().text_len().unwrap());
        assert_eq!(input.select_elements(&indices, limit).unwrap().unwrap(), expected);
        assert!(input.select_elements(&indices, limit - 1).unwrap().is_none());
    }
    assert!(input.select_elements(&[5], usize::MAX).is_err());
}

#[test]
fn scalar_predicates_match_binary_ordering_and_range_errors() {
    let big = "9".repeat(1000);
    let values = [
        "null",
        "false",
        "true",
        "0",
        "-0.0",
        "-0.001",
        "-0.0100",
        "0.00000",
        "1",
        "1.000",
        "10",
        "-10",
        "1e1",
        "100e-2",
        "2.11",
        "2.11000",
        "2.101",
        &big,
        r#""a""#,
        r#""\u0061""#,
        r#""\n""#,
        r#""雪""#,
        "[]",
        "{}",
    ];
    for a in values {
        let left = jsonb::encode(a).unwrap();
        for b in values {
            let right = jsonb::encode(b).unwrap();
            let expected = jsonb::Node::root(&left)
                .unwrap()
                .compare(jsonb::Node::root(&right).unwrap())
                .unwrap()
                .cmp(&0);
            assert_eq!(jsonb::compare(a, b).unwrap(), expected, "{a} vs {b}");
        }
    }
    for bad in [
        "-.",
        "00",
        "1.",
        "1e",
        "--1",
        &"9".repeat(131_073),
        &format!("0.{}", "1".repeat(16_384)),
    ] {
        assert_eq!(
            std::mem::discriminant(&jsonb::compare(bad, "1").unwrap_err()),
            std::mem::discriminant(&jsonb::encode(bad).unwrap_err())
        );
    }
}

#[test]
fn dense_selection_charges_exact_display_length_when_omitting_siblings() {
    let values: Vec<_> = (0..64)
        .map(|i| format!(r#"{{"i":{i}.00,"text":"{}","nested":[false,null]}}"#, "雪".repeat(i)))
        .collect();
    let bytes = jsonb::encode(&format!("[{}]", values.join(","))).unwrap();
    let array = jsonb::Node::root(&bytes).unwrap();
    for indices in [
        (0..64).collect::<Vec<u32>>(),
        (1..63).filter(|i| i % 9 != 0).collect(),
        (1..34).collect(),
        (0..64).rev().collect(),
        (0..33).chain([32, 33]).collect(),
    ] {
        let items: Vec<_> = indices.iter().map(|&i| values[i as usize].as_str()).collect();
        let expected = jsonb::encode(&format!("[{}]", items.join(","))).unwrap();
        let limit = jsonb::Node::root(&expected).unwrap().text_len().unwrap().max(expected.len());
        let selected = array.select_elements(&indices, limit).unwrap().unwrap();
        assert_eq!(selected, expected);
        assert!(array.select_elements(&indices, limit - 1).unwrap().is_none());
    }
}
