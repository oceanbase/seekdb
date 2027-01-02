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

use sql_function::{
    with_standalone_context, ExecutionControl, ExecutionInterruption, FunctionContext,
    FunctionError, JsonPathRows,
};
use std::cell::Cell;
use values::ScalarValue;

struct Limited(Cell<bool>);

impl ExecutionControl for Limited {
    fn memory_budget_bytes(&self) -> usize {
        4096
    }

    fn check(&self) -> Result<(), FunctionError> {
        if self.0.get() {
            return Err(FunctionError::Interrupted(ExecutionInterruption::Cancelled));
        }
        Ok(())
    }
}

fn query_arguments(path: &str) -> [ScalarValue; 4] {
    let document = format!(
        r#"{{"items":[{}]}}"#,
        "0,1,2,".repeat(4096).trim_end_matches(',')
    );
    arguments(&document, path)
}

fn arguments(document: &str, path: &str) -> [ScalarValue; 4] {
    [
        ScalarValue::from_json_storage(
            Oid::JSONB,
            json::postgres::jsonb::encode(document).unwrap(),
        )
        .unwrap(),
        ScalarValue::from_json_storage(
            Oid::JSONPATH,
            json::postgres::jsonpath::parse(path).unwrap(),
        )
        .unwrap(),
        ScalarValue::from_json_storage(
            Oid::JSONB,
            json::postgres::jsonb::encode(r#"{"min":0}"#).unwrap(),
        )
        .unwrap(),
        ScalarValue::boolean(true),
    ]
}

#[test]
fn filtered_path_resumes_with_a_budget_smaller_than_the_result_set() {
    with_standalone_context(|ctx| {
        let limit = Limited(Cell::new(false));
        let ctx = FunctionContext {
            control: &limit,
            ..ctx
        };
        let mut rows = JsonPathRows::open(
            &query_arguments("$.items[*]?(@ > $min)"),
            false,
            ctx,
            &mut |_| false,
        )
        .unwrap();
        for _ in 0..4096 {
            for expected in [b"1", b"2"] {
                let row = rows.next_value(ctx).unwrap().unwrap();
                assert_eq!(row.as_bytes().unwrap().unwrap(), expected);
            }
        }
        assert!(rows.next_value(ctx).unwrap().is_none());
    });
}

#[test]
fn silent_path_propagates_cancellation_between_pulls() {
    with_standalone_context(|ctx| {
        let limit = Limited(Cell::new(false));
        let ctx = FunctionContext {
            control: &limit,
            ..ctx
        };
        for (path, tz) in [
            ("$.items[*]?(@ > $min)", true),
            ("$.items[1 to last]", false),
        ] {
            limit.0.set(false);
            let mut rows =
                JsonPathRows::open(&query_arguments(path), tz, ctx, &mut |_| false).unwrap();
            let first = rows.next_value(ctx).unwrap().unwrap();
            assert_eq!(first.as_bytes().unwrap().unwrap(), b"1");
            limit.0.set(true);
            assert!(matches!(
                rows.next_value(ctx),
                Err(FunctionError::Interrupted(ExecutionInterruption::Cancelled))
            ));
        }
    });
}

#[test]
fn nested_row_contexts_outlive_the_parent_scan_under_a_small_budget() {
    use sql_function::{JsonDocuments, JsonVariables};
    with_standalone_context(|ctx| {
        let limit = Limited(Cell::new(false));
        let ctx = FunctionContext {
            control: &limit,
            ..ctx
        };
        let vars = JsonVariables::default();
        let path = |s| {
            ScalarValue::from_json_storage(
                Oid::JSONPATH,
                json::postgres::jsonpath::parse(s).unwrap(),
            )
            .unwrap()
        };
        let document = format!(
            r#"{{"child":[{{"id":99}}],"rows":[{{"pad":"{}","child":[{{"id":17}}]}}]}}"#,
            "x".repeat(32768)
        );
        for expr in ["strict $.rows[0]", "$.rows[*]"] {
            let parent = {
                let doc = ScalarValue::from_json_storage(
                    Oid::JSONB,
                    json::postgres::jsonb::encode(&document).unwrap(),
                )
                .unwrap();
                let mut rows =
                    JsonDocuments::open(vars.input(&doc, &path(expr)), true, ctx).unwrap();
                rows.batch(ctx)
                    .unwrap()
                    .next_document(&vars, ctx)
                    .unwrap()
                    .unwrap()
                    .retain()
                    .unwrap()
            };
            let mut children = JsonDocuments::open(
                parent
                    .view()
                    .unwrap()
                    .input(&vars, &path("$.child[*]?(@.id == 17)"))
                    .unwrap(),
                true,
                ctx,
            )
            .unwrap();
            drop(parent);
            let mut children = children.batch(ctx).unwrap();
            assert!(children.next_document(&vars, ctx).unwrap().is_some());
            assert!(children.next_document(&vars, ctx).unwrap().is_none());
        }
    });
}

#[test]
fn ranges_resume_in_source_order_including_overlaps_and_duplicates() {
    with_standalone_context(|ctx| {
        let limit = Limited(Cell::new(false));
        let ctx = FunctionContext {
            control: &limit,
            ..ctx
        };
        let args = query_arguments("$.items[last, 1 to 0, 0 to last, 0, 0 to 1]");
        let mut rows = JsonPathRows::open(&args, false, ctx, &mut |_| false).unwrap();
        for expected in [2]
            .into_iter()
            .chain((0..3).cycle().take(12288))
            .chain([0, 0, 1])
        {
            let row = rows.next_value(ctx).unwrap().unwrap();
            assert_eq!(row.as_bytes().unwrap().unwrap(), &[b'0' + expected]);
        }
        assert!(rows.next_value(ctx).unwrap().is_none());
    });
}

#[test]
fn scalar_filter_resumes_at_mixed_types_and_range_boundaries() {
    with_standalone_context(|ctx| {
        let args = arguments(
            r#"[3,1,2.00,2.000000000000000001,[4,1],null,"9",{},5]"#,
            "$[0 to last, 1 to 4, 0]?(@ > 2.0)",
        );
        let mut rows = JsonPathRows::open(&args, false, ctx, &mut |_| false).unwrap();
        for expected in [
            "3",
            "2.000000000000000001",
            "4",
            "5",
            "2.000000000000000001",
            "4",
            "3",
        ] {
            let row = rows.next_value(ctx).unwrap().unwrap();
            assert_eq!(row.as_bytes().unwrap().unwrap(), expected.as_bytes());
        }
        assert!(rows.next_value(ctx).unwrap().is_none());
    });
}

#[test]
fn cancellation_during_a_long_run_of_rejected_siblings_is_not_silent() {
    struct Countdown(Cell<usize>);

    impl ExecutionControl for Countdown {
        fn memory_budget_bytes(&self) -> usize {
            4096
        }

        fn check(&self) -> Result<(), FunctionError> {
            let left = self.0.get();
            if left == 0 {
                return Err(FunctionError::Interrupted(ExecutionInterruption::Cancelled));
            }
            self.0.set(left - 1);
            Ok(())
        }
    }

    with_standalone_context(|ctx| {
        let control = Countdown(Cell::new(32));
        let ctx = FunctionContext {
            control: &control,
            ..ctx
        };
        let args = arguments(&format!("[1,{}2]", "0,".repeat(4096)), "$[*]?(@ > 0)");
        let mut rows = JsonPathRows::open(&args, false, ctx, &mut |_| false).unwrap();
        let first = rows.next_value(ctx).unwrap().unwrap();
        assert_eq!(first.as_bytes().unwrap().unwrap(), b"1");
        control.0.set(3);
        assert!(matches!(
            rows.next_value(ctx),
            Err(FunctionError::Interrupted(ExecutionInterruption::Cancelled))
        ));
    });
}

#[test]
fn root_scalar_conversion_preserves_integer_errors_and_budget() {
    use sql_function::{sql_json, JsonResult, JsonVariables};
    use sql_types::postgres::sql_json::{Behavior, Operation, Options};

    with_standalone_context(|ctx| {
        let limit = Limited(Cell::new(false));
        let ctx = FunctionContext {
            control: &limit,
            ..ctx
        };
        let vars = JsonVariables::default();
        let mut opt = Options::new(Operation::Value);
        opt.error = Behavior::Default;
        let convert = |raw: &str| {
            let [doc, path, ..] = arguments(raw, "$");
            sql_json(
                opt,
                None,
                vars.input(&doc, &path),
                &Oid::INT2.sql_type(),
                ctx,
            )
        };
        let Ok(JsonResult::Value(value)) = convert("-32768") else {
            panic!("smallint minimum should be accepted");
        };
        assert_eq!(value.as_i64().unwrap(), Some(-32768));
        for raw in ["32768", "1.5", r#""bad""#] {
            assert!(matches!(convert(raw), Ok(JsonResult::OnError)));
        }
        // The path and string alone fit. The returned datum must also
        // fit before a conversion failure can select DEFAULT ON ERROR.
        let available =
            limit.memory_budget_bytes() - json::postgres::jsonpath::parse("$").unwrap().len();
        let string = |bytes| format!(r#""{}""#, "x".repeat(bytes - 2));
        let fits = string(available - size_of::<ScalarValue>());
        assert!(matches!(convert(&fits), Ok(JsonResult::OnError)));
        let large = string(available);
        assert!(matches!(
            convert(&large),
            Err(FunctionError::Function(d)) if d.state == sql_error::SqlState::OUT_OF_MEMORY
        ));
    });
}

#[test]
fn an_empty_filtered_range_does_not_finish_the_parent_scan() {
    with_standalone_context(|ctx| {
        let args = arguments(
            r#"[[0,1,2,3,4],[0,0,0,0,0],[5,6,7,8,9]]"#,
            "$[*][0 to 1, 2 to last, 0]?(@ >= 3)",
        );
        for inputs in [&args[..2], &args[..]] {
            let mut rows = JsonPathRows::open(inputs, false, ctx, &mut |_| false).unwrap();
            for expected in ["3", "4", "5", "6", "7", "8", "9", "5"] {
                let row = rows.next_value(ctx).unwrap().unwrap();
                assert_eq!(row.as_bytes().unwrap().unwrap(), expected.as_bytes());
            }
            assert!(rows.next_value(ctx).unwrap().is_none());
        }
    });
}

#[test]
fn nested_member_projection_preserves_ownership_budget_and_cancellation() {
    use sql_function::{sql_json, JsonDocuments, JsonResult, JsonVariables};
    use sql_types::postgres::sql_json::{Behavior, Operation, Options};

    with_standalone_context(|ctx| {
        let limit = Limited(Cell::new(false));
        let ctx = FunctionContext {
            control: &limit,
            ..ctx
        };
        let vars = JsonVariables::default();
        let mut opt = Options::new(Operation::Value);
        opt.error = Behavior::Default;
        let [_, path, ..] = arguments("null", "strict $.a.v");
        let bytes = limit.memory_budget_bytes() - path.packed_json(Oid::JSONPATH).unwrap().len();
        let mut rows = {
            let raw = format!(
                r#"{{"a":{{"v":99}},"items":[{{"a":{{"v":7}}}},{{"a":{{"v":"{}"}}}},{{"a":{{"v":8}}}}]}}"#,
                "x".repeat(bytes - 2)
            );
            let [doc, rows, ..] = arguments(&raw, "$.items[*]");
            JsonDocuments::open(vars.input(&doc, &rows), false, ctx).unwrap()
        };
        let mut read = || {
            let mut batch = rows.batch(ctx)?;
            let item = batch.next_document(&vars, ctx)?.unwrap();
            sql_json(
                opt,
                None,
                item.input(&vars, &path)?,
                &Oid::INT4.sql_type(),
                ctx,
            )
        };
        let JsonResult::Value(first) = read().unwrap() else {
            panic!("expected the first nested value");
        };
        assert_eq!(first.as_i64().unwrap(), Some(7));
        assert!(matches!(
            read(),
            Err(FunctionError::Function(d)) if d.state == sql_error::SqlState::OUT_OF_MEMORY
        ));
        limit.0.set(true);
        assert!(matches!(
            read(),
            Err(FunctionError::Interrupted(ExecutionInterruption::Cancelled))
        ));
    });
}

#[test]
fn terminal_wildcard_requires_an_object_even_without_variable_references() {
    with_standalone_context(|ctx| {
        for raw in ["[]", "42", "null"] {
            let mut args = arguments(r#"{"items":[7]}"#, "$.items[*]");
            args[2] = ScalarValue::from_json_storage(
                Oid::JSONB,
                json::postgres::jsonb::encode(raw).unwrap(),
            )
            .unwrap();
            let result = JsonPathRows::open(&args, false, ctx, &mut |_| false)
                .and_then(|mut rows| rows.next_value(ctx));
            assert!(matches!(
                result,
                Err(FunctionError::Function(d)) if d.state == sql_error::SqlState::INVALID_PARAMETER_VALUE
            ));
        }
    });
}

#[test]
fn scalar_comparison_observes_the_remaining_path_depth_even_when_silent() {
    with_standalone_context(|ctx| {
        let query = |depth| {
            let doc = format!("{}3{}", r#"{"x":"#.repeat(depth), "}".repeat(depth));
            let path = format!("${} == 3", ".x".repeat(depth));
            let args = arguments(&doc, &path);
            let mut rows = JsonPathRows::open(&args, false, ctx, &mut |_| true)?;
            rows.next_value(ctx)
        };
        let row = query(123).unwrap().unwrap();
        assert_eq!(row.as_bytes().unwrap().unwrap(), b"true");
        assert!(matches!(query(124), Err(FunctionError::ProgramLimit)));
    });
}

#[test]
fn member_filter_preserves_the_matched_object_across_lax_fallbacks() {
    with_standalone_context(|ctx| {
        let args = arguments(
            r#"[{"p":{"x":1}},{"p":{"x":2}},{"p":[{"x":4}]},{"p":{"x":null}},{"p":{"x":[5,1]}},{},{"p":{"x":"6"}},{"p":{"x":7}}]"#,
            "$[0 to 2, 3 to last, 1]?(@.p.x >= 2)",
        );
        let mut rows = JsonPathRows::open(&args, false, ctx, &mut |_| false).unwrap();
        for expected in [
            r#"{"p": {"x": 2}}"#,
            r#"{"p": [{"x": 4}]}"#,
            r#"{"p": {"x": [5, 1]}}"#,
            r#"{"p": {"x": 7}}"#,
            r#"{"p": {"x": 2}}"#,
        ] {
            let row = rows.next_value(ctx).unwrap().unwrap();
            assert_eq!(row.as_bytes().unwrap().unwrap(), expected.as_bytes());
        }
        assert!(rows.next_value(ctx).unwrap().is_none());
    });
}

#[test]
fn counting_matches_preserves_cursor_position_and_cancellation() {
    use std::num::NonZeroUsize;

    with_standalone_context(|ctx| {
        let control = Limited(Cell::new(false));
        let ctx = FunctionContext { control: &control, ..ctx };
        let args = arguments("[0,1,2,3,4]", "$[1 to last,2,2]?(@ > 1)");
        let mut rows = JsonPathRows::open(&args, false, ctx, &mut |_| false).unwrap();
        let two = NonZeroUsize::new(2).unwrap();
        assert_eq!(rows.count_batch(two, ctx).unwrap(), 2);
        assert_eq!(rows.next_value(ctx).unwrap().unwrap().as_bytes().unwrap().unwrap(), b"4");
        control.0.set(true);
        assert!(matches!(
            rows.count_batch(two, ctx),
            Err(FunctionError::Interrupted(ExecutionInterruption::Cancelled))
        ));
        control.0.set(false);
        assert_eq!(rows.count_batch(NonZeroUsize::MAX, ctx).unwrap(), 2);
        assert!(rows.next_value(ctx).unwrap().is_none());
    });
}

fn first_document<'a>(
    vars: &sql_function::JsonVariables,
    doc: &'a ScalarValue,
    path: &ScalarValue,
    ctx: FunctionContext<'_>,
) -> Result<sql_function::FirstDocument<'a>, FunctionError> {
    vars.first_packed_document(
        doc.packed_json(Oid::JSONB).unwrap(),
        path.packed_json(Oid::JSONPATH).unwrap(),
        ctx,
    )
}

#[test]
fn borrowed_first_document_obeys_the_result_budget_and_cancellation() {
    with_standalone_context(|ctx| {
        let limit = Limited(Cell::new(false));
        let ctx = FunctionContext { control: &limit, ..ctx };
        let vars = sql_function::JsonVariables::default();
        let [doc, path, ..] = query_arguments("$.items");
        assert!(matches!(
            first_document(&vars, &doc, &path, ctx),
            Err(FunctionError::Function(d)) if d.state == sql_error::SqlState::OUT_OF_MEMORY
        ));

        let [doc, path, ..] = arguments(r#"[{"n":5},{"n":7}]"#, "$[*]");
        let sql_function::FirstDocument::Row(row) = first_document(&vars, &doc, &path, ctx).unwrap() else {
            panic!("expected the first array element");
        };
        assert_eq!(row.member(b"n").unwrap().scalar(), Some("5"));
        limit.0.set(true);
        assert!(matches!(
            first_document(&vars, &doc, &path, ctx),
            Err(FunctionError::Interrupted(ExecutionInterruption::Cancelled))
        ));
    });
}

#[test]
fn borrowed_filter_distinguishes_empty_from_unevaluated_items() {
    use sql_function::{FirstDocument, JsonVariables};
    with_standalone_context(|ctx| {
        let vars = JsonVariables::default();
        let [doc, path, ..] = arguments(r#"[{"n":0},{"n":2},{"n":3}]"#, "$[*]?(@.n>1)");
        let FirstDocument::Row(row) = first_document(&vars, &doc, &path, ctx).unwrap() else {
            panic!("expected the first matching object");
        };
        assert_eq!(row.member(b"n").unwrap().scalar(), Some("2"));
        for data in ["[]", r#"[{"n":0},{"n":1}]"#] {
            let [doc, _, ..] = arguments(data, "$");
            assert!(matches!(
                first_document(&vars, &doc, &path, ctx),
                Ok(FirstDocument::Empty)
            ));
        }
        for path in ["$[*]?(@.n>1)", "strict $[*]?(@.n>1)"] {
            let [doc, path, ..] = arguments(r#"[{"n":[2]},{"n":3}]"#, path);
            assert!(matches!(
                first_document(&vars, &doc, &path, ctx),
                Ok(FirstDocument::Evaluate)
            ));
        }
    });
}
