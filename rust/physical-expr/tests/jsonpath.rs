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
