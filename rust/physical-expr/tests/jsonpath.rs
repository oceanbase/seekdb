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

use physical_expr::{
    with_standalone_context, Error, ExecControl, InputSlot, PhysicalExpr, PhysicalExprKind,
};
use sql_function::{
    conversion::postgres_input, CallDescription, ExecutionInterruption, FunctionManager,
};
use sql_types::{postgres::builtins::procedure, Oid};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    sync::Arc,
};
use values::ScalarValue;

fn expression(oid: Oid) -> Arc<PhysicalExpr> {
    let signature = procedure::signature(oid).unwrap();
    let function = FunctionManager::prepare(CallDescription {
        function_oid: oid,
        operator_oid: None,
        variadic_array: false,
        argument_types: signature.args().iter().map(|ty| ty.sql_type()).collect(),
        return_type: signature.result.sql_type(),
        input_collation: None,
        null_behavior: signature.null_behavior,
    })
    .unwrap();
    let arguments = signature
        .args()
        .iter()
        .enumerate()
        .map(|(i, ty)| PhysicalExpr::input(InputSlot(i), ty.sql_type()))
        .collect();
    PhysicalExpr::try_new(
        PhysicalExprKind::Call {
            function: Arc::new(function),
            arguments,
            site: 0,
            volatility: signature.volatility,
        },
        signature.result.sql_type(),
    )
    .unwrap()
}

fn run(
    plan: &PhysicalExpr,
    doc: &str,
    path: &str,
    control: ExecControl<'_>,
) -> Result<ScalarValue, Error> {
    let inputs = [
        postgres_input(doc.to_owned(), Oid::JSONB, -1).unwrap(),
        postgres_input(path.to_owned(), Oid::JSONPATH, -1).unwrap(),
        postgres_input("{}".into(), Oid::JSONB, -1).unwrap(),
        ScalarValue::boolean(true),
    ];
    with_standalone_context(|ctx| plan.evaluate_with_context(&inputs, ctx.with_control(&control)))
}

#[test]
fn jsonpath_scans_observe_the_current_execution_budget_and_cancel_signal() {
    let array = expression(procedure::JSONB_PATH_QUERY_ARRAY);
    let exists = expression(procedure::JSONB_PATH_EXISTS);
    let doc = format!("[{}]", vec!["1"; 4096].join(","));
    let budget = ExecControl::default().with_memory_budget_bytes(16 * 1024);
    let expected = postgres_input("[1, 1, 1]".into(), Oid::JSONB, -1).unwrap();
    assert_eq!(run(&array, &doc, "$[last,0,0]", budget), Ok(expected));
    assert_eq!(
        run(&exists, &doc, "$[*] ? (@ == 1)", budget),
        Ok(ScalarValue::boolean(true))
    );
    assert!(matches!(run(&array, &doc, "$[*]", budget),
        Err(Error::Function(d)) if d.state == sql_error::SqlState::OUT_OF_MEMORY));

    // Use the production execution probe, not a wall-clock timeout. The same
    // prepared calls must still work after an interrupted or failed execution.
    for (plan, path) in [
        (&array, "$[4095]"),
        (&exists, "$[*] ? (@ == 2)"),
        (&array, "$.size()"),
    ] {
        let checks = AtomicUsize::new(0);
        let cancel = |_| checks.fetch_add(1, Ordering::Relaxed) >= 4;
        let interrupted = budget.with_cancellation_probe(&cancel);
        assert_eq!(
            run(plan, &doc, path, interrupted),
            Err(Error::Interrupted(ExecutionInterruption::Cancelled)),
            "{path}"
        );
    }
    assert_eq!(
        run(&exists, &doc, "$[*] ? (@ == 2)", budget),
        Ok(ScalarValue::boolean(false))
    );
    assert_eq!(
        run(&array, "[1,2.00,3]", "$[1]", budget),
        Ok(postgres_input("[2.00]".into(), Oid::JSONB, -1).unwrap())
    );
}

#[test]
fn jsonpath_subscripts_follow_the_match_before_advancing() {
    let exists = expression(procedure::JSONB_PATH_EXISTS);
    let array = expression(procedure::JSONB_PATH_QUERY_ARRAY);
    let budget = ExecControl::default().with_memory_budget_bytes(16 * 1024);
    let doc = format!("[{}]", vec!["1"; 4096].join(","));
    for path in ["$[0 to last] ? (@ == 1)", "$[0,$missing] ? (@ == 1)"] {
        assert_eq!(
            run(&exists, &doc, path, budget),
            Ok(ScalarValue::boolean(true))
        );
    }
    for path in [
        "strict $[0,$missing] ? (@ == 1)",
        "$[0,$missing] ? (@ == 2)",
    ] {
        assert!(matches!(run(&exists, &doc, path, budget),
            Err(Error::Function(d)) if d.state == sql_error::SqlState::UNDEFINED_OBJECT));
    }
    let expected = postgres_input("[true]".into(), Oid::JSONB, -1).unwrap();
    assert_eq!(
        run(&array, &doc, "exists ($[0,$missing] ? (@ == 1))", budget),
        Ok(expected)
    );
    assert!(matches!(run(&array, &doc, "$[0 to last]", budget),
        Err(Error::Function(d)) if d.state == sql_error::SqlState::OUT_OF_MEMORY));
}

