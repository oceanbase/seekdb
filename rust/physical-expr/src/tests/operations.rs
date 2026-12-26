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
use PhysicalExprKind as Kind;
use sql_types::{FractionalSecondsPrecision, postgres::routines::SessionFunction};

fn text(s: &str) -> ScalarValue {
    postgres::text(s.to_owned())
}

#[test]
fn like_rechecks_pattern_and_escape_on_each_row() {
    let expr = PhysicalExpr::try_new(
        Kind::Like {
            input: PhysicalExpr::input(InputSlot(0), TEXT),
            pattern: PhysicalExpr::input(InputSlot(1), TEXT),
            escape: PhysicalExpr::input(InputSlot(2), TEXT),
            insensitive: true,
            cache: Default::default(),
        },
        BOOLEAN,
    )
    .unwrap();
    let matches = |pattern, escape| expr.evaluate(&[text("ABC_"), text(pattern), text(escape)]);
    assert_eq!(matches("a%!_", "!"), Ok(ScalarValue::boolean(true)));
    assert_eq!(matches("a%!_", "~"), Ok(ScalarValue::boolean(false)));
    assert_eq!(matches("b%", "!"), Ok(ScalarValue::boolean(false)));
    assert_eq!(matches("a%!_", "!"), Ok(ScalarValue::boolean(true)));
}

#[test]
fn quantified_equality_distinguishes_unknown_false_and_later_match() {
    let Kind::Call { function, .. } = test_call(procedure::INT4EQ, [0, 1]) else {
        unreachable!()
    };
    let expr = PhysicalExpr::try_new(
        Kind::ArrayComparison {
            input: PhysicalExpr::input(InputSlot(0), INTEGER),
            array: PhysicalExpr::input(InputSlot(1), Oid::INT4_ARRAY.sql_type()),
            function,
            all: false,
        },
        BOOLEAN,
    )
    .unwrap();
    let any = |array| expr.evaluate(&[ScalarValue::integer(2), text(array)]);
    assert_eq!(any("{1,NULL,2}"), Ok(ScalarValue::boolean(true)));
    assert_eq!(any("{1,NULL}"), Ok(ScalarValue::NULL));
    assert_eq!(any("{}"), Ok(ScalarValue::boolean(false)));
}

#[test]
fn row_null_test_and_extraction_keep_null_fields_and_escaped_text() {
    let row = PhysicalExpr::try_new(
        Kind::Record {
            inputs: vec![
                PhysicalExpr::input(InputSlot(0), INTEGER),
                PhysicalExpr::input(InputSlot(1), TEXT),
            ],
            types: vec![INTEGER, TEXT],
        },
        Oid::RECORD.sql_type(),
    )
    .unwrap();
    let field = PhysicalExpr::try_new(
        Kind::Field {
            input: row.clone(),
            slot: 1,
            ty: TEXT,
        },
        TEXT,
    )
    .unwrap();
    let null = |negated| {
        PhysicalExpr::try_new(
            Kind::RecordNull {
                input: row.clone(),
                negated,
                row_width: Some(2),
            },
            BOOLEAN,
        )
        .unwrap()
    };
    let mixed = [ScalarValue::NULL, text("a,\"b")];
    assert_eq!(field.evaluate(&mixed), Ok(mixed[1].clone()));
    assert_eq!(
        null(false).evaluate(&mixed),
        Ok(ScalarValue::boolean(false))
    );
    assert_eq!(null(true).evaluate(&mixed), Ok(ScalarValue::boolean(false)));
    let empty = [ScalarValue::NULL, ScalarValue::NULL];
    assert_eq!(field.evaluate(&empty), Ok(ScalarValue::NULL));
    assert_eq!(null(false).evaluate(&empty), Ok(ScalarValue::boolean(true)));
}

#[test]
fn invalid_attributes_are_reported_only_for_reached_operands() {
    let truth = PhysicalExpr::try_new(
        Kind::Truth(PhysicalExpr::input(InputSlot(0), INTEGER)),
        BOOLEAN,
    )
    .unwrap();
    let invalid = PhysicalExpr::try_new(
        Kind::InvalidAttribute {
            number: 3,
            current: None,
        },
        BOOLEAN,
    )
    .unwrap();
    let expr = PhysicalExpr::try_new(Kind::Xor(vec![truth.clone(), invalid]), BOOLEAN).unwrap();
    assert_eq!(expr.evaluate(&[ScalarValue::NULL]), Ok(ScalarValue::NULL));
    assert!(
        matches!(expr.evaluate(&[ScalarValue::integer(-1)]), Err(Error::Function(e))
        if e.state == sql_error::SqlState::UNDEFINED_COLUMN && e.message.contains("attribute 3"))
    );
    let inverse = PhysicalExpr::try_new(
        Kind::Xor(vec![
            truth,
            PhysicalExpr::constant(ScalarValue::boolean(true), BOOLEAN),
        ]),
        BOOLEAN,
    )
    .unwrap();
    assert_eq!(
        inverse.evaluate(&[ScalarValue::integer(0)]),
        Ok(ScalarValue::boolean(true))
    );
    assert_eq!(
        inverse.evaluate(&[ScalarValue::integer(-1)]),
        Ok(ScalarValue::boolean(false))
    );
}

