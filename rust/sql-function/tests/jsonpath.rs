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

use sql_function::immutable_json_path;
use sql_types::Oid;

#[test]
fn datetime_comparisons_consider_the_passing_type() {
    for (ty, local, zoned, unspecified) in [
        (Oid::DATE, true, false, false),
        (Oid::TIMESTAMP, true, false, false),
        (Oid::TIME_WITH_TIME_ZONE, false, true, false),
        (Oid::TIMESTAMPTZ, false, true, false),
        (Oid::INT4, true, true, true),
    ] {
        let variable = |name: &str| (name == "v").then_some(ty);
        assert_eq!(
            immutable_json_path(br#"$.datetime("HH:MI") < $v"#, variable),
            local
        );
        assert_eq!(
            immutable_json_path(br#"$.datetime("HH:MI TZH") < $v"#, variable),
            zoned
        );
        assert_eq!(
            immutable_json_path(b"$.datetime() < $v", variable),
            unspecified
        );
    }
}

#[test]
fn range_bounds_and_nested_filters_inherit_the_current_item() {
    let variable = |name: &str| (name == "x").then_some(Oid::TIME);
    assert!(!immutable_json_path(b"$.datetime() ? (@ == $x)", variable));
    assert!(!immutable_json_path(
        b"$[1, 0 to $.a ? (@.datetime() == $x)]",
        variable
    ));
    assert!(immutable_json_path(
        br#"$[1, $.a ? (@.datetime("HH:MI") == $x)]"#,
        variable
    ));
    assert!(immutable_json_path(
        br#"$."date()"."timestamp_tz()""#,
        variable
    ));
    assert!(!immutable_json_path(b"$.timestamp_tz()", variable));
    assert!(!immutable_json_path(b"$[", variable));
}