#[test]
fn jsonpath_nested_views_and_keyvalue_share_execution_control() {
    let exists = expression(procedure::JSONB_PATH_EXISTS);
    let array = expression(procedure::JSONB_PATH_QUERY_ARRAY);
    let budget = ExecControl::default().with_memory_budget_bytes(16 * 1024);
    // Input storage belongs to the caller. Only the selected scalar and
    // traversal state need space in the path evaluator.
    let values = vec!["1"; 8192].join(",");
    let deep = format!("{}{}{}", "[".repeat(51), values, "]".repeat(51));
    let path = format!("${} ? (@ == 1)", "[*]".repeat(51));
    assert_eq!(
        run(&exists, &deep, &path, budget),
        Ok(ScalarValue::boolean(true))
    );

    let objects = format!(r#"[{{"a":[{}]}},{{"b":2}}]"#, values);
    let checks = AtomicUsize::new(0);
    let cancel = |_| checks.fetch_add(1, Ordering::Relaxed) >= 4;
    assert_eq!(
        run(
            &array,
            &objects,
            "$[1].keyvalue().id",
            budget.with_cancellation_probe(&cancel)
        ),
        Err(Error::Interrupted(ExecutionInterruption::Cancelled))
    );
    // Querying the second object still requires computing the first one's
    // binary size. A previous interruption must not affect the next call.
    assert_eq!(
        run(&array, &objects, "$[1].keyvalue().key", budget),
        Ok(postgres_input(r#"["b"]"#.into(), Oid::JSONB, -1).unwrap())
    );
    assert_eq!(
        run(
            &array,
            r#"[{"a":1},{"b":2}]"#,
            "$[1,0,1].keyvalue().id",
            budget
        ),
        Ok(postgres_input("[36,12,36]".into(), Oid::JSONB, -1).unwrap())
    );
}

#[test]
fn object_paths_stop_after_a_lax_hit_and_validate_strict_siblings() {
    let exists = expression(procedure::JSONB_PATH_EXISTS);
    let budget = ExecControl::default().with_memory_budget_bytes(16 * 1024);
    let wide = format!(
        "{{{}}}",
        (0..1024)
            .map(|i| format!(r#""k{i}":{i}"#))
            .collect::<Vec<_>>()
            .join(",")
    );
    for path in [
        r#"$.keyvalue().key ? (@ == "k0")"#,
        "$.* ? (@ == 0)",
        "$.** ? (@ == 0)",
    ] {
        assert_eq!(
            run(&exists, &wide, path, budget),
            Ok(ScalarValue::boolean(true)),
            "{path}"
        );
    }
    let doc = format!(r#"{{"a":1,"b":"{}"}}"#, "x".repeat(32768));
    assert_eq!(
        run(&exists, &doc, r#"$.keyvalue().key ? (@ == "a")"#, budget),
        Ok(ScalarValue::boolean(true))
    );
    assert!(
        matches!(run(&exists,&doc,r#"strict $.keyvalue().key ? (@ == "a")"#,budget),
        Err(Error::Function(d)) if d.state == sql_error::SqlState::OUT_OF_MEMORY)
    );
    assert_eq!(
        run(&exists, r#"{"a":1,"b":"bad"}"#, "strict $.*.abs()", budget),
        Ok(ScalarValue::NULL)
    );
    assert_eq!(
        run(&exists, "{}", "$.keyvalue()", budget),
        Ok(ScalarValue::boolean(false))
    );
}

#[test]
fn strings_and_object_offsets_respect_the_execution_control() {
    let array = expression(procedure::JSONB_PATH_QUERY_ARRAY);
    let exists = expression(procedure::JSONB_PATH_EXISTS);
    let budget = ExecControl::default().with_memory_budget_bytes(16 * 1024);
    let long = "A".repeat(65536);
    let key = format!(r#"{{"{long}":1}}"#);
    let text = format!(r#""{long}""#);
    let doc = format!(r#"[{{"a":{text}}}]"#);
    for path in ["$[*].a.lower()", "$[*].a.string()", "$[*].a.btrim()"] {
        assert!(
            matches!(run(&array,&doc,path,budget), Err(Error::Function(d)) if d.state==sql_error::SqlState::OUT_OF_MEMORY),
            "{path}"
        );
    }
    assert_eq!(
        run(&exists, &doc, r#"$[*].a ? (@ == "AA")"#, budget),
        Ok(ScalarValue::boolean(false))
    );
    assert_eq!(
        run(&exists, &key, "$.missing", budget),
        Ok(ScalarValue::boolean(false))
    );
    let escaped = format!(r#"["{}",{{"a":1}}]"#, r"\n".repeat(65536));
    for (doc, path) in [
        (&key, "$.missing"),
        (&key, "$.keyvalue().key"),
        (&escaped, "$[1].keyvalue().id"),
        (&text, "$.upper()"),
    ] {
        let checks = AtomicUsize::new(0);
        let cancel = |_| checks.fetch_add(1, Ordering::Relaxed) >= 4;
        let interrupt = ExecControl::default().with_cancellation_probe(&cancel);
        assert_eq!(
            run(&array, doc, path, interrupt),
            Err(Error::Interrupted(ExecutionInterruption::Cancelled)),
            "{path}"
        );
    }
    // Header + two JEntries + decoded bytes of the first scalar.
    assert_eq!(
        run(&array, &escaped, "$[1].keyvalue().id", budget),
        Ok(postgres_input("[65548]".into(), Oid::JSONB, -1).unwrap())
    );
    assert_eq!(
        run(
            &array,
            r#"{"a\"b":"Hi\nb"}"#,
            r#"$."a\"b".initcap()"#,
            budget
        ),
        Ok(postgres_input(r#"["Hi\nB"]"#.into(), Oid::JSONB, -1).unwrap())
    );
}

#[test]
fn method_arguments_and_live_results_share_the_statement_limit() {
    let array = expression(procedure::JSONB_PATH_QUERY_ARRAY);
    let budget = ExecControl::default().with_memory_budget_bytes(16 * 1024);
    let long = "x".repeat(131072);
    for path in [
        format!(r#"$.replace("z","{long}")"#),
        format!(r#"$.btrim("{long}")"#),
        format!(r#"$.split_part("{long}",1)"#),
    ] {
        assert!(matches!(run(&array, r#""abc""#, &path, budget),
            Err(Error::Function(d)) if d.state == sql_error::SqlState::OUT_OF_MEMORY));
    }
    // A short path can still produce an over-budget replacement.
    let expanding = format!(r#""{}""#, "a".repeat(6000));
    assert!(
        matches!(run(&array, &expanding, r#"$.replace("a","aaaa")"#, budget),
        Err(Error::Function(d)) if d.state == sql_error::SqlState::OUT_OF_MEMORY)
    );

    // Distinct compiled steps must yield their space to live traversal state.
    let chain = format!("${}", ".btrim()".repeat(80));
    assert_eq!(
        run(&array, r#"" x ""#, &chain, budget),
        Ok(postgres_input(r#"["x"]"#.into(), Oid::JSONB, -1).unwrap())
    );
    // The output fits, including when the library would collect all fields.
    let expected = postgres_input(r#"["x"]"#.into(), Oid::JSONB, -1).unwrap();
    for (doc, path) in [
        (
            format!(r#""x,{}""#, ",".repeat(6000)),
            r#"$.split_part(",",1)"#,
        ),
        (format!(r#""{}x""#, " ".repeat(6000)), "$.btrim()"),
        (
            format!(r#""{}x""#, "a".repeat(6000)),
            r#"$.replace("a","")"#,
        ),
    ] {
        assert_eq!(
            run(&array, &doc, path, budget),
            Ok(expected.clone()),
            "{path}"
        );
    }
    let path = format!(r#"$[*].replace("a","{}")"#, "z".repeat(100));
    let rows = format!("[{}]", vec![r#""a""#; 32].join(","));
    let result = format!(
        "[{}]",
        vec![format!(r#""{}""#, "z".repeat(100)); 32].join(",")
    );
    assert_eq!(
        run(&array, &rows, &path, budget),
        Ok(postgres_input(result, Oid::JSONB, -1).unwrap())
    );
}

#[test]
fn long_trim_sets_and_string_scans_yield_to_cancellation() {
    let array = expression(procedure::JSONB_PATH_QUERY_ARRAY);
    let doc = format!(r#""{}""#, "a".repeat(16384));
    let set = "b".repeat(32768);
    for path in [
        format!(r#"$.btrim("{set}a")"#),
        r#"$.split_part("a",-1)"#.to_owned(),
        r#"$.replace("z","x")"#.to_owned(),
    ] {
        // Allow the input decoder to finish. The method itself must yield.
        let checks = AtomicUsize::new(0);
        let cancel = |_| checks.fetch_add(1, Ordering::Relaxed) >= 20;
        let control = ExecControl::default().with_cancellation_probe(&cancel);
        assert_eq!(
            run(&array, &doc, &path, control),
            Err(Error::Interrupted(ExecutionInterruption::Cancelled))
        );
    }
    let path = format!(r#"$.btrim("{set}a界")"#);
    assert_eq!(
        run(&array, r#""界ax界""#, &path, ExecControl::default()),
        Ok(postgres_input(r#"["x"]"#.into(), Oid::JSONB, -1).unwrap())
    );
}
