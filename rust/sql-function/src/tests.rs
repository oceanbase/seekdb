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

use super::*;
use crate::conversion::convert_value;
use crate::test_support::with_context;
use sql_types::{
    postgres::{
        builtins::{procedure, CASTS, PROCEDURES},
        routines::{AggregateDefinition, NullBehavior, ProcedureKind},
    },
    Oid, SqlType,
};
use values::ScalarValue;

mod numeric;
mod resolve;
mod system;

fn description(oid: Oid) -> CallDescription {
    let signature = procedure::signature(oid).unwrap();
    CallDescription {
        function_oid: oid,
        operator_oid: None,
        variadic_array: false,
        argument_types: signature.args().iter().map(|oid| oid.sql_type()).collect(),
        return_type: signature.result.sql_type(),
        input_collation: None,
        null_behavior: signature.null_behavior,
    }
}

fn prepare(oid: Oid) -> FunctionInfo {
    FunctionManager::prepare(description(oid)).unwrap()
}

fn invoke(oid: Oid, arguments: &[ScalarValue]) -> Result<ScalarValue, FunctionError> {
    let info = prepare(oid);
    with_context(|context| info.invoke(arguments, &context))
}

fn text(value: &str) -> ScalarValue {
    ScalarValue::from_bytes(&Oid::TEXT.sql_type(), value.as_bytes()).unwrap()
}