#[test]
fn integer_ranges_keep_bound_flags_and_recover_after_invalid_input() {
    let expr = PhysicalExpr::try_new(
        Kind::Range {
            inputs: vec![
                PhysicalExpr::input(InputSlot(0), INTEGER),
                PhysicalExpr::input(InputSlot(1), INTEGER),
                PhysicalExpr::input(InputSlot(2), TEXT),
            ],
        },
        Oid::INT4_RANGE.sql_type(),
    )
    .unwrap();
    let range = |s| expr.evaluate(&[ScalarValue::integer(5), ScalarValue::integer(9), text(s)]);
    assert_eq!(range("[]"), Ok(text("[5,9]")));
    assert!(
        matches!(range("??"),Err(Error::Function(e)) if e.state == sql_error::SqlState::INVALID_PARAMETER_VALUE)
    );
    assert_eq!(range("()"), Ok(text("(5,9)")));
}

#[test]
fn bit_cast_binary_output_and_collation_have_distinct_meanings() {
    let input = PhysicalExpr::input(InputSlot(0), INTEGER);
    let bits = PhysicalExpr::try_new(
        Kind::BinaryCast {
            input: input.clone(),
        },
        Oid::FLOAT4.sql_type(),
    )
    .unwrap();
    let binary = PhysicalExpr::try_new(Kind::ToBinary(input), BYTEA).unwrap();
    assert_eq!(
        bits.evaluate(&[ScalarValue::integer(0x3fc00000)]),
        Ok(ScalarValue::float(1.5))
    );
    let value = binary.evaluate(&[ScalarValue::integer(-42)]).unwrap();
    assert_eq!(value.as_bytes().unwrap(), Some(&b"-42"[..]));
    let ty = SqlType::varchar(4, TextCollation::C);
    let collate = PhysicalExpr::try_new(
        Kind::Collate {
            input: PhysicalExpr::input(InputSlot(0), ty.clone()),
            target: ty.clone(),
        },
        ty,
    )
    .unwrap();
    assert_eq!(collate.evaluate(&[text("表")]), Ok(text("表")));
}

#[test]
fn timestamp_and_session_calls_use_the_current_execution_services() {
    let now = PhysicalExpr::try_new(
        Kind::StatementTimestamp {
            utc: true,
            precision: FractionalSecondsPrecision::new(3).unwrap(),
        },
        Oid::TIMESTAMP.sql_type(),
    )
    .unwrap();
    let setting = PhysicalExpr::try_new(
        Kind::SessionCall {
            function: SessionFunction::CurrentSetting,
            arguments: vec![PhysicalExpr::constant(text("application_name"), TEXT)],
            fields: Box::new([]),
        },
        TEXT,
    )
    .unwrap();
    for (name, micros, expected) in [("one", 1120, 1000), ("two", 2680, 3000)] {
        let get = |function, args: &[ScalarValue]| {
            assert_eq!(function, SessionFunction::CurrentSetting);
            assert_eq!(args, &[text("application_name")]);
            Ok(text(name))
        };
        sql_function::with_relation_context(None, Some(&get), |functions| {
            let state = ExpressionState::default();
            let mut ctx = EvalContext::new(functions, &state, ExecControl::default());
            ctx.statement_timestamp = Some(946_684_800_000_000 + micros);
            assert_eq!(
                now.evaluate_with_context(&[], ctx),
                Ok(ScalarValue::bigint(expected))
            );
            assert_eq!(setting.evaluate_with_context(&[], ctx), Ok(text(name)));
        });
    }
}

#[test]
fn session_calls_observe_each_row_and_respect_strictness() {
    use sql_types::postgres::routines::{RoutineCall, RoutineLanguage};

    let call = |function, arguments| {
        PhysicalExpr::try_new(
            Kind::SessionCall { function, arguments, fields: Box::new([]) },
            TEXT,
        )
        .unwrap()
    };
    let no_args = call(SessionFunction::CurrentSchema, vec![]);
    let unary = |strict| {
        call(
            SessionFunction::Stored(RoutineCall {
                oid: Oid(12345),
                language: RoutineLanguage::Sql,
                strict,
                returns_set: false,
                types: Default::default(),
            }),
            vec![PhysicalExpr::input(InputSlot(0), TEXT)],
        )
    };
    let strict = unary(true);
    let nullable = unary(false);
    let get = |function, args: &[ScalarValue]| match (function, args) {
        (SessionFunction::CurrentSchema, []) => Ok(text("public")),
        (SessionFunction::Stored(routine), [arg]) if arg.is_null() => {
            assert!(!routine.strict);
            Ok(text("missing"))
        }
        (SessionFunction::Stored(_), [arg]) => Ok(arg.clone()),
        _ => panic!("unexpected service call {function:?} with {args:?}"),
    };
    sql_function::with_relation_context(None, Some(&get), |functions| {
        let state = ExpressionState::default();
        let ctx = EvalContext::new(functions, &state, ExecControl::default());
        assert_eq!(no_args.evaluate_with_context(&[], ctx), Ok(text("public")));
        for value in [text("first"), ScalarValue::NULL, text(&"表".repeat(1024))] {
            let row = std::slice::from_ref(&value);
            assert_eq!(strict.evaluate_with_context(row, ctx), Ok(value.clone()));
            let expected = if value.is_null() { text("missing") } else { value.clone() };
            assert_eq!(nullable.evaluate_with_context(row, ctx), Ok(expected));
        }
    });
}
