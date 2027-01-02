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

use json::postgres::jsonpath::{normalize, parse, program::Program, ParseError};

#[test]
fn comments_interrupt_only_unfinished_identifiers() {
    for (path, expected) in [
        ("$.foo/**/bar", r#"$."bar""#),
        ("$.foo /**/.bar", r#"$."foo"."bar""#),
        (r#"$."foo"/**/.bar"#, r#"$."foo"."bar""#),
        ("$v/**/", r#"$"v""#),
        ("1/**/", "1"),
    ] {
        assert_eq!(normalize(path).unwrap(), expected, "{path}");
    }
    assert!(matches!(normalize("$.foo/**/.bar"), Err(ParseError::Syntax(token)) if token == "."));
    assert!(matches!(normalize("bad  word"), Err(ParseError::Syntax(token)) if token == "  "));
}

#[test]
fn relocated_path_program_retains_filter_scope_and_range() {
    let sql = r#"strict $.items[0 to last].price ? (@ >= $min)"#;
    let mut page = vec![0xff; 37];
    page.extend(parse(sql).unwrap());
    let path = Program::read(&page[37..]).unwrap();
    assert_eq!(
        path.text().unwrap(),
        r#"strict $."items"[0 to last]."price"?(@ >= $"min")"#
    );
}

#[test]
fn malformed_path_programs_fail_before_rendering_a_partial_path() {
    let mut bytes = parse("$.items[*]?(@.price >= 100)").unwrap();
    assert!(Program::read(&bytes).is_ok());
    for end in 0..bytes.len() {
        assert!(Program::read(&bytes[..end]).is_err(), "prefix {end}");
    }
    bytes.push(0);
    assert!(Program::read(&bytes).is_err());
}