#[test]
fn jsonpath_reports_pg_method_and_accessor_states() {
    for (doc, path, state) in [
        ("1", "strict $.a", "2203A"),
        ("1", "strict $.*", "2203C"),
        ("1", "strict $.size()", "22039"),
        ("true", "-$", "2203B"),
        ("null", "$.string()", "22036"),
        ("false", "$.datetime()", "22031"),
        (r#""bad""#, "$.double()", "22036"),
        (r#""abc""#, r#"$.split_part(",",0)"#, "22023"),
        (r#""abc""#, r#"$.split_part(",",9223372036854775808)"#, "22023"),
        (r#""1e-401""#, "$.double()", "22036"),
        (r#""12:13:14+08:02:03""#, "$.time_tz()", "22031"),
        (r#""24:00:00""#, "$.time()", "22031"),
        (r#""12:13:14 UTC""#, "$.datetime()", "22031"),
    ] {
        let args = [text(doc), text(path), text("{}"), ScalarValue::boolean(false)];
        assert!(matches!(invoke(procedure::JSONB_PATH_QUERY_ARRAY, &args),
            Err(FunctionError::Function(d)) if d.state.code() == state), "{path}");
    }
}

#[test]
fn jsonpath_double_validates_numbers_and_converts_only_strings() {
    for (doc, path, expected) in [
        ("[9007199254740992,9007199254740993]", "$[*] ? (@.double() == 9007199254740992)", "[9007199254740992]"),
        (r#"[1.00,"1.2345678901234567","0x10"]"#, "$[*].double()", "[1.00, 1.23456789012346, 16]"),
        (r#"[2,"1e-401",3]"#, "$[*].double()", "[2]"),
    ] {
        let args = [text(doc), text(path), text("{}"), ScalarValue::boolean(true)];
        assert_eq!(invoke(procedure::JSONB_PATH_QUERY_ARRAY, &args), Ok(text(expected)), "{doc}");
    }
}

#[test]
fn jsonpath_methods_preserve_decoded_arguments_and_silent_errors() {
    for (doc, path, expected) in [
        (r#""a\u0001b""#, r#"$.replace("\u0001","X")"#, r#"["aXb"]"#),
        (r#""abc""#, r#"$.replace("b","\\u001f")"#, r#"["a\\u001fc"]"#),
        (r#""\u001fa\u001f""#, r#"$.btrim("\u001f")"#, r#"["a"]"#),
        (r#""a\u000bb""#, r#"$.split_part("\u000b",-1)"#, r#"["b"]"#),
        (r#""abc""#, r#"$.split_part(",",9223372036854775808)"#, "[]"),
        (r#"[" a,b "," c,d "]"#, r#"$[*].btrim().split_part(",",2)"#, r#"["b", "d"]"#),
        (r#""12:13:14EST""#, "$.time_tz()", r#"["12:13:14-05:00"]"#),
        (r#"["12:13:14Z","12:13:14+08:02:03"]"#, "$[*].time_tz()", r#"["12:13:14+00:00"]"#),
    ] {
        let args = [text(doc), text(path), text("{}"), ScalarValue::boolean(true)];
        assert_eq!(invoke(procedure::JSONB_PATH_QUERY_ARRAY, &args), Ok(text(expected)), "{path}");
    }
}

#[test]
fn jsonpath_item_arguments_are_scoped_to_the_current_step() {
    let args = [
        text(r#"["aaa","aba","bbb"]"#),
        text(r#"$[*].replace("a","b").replace("b","c")"#),
        text("{}"),
        ScalarValue::boolean(false),
    ];
    assert_eq!(
        invoke(procedure::JSONB_PATH_QUERY_ARRAY, &args),
        Ok(text(r#"["ccc", "ccc", "ccc"]"#))
    );
}

#[test]
fn jsonpath_item_failure_keeps_only_completed_results_in_silent_mode() {
    let mut args = [
        text(r#"["2", 3, "bad", 4]"#),
        text("$[*].double()"),
        text("{}"),
        ScalarValue::boolean(true),
    ];
    assert_eq!(invoke(procedure::JSONB_PATH_QUERY_ARRAY, &args), Ok(text("[2, 3]")));
    args[3] = ScalarValue::boolean(false);
    assert!(matches!(invoke(procedure::JSONB_PATH_QUERY_ARRAY, &args),
        Err(FunctionError::Function(d)) if d.state.code() == "22036"));
}

#[test]
fn jsonpath_comparison_preserves_exact_operands_and_decimal_arithmetic() {
    for (document, path, expected) in [
        (r#"{"x":9007199254740992}"#, "$.x == 9007199254740993", false),
        (r#"{"x":9007199254740993}"#, "$.x > 9007199254740992", true),
        ("1.00000000000000001", "$ == 1", false),
        ("0.3", "$ == 0.1 + 0.2", true),
    ] {
        let args = [text(document), text(path)];
        assert_eq!(invoke(procedure::JSONB_PATH_MATCH_OPR, &args), Ok(ScalarValue::boolean(expected)));
    }
}

#[test]
fn jsonpath_cancellation_is_not_a_silent_json_error() {
    struct CancelAfterStart(std::cell::Cell<u32>);
    impl ExecutionControl for CancelAfterStart {
        fn check(&self) -> Result<(), FunctionError> {
            if self.0.replace(self.0.get() + 1) == 0 {
                Ok(())
            } else {
                Err(FunctionError::Interrupted(ExecutionInterruption::Cancelled))
            }
        }
    }
    with_context(|ctx| {
        let control = CancelAfterStart(std::cell::Cell::new(0));
        let ctx = FunctionContext { control: &control, ..ctx };
        let args = [text(r#"{"v":{"id":2}}"#), text("$.**.id ? (@ > 1)")];
        assert_eq!(prepare(procedure::JSONB_PATH_EXISTS_OPR).invoke(&args, &ctx),
            Err(FunctionError::Interrupted(ExecutionInterruption::Cancelled)));
    });
}

#[test]
fn jsonpath_string_expansion_obeys_query_budget() {
    struct Small;
    impl ExecutionControl for Small {
        fn memory_budget_bytes(&self) -> usize { 512 }
        fn check(&self) -> Result<(), FunctionError> { Ok(()) }
    }
    with_context(|ctx| {
        let ctx = FunctionContext { control: &Small, ..ctx };
        let overlap = [
            text(r#""0123456789012345aaa""#), text(r#"$.split_part("aa",-1)"#),
            text("{}"), ScalarValue::boolean(false),
        ];
        assert_eq!(prepare(procedure::JSONB_PATH_QUERY_ARRAY).invoke(&overlap, &ctx),
            Ok(text(r#"["a"]"#)));
        let args = [text(&format!("\"{}\"", "a".repeat(64))),
            text(r#"$.replace("a","abcdefghij")"#), text("{}"), ScalarValue::boolean(true)];
        assert!(matches!(prepare(procedure::JSONB_PATH_QUERY_ARRAY).invoke(&args, &ctx),
            Err(FunctionError::Function(d)) if d.state == sql_error::SqlState::OUT_OF_MEMORY));
    });
}


#[test]
fn jsonpath_named_functions_distinguish_missing_and_json_null() {
    let first = prepare(procedure::JSONB_PATH_QUERY_FIRST);
    let all = prepare(procedure::JSONB_PATH_QUERY_ARRAY);
    let exists = prepare(procedure::JSONB_PATH_EXISTS);
    with_context(|context| {
        let args = |path: &str, silent: bool| [
            text(r#"[{"v":null},{"v":5},{}]"#), text(path),
            text(r#"{"min":4}"#), ScalarValue::boolean(silent),
        ];
        assert_eq!(first.invoke(&args("$[*].v", false), &context), Ok(text("null")));
        assert_eq!(first.invoke(&args("$[*].missing", false), &context), Ok(ScalarValue::NULL));
        assert_eq!(all.invoke(&args("$[*].v ? (@ > $min)", false), &context), Ok(text("[5]")));
        assert_eq!(all.invoke(&args("strict $[*].v", true), &context), Ok(text("[null, 5]")));
        assert_eq!(exists.invoke(&args("strict $[*].v", true), &context), Ok(ScalarValue::NULL));
        assert!(matches!(first.invoke(&args("strict $[*].v", false), &context),
            Err(FunctionError::Function(d)) if d.state == sql_error::SqlState::SQL_JSON_MEMBER_NOT_FOUND));
    });
}

#[test]
fn jsonpath_predicates_share_json_null_ordering() {
    for (path, expected) in [
        ("$ <= null", true), ("$ >= null", true), ("$ == null", true),
        ("$ < null", false), ("$ != null", false), ("$ != 1", true),
        ("$ >= 1", false),
    ] {
        let args = [text("null"), text(path), text("{}"), ScalarValue::boolean(false)];
        let want = Ok(ScalarValue::boolean(expected));
        assert_eq!(invoke(procedure::JSONB_PATH_MATCH_OPR, &args[..2]), want, "{path}");
        assert_eq!(invoke(procedure::JSONB_PATH_MATCH, &args), want, "{path}");
    }
}

#[test]
fn jsonpath_silent_errors_preserve_only_completed_matches() {
    let mut args = [
        text(r#"[{"a":-1},{"a":2},{},{"a":3}]"#), text("strict $[*].a.abs()"),
        text("{}"), ScalarValue::boolean(true),
    ];
    assert_eq!(invoke(procedure::JSONB_PATH_QUERY_ARRAY, &args), Ok(text("[1, 2]")));
    assert_eq!(invoke(procedure::JSONB_PATH_QUERY_FIRST, &args), Ok(text("1")));
    assert_eq!(invoke(procedure::JSONB_PATH_EXISTS_OPR, &args[..2]), Ok(ScalarValue::NULL));
    args[3] = ScalarValue::boolean(false);
    assert!(matches!(invoke(procedure::JSONB_PATH_QUERY_ARRAY, &args),
        Err(FunctionError::Function(d)) if d.state == sql_error::SqlState::SQL_JSON_MEMBER_NOT_FOUND));
}

#[test]
fn jsonpath_exists_stops_at_the_first_lax_hit_only() {
    for path in ["$.abs()", "$[*].abs()", "$.abs().type()"] {
        let args = [text(r#"[1,"bad"]"#), text(path), text("{}"), ScalarValue::boolean(false)];
        assert_eq!(invoke(procedure::JSONB_PATH_EXISTS, &args), Ok(ScalarValue::boolean(true)));
        assert_eq!(invoke(procedure::JSONB_PATH_EXISTS_OPR, &args[..2]), Ok(ScalarValue::boolean(true)));
    }
    let args = [text(r#"[1,"bad"]"#), text("strict $[*].abs()")];
    assert_eq!(invoke(procedure::JSONB_PATH_EXISTS_OPR, &args), Ok(ScalarValue::NULL));
}

#[test]
fn jsonpath_match_counts_booleans_before_a_suppressed_error() {
    for (doc, expected) in [
        (r#"[{"a":true},{}]"#, ScalarValue::boolean(true)),
        (r#"[{"a":false},{}]"#, ScalarValue::boolean(false)),
        (r#"[{},{"a":true}]"#, ScalarValue::NULL),
        (r#"[{"a":true},{"a":false},{}]"#, ScalarValue::NULL),
    ] {
        let args = [text(doc), text("strict $[*].a"), text("{}"), ScalarValue::boolean(true)];
        assert_eq!(invoke(procedure::JSONB_PATH_MATCH_OPR, &args[..2]), Ok(expected.clone()));
        assert_eq!(invoke(procedure::JSONB_PATH_MATCH, &args), Ok(expected));
    }
}

#[test]
fn jsonpath_generated_ids_follow_argument_base_objects() {
    let args = [
        text(r#"{"k":1}"#), text("$.keyvalue().keyvalue().id == 10000000000"),
        text("{}"), ScalarValue::boolean(false),
    ];
    assert_eq!(invoke(procedure::JSONB_PATH_MATCH_OPR, &args[..2]), Ok(ScalarValue::boolean(true)));
    assert_eq!(invoke(procedure::JSONB_PATH_MATCH, &args), Ok(ScalarValue::boolean(false)));
}

#[test]
fn jsonpath_array_preserves_order_duplicates_scale_and_variable_filters() {
    let array = prepare(procedure::JSONB_PATH_QUERY_ARRAY);
    with_context(|ctx| {
        // The function receives jsonb values after SQL input normalization.
        let jsonb = |raw| {
            convert_value(&ctx, text(raw), &Oid::TEXT.sql_type(), &Oid::JSONB.sql_type()).unwrap()
        };
        for (doc, path, expected) in [
            ("[3,2,1]", "$[0,0,2]", "[3, 3, 1]"),
            ("[1,2.00,3]", "$[*] ? (@ >= $min)", "[2.00, 3]"),
            (r#"[{"abc": 2, "x": null}]"#, "$[*]", r#"[{"x": null, "abc": 2}]"#),
            ("[]", "$[*]", "[]"),
        ] {
            let args = [jsonb(doc), text(path), jsonb(r#"{"min":2}"#), ScalarValue::boolean(false)];
            assert_eq!(array.invoke(&args, &ctx), Ok(text(expected)), "{path}");
        }
    });
}

#[test]
fn jsonpath_retains_datetime_type_through_filters() {
    let all = prepare(procedure::JSONB_PATH_QUERY_ARRAY);
    with_context(|context| {
        let args = [text(r#"["2025-03-19","2025-03-20"]"#),
            text(r#"$[*].datetime() ? (@ >= "20.03.2025".datetime("dd.mm.yyyy")).type()"#),
            text("{}"), ScalarValue::boolean(false)];
        assert_eq!(all.invoke(&args, &context), Ok(text(r#"["date"]"#)));
    });
}

#[test]
fn jsonpath_preserves_cardinality_and_strict_errors_under_a_small_budget() {
    struct Control;
    impl ExecutionControl for Control {
        fn memory_budget_bytes(&self) -> usize {
            512
        }
        fn check(&self) -> Result<(), FunctionError> {
            Ok(())
        }
    }
    let exists = prepare(procedure::JSONB_PATH_EXISTS_OPR);
    let matches = prepare(procedure::JSONB_PATH_MATCH_OPR);
    with_context(|context| {
        let context = FunctionContext { control: &Control, ..context };
        let repeated = [text("true"), text(&format!("${}", "[0,0]".repeat(10)))];
        assert_eq!(exists.invoke(&repeated, &context), Ok(ScalarValue::boolean(true)));
        assert_eq!(matches.invoke(&repeated, &context), Ok(ScalarValue::NULL));
        let singleton = [text("[true]"), text("$[*]")];
        assert_eq!(matches.invoke(&singleton, &context), Ok(ScalarValue::boolean(true)));
        let missing = [text(r#"[{"key":true},{}]"#), text("strict $[*].key")];
        assert_eq!(exists.invoke(&missing, &context), Ok(ScalarValue::NULL));

        // A terminal wildcard only observes cardinality. A nested comparison
        // must retain its input and propagate limits through the filter.
        let numbers = format!("[{}]", vec!["1"; 64].join(","));
        assert_eq!(
            exists.invoke(&[text(&numbers), text("$[*]")], &context),
            Ok(ScalarValue::boolean(true))
        );
        assert!(matches!(
            exists.invoke(&[text(&numbers), text("$[0] ? ($[*] == 1)")], &context),
            Err(FunctionError::Function(error)) if error.state == sql_error::SqlState::OUT_OF_MEMORY
        ));
    });
}

#[test]
fn jsonpath_comparison_propagates_cancellation_during_pair_search() {
    use std::cell::Cell;
    struct Control(Cell<usize>);
    impl ExecutionControl for Control {
        fn check(&self) -> Result<(), FunctionError> {
            self.0.set(self.0.get() + 1);
            if self.0.get() > 4 {
                return Err(FunctionError::Interrupted(ExecutionInterruption::Cancelled));
            }
            Ok(())
        }
    }
    let document = format!(
        r#"{{"a":[{}],"b":[{}]}}"#,
        vec!["1"; 32].join(","),
        vec!["2"; 32].join(",")
    );
    let args = [text(&document), text("$.a[*] == $.b[*]")];
    let matches = prepare(procedure::JSONB_PATH_MATCH_OPR);
    with_context(|context| {
        assert_eq!(matches.invoke(&args, &context), Ok(ScalarValue::boolean(false)));
        let control = Control(Cell::new(0));
        let interrupted = FunctionContext { control: &control, ..context };
        assert_eq!(
            matches.invoke(&args, &interrupted),
            Err(FunctionError::Interrupted(ExecutionInterruption::Cancelled))
        );
    });
}

#[test]
fn jsonb_path_operators_take_an_array_and_named_calls_take_text_keys() {
    for oid in [
        procedure::JSONB_EXTRACT_PATH,
        procedure::JSONB_EXTRACT_PATH_TEXT,
    ] {
        let mut call = description(oid);
        let mut operator = call.clone();
        operator.operator_oid = Some(
            sql_types::postgres::builtins::OPERATORS
                .iter()
                .find(|entry| entry.procedure.oid == oid)
                .unwrap()
                .oid,
        );
        FunctionManager::prepare(operator.clone()).unwrap();
        operator.argument_types[1] = Oid::TEXT.sql_type();
        assert_eq!(
            FunctionManager::prepare(operator),
            Err(PrepareError::ArgumentType(1))
        );
        assert_eq!(
            FunctionManager::prepare(call.clone()),
            Err(PrepareError::ArgumentType(1))
        );
        call.argument_types = Box::new([
            Oid::JSONB.sql_type(),
            Oid::TEXT.sql_type(),
            Oid::TEXT.sql_type(),
        ]);
        let function = FunctionManager::prepare(call).unwrap();
        let input = ScalarValue::from_bytes(&Oid::JSONB.sql_type(), br#"{"x":{"y":5}}"#).unwrap();
        let result =
            with_context(|context| function.invoke(&[input, text("x"), text("y")], &context));
        assert_eq!(result.unwrap(), text("5"));
    }
}

#[test]
fn only_executable_scalar_signatures_can_be_prepared_as_ordinary_calls() {
    for signature in PROCEDURES {
        let expected = signature.kind == ProcedureKind::Function
            && signature.executable
            && !signature.support_only;
        // pg_proc declares the array, but ordinary calls are prepared
        // after expanding the variadic tail into individual arguments.
        let mut call = description(signature.oid);
        if signature.variadic != Oid::INVALID {
            *call.argument_types.last_mut().unwrap() = signature.variadic.sql_type();
        }
        if signature.args().contains(&Oid::ANYENUM) {
            // A polymorphic call is executable only after type resolution.
            let concrete = SqlType::named_enum(Oid(20001), [(Oid(20002), "ready".into())]).unwrap();
            for (arg, ty) in call.argument_types.iter_mut().zip(signature.args()) {
                if *ty == Oid::ANYENUM {
                    *arg = concrete.clone();
                }
            }
            if signature.result == Oid::ANYENUM {
                call.return_type = concrete;
            } else if signature.result == Oid::ANYARRAY {
                call.return_type = SqlType::enum_array(Oid(20003), concrete).unwrap();
            }
        }
        let actual = FunctionManager::prepare(call);
        assert_eq!(actual.is_ok(), expected, "{signature:?} -> {actual:?}");
    }
    let mut mixed = description(procedure::ENUM_EQ);
    mixed.argument_types = Box::new([
        SqlType::named_enum(Oid(20001), [(Oid(20002), "ready".into())]).unwrap(),
        SqlType::named_enum(Oid(20003), [(Oid(20004), "ready".into())]).unwrap(),
    ]);
    assert_eq!(FunctionManager::prepare(mixed), Err(PrepareError::ArgumentType(1)));
    let mut call = description(procedure::LOWER);
    call.function_oid = Oid::INVALID;
    assert_eq!(
        FunctionManager::prepare(call),
        Err(PrepareError::NoScalarEntry(Oid::INVALID))
    );
}

#[test]
fn window_call_uses_the_position_supplied_by_each_partition() {
    let row_number = FunctionManager::prepare_window(procedure::ROW_NUMBER).unwrap();
    for position in [1, 2, 1] {
        assert_eq!(
            row_number.invoke(position),
            Ok(ScalarValue::bigint(position))
        );
    }
    for oid in [procedure::COUNT_STAR, procedure::INT8INC, procedure::LOWER, procedure::RANK] {
        assert!(FunctionManager::prepare_window(oid).is_none());
    }
}

#[test]
fn aggregate_support_requires_the_correct_calling_convention() {
    let count = |transition, final_function| AggregateDefinition {
        transition,
        transition_strict: true,
        state_type: Oid::INT8,
        final_function,
        result_type: Oid::INT8,
        initial_value: Some("0".into()),
    };
    // These procedures all have signature (int8) -> int8.
    let rows = count(procedure::INT8INC, Oid::INVALID);
    let aggregate = FunctionManager::prepare_aggregate(rows, false).unwrap();
    let state = aggregate.advance(aggregate.initial.clone(), None).unwrap();
    assert_eq!(aggregate.finish(state), Ok(ScalarValue::bigint(1)));

    for invalid in ["{0,0}", "9223372036854775808"] {
        let mut rows = count(procedure::INT8INC, Oid::INVALID);
        rows.initial_value = Some(invalid.into());
        assert!(FunctionManager::prepare_aggregate(rows, false).is_none());
    }
    let scalar_transition = count(procedure::ABS_INT8, Oid::INVALID);
    assert!(FunctionManager::prepare_aggregate(scalar_transition, false).is_none());
    let transition_as_final = count(procedure::INT8INC, procedure::INT8DEC);
    assert!(FunctionManager::prepare_aggregate(transition_as_final, false).is_none());
}

#[test]
fn layout_validation_never_reselects_an_overload_or_inserts_a_cast() {
    let mut call = description(procedure::INT4PL);
    call.argument_types[0] = Oid::INT8.sql_type();
    assert_eq!(
        FunctionManager::prepare(call),
        Err(PrepareError::ArgumentType(0))
    );

    let mut call = description(procedure::SUBSTR_TEXT_INT4_INT4);
    call.argument_types = description(procedure::SUBSTR_TEXT_INT4).argument_types;
    assert_eq!(
        FunctionManager::prepare(call),
        Err(PrepareError::ArgumentCount)
    );

    let mut call = description(procedure::CONCAT);
    call.argument_types = Box::new([]);
    assert_eq!(
        FunctionManager::prepare(call),
        Err(PrepareError::ArgumentCount)
    );
    with_context(|context| {
        let lower = prepare(procedure::LOWER);
        assert_eq!(
            lower.invoke(&[], &context),
            Err(FunctionError::InvalidProgram)
        );
        assert_eq!(
            lower.invoke(&[ScalarValue::integer(3)], &context),
            Err(FunctionError::TypeMismatch)
        );
    });
}

#[test]
fn shared_cast_procedures_accept_only_approved_source_result_pairs() {
    for cast in CASTS.iter().filter(|cast| cast.function != Oid::INVALID) {
        let mut call = description(cast.function);
        call.argument_types[0] = cast.source.sql_type();
        call.return_type = cast.target.sql_type();
        FunctionManager::prepare(call).unwrap();
    }
    let mut call = description(procedure::INT4_FROM_INT2);
    call.return_type = Oid::REGPROC.sql_type();
    let cast = FunctionManager::prepare(call.clone()).unwrap();
    with_context(|context| {
        assert_eq!(
            cast.invoke(&[ScalarValue::smallint(-1)], &context),
            Ok(ScalarValue::bigint(u32::MAX.into()))
        )
    });
    call.argument_types[0] = Oid::INT8.sql_type();
    assert!(FunctionManager::prepare(call).is_err());
    let mut call = description(procedure::BPCHAR_TYPMOD);
    call.argument_types[2] = Oid::INT4.sql_type();
    assert_eq!(
        FunctionManager::prepare(call),
        Err(PrepareError::ArgumentType(2))
    );
}

#[test]
fn prepare_once_and_apply_catalog_null_policy_after_argument_evaluation() {
    test_support::reset_counts();
    let lower = prepare(procedure::LOWER);
    with_context(|context| {
        for _ in 0..100 {
            assert_eq!(lower.invoke(&[text("ABC")], &context), Ok(text("abc")));
            assert_eq!(
                lower.invoke(&[ScalarValue::NULL], &context),
                Ok(ScalarValue::NULL)
            );
        }
    });
    assert_eq!(
        test_support::counts(),
        test_support::Counts {
            prepare: 1,
            lookup: 1,
            invoke: 100
        }
    );

    let mut call = description(procedure::CONCAT);
    call.argument_types = Box::new([
        Oid::TEXT.sql_type(),
        Oid::INT4.sql_type(),
        Oid::BOOL.sql_type(),
    ]);
    let arguments = [text("abc"), ScalarValue::NULL, ScalarValue::boolean(true)];
    with_context(|context| {
        let concat = FunctionManager::prepare(call.clone()).unwrap();
        assert_eq!(concat.invoke(&arguments, &context), Ok(text("abct")));

        // The resolved catalog attribute, not the implementation or OID,
        // determines whether the very same body receives NULL.
        call.null_behavior = NullBehavior::Strict;
        let strict = FunctionManager::prepare(call).unwrap();
        assert_eq!(strict.invoke(&arguments, &context), Ok(ScalarValue::NULL));
        assert_eq!(test_support::counts().invoke, 101);
    });
}

#[test]
fn substring_overloads_count_characters_and_clip_the_original_interval() {
    let start = ScalarValue::integer(2);
    assert_eq!(
        invoke(procedure::SUBSTR_TEXT_INT4, &[text("海星a"), start.clone()]),
        Ok(text("星a"))
    );
    assert_eq!(
        invoke(
            procedure::SUBSTR_TEXT_INT4_INT4,
            &[text("海星a"), start, ScalarValue::integer(1)]
        ),
        Ok(text("星"))
    );
    assert_eq!(
        invoke(
            procedure::SUBSTRING_TEXT_INT4_INT4,
            &[
                text("海星a"),
                ScalarValue::integer(0),
                ScalarValue::integer(2)
            ]
        ),
        Ok(text("海"))
    );
    assert_eq!(
        invoke(
            procedure::SUBSTRING_TEXT_INT4_INT4,
            &[text("a"), ScalarValue::integer(1), ScalarValue::integer(-1)]
        ),
        Err(FunctionError::NegativeSubstringLength)
    );
}

#[test]
fn character_width_octets_and_textcat_use_their_own_semantics() {
    assert_eq!(
        invoke(procedure::TEXTCAT, &[text("首"), text("-42")]),
        Ok(text("首-42"))
    );
    assert_eq!(
        invoke(procedure::TEXTCAT, &[ScalarValue::NULL, text("a")]),
        Ok(ScalarValue::NULL)
    );
    assert_eq!(
        invoke(procedure::LENGTH_TEXT, &[text("首-42")]),
        Ok(ScalarValue::integer(4))
    );
    assert_eq!(
        invoke(procedure::OCTET_LENGTH_TEXT, &[text("首-42")]),
        Ok(ScalarValue::integer(6))
    );
    assert_eq!(
        invoke(procedure::LENGTH_BPCHAR, &[text("首-42  ")]),
        Ok(ScalarValue::integer(4))
    );
    let bytes = ScalarValue::binary([0, 255].into());
    assert_eq!(
        invoke(procedure::LENGTH_BYTEA, &[bytes]),
        Ok(ScalarValue::integer(2))
    );

    for (oid, width, expected) in [(Oid::VARCHAR, 2, "海星"), (Oid::BPCHAR, 4, "海星a ")] {
        let target = oid.declared(width).unwrap();
        with_context(|context| {
            assert_eq!(
                convert_value(&context, text("海星a"), &Oid::TEXT.sql_type(), &target),
                Ok(text(expected))
            );
        });
        let function = if oid == Oid::VARCHAR {
            procedure::VARCHAR_TYPMOD
        } else {
            procedure::BPCHAR_TYPMOD
        };
        let arguments = [
            text("海星a"),
            ScalarValue::integer(target.typmod()),
            ScalarValue::boolean(true),
        ];
        assert_eq!(invoke(function, &arguments), Ok(text(expected)));
    }
}

#[test]
fn text_decoding_rejects_invalid_input_and_keeps_binary_output_intact() {
    let invalid = ScalarValue::binary([0xff].into());
    assert_eq!(
        invoke(procedure::LOWER, &[invalid]),
        Err(FunctionError::InvalidText)
    );

    with_context(|context| {
        let bytea = |input| {
            convert_value(
                &context,
                text(input),
                &Oid::TEXT.sql_type(),
                &Oid::BYTEA.sql_type(),
            )
        };
        assert_eq!(bytea(r"\x00Ff"), Ok(ScalarValue::binary([0, 255].into())));
        for input in [r"\xF", r"\x中"] {
            let Err(FunctionError::Function(diagnostic)) = bytea(input) else {
                panic!("expected invalid hexadecimal input for {input}");
            };
            assert_eq!(diagnostic.state, sql_error::SqlState::INVALID_PARAMETER_VALUE);
        }
    });
}

#[test]
fn implicit_character_coercion_only_discards_trailing_spaces() {
    for function in [procedure::VARCHAR_TYPMOD, procedure::BPCHAR_TYPMOD] {
        let target = procedure::signature(function)
            .unwrap()
            .result
            .declared(1)
            .unwrap();
        let coerce = |input: &str, explicit| {
            invoke(
                function,
                &[
                    text(input),
                    ScalarValue::integer(target.typmod()),
                    ScalarValue::boolean(explicit),
                ],
            )
        };
        assert_eq!(coerce("海星", false), Err(FunctionError::StringTooLong));
        assert_eq!(coerce("海 ", false), Ok(text("海")));
        assert_eq!(coerce("海星", true), Ok(text("海")));
    }
}

#[test]
fn comparisons_keep_integer_precision_bytes_and_fixed_character_padding() {
    let maximum = ScalarValue::bigint(i64::MAX);
    assert_eq!(
        invoke(
            procedure::INT8LT,
            &[ScalarValue::bigint(i64::MAX - 1), maximum.clone()]
        ),
        Ok(ScalarValue::boolean(true))
    );
    assert_eq!(
        invoke(procedure::INT8EQ, &[maximum.clone(), maximum]),
        Ok(ScalarValue::boolean(true))
    );
    assert_eq!(
        invoke(
            procedure::BYTEALT,
            &[
                ScalarValue::binary([0, 255].into()),
                ScalarValue::binary([1, 0].into())
            ]
        ),
        Ok(ScalarValue::boolean(true))
    );
    with_context(|context| {
        let mut description = description(procedure::BPCHAREQ);
        description.input_collation = Some(Oid::C_COLLATION);
        let compare = FunctionManager::prepare(description.clone()).unwrap();
        let arguments = [text("a"), text("a  ")];
        assert_eq!(
            compare.invoke(&arguments, &context),
            Ok(ScalarValue::boolean(true))
        );
        // The binder must coerce varchar before calling bpchareq.
        description.argument_types[1] = Oid::VARCHAR.sql_type();
        assert_eq!(
            FunctionManager::prepare(description),
            Err(PrepareError::ArgumentType(1))
        );
    });
}

#[test]
fn character_count_checks_cancellation_between_chunks() {
    use std::cell::Cell;
    struct Control(Cell<usize>);
    impl ExecutionControl for Control {
        fn check(&self) -> Result<(), FunctionError> {
            self.0.set(self.0.get() + 1);
            if self.0.get() > 1 {
                Err(FunctionError::Interrupted(ExecutionInterruption::Cancelled))
            } else {
                Ok(())
            }
        }
    }
    let argument = [text(&format!("a{}", "😀".repeat(4096)))];
    let length = prepare(procedure::LENGTH_TEXT);
    with_context(|context| {
        assert_eq!(
            length.invoke(&argument, &context),
            Ok(ScalarValue::integer(4097))
        );
        let control = Control(Cell::new(0));
        let cancelled = FunctionContext {
            control: &control,
            ..context
        };
        assert_eq!(
            length.invoke(&argument, &cancelled),
            Err(FunctionError::Interrupted(ExecutionInterruption::Cancelled))
        );
    });
}

#[test]
fn new_functions_use_the_same_interface_regardless_of_session_access() {
    let prepare_fixture = |oid| {
        let signature = test_support::fixture(oid).unwrap().signature;
        assert!(procedure::signature(oid).is_none());
        FunctionManager::prepare(CallDescription {
            function_oid: signature.oid,
            operator_oid: None,
            variadic_array: false,
            argument_types: signature
                .args
                .iter()
                .map(|argument| argument.sql_type())
                .collect(),
            return_type: signature.result.sql_type(),
            input_collation: None,
            null_behavior: signature.null_behavior,
        })
        .unwrap()
    };
    with_context(|context| {
        context
            .session
            .stage_setting(
                "application_name",
                "runtime",
                sql_session::SettingScope::Session,
            )
            .unwrap();
        let increment = prepare_fixture(test_support::PURE_INCREMENT);
        let read = prepare_fixture(test_support::READ_SETTING);
        let conditional = prepare_fixture(test_support::MAYBE_SETTING);
        assert_eq!(
            increment.invoke(&[ScalarValue::integer(1)], &context),
            Ok(ScalarValue::integer(2))
        );
        assert_eq!(read.invoke(&[], &context), Ok(text("runtime")));
        for (flag, expected) in [(false, "fallback"), (true, "runtime")] {
            assert_eq!(
                conditional.invoke(&[ScalarValue::boolean(flag), text("fallback")], &context),
                Ok(text(expected))
            );
        }
        test_support::reset_counts();
        let first = prepare_fixture(test_support::VOLATILE_TICK);
        let second = prepare_fixture(test_support::VOLATILE_TICK);
        assert_eq!(first.invoke(&[], &context), Ok(ScalarValue::integer(1)));
        assert_eq!(second.invoke(&[], &context), Ok(ScalarValue::integer(2)));
        assert_eq!(test_support::ticks(), 2);
    });
}

#[test]
fn catalog_comparisons_accept_only_the_bound_literal_layouts() {
    for (procedure_oid, width, valid) in [
        (procedure::NAMEEQ, 6, true),
        (procedure::NAMEEQ, 64, false),
        (procedure::CHAREQ, 1, true),
        (procedure::CHAREQ, 2, false),
    ] {
        let mut call = description(procedure_oid);
        call.argument_types[1] = SqlType::varchar(width, charset::TextCollation::C);
        assert_eq!(FunctionManager::prepare(call).is_ok(), valid);
    }
    for (source, valid) in [
        (Oid::INT4, true),
        (Oid::REGPROC, true),
        (Oid::REGPROCEDURE, true),
        (Oid::REGOPERATOR, true),
        (Oid::REGCLASS, true),
        (Oid::INT8, false),
        (Oid::BOOL, false),
    ] {
        let mut call = description(procedure::OIDEQ);
        call.argument_types[1] = source.sql_type();
        assert_eq!(FunctionManager::prepare(call).is_ok(), valid);
    }
}

#[test]
fn numeric_array_input_preserves_scale_nulls_and_bounds() {
    use crate::conversion::postgres_input;
    let parse = |value: &str| postgres_input(value.to_owned(), Oid::NUMERIC_ARRAY, -1);
    assert_eq!(Oid::NUMERIC.array_type(), Some(Oid(1231)));
    assert_eq!(parse("[0:2]={001.230, NULL, -4.56}"), Ok(text("[0:2]={1.230,NULL,-4.56}")));
    assert!(parse("{1.2,bad}").is_err());
}

#[test]
fn array_calls_preserve_bounds_and_remove_null_elements() {
    let mut remove = description(procedure::ARRAY_REMOVE);
    remove.argument_types = Box::new([Oid::INT4_ARRAY.sql_type(), Oid::INT4.sql_type()]);
    remove.return_type = Oid::INT4_ARRAY.sql_type();
    let remove = FunctionManager::prepare(remove).unwrap();
    let mut lower = description(procedure::ARRAY_LOWER);
    lower.argument_types[0] = Oid::INT4_ARRAY.sql_type();
    let lower = FunctionManager::prepare(lower).unwrap();
    let mut upper = description(procedure::ARRAY_UPPER);
    upper.argument_types[0] = Oid::INT4_ARRAY.sql_type();
    let upper = FunctionManager::prepare(upper).unwrap();
    with_context(|context| {
        let result = remove
            .invoke(&[text("[3:5]={1,NULL,2}"), ScalarValue::NULL], &context)
            .unwrap();
        assert_eq!(result, text("[3:4]={1,2}"));
        for (value, dim, expected) in [
            (result.clone(), 1, ScalarValue::integer(3)),
            (result.clone(), 2, ScalarValue::NULL),
            (text("{}"), 1, ScalarValue::NULL),
        ] {
            assert_eq!(lower.invoke(&[value, ScalarValue::integer(dim)], &context), Ok(expected));
        }
        assert_eq!(
            upper.invoke(&[result, ScalarValue::integer(1)], &context),
            Ok(ScalarValue::integer(4))
        );
    });
}
