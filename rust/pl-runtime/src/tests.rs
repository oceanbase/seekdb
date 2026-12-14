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
use crate::compiler::{CompileOptions, PackageCursorLookup, ParameterDefault, SqlArgumentType, SqlOperandContext};
use scalar::{BinaryOp, Comparison, DivisionByZero, LogicalType, PhysicalExprKind, OverflowPolicy};

const COMPILE_OPTIONS: CompileOptions<'static> = CompileOptions {
    overflow: OverflowPolicy::Error,
    no_unsigned_subtraction: false,
    division_by_zero: DivisionByZero::Null,
    div_precision_increment: Some(4),
    invalid_signal_item_code: 0,
    deferred_condition: &|error| {
        use crate::compiler::DeferredStatementError::*;
        let (code, mysql_errno, sqlstate) = match error {
            InactiveResignal => (-9702, 1645, *b"0K000"),
            InactiveStackedDiagnostics => (-5402, 3004, *b"0Z002"),
        };
        Condition { code, mysql_errno, sqlstate, diagnostic_code: None,
            message: Box::new([]), severity: Severity::Error, internal: false }
    },
    connection_collation: Some(scalar::TextCollation::Utf8mb4UnicodeCi),
    local_enum_set: &|_, _| None,
    pad_char_to_full_length: false,
    fractional_seconds_mode: scalar::FractionalSecondsMode::Round,
    date_representation: scalar::DateRepresentation::Epoch,
    convert_real_type_to_decimal: false,
    system_variable_exists: |name| [b"time_zone".as_slice(), b"sql_select_limit", b"autocommit"]
        .iter().any(|setting| name.eq_ignore_ascii_case(setting)),
    session_argument_type: &|_, _| None,
    sql_argument_type: &|_, _, _| None,
    in_trigger: false,
    procedure_lookup: &|_| crate::compiler::ProcedureLookup::Unsupported,
    package_scope: None,
    record_parameters: &[],
    record_types_compatible: &|_, _| false,
};

#[test]
fn numeric_parameter_defaults_keep_exact_values_and_defer_invalid_casts() {
    use crate::compiler::compile_constant_parameter_default;
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::DecimalType;

    let signed = LogicalType::TINYINT;
    let unsigned = LogicalType::UNSIGNED_TINYINT;
    let decimal = LogicalType::decimal(DecimalType::new(5, 2).unwrap());
    let bind = |source: &[u8], logical_type| {
        let parsed = parse(source, SqlMode::default(), ParseMode::PlExpression,
            StackBounds { low: 0, high: usize::MAX }).unwrap();
        compile_constant_parameter_default(parsed.root(), logical_type, false, scalar::DateRepresentation::Epoch)
    };

    assert_eq!(bind(b"-128", signed.clone()), Some(Value::Signed(-128)));
    assert_eq!(bind(b"128", signed.clone()), None);
    assert_eq!(bind(b"255", unsigned.clone()), Some(Value::Unsigned(255)));
    assert_eq!(bind(b"-1", unsigned), None);
    assert_eq!(bind(b"NULL", signed.clone()), Some(Value::Null));
    assert!(matches!(bind(b"1.250", decimal.clone()), Some(Value::Decimal(value)) if value.to_sql_text() == "1.25"));
    assert_eq!(bind(b"1.251", decimal.clone()), None);
    assert_eq!(bind(b"1000", decimal), None);
    assert_eq!(bind(b"1 + 1", signed), None);
}

#[test]
fn floating_and_bit_parameter_defaults_use_the_declared_assignment() {
    use crate::compiler::compile_constant_parameter_default;
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{BitType, FloatingType, FloatingWidth};

    let single = LogicalType::FLOAT;
    let double = LogicalType::DOUBLE;
    let fixed = LogicalType::floating(FloatingType::declare(FloatingWidth::Double, false, 6, Some(2)).unwrap());
    let fixed_single = LogicalType::floating(FloatingType::declare(FloatingWidth::Single, false, 6, Some(2)).unwrap());
    let unsigned = LogicalType::floating(FloatingType::unscaled(FloatingWidth::Double, true));
    let bit8 = LogicalType::bit(BitType::declare(8).unwrap());
    let bit64 = LogicalType::bit(BitType::declare(64).unwrap());
    let bind = |source: &[u8], logical_type| {
        let parsed = parse(source, SqlMode::default(), ParseMode::PlExpression,
            StackBounds { low: 0, high: usize::MAX }).unwrap();
        compile_constant_parameter_default(parsed.root(), logical_type, false, scalar::DateRepresentation::Epoch)
    };

    assert_eq!(bind(b"1.23456789e0", single.clone()), Some(Value::Float32(1.2345679)));
    assert_eq!(bind(b"16777217", single.clone()), Some(Value::Float32(16_777_216.0)));
    assert_eq!(bind(b"2.3", double), Some(Value::Float64(2.3)));
    assert_eq!(bind(b"4.255e0", fixed), Some(Value::Float64(4.25)));
    assert_eq!(bind(b"4.255e0", fixed_single), Some(Value::Float32(4.26)));
    assert_eq!(bind(b"1e39", single), None);
    assert_eq!(bind(b"-1.5e0", unsigned), None);
    assert_eq!(bind(b"b'10000001'", bit8.clone()), Some(Value::Bit(129)));
    assert_eq!(bind(b"X'00FE'", bit8.clone()), Some(Value::Bit(254)));
    assert_eq!(bind(b"18446744073709551615", bit64.clone()), Some(Value::Bit(u64::MAX)));
    assert_eq!(bind(b"256", bit8), None);
    assert_eq!(bind(b"-1", bit64), None);
}

#[test]
fn enum_set_parameter_defaults_use_the_declared_label_order_and_collation() {
    use crate::compiler::{compile_enum_set_parameter_default, equivalent_enum_set_parameter_defaults};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{EnumSetKind, EnumSetType, TextCollation};

    let ci = TextCollation::Utf8mb4GeneralCi;
    let binary = TextCollation::Utf8mb4Bin;
    let domain = |kind, labels: &[&[u8]], collation| {
        EnumSetType::new(kind, labels.iter().map(|&label| Arc::from(label)).collect(), collation).unwrap()
    };
    let forward = domain(EnumSetKind::Enum, &[b"z", b"a", b""], ci);
    let reverse = domain(EnumSetKind::Enum, &[b"a", b"z", b""], ci);
    let exact = domain(EnumSetKind::Enum, &[b"z", b"a", b""], binary);
    let members = domain(EnumSetKind::Set, &[b"z", b"a", b""], ci);
    let parse_default = |source: &[u8]| {
        parse(source, SqlMode::default(), ParseMode::PlExpression,
            StackBounds { low: 0, high: usize::MAX }).unwrap()
    };
    let bind = |source: &[u8], domain: &EnumSetType, source_collation| {
        compile_enum_set_parameter_default(parse_default(source).root(), domain, source_collation)
    };
    let same_default = |header: &[u8], body: &[u8], domain: &EnumSetType| {
        equivalent_enum_set_parameter_defaults(
            parse_default(header).root(), parse_default(body).root(), domain, Some(ci),
        )
    };

    assert_eq!(bind(b"'A'", &forward, Some(binary)), Some(Value::Enum(2)));
    assert_eq!(bind(b"('A')", &reverse, Some(ci)), Some(Value::Enum(1)));
    assert_eq!(bind(b"'A'", &exact, Some(ci)), None);
    assert_eq!(bind(b"''", &forward, Some(ci)), Some(Value::Enum(3)));
    assert_eq!(bind(b"2", &reverse, None), Some(Value::Enum(2)));
    assert_eq!(bind(b"'A,z'", &members, Some(ci)), Some(Value::Set(3)));
    assert_eq!(bind(b"4", &members, None), Some(Value::Set(4)));
    assert_eq!(bind(b"NULL", &members, None), Some(Value::Null));
    assert_eq!(bind(b"'z'", &forward, None), None);
    assert_eq!(bind(b"'unknown'", &forward, Some(ci)), None);
    assert_eq!(bind(b"'z,unknown'", &members, Some(ci)), None);
    assert_eq!(bind(b"4", &forward, Some(ci)), None);
    assert!(same_default(b"'A'", b"'a'", &forward));
    assert!(!same_default(b"'A'", b"'a'", &exact));
    assert!(same_default(b"'a,z'", b"'z,a'", &members));
    assert!(!same_default(b"'a'", b"'z'", &forward));
    assert!(!same_default(b"'unknown'", b"'unknown'", &forward));
}

#[test]
fn parameter_defaults_use_the_domain_owned_by_the_logical_type() {
    use crate::compiler::{compile_parameter_default, equivalent_parameter_defaults, CompiledParameterDefault};
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{DateRepresentation, EnumSetKind, EnumSetType, TextCollation};

    let literal = |source: &[u8]| {
        parse(source, SqlMode::default(), ParseMode::PlExpression,
            StackBounds { low: 0, high: usize::MAX }).unwrap()
    };
    let domain = |kind, collation| {
        let labels = [b"z", b"a"].map(|label| Arc::from(label.as_slice())).to_vec();
        LogicalType::enum_set(EnumSetType::new(kind, labels, collation).unwrap())
    };
    let lower = literal(b"'a'");
    let upper = literal(b"'A'");
    let category = domain(EnumSetKind::Enum, TextCollation::Utf8mb4GeneralCi);
    let case_sensitive = domain(EnumSetKind::Enum, TextCollation::Utf8mb4Bin);
    let members = domain(EnumSetKind::Set, TextCollation::Utf8mb4GeneralCi);
    let bind = |source: &[u8], target| {
        compile_parameter_default(literal(source).root(), target, true, DateRepresentation::Epoch,
            &|_| false, &|_| false)
    };
    assert_eq!(bind(b"'A'", category.clone()), Some(CompiledParameterDefault::Constant(Value::Enum(2))));
    assert_eq!(bind(b"'a,z'", members.clone()), Some(CompiledParameterDefault::Constant(Value::Set(3))));
    assert!(equivalent_parameter_defaults(lower.root(), upper.root(), category));
    assert!(!equivalent_parameter_defaults(lower.root(), upper.root(), case_sensitive));
    assert!(equivalent_parameter_defaults(literal(b"'z,a'").root(), literal(b"'a,z'").root(), members));
}

#[test]
fn string_parameter_defaults_use_character_or_byte_width_and_keep_literal_bytes() {
    use crate::compiler::compile_constant_parameter_default;
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{BinaryStringType, CharacterType, CollationCoercibility, TextCollation, TextType};

    let text = TextType::utf8mb4(TextCollation::Utf8mb4Bin, CollationCoercibility::Implicit);
    let chars = CharacterType { max_chars: 3, text };
    let bytes = BinaryStringType { max_bytes: 3, coercibility: CollationCoercibility::Implicit };
    let bind = |source: &str, logical_type, source_is_utf8| {
        let parsed = parse(
            source.as_bytes(),
            SqlMode::default(),
            ParseMode::PlExpression,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .unwrap();
        compile_constant_parameter_default(
            parsed.root(),
            logical_type,
            source_is_utf8,
            scalar::DateRepresentation::Epoch,
        )
    };

    assert_eq!(bind("'é猫x'", LogicalType::varchar(chars), true), Some(Value::Text(Arc::from("é猫x".as_bytes()), text)));
    assert_eq!(bind("'é猫x'", LogicalType::varchar(chars), false), None);
    assert_eq!(bind("'ab '", LogicalType::char(chars), true), Some(Value::Text(Arc::from(&b"ab "[..]), text)));
    assert_eq!(bind("'é猫x '", LogicalType::char(chars), true), None);
    assert_eq!(bind("'é'", LogicalType::varbinary(bytes), true), Some(Value::Binary(Arc::from("é".as_bytes()))));
    assert_eq!(bind("'é'", LogicalType::varbinary(bytes), false), None);
    assert_eq!(bind("'é猫'", LogicalType::varbinary(bytes), true), None);
    assert_eq!(bind("X'00FF'", LogicalType::binary(bytes), false), Some(Value::Binary(Arc::from(&[0, 255][..]))));
    assert_eq!(bind("b'0000000011111111'", LogicalType::varbinary(bytes), false), Some(Value::Binary(Arc::from(&[0, 255][..]))));
    assert_eq!(bind("X'00010203'", LogicalType::binary(bytes), true), None);
}

#[test]
fn temporal_parameter_defaults_round_and_keep_the_declared_date_representation() {
    use crate::compiler::compile_constant_parameter_default;
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{
        CalendarDate, CalendarDateTime, DateRepresentation, FractionalSecondsPrecision,
        Temporal, TemporalType,
    };

    let bind = |source: &[u8], temporal_type, dates| {
        let parsed = parse(source, SqlMode::default(), ParseMode::PlExpression,
            StackBounds { low: 0, high: usize::MAX }).unwrap();
        compile_constant_parameter_default(parsed.root(), LogicalType::temporal(temporal_type), true, dates)
    };
    let calendar = DateRepresentation::Calendar;
    let epoch = DateRepresentation::Epoch;
    let millis = FractionalSecondsPrecision::new(3).unwrap();
    let date = CalendarDate { year: 2024, month: 2, day: 29 };
    assert_eq!(bind(b"DATE '2024-02-29'", TemporalType::Date, calendar), Some(Value::Temporal(Temporal::CalendarDate(date))));
    assert_eq!(bind(b"'2024-02-29'", TemporalType::Date, epoch), Some(Value::Temporal(Temporal::Date(Some(19782)))));
    assert_eq!(bind(b"'2023-02-29'", TemporalType::Date, calendar), None);
    assert_eq!(bind(b"'0000-00-00'", TemporalType::Date, epoch), None);
    let midnight = b"'1999-12-31 23:59:59.9995'";
    let new_year = CalendarDateTime {
        date: CalendarDate { year: 2000, month: 1, day: 1 },
        ..CalendarDateTime::default()
    };
    assert_eq!(bind(midnight, TemporalType::DateTime(millis), calendar), Some(Value::Temporal(Temporal::CalendarDateTime(new_year))));
    assert_eq!(bind(midnight, TemporalType::DateTime(millis), epoch), Some(Value::Temporal(Temporal::DateTime(Some(946_684_800_000_000)))));
    assert_eq!(bind(b"'9999-12-31 23:59:59.9995'", TemporalType::DateTime(millis), calendar), None);
    assert_eq!(bind(b"'-01:02:03.4565'", TemporalType::Time(millis), epoch), Some(Value::Temporal(Temporal::Time(-3_723_456_000))));
    assert_eq!(bind(b"'839:00:00'", TemporalType::Time(millis), epoch), None);
    assert_eq!(bind(b"2024", TemporalType::Year, epoch), Some(Value::Temporal(Temporal::Year(2024))));
    assert_eq!(bind(b"2156", TemporalType::Year, epoch), None);
}

#[test]
fn timestamp_parameter_defaults_keep_the_callers_time_zone() {
    use crate::compiler::{CompiledParameterDefault, compile_parameter_default};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{DateRepresentation, FractionalSecondsPrecision, TemporalType};

    let timestamp = LogicalType::temporal(TemporalType::Timestamp(FractionalSecondsPrecision::new(3).unwrap()));
    let bind = |source: &[u8], source_is_utf8| {
        let parsed = parse(source, SqlMode::default(), ParseMode::PlExpression,
            StackBounds { low: 0, high: usize::MAX }).unwrap();
        compile_parameter_default(parsed.root(), timestamp.clone(), source_is_utf8, DateRepresentation::Epoch, &|_| false, &|_| false)
    };
    for source in [
        b"'2024-02-29 23:59:59.123'".as_slice(),
        b"(TIMESTAMP '2024-02-29 23:59:59.123')",
        b"'9999-01-01 00:00:00.000'",
    ] {
        assert_eq!(bind(source, true), Some(CompiledParameterDefault::SqlExpression));
    }
    assert_eq!(bind(b"'2023-02-29 00:00:00.000'", true), None);
    assert_eq!(bind(b"CURRENT_TIMESTAMP(3)", true), Some(CompiledParameterDefault::SqlExpression));
    assert_eq!(bind(b"'2024-02-29 23:59:59.123'", false), None);
    assert_eq!(bind(b"NULL", true), Some(CompiledParameterDefault::Constant(Value::Null)));
}

#[test]
fn package_default_expressions_resolve_without_a_pl_scope() {
    use crate::compiler::{CompiledParameterDefault, compile_parameter_default};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::DateRepresentation;

    let integer = LogicalType::INTEGER;
    let bind_with_shadow = |source: &str, shadow: Option<&str>| {
        let parsed = parse(source.as_bytes(), SqlMode::default(), ParseMode::PlExpression,
            StackBounds { low: 0, high: usize::MAX }).unwrap();
        compile_parameter_default(parsed.root(), integer.clone(), true, DateRepresentation::Epoch,
            &|name| name.eq_ignore_ascii_case("auto_increment_increment"),
            &|name| shadow.is_some_and(|shadow| name.eq_ignore_ascii_case(shadow)))
    };
    let bind = |source| bind_with_shadow(source, None);
    for source in [
        "2 + 3 * 4",
        "IF(1, 17, 1 / 0)",
        "CASE WHEN 1 > 0 THEN (7 / 8) + 1 ELSE 2 END",
        "CURRENT_TIMESTAMP(3)",
        "CURRENT_DATE",
        "CURRENT_TIME(2)",
        "ABS(-7)",
        "ROUND(ABS(-7), 1)",
        "LOWER(CONCAT('ABC','D'))",
        "IFNULL(17, 1 / 0)",
    ] {
        assert_eq!(bind(source), Some(CompiledParameterDefault::SqlExpression), "{source}");
    }
    for source in [
        "@v + 1",
        "IF(1, 17, @v)",
        "@v",
        "-(@v)",
        "@@auto_increment_increment",
        "@@LOCAL.auto_increment_increment",
        "@@GLOBAL.auto_increment_increment",
        "COALESCE(@v, 4)",
    ] {
        assert_eq!(bind(source), Some(CompiledParameterDefault::VariableExpression), "{source}");
    }
    for (source, count, reads_variables) in [
        ("catalog_fn(3)", 1, false),
        ("catalog_database.catalog_fn(ABS(-7))", 1, false),
        ("user_package.f(1)", 1, false),
        ("catalog_database.user_package.f()", 1, false),
        ("catalog_database.user_package.f(NULL)", 1, false),
        ("catalog_fn(3) + 1", 1, false),
        ("catalog_fn(@v)", 1, true),
        ("catalog_fn(@@LOCAL.auto_increment_increment)", 1, true),
        ("catalog_fn(other_fn(1))", 2, false),
        ("IF(1, catalog_fn(@v), other_fn(1))", 2, true),
        ("SIN(1) + catalog_fn(7)", 2, false),
    ] {
        assert_eq!(
            bind(source), Some(CompiledParameterDefault::StoredFunctionExpression { count, reads_variables }), "{source}",
        );
    }
    for source in [
        "v + 1",
        "@@unknown_pl_session_setting + 1",
        "(@v := 1)",
        "IF(1, 17, v)",
        "catalog_fn(v)",
        "catalog_fn(@@unknown_pl_session_setting)",
        "ABS(1, 2)",
        "ROUND()",
        "'x'",
    ] {
        assert_eq!(bind(source), None, "{source}");
    }
    assert_eq!(bind_with_shadow("ROUND(ABS(-7), 1)", Some("abs")), None);
    assert_eq!(bind_with_shadow("local_fn(3)", Some("local_fn")), None);
    assert_eq!(bind_with_shadow("user_package.f(1)", Some("user_package")), None);
    assert_eq!(bind_with_shadow("catalog_database.user_package.f()", Some("catalog_database")), None);
}

#[test]
fn package_default_comparison_preserves_expression_structure() {
    use crate::compiler::equivalent_parameter_defaults;
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{DecimalType, FractionalSecondsPrecision, TemporalType};

    let integer = LogicalType::INTEGER;
    let decimal = LogicalType::decimal(DecimalType::new(8, 3).unwrap());
    let timestamp = LogicalType::temporal(TemporalType::Timestamp(FractionalSecondsPrecision::new(3).unwrap()));
    let matches = |header: &str, body: &str, logical_type| {
        let parse_expr = |source: &str| {
            parse(source.as_bytes(), SqlMode::default(), ParseMode::PlExpression,
                StackBounds { low: 0, high: usize::MAX }).unwrap()
        };
        equivalent_parameter_defaults(parse_expr(header).root(), parse_expr(body).root(), logical_type)
    };
    assert!(matches("3", "((3))", integer.clone()));
    assert!(matches("1 + 2", "(1) + (2)", integer.clone()));
    assert!(matches("1.250", "(1.25)", decimal.clone()));
    assert!(matches("CURRENT_TIMESTAMP(3)", "NOW(3)", timestamp.clone()));
    assert!(!matches("1 + 2", "3", integer.clone()));
    assert!(!matches("1.250", "1.251", decimal));
    assert!(!matches("CURRENT_TIMESTAMP(3)", "NOW(2)", timestamp));
    assert!(!matches("1 + (2 * 3)", "(1 + 2) * 3", integer));
}

#[test]
fn stored_body_rejects_nested_create_without_binding_its_return() {
    use crate::compiler::{CompileError, compile_routine};
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    for (source, expected) in [
        (b"CREATE FUNCTION inner_f() RETURNS DOUBLE RETURN 2.3".as_slice(), true),
        (b"CREATE PROCEDURE inner_p() SET @nested_result=1".as_slice(), true),
        (b"RETURN 2.3".as_slice(), false),
    ] {
        let parsed = parse(
            source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
        ).unwrap_or_else(|_| panic!("stored body should parse"));
        let result = compile_routine(parsed.root(), source, &[], None, COMPILE_OPTIONS);
        if expected {
            assert!(matches!(result, Err(CompileError::NestedRoutineDefinition)));
        } else {
            assert!(matches!(result, Err(CompileError::ReturnOutsideFunction)));
        }
    }
}

#[test]
fn compiled_temporal_assignments_preserve_the_value_domain_and_use_routine_precision() {
    use crate::compiler::{CompileError, Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{
        CalendarDate, CalendarDateTime, FractionalSecondsMode, FractionalSecondsPrecision,
        Temporal, TemporalType,
    };

    let precision = |digits| FractionalSecondsPrecision::new(digits).unwrap();
    let temporal = Value::Temporal;
    let run = |source: &str, from, to, mode, value| {
        let parsed = parse(
            source.as_bytes(),
            SqlMode::default(),
            ParseMode::Routine,
            StackBounds { low: 0, high: usize::MAX },
        ).unwrap_or_else(|_| panic!("{source} should parse"));
        let body = compile_routine(
            parsed.root(), source.as_bytes(),
            &[Parameter { name: b"input_value", logical_type: LogicalType::temporal(from), output: false }],
            Some(LogicalType::temporal(to)), CompileOptions { fractional_seconds_mode: mode, ..COMPILE_OPTIONS },
        )?.unwrap();
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![value]).unwrap();
        let Event::Complete(Ok(completion)) = runtime.step(frame, 100).unwrap() else {
            panic!("{source} should complete without host SQL");
        };
        let Return::Value(value) = completion.returned else {
            panic!("{source} should return a value");
        };
        Ok(value)
    };

    use FractionalSecondsMode::{Round, Truncate};
    let clock = "BEGIN DECLARE v TIME(3) DEFAULT input_value; SET v=input_value; RETURN v; END";
    for (mode, input, expected) in [
        (Round, 1_123_500, 1_124_000),
        (Round, -1_123_500, -1_123_000),
        (Truncate, -1_123_999, -1_123_000),
        (Round, 3_016_799_999_500, 3_016_800_000_000),
    ] {
        assert_eq!(run(
            clock, TemporalType::Time(precision(6)), TemporalType::Time(precision(3)),
            mode, temporal(Temporal::Time(input)),
        ).unwrap(), temporal(Temporal::Time(expected)));
    }
    let date = CalendarDate { year: 2026, month: 2, day: 31 };
    let invalid_midnight = CalendarDateTime {
        date, hour: 23, minute: 59, second: 59, microsecond: 500_000,
    };
    let rounded_midnight = CalendarDateTime {
        date: CalendarDate { year: 2026, month: 3, day: 1 },
        ..CalendarDateTime::default()
    };
    let max_date = CalendarDate { year: 9999, month: 12, day: 31 };
    for (mode, value, expected) in [
        (Round, temporal(Temporal::CalendarDateTime(invalid_midnight)),
            temporal(Temporal::CalendarDateTime(rounded_midnight))),
        (Truncate, temporal(Temporal::CalendarDateTime(invalid_midnight)),
            temporal(Temporal::CalendarDateTime(CalendarDateTime { microsecond: 0, ..invalid_midnight }))),
        (Round, temporal(Temporal::CalendarDateTime(CalendarDateTime { date: max_date, ..invalid_midnight })), Value::Null),
        (Truncate, temporal(Temporal::DateTime(Some(-500_000))), temporal(Temporal::DateTime(Some(0)))),
        (Round, temporal(Temporal::DateTime(None)), temporal(Temporal::DateTime(None))),
        (Round, Value::Null, Value::Null),
    ] {
        assert_eq!(run(
            "BEGIN DECLARE v DATETIME(0); SET v=input_value; RETURN v; END",
            TemporalType::DateTime(precision(6)), TemporalType::DateTime(precision(0)), mode, value,
        ).unwrap(), expected);
    }
    for (declaration, temporal_type, value) in [
        ("DATE", TemporalType::Date, temporal(Temporal::CalendarDate(date))),
        ("YEAR(2)", TemporalType::Year, temporal(Temporal::Year(2155))),
    ] {
        let source = format!("BEGIN DECLARE v {declaration} DEFAULT input_value; RETURN v; END");
        assert_eq!(run(&source, temporal_type, temporal_type, Round, value.clone()).unwrap(), value);
    }
    assert_eq!(run(
        "RETURN input_value", TemporalType::Timestamp(precision(6)), TemporalType::Timestamp(precision(0)),
        Round, temporal(Temporal::Timestamp(Some(2_147_483_647_500_000))),
    ).unwrap(), temporal(Temporal::Timestamp(Some(2_147_483_648_000_000))));
    assert!(matches!(run(
        "BEGIN DECLARE v TIME(7); RETURN v; END",
        TemporalType::Time(precision(6)), TemporalType::Time(precision(0)), Round, Value::Null,
    ), Err(CompileError::TemporalPrecisionTooLarge { name, precision: 7 }) if name == b"v"));
}

#[test]
fn compiled_temporal_choices_keep_null_and_only_convert_the_selected_value() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{
        CalendarDate, CalendarDateTime, FractionalSecondsPrecision,
        Temporal, TemporalType,
    };

    let precise = FractionalSecondsPrecision::new(6).unwrap();
    let coarse = FractionalSecondsPrecision::new(3).unwrap();
    let date_time = LogicalType::temporal(TemporalType::DateTime(precise));
    let day = LogicalType::DATE;
    let clock = LogicalType::temporal(TemporalType::Time(precise));
    let narrow_clock = LogicalType::temporal(TemporalType::Time(coarse));
    let integer = LogicalType::BIGINT;
    let program = |source: &[u8], params: &[Parameter<'_>], result| {
        let parsed = parse(
            source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
        ).unwrap_or_else(|_| panic!("stored function should parse"));
        Arc::new(compile_routine(parsed.root(), source, params, Some(result), COMPILE_OPTIONS)
            .unwrap().unwrap().program.unwrap())
    };
    let run = |program: &Arc<Program>, values| {
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::clone(program), values).unwrap();
        let Event::Complete(Ok(result)) = runtime.step(frame, 100).unwrap() else {
            panic!("the selected branch should return without host SQL");
        };
        result.returned
    };
    let width = program(
        b"RETURN IFNULL(a, CASE WHEN flag * flag = 1 THEN b ELSE NULL END)",
        &[
            Parameter { name: b"a", logical_type: clock, output: false },
            Parameter { name: b"b", logical_type: narrow_clock.clone(), output: false },
            Parameter { name: b"flag", logical_type: integer, output: false },
        ],
        narrow_clock,
    );
    for (values, expected) in [
        (vec![Value::Temporal(Temporal::Time(-1_123_500)), Value::Null, Value::Signed(i64::MAX)],
            Value::Temporal(Temporal::Time(-1_123_000))),
        (vec![Value::Null, Value::Temporal(Temporal::Time(3_000)), Value::Signed(1)],
            Value::Temporal(Temporal::Time(3_000))),
        (vec![Value::Null, Value::Null, Value::Signed(0)], Value::Null),
    ] {
        assert_eq!(run(&width, values), Return::Value(expected));
    }

    let calendar_date = CalendarDate { year: 2026, month: 0, day: 15 };
    let midnight = CalendarDateTime { date: calendar_date, ..CalendarDateTime::default() };
    for source in [
        b"RETURN CASE a WHEN b THEN c ELSE COALESCE(a,c) END".as_slice(),
        b"RETURN COALESCE(CASE WHEN a = c THEN b END, a, c)".as_slice(),
    ] {
        let mixed = program(
            source,
            &[
                Parameter { name: b"a", logical_type: day.clone(), output: false },
                Parameter { name: b"b", logical_type: date_time.clone(), output: false },
                Parameter { name: b"c", logical_type: day.clone(), output: false },
            ],
            date_time.clone(),
        );
        for (input, expected) in [
            (Value::Temporal(Temporal::CalendarDate(calendar_date)),
                Value::Temporal(Temporal::CalendarDateTime(midnight))),
            (Value::Temporal(Temporal::Date(None)), Value::Temporal(Temporal::DateTime(None))),
            (Value::Temporal(Temporal::Date(Some(-1))), Value::Temporal(Temporal::DateTime(Some(-86_400_000_000)))),
            (Value::Null, Value::Null),
        ] {
            assert_eq!(run(&mixed, vec![input, Value::Null, Value::Null]), Return::Value(expected));
        }
    }
}

#[test]
fn compiled_civil_time_conversions_preserve_dates_and_cast_precision() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{
        CalendarDate, CalendarDateTime, FractionalSecondsMode, FractionalSecondsPrecision,
        Temporal, TemporalType,
    };

    let source = b"BEGIN
        DECLARE d DATE DEFAULT input_value;
        SET day_out = CAST(input_value AS DATE);
        SET assigned_clock = input_value;
        SET cast_clock = CAST(input_value AS TIME(3));
        SET same_midnight = d IN (input_value, NULL) AND input_value BETWEEN d AND input_value;
      END";
    let temporal = LogicalType::temporal;
    let precise = FractionalSecondsPrecision::new(6).unwrap();
    let coarse = FractionalSecondsPrecision::new(3).unwrap();
    let day = temporal(TemporalType::Date);
    let clock = temporal(TemporalType::Time(coarse));
    let parameters = [
        Parameter { name: b"input_value", logical_type: temporal(TemporalType::DateTime(precise)), output: false },
        Parameter { name: b"day_out", logical_type: day, output: true },
        Parameter { name: b"assigned_clock", logical_type: clock.clone(), output: true },
        Parameter { name: b"cast_clock", logical_type: clock, output: true },
        Parameter { name: b"same_midnight", logical_type: LogicalType::BIGINT, output: true },
    ];
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored procedure should parse"));
    let program = Arc::new(compile_routine(
        parsed.root(), source, &parameters, None,
        CompileOptions { fractional_seconds_mode: FractionalSecondsMode::Truncate, ..COMPILE_OPTIONS },
    ).unwrap().unwrap().program.unwrap());
    let date = CalendarDate { year: 2024, month: 2, day: 31 };
    let calendar = Temporal::CalendarDateTime(CalendarDateTime {
        date, hour: 23, minute: 59, second: 59, microsecond: 999_999,
    });
    for (value, expected) in [
        (Temporal::DateTime(Some(-1)), Temporal::Date(Some(-1))),
        (calendar, Temporal::CalendarDate(date)),
    ] {
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::clone(&program), vec![Value::Temporal(value)]).unwrap();
        let Event::Complete(Ok(result)) = runtime.step(frame, 100).unwrap() else {
            panic!("typed civil time conversions should complete without host SQL");
        };
        assert_eq!(result.outputs, [
            Value::Temporal(expected),
            Value::Temporal(Temporal::Time(86_399_999_000)),
            Value::Temporal(Temporal::Time(86_400_000_000)),
            Value::Null,
        ]);
    }

    let mut runtime = Runtime::default();
    let frame = runtime.enter(program, vec![Value::Temporal(Temporal::DateTime(None))]).unwrap();
    let Event::Complete(Ok(result)) = runtime.step(frame, 100).unwrap() else {
        panic!("zero date-time should be converted as a temporal value");
    };
    assert_eq!(result.outputs, [
        Value::Temporal(Temporal::Date(None)),
        Value::Temporal(Temporal::Time(0)),
        Value::Temporal(Temporal::Time(0)),
        Value::Signed(1),
    ]);
}

#[test]
fn timestamp_conversion_reacquires_the_time_zone_after_sql() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{
        CalendarDate, CalendarDateTime, DateRepresentation, FractionalSecondsPrecision,
        Temporal, EvalContext, TemporalType, TimestampTimeZone,
    };

    struct Offset(i32);
    impl TimestampTimeZone for Offset {
        fn offset_at_utc(&self, _: i64) -> Result<i32, row_data::Error> {
            Ok(self.0)
        }
        fn offset_at_local(&self, _: i64) -> Result<i32, row_data::Error> {
            Ok(self.0)
        }
    }

    let source = b"BEGIN
        DECLARE marker BIGINT;
        SET original=stamp;
        SELECT 1 INTO marker;
        SET shifted=stamp;
        SET round_trip=shifted;
      END";
    let precision = FractionalSecondsPrecision::new(6).unwrap();
    let timestamp = LogicalType::temporal(TemporalType::Timestamp(precision));
    let datetime = LogicalType::temporal(TemporalType::DateTime(precision));
    let parameters = [
        Parameter { name: b"stamp", logical_type: timestamp.clone(), output: false },
        Parameter { name: b"original", logical_type: datetime.clone(), output: true },
        Parameter { name: b"shifted", logical_type: datetime, output: true },
        Parameter { name: b"round_trip", logical_type: timestamp, output: true },
    ];
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX })
        .unwrap_or_else(|_| panic!("stored procedure should parse"));
    let utc = 84_600_123_456;
    let stamp = Value::Temporal(Temporal::Timestamp(Some(utc)));
    let local_calendar = |day, hour, minute| Temporal::CalendarDateTime(CalendarDateTime {
        date: CalendarDate { year: 1970, month: 1, day },
        hour, minute, second: 0, microsecond: 123_456,
    });
    for (date_representation, before, after) in [
        (DateRepresentation::Epoch, Temporal::DateTime(Some(utc)), Temporal::DateTime(Some(104_400_123_456))),
        (DateRepresentation::Calendar, local_calendar(1, 23, 30), local_calendar(2, 5, 0)),
    ] {
        let body = compile_routine(
            parsed.root(), source, &parameters, None,
            CompileOptions { date_representation, ..COMPILE_OPTIONS },
        ).unwrap().unwrap();
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![stamp.clone()]).unwrap();
        let request = loop {
            let context = EvalContext { time_zone: Some(&Offset(0)), ..EvalContext::default() };
            match runtime.step_with_context(frame, 100, context).unwrap() {
                Event::CheckStatus => {}
                Event::Sql(request) => break request,
                event => panic!("expected SQL request, got {event:?}"),
            }
        };
        runtime.resume(request.id, SqlReply::Values(vec![Value::Signed(1)]), WarningWindow::default()).unwrap();
        let context = EvalContext { time_zone: Some(&Offset(19_800)), ..EvalContext::default() };
        let Event::Complete(Ok(result)) = runtime.step_with_context(frame, 100, context).unwrap() else {
            panic!("temporal conversions should complete after the host reply");
        };
        assert_eq!(result.outputs, vec![Value::Temporal(before), Value::Temporal(after), stamp.clone()]);
    }
}

#[test]
fn local_timestamp_gap_respects_calendar_conversion_mode() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{
        CalendarDate, CalendarDateTime, Error, FractionalSecondsPrecision, Temporal,
        EvalContext, TemporalType, TimestampTimeZone,
    };

    struct Gap;
    impl TimestampTimeZone for Gap {
        fn offset_at_utc(&self, _: i64) -> Result<i32, row_data::Error> {
            Ok(0)
        }
        fn offset_at_local(&self, _: i64) -> Result<i32, row_data::Error> {
            Err(row_data::Error::InvalidTemporal)
        }
    }

    let source = b"RETURN local_time";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX })
        .unwrap_or_else(|_| panic!("stored function should parse"));
    let precision = FractionalSecondsPrecision::new(6).unwrap();
    let parameter = Parameter {
        name: b"local_time",
        logical_type: LogicalType::temporal(TemporalType::DateTime(precision)),
        output: false,
    };
    let return_type = Some(LogicalType::temporal(TemporalType::Timestamp(precision)));
    let local = 9_000_123_456;
    let calendar = Temporal::CalendarDateTime(CalendarDateTime {
        date: CalendarDate { year: 1970, month: 1, day: 1 },
        hour: 2, minute: 30, second: 0, microsecond: 123_456,
    });
    for (input, overflow, expected) in [
        (calendar, OverflowPolicy::Error, Err(Fault::Scalar(Error::InvalidTemporal))),
        (calendar, OverflowPolicy::Clamp, Ok(Return::Value(Value::Temporal(Temporal::Timestamp(Some(local)))))),
        (Temporal::DateTime(Some(local)), OverflowPolicy::Clamp, Err(Fault::Scalar(Error::InvalidTemporal))),
    ] {
        let body = compile_routine(
            parsed.root(), source, std::slice::from_ref(&parameter), return_type.clone(),
            CompileOptions { overflow, ..COMPILE_OPTIONS },
        ).unwrap().unwrap();
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![Value::Temporal(input)]).unwrap();
        let context = EvalContext { time_zone: Some(&Gap), ..EvalContext::default() };
        let Event::Complete(result) = runtime.step_with_context(frame, 100, context).unwrap() else {
            panic!("time-zone conversion should complete without host SQL");
        };
        assert_eq!(result.map(|output| output.returned), expected);
    }
}

#[test]
fn timestamp_choices_compare_each_pair_in_the_legacy_domain() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{
        CalendarDate, CalendarDateTime, DateRepresentation, FractionalSecondsPrecision,
        Temporal, EvalContext, TemporalType, TimestampTimeZone,
    };

    struct FallBack;
    impl TimestampTimeZone for FallBack {
        fn offset_at_utc(&self, seconds: i64) -> Result<i32, row_data::Error> {
            Ok(if seconds < 1_730_613_600 { -14_400 } else { -18_000 })
        }
        fn offset_at_local(&self, _: i64) -> Result<i32, row_data::Error> {
            Err(row_data::Error::InvalidTemporal)
        }
    }

    let precise = FractionalSecondsPrecision::new(6).unwrap();
    let timestamp = LogicalType::temporal(TemporalType::Timestamp(precise));
    let datetime = LogicalType::temporal(TemporalType::DateTime(precise));
    let integer = LogicalType::BIGINT;
    let parameters = [
        Parameter { name: b"a", logical_type: timestamp.clone(), output: false },
        Parameter { name: b"b", logical_type: timestamp, output: false },
        Parameter { name: b"wall", logical_type: datetime, output: false },
    ];
    let local = CalendarDateTime {
        date: CalendarDate { year: 2024, month: 11, day: 3 },
        hour: 1, minute: 30, second: 0, microsecond: 123_456,
    };
    let run = |source: &[u8], wall, expected| {
        let parsed = parse(
            source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
        ).unwrap_or_else(|_| panic!("stored function should parse"));
        let options = CompileOptions { date_representation: DateRepresentation::Calendar, ..COMPILE_OPTIONS };
        let body = compile_routine(parsed.root(), source, &parameters, Some(integer.clone()), options).unwrap().unwrap();
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![
            Value::Temporal(Temporal::Timestamp(Some(1_730_611_800_123_456))),
            Value::Temporal(Temporal::Timestamp(Some(1_730_615_400_123_456))),
            wall,
        ]).unwrap();
        let context = EvalContext { time_zone: Some(&FallBack), ..EvalContext::default() };
        let Event::Complete(Ok(result)) = runtime.step_with_context(frame, 100, context).unwrap() else {
            panic!("the selected temporal comparison should complete without SQL");
        };
        assert_eq!(result.returned, Return::Value(expected));
    };
    let wall = Value::Temporal(Temporal::CalendarDateTime(local));
    for (source, expected) in [
        (b"RETURN a=b".as_slice(), 0),
        (b"RETURN a=wall AND b=wall", 1),
        (b"RETURN a IN (b,wall)", 1),
        (b"RETURN a BETWEEN b AND wall", 1),
        (b"RETURN CASE a WHEN b THEN 11 WHEN wall THEN 22 ELSE 33 END", 22),
        (b"BEGIN CASE a WHEN b THEN RETURN 11; WHEN wall THEN RETURN 22; ELSE RETURN 33; END CASE; END", 22),
    ] {
        run(source, wall.clone(), Value::Signed(expected));
    }
    run(b"RETURN a IN (b,wall)", Value::Null, Value::Null);
    run(
        b"RETURN a IN (wall,b)",
        Value::Temporal(Temporal::CalendarDateTime(CalendarDateTime { hour: 0, ..local })),
        Value::Signed(0),
    );
}

#[test]
fn unused_record_arguments_preserve_the_positions_of_scalar_parameters() {
    use crate::compiler::{Parameter, RecordParameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let logical_type = LogicalType::BIGINT;
    let scalar_parameters = [
        Parameter { name: b"initial", logical_type: logical_type.clone(), output: false },
        Parameter { name: b"amount", logical_type, output: true },
    ];
    let records = [
        RecordParameter { position: 1, name: b"incoming", table_id: 41 },
        RecordParameter { position: 3, name: b"prior", table_id: 41 },
    ];
    let options = CompileOptions { record_parameters: &records, ..COMPILE_OPTIONS };
    let parse_body = |source| {
        parse(source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX }).unwrap()
    };
    let source = b"SET amount=initial+2";
    let syntax = parse_body(source);
    let body = compile_routine(syntax.root(), source, &scalar_parameters, None, options).unwrap().unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![
        Value::Signed(5), Value::Null, Value::Null, Value::Null,
    ]).unwrap();
    let Event::Complete(result) = runtime.step(frame, 100).unwrap() else {
        panic!("the scalar assignment should complete in Rust");
    };
    assert_eq!(result.unwrap().outputs, [Value::Signed(7)]);

    let source = b"SET amount=INCOMING.amount";
    let syntax = parse_body(source);
    assert!(compile_routine(syntax.root(), source, &scalar_parameters, None, options).unwrap().is_none());
}

#[test]
fn sql_source_qualifiers_do_not_access_same_named_record_parameters() {
    use crate::compiler::{compile_routine, Parameter, RecordParameter};
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let records = [RecordParameter { position: 1, name: b"incoming", table_id: 31 }];
    let parameters = [Parameter {
        name: b"result", logical_type: LogicalType::BIGINT, output: true,
    }];
    let options = CompileOptions { record_parameters: &records, ..COMPILE_OPTIONS };
    for (source, supported) in [
        ("SELECT incoming.amount INTO result FROM balances AS incoming", true),
        ("SELECT incoming.amount INTO result FROM incoming", true),
        ("SELECT incoming.amount INTO result FROM balances AS b JOIN incoming ON incoming.id=b.id", true),
        ("SELECT incoming.amount INTO result FROM incoming AS other JOIN balances AS incoming ON incoming.id=other.id", true),
        ("SELECT (SELECT incoming.amount FROM balances AS incoming) INTO result", true),
        ("SELECT (SELECT incoming.amount) INTO result FROM balances AS incoming", true),
        ("SELECT nested.amount INTO result FROM balances AS incoming JOIN LATERAL (SELECT incoming.amount) AS nested ON TRUE", true),
        ("SELECT (SELECT nested.amount FROM (SELECT incoming.amount) AS nested) INTO result FROM balances AS incoming", true),
        ("SELECT (WITH t AS (SELECT incoming.amount) SELECT amount FROM t) INTO result FROM balances AS incoming", true),
        ("UPDATE balances AS incoming SET incoming.amount=incoming.amount+1 WHERE EXISTS (SELECT 1 FROM marks WHERE marks.id=incoming.id)", true),
        ("DELETE incoming FROM balances AS incoming JOIN marks ON marks.id=incoming.id WHERE incoming.amount=1", true),
        ("INSERT INTO incoming(id,incoming) SELECT id,incoming.amount FROM balances AS incoming", true),
        ("INSERT INTO incoming VALUES(1,2) ON DUPLICATE KEY UPDATE amount=incoming.amount+1", true),
        ("INSERT INTO target SELECT id,amount FROM balances AS incoming ON DUPLICATE KEY UPDATE amount=incoming.amount+1", true),
        ("INSERT INTO target VALUES(1,2) AS incoming ON DUPLICATE KEY UPDATE amount=(SELECT incoming.amount)+1", true),
        ("INSERT INTO incoming SELECT id,incoming.amount FROM balances AS other ON DUPLICATE KEY UPDATE amount=incoming.amount+1", false),
        ("INSERT INTO target VALUES(1,incoming.amount) AS incoming ON DUPLICATE KEY UPDATE amount=incoming.amount+1", false),
        ("INSERT INTO target SET id=1,amount=incoming.amount AS incoming ON DUPLICATE KEY UPDATE amount=incoming.amount+1", false),
        ("UPDATE balances AS other SET amount=incoming.amount", false),
        ("DELETE FROM balances AS other WHERE incoming.amount=1", false),
        ("INSERT INTO incoming(id,incoming) SELECT id,incoming.amount FROM balances AS other", false),
        ("SELECT nested.amount INTO result FROM balances AS incoming JOIN (SELECT incoming.amount) AS nested ON TRUE", false),
        ("SELECT nested.amount INTO result FROM LATERAL (SELECT incoming.amount) AS nested JOIN balances AS incoming ON TRUE", false),
        ("WITH t AS (SELECT incoming.amount) SELECT t.amount INTO result FROM t JOIN balances AS incoming ON TRUE", false),
        ("SELECT incoming.amount INTO result FROM (SELECT incoming.amount FROM balances AS incoming) AS nested", false),
        ("SELECT incoming INTO result FROM balances AS incoming", false),
        ("SET result=incoming.amount", false),
    ] {
        let bytes = source.as_bytes();
        let syntax = parse(bytes, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX })
            .unwrap();
        let compiled = compile_routine(syntax.root(), bytes, &parameters, None, options).unwrap();
        if supported {
            let body = compiled.unwrap();
            let [command] = body.sql_commands.as_slice() else { panic!("expected one query") };
            assert!(command.sql.windows(b"incoming.amount".len()).any(|word| word == b"incoming.amount"));
            assert!(command.inputs.is_empty());
        } else {
            assert!(compiled.is_none());
        }
    }
}

#[test]
fn trigger_call_binds_a_whole_row_by_formal_position() {
    use crate::compiler::{
        compile_trigger, CommandKind, ProcedureCall, ProcedureLookup, ProcedureMode, ProcedureParameter,
        ProcedureParameterType, ProcedureTarget,
    };
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let lookup = |_: &parser::Node| ProcedureLookup::Found {
        procedure: ProcedureTarget::CatalogPackageMember { package: 19, slot: 3, version: 4 },
        parameters: vec![
            ProcedureParameter {
                name: b"row_value".to_vec(), mode: ProcedureMode::In, default_argument: ParameterDefault::None,
                parameter_type: ProcedureParameterType::Record { table_id: 31, accepts_old: false, accepts_new: true },
            },
            ProcedureParameter {
                name: b"answer".to_vec(), mode: ProcedureMode::Out, default_argument: ParameterDefault::None,
                parameter_type: ProcedureParameterType::Scalar(LogicalType::BIGINT),
            },
        ],
    };
    let options = CompileOptions { in_trigger: true, procedure_lookup: &lookup, ..COMPILE_OPTIONS };
    for (spelling, supported) in [("NEW", true), ("OLD", false)] {
        let sql = format!("CALL target.receive(answer=>@answer,row_value=>{spelling})");
        let source = sql.as_bytes();
        let syntax = parse(source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX })
            .unwrap();
        let compiled = compile_trigger(syntax.root(), source, &[], 4, options).unwrap();
        if supported {
            let body = compiled.unwrap();
            let [call] = body.sql_commands.as_slice() else { panic!("expected one CALL") };
            assert!(matches!(&call.kind, CommandKind::Call(ProcedureCall::Invoke {
                record_arguments, variable_arguments, ..
            }) if matches!(record_arguments.as_slice(), [argument] if argument.index == 0 && argument.parameter == 1)
                && matches!(variable_arguments.as_slice(), [argument] if argument.index == 1 && argument.write_back)));
        } else {
            assert!(compiled.is_none());
        }
    }
}

#[test]
fn package_call_forwards_a_record_parameter_by_its_own_slot() {
    use crate::compiler::{
        compile_routine, CommandKind, Parameter, ProcedureCall, ProcedureLookup, ProcedureMode,
        ProcedureParameter, ProcedureParameterType, ProcedureTarget, RecordParameter,
    };
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let source = b"CALL receive(answer=>amount, incoming=>incoming)";
    let syntax = parse(source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX })
        .unwrap();
    let logical_type = LogicalType::BIGINT;
    let parameters = [Parameter { name: b"amount", logical_type: logical_type.clone(), output: true }];
    let records = [RecordParameter { position: 1, name: b"incoming", table_id: 31 }];
    for (table_id, supported) in [(31, true), (97, true), (17, false)] {
        let procedure = if table_id == 31 {
            ProcedureTarget::PackageMember { slot: 3 }
        } else {
            ProcedureTarget::CatalogPackageMember { package: 19, slot: 3, version: 4 }
        };
        let lookup = |_: &parser::Node| ProcedureLookup::Found {
            procedure,
            parameters: vec![
                ProcedureParameter {
                    name: b"incoming".to_vec(), mode: ProcedureMode::In, default_argument: ParameterDefault::None,
                    parameter_type: ProcedureParameterType::Record { table_id, accepts_old: false, accepts_new: false },
                },
                ProcedureParameter {
                    name: b"answer".to_vec(), mode: ProcedureMode::Out, default_argument: ParameterDefault::None,
                    parameter_type: ProcedureParameterType::Scalar(logical_type.clone()),
                },
            ],
        };
        let options = CompileOptions {
            procedure_lookup: &lookup,
            record_parameters: &records,
            record_types_compatible: &|source, target| (source, target) == (31, 97),
            ..COMPILE_OPTIONS
        };
        let compiled = compile_routine(syntax.root(), source, &parameters, None, options).unwrap();
        if supported {
            let body = compiled.unwrap();
            let [call] = body.sql_commands.as_slice() else { panic!("expected one CALL") };
            assert!(matches!(&call.kind, CommandKind::Call(ProcedureCall::Invoke { record_arguments, .. })
                if matches!(record_arguments.as_slice(), [argument] if argument.index == 0 && argument.parameter == 1)));
        } else {
            assert!(compiled.is_none());
        }
    }
}

#[test]
fn package_overload_prefers_the_declared_record_type_to_a_structural_cast() {
    use crate::compiler::{
        compile_routine, CommandKind, CompileError, PackageScope, ProcedureCall, ProcedureLookup,
        ProcedureMode, ProcedureParameter, ProcedureParameterType, ProcedureSignature, ProcedureTarget, RecordParameter,
    };
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let source = b"CALL choose_row(incoming=>actual)";
    let syntax = parse(source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX })
        .unwrap();
    let records = [RecordParameter { position: 0, name: b"actual", table_id: 31 }];
    for (formal_types, expected) in [([97, 31], Some(31)), ([17, 97], Some(97)), ([97, 101], None)] {
        let lookup = |_: &parser::Node| {
            ProcedureLookup::Overloads(formal_types.into_iter().map(|table_id| ProcedureSignature {
                name: b"choose_row".to_vec(),
                target: ProcedureTarget::PackageMember { slot: table_id },
                parameters: vec![ProcedureParameter {
                    name: b"incoming".to_vec(), mode: ProcedureMode::In, default_argument: ParameterDefault::None,
                    parameter_type: ProcedureParameterType::Record { table_id, accepts_old: false, accepts_new: false },
                }],
            }).collect())
        };
        let options = CompileOptions {
            procedure_lookup: &lookup,
            package_scope: Some(PackageScope {
                name_exists: &|_| false, variable: &|_| None, cursor: &|_| PackageCursorLookup::Missing, can_cast: &|_, _| false,
            }),
            record_parameters: &records,
            record_types_compatible: &|from, to| from == 31 && matches!(to, 97 | 101),
            ..COMPILE_OPTIONS
        };
        let compiled = compile_routine(syntax.root(), source, &[], None, options);
        if let Some(expected) = expected {
            let body = compiled.unwrap().unwrap();
            let [call] = body.sql_commands.as_slice() else { panic!("expected one CALL") };
            assert!(matches!(&call.kind, CommandKind::Call(ProcedureCall::Invoke {
                procedure: ProcedureTarget::PackageMember { slot }, ..
            }) if *slot == expected));
        } else {
            assert!(matches!(compiled, Err(CompileError::AmbiguousPackageCall { .. })));
        }
    }
}

#[test]
fn package_overload_ranks_only_the_defaults_it_uses() {
    use crate::compiler::{
        compile_routine, CommandKind, CompileError, PackageScope, Parameter, ProcedureCall,
        ProcedureLookup, ProcedureMode, ProcedureParameter, ProcedureParameterType, ProcedureSignature,
        ProcedureTarget,
    };
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let date = LogicalType::DATE;
    let integer = LogicalType::BIGINT;
    let parameters = [Parameter { name: b"stamp", logical_type: date.clone(), output: false }];
    for (source, second_default, expected) in [
        ("CALL choose()", ParameterDefault::Exact, Some(2)),
        ("CALL choose(payload=>stamp)", ParameterDefault::Exact, Some(1)),
        ("CALL choose()", ParameterDefault::RequiresCast, None),
    ] {
        let lookup = |_: &parser::Node| {
            ProcedureLookup::Overloads([
                (1, date.clone(), ParameterDefault::RequiresCast),
                (2, integer.clone(), second_default),
            ].map(|(slot, logical_type, default_argument)| ProcedureSignature {
                name: b"choose".to_vec(),
                target: ProcedureTarget::PackageMember { slot },
                parameters: vec![ProcedureParameter {
                    name: b"payload".to_vec(),
                    mode: ProcedureMode::In,
                    parameter_type: ProcedureParameterType::Scalar(logical_type),
                    default_argument,
                }],
            }).into())
        };
        let options = CompileOptions {
            procedure_lookup: &lookup,
            package_scope: Some(PackageScope {
                name_exists: &|_| false, variable: &|_| None, cursor: &|_| PackageCursorLookup::Missing, can_cast: &|_, _| true,
            }),
            ..COMPILE_OPTIONS
        };
        let bytes = source.as_bytes();
        let syntax = parse(bytes, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX })
            .unwrap();
        let compiled = compile_routine(syntax.root(), bytes, &parameters, None, options);
        if let Some(expected) = expected {
            let body = compiled.unwrap().unwrap();
            let [call] = body.sql_commands.as_slice() else { panic!("expected one CALL") };
            assert!(matches!(&call.kind, CommandKind::Call(ProcedureCall::Invoke {
                procedure: ProcedureTarget::PackageMember { slot }, ..
            }) if *slot == expected));
        } else {
            assert!(matches!(compiled, Err(CompileError::AmbiguousPackageCall { .. })));
        }
    }
}

#[test]
fn package_overload_uses_the_sql_type_of_session_arguments() {
    use crate::compiler::{
        compile_routine, CommandKind, PackageScope, ProcedureCall, ProcedureLookup, ProcedureMode,
        ProcedureParameter, ProcedureParameterType, ProcedureSignature, ProcedureTarget, VariableArgumentScope,
    };
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let date = LogicalType::DATE;
    let integer = LogicalType::UNSIGNED_BIGINT;
    let lookup = |_: &parser::Node| {
        ProcedureLookup::Overloads([(1, date.clone()), (2, integer.clone())].map(|(slot, logical_type)| ProcedureSignature {
            name: b"choose".to_vec(),
            target: ProcedureTarget::PackageMember { slot },
            parameters: vec![ProcedureParameter {
                name: b"payload".to_vec(),
                mode: ProcedureMode::In,
                parameter_type: ProcedureParameterType::Scalar(logical_type),
                default_argument: ParameterDefault::None,
            }],
        }).into())
    };
    let options = CompileOptions {
        procedure_lookup: &lookup,
        session_argument_type: &|name, scope| match (name, scope) {
            (b"value_in", VariableArgumentScope::User) => Some(SqlArgumentType::Scalar(date.clone())),
            (b"sql_select_limit", VariableArgumentScope::GlobalSystem) => Some(SqlArgumentType::Scalar(integer.clone())),
            _ => None,
        },
        package_scope: Some(PackageScope {
            name_exists: &|_| false, variable: &|_| None, cursor: &|_| PackageCursorLookup::Missing, can_cast: &|_, _| true,
        }),
        ..COMPILE_OPTIONS
    };
    for (source, expected) in [("CALL choose(@value_in)", 1), ("CALL choose(@@global.sql_select_limit)", 2)] {
        let bytes = source.as_bytes();
        let syntax = parse(bytes, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX })
            .unwrap();
        let body = compile_routine(syntax.root(), bytes, &[], None, options).unwrap().unwrap();
        let [call] = body.sql_commands.as_slice() else { panic!("expected one CALL") };
        assert!(matches!(&call.kind, CommandKind::Call(ProcedureCall::Invoke {
            procedure: ProcedureTarget::PackageMember { slot }, variable_arguments, ..
        }) if *slot == expected && variable_arguments.len() == 1));
    }
}

#[test]
fn package_call_binds_session_arguments_with_and_without_defaults() {
    use crate::compiler::{
        compile_routine, CommandKind, Parameter, ProcedureCall, ProcedureLookup, ProcedureMode,
        ProcedureParameter, ProcedureParameterType, ProcedureTarget, VariableArgumentScope,
    };
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let logical_type = LogicalType::BIGINT;
    let lookup = |_: &parser::Node| ProcedureLookup::Found {
        procedure: ProcedureTarget::CatalogPackageMember { package: 2, slot: 3, version: 4 },
        parameters: [
            (b"value_in".as_slice(), ProcedureMode::In, ParameterDefault::None),
            (b"answer", ProcedureMode::Out, ParameterDefault::None),
            (b"optional", ProcedureMode::In, ParameterDefault::Exact),
        ].into_iter().map(|(name, mode, default_argument)| ProcedureParameter {
            name: name.to_vec(), mode, parameter_type: ProcedureParameterType::Scalar(logical_type.clone()), default_argument,
        }).collect(),
    };
    let options = CompileOptions { procedure_lookup: &lookup, ..COMPILE_OPTIONS };
    let parameters = [Parameter { name: b"answer", logical_type: logical_type.clone(), output: true }];
    for (source, expected_scope, host_default) in [
        ("CALL fill(answer=>@answer,value_in=>@source)", Some(VariableArgumentScope::User), true),
        ("CALL fill(answer=>@answer,value_in=>@@session.sql_select_limit)", Some(VariableArgumentScope::SessionSystem), true),
        ("CALL fill(answer=>@answer,value_in=>@source,optional=>9)", Some(VariableArgumentScope::User), false),
        ("CALL fill(answer=>@answer,value_in=>@@session.sql_select_limit,optional=>9)", Some(VariableArgumentScope::SessionSystem), false),
        ("CALL fill(7,answer)", None, false),
    ] {
        let bytes = source.as_bytes();
        let syntax = parse(bytes, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX })
            .unwrap();
        let body = compile_routine(syntax.root(), bytes, &parameters, None, options).unwrap().unwrap();
        let [call] = body.sql_commands.as_slice() else { panic!("expected one CALL") };
        let CommandKind::Call(ProcedureCall::Invoke { variable_arguments, host_defaults, .. }) = &call.kind else {
            panic!("expected a bound procedure");
        };
        let expected_defaults: &[usize] = if host_default { &[2] } else { &[] };
        assert_eq!(host_defaults, expected_defaults);
        if let Some(scope) = expected_scope {
            assert!(matches!(variable_arguments.as_slice(), [input, output]
                if input.index == 0 && input.scope == scope && !input.write_back
                && output.index == 1 && output.scope == VariableArgumentScope::User && output.write_back));
        } else {
            assert!(variable_arguments.is_empty());
        }
    }
}

#[test]
fn enum_set_call_marks_only_omitted_arguments_for_defaults() {
    use crate::compiler::{
        compile_routine, CommandKind, ProcedureCall, ProcedureLookup, ProcedureMode, ProcedureParameter,
        ProcedureParameterType, ProcedureTarget,
    };
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let lookup = |_: &parser::Node| ProcedureLookup::Found {
        procedure: ProcedureTarget::CatalogPackageMember { package: 2, slot: 3, version: 4 },
        parameters: [b"category".as_slice(), b"members"].into_iter().map(|name| ProcedureParameter {
            name: name.to_vec(),
            mode: ProcedureMode::In,
            parameter_type: ProcedureParameterType::EnumSet,
            default_argument: ParameterDefault::Exact,
        }).collect(),
    };
    let options = CompileOptions { procedure_lookup: &lookup, ..COMPILE_OPTIONS };
    for (source, markers) in [
        (b"CALL report_values()".as_slice(), &[0, 1][..]),
        (b"CALL report_values(members=>NULL)", &[0][..]),
        (b"CALL report_values(NULL,NULL)", &[][..]),
    ] {
        let syntax = parse(source, SqlMode::default(), ParseMode::Routine,
            StackBounds { low: 0, high: usize::MAX }).unwrap();
        let compiled = compile_routine(syntax.root(), source, &[], None, options).unwrap().unwrap();
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![]).unwrap();
        if !markers.is_empty() {
            assert!(matches!(runtime.step(frame, 100), Ok(Event::ClearDiagnostics)));
        }
        let request = run_to_query(&mut runtime, frame);
        let CommandKind::Call(ProcedureCall::Invoke { host_defaults, .. }) =
            &compiled.sql_commands[request.command as usize].kind
        else {
            panic!("expected a procedure call");
        };
        assert_eq!(host_defaults, markers);
        assert_eq!(request.bindings, [Value::Null, Value::Null]);
    }
}

#[test]
fn package_call_uses_host_sql_inputs_and_omitted_defaults() {
    use crate::compiler::{
        compile_routine, CommandKind, PackageScope, Parameter, ProcedureCall, ProcedureLookup, ProcedureMode,
        ProcedureParameter, ProcedureParameterType, ProcedureTarget,
    };
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let logical_type = LogicalType::BIGINT;
    let lookup = |_: &parser::Node| ProcedureLookup::Found {
        procedure: ProcedureTarget::CatalogPackageMember { package: 2, slot: 3, version: 4 },
        parameters: [
            (b"value_in".as_slice(), ProcedureMode::In, ParameterDefault::None),
            (b"answer", ProcedureMode::Out, ParameterDefault::None),
            (b"optional", ProcedureMode::In, ParameterDefault::Exact),
        ].into_iter().map(|(name, mode, default_argument)| ProcedureParameter {
            name: name.to_vec(), mode, parameter_type: ProcedureParameterType::Scalar(logical_type.clone()), default_argument,
        }).collect(),
    };
    let options = CompileOptions {
        procedure_lookup: &lookup,
        package_scope: Some(PackageScope {
            name_exists: &|name| name == b"sql_adjust",
            variable: &|_| None,
            cursor: &|_| PackageCursorLookup::Missing, can_cast: &|_, _| true,
        }),
        sql_argument_type: &|sql, _, _| {
            if sql.starts_with(b"REPEAT(") {
                Some(SqlArgumentType::HostOnly)
            } else {
                matches!(sql, b"sql_adjust(?)" | b"`other_db`.`sql_adjust`(?)"
                    | b"sql_adjust(?)+other_db.sql_adjust(?)"
                    | b"other_db.other_pkg.sql_adjust(?)")
                    .then_some(SqlArgumentType::Scalar(logical_type.clone()))
            }
        },
        ..COMPILE_OPTIONS
    };
    let parameters = [
        Parameter { name: b"delta", logical_type: logical_type.clone(), output: false },
        Parameter { name: b"answer", logical_type: logical_type.clone(), output: true },
    ];
    for (source, query, input_count) in [
        ("CALL fill(answer=>answer,value_in=>@value+delta)", false, 1),
        ("CALL fill((SELECT delta),answer)", true, 1),
        ("CALL fill(REPEAT(@value,delta),answer)", false, 1),
        ("CALL fill(sql_adjust(delta),answer)", false, 1),
        ("CALL fill(`other_db`.`sql_adjust`(delta),answer)", false, 1),
        ("CALL fill(sql_adjust(delta)+other_db.sql_adjust(delta),answer)", false, 2),
        ("CALL fill(other_db.other_pkg.sql_adjust(delta),answer)", false, 1),
    ] {
        let bytes = source.as_bytes();
        let syntax = parse(bytes, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX })
            .unwrap();
        let body = compile_routine(syntax.root(), bytes, &parameters, None, options).unwrap().unwrap();
        let [call] = body.sql_commands.as_slice() else { panic!("expected one CALL") };
        let CommandKind::Call(ProcedureCall::Invoke { expression_arguments, host_defaults, .. }) = &call.kind else {
            panic!("expected a bound procedure");
        };
        assert_eq!(host_defaults, &[2]);
        assert!(matches!(expression_arguments.as_slice(), [input]
            if input.index == 0 && input.is_query == query && input.input_count == input_count));
    }
}

#[test]
fn package_overload_ranks_sql_inputs_by_the_host_result_type() {
    use crate::compiler::{
        compile_routine, CommandKind, PackageScope, Parameter, ProcedureCall, ProcedureLookup, ProcedureMode,
        ProcedureParameter, ProcedureParameterType, ProcedureSignature, ProcedureTarget,
    };
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{
        CharacterType, CollationCoercibility, TextCollation, TextType,
    };

    let integer = LogicalType::BIGINT;
    let text = LogicalType::varchar(CharacterType {
        max_chars: 40,
        text: TextType::utf8mb4(TextCollation::Utf8mb4UnicodeCi, CollationCoercibility::Implicit),
    });
    let lookup = |_: &parser::Node| {
        ProcedureLookup::Overloads(
            [(1, integer.clone()), (2, text.clone())]
                .map(|(slot, logical_type)| ProcedureSignature {
                    name: b"choose".to_vec(),
                    target: ProcedureTarget::PackageMember { slot },
                    parameters: vec![ProcedureParameter {
                        name: b"payload".to_vec(),
                        mode: ProcedureMode::In,
                        parameter_type: ProcedureParameterType::Scalar(logical_type),
                        default_argument: ParameterDefault::None,
                    }],
                })
                .into(),
        )
    };
    let options = CompileOptions {
        procedure_lookup: &lookup,
        sql_argument_type: &|sql, inputs, operand| {
            assert_eq!(inputs, std::slice::from_ref(&integer));
            let is_query = operand == SqlOperandContext::Query;
            assert_eq!(sql.starts_with(b"SELECT "), is_query);
            Some(if sql.starts_with(b"REPEAT(@value,") {
                SqlArgumentType::HostOnly
            } else {
                SqlArgumentType::Scalar(
                    if is_query || sql.starts_with(b"REPEAT(") { text.clone() } else { integer.clone() }
                )
            })
        },
        package_scope: Some(PackageScope {
            name_exists: &|_| false, variable: &|_| None, cursor: &|_| PackageCursorLookup::Missing, can_cast: &|_, _| true,
        }),
        ..COMPILE_OPTIONS
    };
    let parameters = [Parameter { name: b"delta", logical_type: integer.clone(), output: false }];
    for (source, expected) in [
        ("CALL choose(@value+delta)", Some(1)),
        ("CALL choose((SELECT delta))", Some(2)),
        ("CALL choose(REPEAT('a',delta))", Some(2)),
        ("CALL choose(REPEAT(@value,delta))", None),
    ] {
        let bytes = source.as_bytes();
        let syntax = parse(bytes, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX })
            .unwrap();
        let body = compile_routine(syntax.root(), bytes, &parameters, None, options).unwrap();
        let Some(expected) = expected else {
            assert!(body.is_none(), "a host-only SQL type cannot rank overloads");
            continue;
        };
        let body = body.unwrap();
        let [call] = body.sql_commands.as_slice() else { panic!("expected one CALL") };
        assert!(matches!(&call.kind, CommandKind::Call(ProcedureCall::Invoke {
            procedure: ProcedureTarget::PackageMember { slot }, expression_arguments, ..
        }) if *slot == expected && expression_arguments.len() == 1));
    }
}

#[test]
fn package_overload_uses_decimal_int_cast_rules_for_sql_arguments() {
    use crate::compiler::{
        CommandKind, PackageScope, Parameter, ProcedureCall, ProcedureLookup, ProcedureMode,
        ProcedureParameter, ProcedureParameterType, ProcedureSignature, ProcedureTarget, compile_routine,
    };
    use sql_decimal::DecimalType;
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let decimal = DecimalType::new(14, 6).unwrap();
    let integer = LogicalType::BIGINT;
    let lookup = |_: &parser::Node| {
        ProcedureLookup::Overloads(
            [(1, LogicalType::decimal(decimal)), (2, integer.clone())]
                .map(|(slot, logical_type)| ProcedureSignature {
                    name: b"choose".to_vec(),
                    target: ProcedureTarget::PackageMember { slot },
                    parameters: vec![ProcedureParameter {
                        name: b"payload".to_vec(),
                        mode: ProcedureMode::In,
                        parameter_type: ProcedureParameterType::Scalar(logical_type),
                        default_argument: ParameterDefault::None,
                    }],
                })
                .into(),
        )
    };
    let targets = std::cell::RefCell::new(Vec::new());
    let can_cast = |source, target| {
        assert!(matches!(source, SqlArgumentType::DecimalInt));
        targets.borrow_mut().push(target);
        true
    };
    let options = CompileOptions {
        procedure_lookup: &lookup,
        sql_argument_type: &|sql, inputs, context| {
            assert_eq!(context, SqlOperandContext::CallExpression);
            assert_eq!(sql, b"CAST(?/3 + ? AS DECIMAL(14,6))");
            assert_eq!(inputs, &[integer.clone(), integer.clone()]);
            Some(SqlArgumentType::DecimalInt)
        },
        session_argument_type: &|name, scope| {
            assert_eq!(name, b"amount");
            assert_eq!(scope, crate::compiler::VariableArgumentScope::User);
            Some(SqlArgumentType::DecimalInt)
        },
        package_scope: Some(PackageScope {
            name_exists: &|_| false, variable: &|_| None, cursor: &|_| PackageCursorLookup::Missing, can_cast: &can_cast,
        }),
        ..COMPILE_OPTIONS
    };
    let parameters = [Parameter { name: b"amount", logical_type: integer.clone(), output: false }];
    for (source, host_expression) in [
        ("CALL choose(payload=>CAST(amount/3 + amount AS DECIMAL(14,6)))", true),
        ("CALL choose(payload=>@amount)", false),
    ] {
        let source = source.as_bytes();
        let syntax = parse(source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX })
            .unwrap();
        let body = compile_routine(syntax.root(), source, &parameters, None, options).unwrap().unwrap();
        let [call] = body.sql_commands.as_slice() else { panic!("expected one CALL") };
        let CommandKind::Call(ProcedureCall::Invoke {
            procedure: ProcedureTarget::PackageMember { slot: 1 }, expression_arguments, variable_arguments, ..
        }) = &call.kind else { panic!("expected the decimal overload") };
        if host_expression {
            assert_eq!(expression_arguments[0].input_count, 2);
        } else {
            assert_eq!(variable_arguments[0].name, b"amount");
            assert!(!variable_arguments[0].write_back);
        }
        assert_eq!(*targets.borrow(), [LogicalType::decimal(decimal), integer.clone()]);
        targets.borrow_mut().clear();
    }
}

#[test]
fn computed_enum_call_binds_a_double_before_formal_conversion() {
    use crate::compiler::{compile_routine, CommandKind, Parameter, ProcedureCall, ProcedureLookup,
        ProcedureMode, ProcedureParameter, ProcedureParameterType, ProcedureTarget};
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{EnumSetKind, EnumSetType, TextCollation};

    let integer = LogicalType::BIGINT;
    let category = LogicalType::enum_set(EnumSetType::new(EnumSetKind::Enum, vec![Arc::from(&b"a"[..]), Arc::from(&b"z"[..])],
        TextCollation::Utf8mb4GeneralCi).unwrap());
    let procedure = ProcedureTarget::CatalogPackageMember { package: 12, slot: 9, version: 51 };
    let lookup = |_: &parser::Node| ProcedureLookup::Found {
        procedure,
        parameters: [
            (b"amount".as_slice(), ProcedureMode::In),
            (b"result", ProcedureMode::Out),
        ]
        .into_iter()
        .map(|(name, mode)| ProcedureParameter {
            name: name.to_vec(),
            mode,
            parameter_type: ProcedureParameterType::Scalar(integer.clone()),
            default_argument: ParameterDefault::None,
        })
        .collect(),
    };
    let params = [
        Parameter { name: b"category", logical_type: category, output: false },
        Parameter { name: b"result", logical_type: integer.clone(), output: true },
    ];
    let source = b"BEGIN CALL destination.save_value(result=>result,amount=>COALESCE(category+2,8)*3); END";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let body = compile_routine(parsed.root(), source, &params, None, CompileOptions {
        procedure_lookup: &lookup, ..COMPILE_OPTIONS
    }).unwrap().unwrap();
    let [call] = body.sql_commands.as_slice() else { panic!("expected a single nested call") };
    assert!(matches!(&call.kind, CommandKind::Call(ProcedureCall::Invoke {
        procedure: target, expression_arguments, output_arguments, ..
    }) if *target == procedure && expression_arguments.is_empty()
        && output_arguments.len() == 1 && output_arguments[0].index == 1));
    let program = Arc::new(body.program.unwrap());
    for (category, amount) in [(Value::Enum(2), 12), (Value::Null, 24)] {
        let mut runtime = Runtime::default();
        let frame = runtime.enter(program.clone(), vec![category, Value::Null]).unwrap();
        assert!(matches!(runtime.step(frame, 100), Ok(Event::ClearDiagnostics)));
        let request = run_to_query(&mut runtime, frame);
        assert_eq!(request.bindings, [Value::Float64(f64::from(amount)), Value::Null]);
        runtime.resume(request.id, SqlReply::Values(vec![Value::Signed(i64::from(amount))]),
            WarningWindow::default()).unwrap();
        assert!(matches!(runtime.step(frame, 100), Ok(Event::Complete(Ok(Completion { outputs, .. })))
            if outputs == [Value::Signed(i64::from(amount))]));
    }
}

#[test]
fn computed_enum_call_binds_session_operand_by_direction_and_keeps_default() {
    use crate::compiler::{compile_routine, CommandKind, Parameter, ProcedureCall, ProcedureLookup,
        ProcedureMode, ProcedureParameter, ProcedureParameterType, ProcedureTarget, VariableArgumentScope};
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{EnumSetKind, EnumSetType, TextCollation};

    let integer = LogicalType::BIGINT;
    let category = LogicalType::enum_set(EnumSetType::new(EnumSetKind::Enum, vec![Arc::from(&b"a"[..]), Arc::from(&b"z"[..])],
        TextCollation::Utf8mb4GeneralCi).unwrap());
    let procedure = ProcedureTarget::CatalogPackageMember { package: 12, slot: 9, version: 51 };
    let params = [Parameter { name: b"category", logical_type: category, output: false }];
    let source = b"BEGIN CALL destination.save_value(result=>@destination,amount=>category+4); END";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    for mode in [ProcedureMode::In, ProcedureMode::Out, ProcedureMode::InOut] {
        let lookup = |_: &parser::Node| ProcedureLookup::Found {
            procedure,
            parameters: [
                (b"amount".as_slice(), ProcedureMode::In, ParameterDefault::None),
                (b"result", mode, ParameterDefault::None),
                (b"bump", ProcedureMode::In, ParameterDefault::Exact),
            ].into_iter().map(|(name, mode, default_argument)| ProcedureParameter {
                name: name.to_vec(), mode, parameter_type: ProcedureParameterType::Scalar(integer.clone()), default_argument,
            }).collect(),
        };
        let body = compile_routine(parsed.root(), source, &params, None, CompileOptions {
            procedure_lookup: &lookup, ..COMPILE_OPTIONS
        }).unwrap().unwrap();
        let [call] = body.sql_commands.as_slice() else { panic!("expected a single nested call") };
        assert!(matches!(&call.kind, CommandKind::Call(ProcedureCall::Invoke {
            procedure: target, expression_arguments, variable_arguments, host_defaults, ..
        }) if *target == procedure && expression_arguments.is_empty() && host_defaults == &[2]
            && variable_arguments.len() == 1 && variable_arguments[0].index == 1
            && variable_arguments[0].name == b"destination"
            && variable_arguments[0].scope == VariableArgumentScope::User
            && variable_arguments[0].write_back == (mode != ProcedureMode::In)));
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![Value::Enum(2)]).unwrap();
        assert_eq!(runtime.step(frame, 100).unwrap(), Event::ClearDiagnostics);
        let request = run_to_query(&mut runtime, frame);
        assert!(request.ordered);
        assert_eq!(runtime.evaluate_call_argument(request.id, 0, Default::default()), Ok(Ok(Value::Float64(6.0))));
    }
}

#[test]
fn computed_enum_call_preserves_scalar_and_enum_default_markers() {
    use crate::compiler::{compile_routine, CommandKind, Parameter, ProcedureCall, ProcedureLookup,
        ProcedureMode, ProcedureParameter, ProcedureParameterType, ProcedureTarget};
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{EnumSetKind, EnumSetType, TextCollation};

    let integer = LogicalType::BIGINT;
    let category = LogicalType::enum_set(EnumSetType::new(EnumSetKind::Enum, vec![Arc::from(&b"a"[..])],
        TextCollation::Utf8mb4GeneralCi).unwrap());
    let lookup = |_: &parser::Node| ProcedureLookup::Found {
        procedure: ProcedureTarget::Standalone { id: 12, version: 51 },
        parameters: [
            (b"amount".as_slice(), ProcedureParameterType::Scalar(integer.clone()), ParameterDefault::None),
            (b"label_value", ProcedureParameterType::EnumSet, ParameterDefault::Exact),
            (b"increment", ProcedureParameterType::Scalar(integer.clone()), ParameterDefault::Exact),
        ].into_iter().map(|(name, parameter_type, default_argument)| ProcedureParameter {
            name: name.to_vec(), mode: ProcedureMode::In, parameter_type, default_argument,
        }).collect(),
    };
    let source = b"BEGIN CALL put_value(category+4); CALL put_value(5); END";
    let params = [Parameter { name: b"category", logical_type: category, output: false }];
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let body = compile_routine(parsed.root(), source, &params, None, CompileOptions {
        procedure_lookup: &lookup, ..COMPILE_OPTIONS
    }).unwrap().unwrap();
    let [computed, plain] = body.sql_commands.as_slice() else { panic!("expected two calls") };
    assert!(matches!(&computed.kind, CommandKind::Call(ProcedureCall::Invoke { host_defaults, .. })
        if host_defaults == &[1, 2]));
    assert!(matches!(&plain.kind, CommandKind::Call(ProcedureCall::Invoke { host_defaults, .. })
        if host_defaults == &[1]));
}

#[test]
fn computed_enum_overload_with_omission_requires_a_unique_exact_match() {
    use crate::compiler::{compile_routine, CommandKind, PackageScope, Parameter, ProcedureCall,
        ProcedureLookup, ProcedureMode, ProcedureParameter, ProcedureParameterType, ProcedureSignature, ProcedureTarget};
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{EnumSetKind, EnumSetType, TextCollation};

    let integer = LogicalType::BIGINT;
    let double = LogicalType::DOUBLE;
    let single = LogicalType::FLOAT;
    let category = LogicalType::enum_set(EnumSetType::new(EnumSetKind::Enum, vec![Arc::from(&b"a"[..])],
        TextCollation::Utf8mb4GeneralCi).unwrap());
    let source = b"BEGIN CALL choose(amount=>category+4); END";
    let params = [Parameter { name: b"category", logical_type: category, output: false }];
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    for (types, expected) in [
        ([integer.clone(), double.clone()], Some(2)),
        ([double.clone(), double], None),
        ([integer.clone(), single], None),
    ] {
        let lookup = |_: &parser::Node| {
            ProcedureLookup::Overloads(
                types.clone()
                    .into_iter()
                    .enumerate()
                    .map(|(i, amount_type)| {
                        let parameters = [
                            (b"amount".as_slice(), amount_type, ParameterDefault::None),
                            (b"increment", integer.clone(), ParameterDefault::Exact),
                        ]
                        .into_iter()
                        .map(|(name, logical_type, default_argument)| ProcedureParameter {
                            name: name.to_vec(),
                            mode: ProcedureMode::In,
                            parameter_type: ProcedureParameterType::Scalar(logical_type),
                            default_argument,
                        })
                        .collect();
                        ProcedureSignature {
                            name: b"choose".to_vec(),
                            target: ProcedureTarget::PackageMember { slot: i as u64 + 1 },
                            parameters,
                        }
                    })
                    .collect(),
            )
        };
        let body = compile_routine(parsed.root(), source, &params, None, CompileOptions {
            procedure_lookup: &lookup,
            package_scope: Some(PackageScope {
                name_exists: &|_| false, variable: &|_| None, cursor: &|_| PackageCursorLookup::Missing, can_cast: &|_, _| true,
            }), ..COMPILE_OPTIONS
        }).unwrap();
        if let Some(slot) = expected {
            let body = body.unwrap();
            assert!(matches!(&body.sql_commands[0].kind, CommandKind::Call(ProcedureCall::Invoke {
                procedure: ProcedureTarget::PackageMember { slot: selected }, host_defaults, ..
            }) if *selected == slot && host_defaults == &[1]));
        } else {
            assert!(body.is_none());
        }
    }
}

#[test]
fn procedure_call_checks_width_for_integer_writeback_to_local_outputs() {
    use crate::compiler::{compile_routine, CommandKind, Parameter, ProcedureCall, ProcedureLookup,
        ProcedureMode, ProcedureParameter, ProcedureParameterType, ProcedureTarget};
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{IntegerType, IntegerWidth};

    let tiny = IntegerType::Signed(IntegerWidth::Bits8);
    let big = IntegerType::Signed(IntegerWidth::Bits64);
    let unsigned = IntegerType::Unsigned(IntegerWidth::Bits32);
    let unsigned_big = IntegerType::Unsigned(IntegerWidth::Bits64);
    let unsigned_tiny = IntegerType::Unsigned(IntegerWidth::Bits8);
    let scalar = |integer_type| ProcedureParameterType::Scalar(LogicalType::integer(integer_type));
    let source = b"BEGIN CALL write_value(output=>destination); END";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    for (formal, local, expected) in [
        (scalar(tiny), big, Some((tiny, None))),
        (scalar(big), big, Some((big, None))),
        (scalar(unsigned), unsigned_big, Some((unsigned, None))),
        (scalar(big), tiny, Some((big, Some(IntegerWidth::Bits8)))),
        (scalar(unsigned_big), unsigned_tiny, Some((unsigned_big, Some(IntegerWidth::Bits8)))),
        (scalar(unsigned), big, Some((unsigned, Some(IntegerWidth::Bits64)))),
        (scalar(big), unsigned_tiny, Some((big, Some(IntegerWidth::Bits8)))),
        (ProcedureParameterType::EnumSet, unsigned_tiny, None),
    ] {
        let lookup = |_: &parser::Node| ProcedureLookup::Found {
            procedure: ProcedureTarget::Standalone { id: 14, version: 51 },
            parameters: vec![ProcedureParameter {
                name: b"output".to_vec(), mode: ProcedureMode::Out,
                parameter_type: formal.clone(), default_argument: ParameterDefault::None,
            }],
        };
        let parameters = [Parameter { name: b"destination", logical_type: LogicalType::integer(local), output: true }];
        let body = compile_routine(parsed.root(), source, &parameters, None,
            CompileOptions { procedure_lookup: &lookup, ..COMPILE_OPTIONS }).unwrap().unwrap();
        assert!(matches!(&body.sql_commands[0].kind, CommandKind::Call(ProcedureCall::Invoke {
            output_arguments, ..
        }) if output_arguments.len() == 1
            && output_arguments[0].integer_writeback.as_ref().map(|writeback| (writeback.source, writeback.checked_width)) == expected));
    }
}

#[test]
fn procedure_call_binds_inputs_and_writes_aliased_outputs_in_order() {
    use crate::compiler::{
        compile_routine, CommandKind, Parameter, ProcedureCall, ProcedureLookup, ProcedureMode,
        ProcedureParameter, ProcedureTarget,
    };
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let logical_type = LogicalType::BIGINT;
    let procedure = ProcedureTarget::Standalone { id: 14, version: 51 };
    let lookup = |_: &parser::Node| ProcedureLookup::Found {
        procedure,
        parameters: [
            (b"amount".as_slice(), ProcedureMode::In),
            (b"current", ProcedureMode::InOut),
            (b"next", ProcedureMode::Out),
        ]
        .into_iter()
        .map(|(name, mode)| ProcedureParameter {
            name: name.to_vec(),
            mode,
            parameter_type: crate::compiler::ProcedureParameterType::Scalar(logical_type.clone()),
            default_argument: ParameterDefault::None,
        })
        .collect(),
    };
    let options = CompileOptions { procedure_lookup: &lookup, ..COMPILE_OPTIONS };
    let parameters = [Parameter { name: b"result", logical_type: logical_type.clone(), output: true }];
    for arguments in [
        "3,result,result",
        "next=>result,amount=>3,CURRENT=>result",
        "3,next=>result,current=>result",
    ] {
        let sql = format!("BEGIN SET result=40; CALL number_step({arguments}); END");
        let source = sql.as_bytes();
        let parsed = parse(
            source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
        ).unwrap();
        let body = compile_routine(parsed.root(), source, &parameters, None, options).unwrap().unwrap();
        let [call] = body.sql_commands.as_slice() else {
            panic!("expected one procedure call");
        };
        assert!(matches!(&call.kind, CommandKind::Call(ProcedureCall::Invoke {
            procedure: target, output_arguments, ..
        }) if *target == procedure
            && output_arguments.iter().map(|arg| (arg.index, arg.trigger_field)).eq([(1, None), (2, None)])));
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![]).unwrap();
        let Event::Sql(request) = runtime.step(frame, 100).unwrap() else {
            panic!("expected a procedure call request");
        };
        assert_eq!(request.bindings, [Value::Signed(3), Value::Signed(40), Value::Null]);
        runtime.resume(request.id, SqlReply::Values(vec![Value::Signed(43), Value::Signed(44)]),
            crate::WarningWindow::default()).unwrap();
        let Event::Complete(Ok(completed)) = runtime.step(frame, 100).unwrap() else {
            panic!("expected the procedure output");
        };
        assert_eq!(completed.outputs, [Value::Signed(44)]);
    }
}

#[test]
fn procedure_call_binds_a_user_variable_to_the_host() {
    use crate::compiler::{
        compile_routine, CommandKind, ProcedureCall, ProcedureLookup, ProcedureMode,
        ProcedureParameter, ProcedureTarget, VariableArgumentScope,
    };
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let logical_type = LogicalType::BIGINT;
    let lookup = |_: &parser::Node| ProcedureLookup::Found {
        procedure: ProcedureTarget::Standalone { id: 14, version: 51 },
        parameters: vec![
            ProcedureParameter {
                name: b"input".to_vec(),
                mode: ProcedureMode::In,
                parameter_type: crate::compiler::ProcedureParameterType::Scalar(logical_type.clone()),
                default_argument: ParameterDefault::None,
            },
            ProcedureParameter {
                name: b"result".to_vec(),
                mode: ProcedureMode::Out,
                parameter_type: crate::compiler::ProcedureParameterType::Scalar(logical_type.clone()),
                default_argument: ParameterDefault::None,
            },
        ],
    };
    let options = CompileOptions { procedure_lookup: &lookup, ..COMPILE_OPTIONS };
    for (arguments, ordered) in [
        ("result=>@destination,input=>1", false),
        ("result=>((@destination)),input=>1", false),
        ("1,@destination", false),
        ("1+2,@destination", true),
    ] {
        let statement = format!("CALL number_step({arguments})");
        let source = statement.as_bytes();
        let parsed = parse(
            source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
        ).unwrap();
        let body = compile_routine(parsed.root(), source, &[], None, options).unwrap().unwrap();
        assert!(matches!(&body.sql_commands[0].kind, CommandKind::Call(
            ProcedureCall::Invoke { variable_arguments, output_arguments, .. })
            if output_arguments.is_empty() && variable_arguments.len() == 1
                && variable_arguments[0].index == 1 && variable_arguments[0].name == b"destination"
                && variable_arguments[0].scope == VariableArgumentScope::User
                && variable_arguments[0].write_back));
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![]).unwrap();
        if ordered {
            assert_eq!(runtime.step(frame, 100).unwrap(), Event::ClearDiagnostics);
        }
        let Event::Sql(request) = runtime.step(frame, 100).unwrap() else {
            panic!("expected a procedure call");
        };
        assert_eq!(request.ordered, ordered);
        if ordered {
            assert!(request.bindings.is_empty());
            assert_eq!(runtime.evaluate_call_argument(request.id, 0, Default::default()),
                Ok(Ok(Value::Signed(3))));
        }
    }
}

#[test]
fn procedure_call_retains_system_variable_scope_and_rejects_output_at_first_use() {
    use crate::compiler::{
        compile_routine, CommandKind, CompileError, FirstUseError, ProcedureCall, ProcedureLookup,
        ProcedureMode, ProcedureParameter, ProcedureTarget, VariableArgumentScope,
    };
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let logical_type = LogicalType::BIGINT;
    let lookup = |_: &parser::Node| ProcedureLookup::Found {
        procedure: ProcedureTarget::Standalone { id: 14, version: 51 },
        parameters: vec![
            ProcedureParameter {
                name: b"input".to_vec(),
                mode: ProcedureMode::In,
                parameter_type: crate::compiler::ProcedureParameterType::Scalar(logical_type.clone()),
                default_argument: ParameterDefault::None,
            },
            ProcedureParameter {
                name: b"result".to_vec(),
                mode: ProcedureMode::Out,
                parameter_type: crate::compiler::ProcedureParameterType::Scalar(logical_type.clone()),
                default_argument: ParameterDefault::None,
            },
        ],
    };
    let options = CompileOptions {
        procedure_lookup: &lookup,
        system_variable_exists: |name| name == b"autocommit",
        ..COMPILE_OPTIONS
    };
    let compile = |source: &[u8]| {
        let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
            StackBounds { low: 0, high: usize::MAX }).unwrap();
        compile_routine(parsed.root(), source, &[], None, options)
    };
    for (spelling, scope) in [
        ("@@autocommit", VariableArgumentScope::DefaultSystem),
        ("@@LOCAL.autocommit", VariableArgumentScope::SessionSystem),
        ("@@SESSION.autocommit", VariableArgumentScope::SessionSystem),
        ("@@GLOBAL.autocommit", VariableArgumentScope::GlobalSystem),
        ("((@@GLOBAL.autocommit))", VariableArgumentScope::GlobalSystem),
    ] {
        let source = format!("CALL transfer(result=>@destination,input=>{spelling})");
        let body = compile(source.as_bytes()).unwrap().expect("native CALL with a system input");
        assert!(body.program.is_ok());
        assert!(matches!(&body.sql_commands[0].kind, CommandKind::Call(
            ProcedureCall::Invoke { variable_arguments, .. })
            if variable_arguments.len() == 2 && variable_arguments[0].scope == scope
                && variable_arguments[0].index == 0 && !variable_arguments[0].write_back));
    }
    for source in [b"CALL transfer(1,@@autocommit)".as_slice(), b"CALL transfer(1,((@@autocommit)))"] {
        let body = compile(source).unwrap().expect("CREATE accepts the CALL");
        assert!(matches!(body.program, Err(FirstUseError::SystemVariableOutput)));
    }
    assert!(matches!(compile(b"CALL transfer(@@unknown_var,@destination)"),
        Err(CompileError::UnknownSystemVariable { name, offset: 14 }) if name == b"unknown_var"));
}

#[test]
fn call_sql_expression_reads_the_current_local() {
    use crate::compiler::{
        CommandKind, ProcedureCall, ProcedureLookup, ProcedureMode, ProcedureParameter,
        ProcedureTarget, compile_routine,
    };
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let logical_type = LogicalType::BIGINT;
    let lookup = |_: &parser::Node| ProcedureLookup::Found {
        procedure: ProcedureTarget::Standalone { id: 14, version: 51 },
        parameters: vec![ProcedureParameter {
            name: b"input".to_vec(),
            mode: ProcedureMode::In,
            parameter_type: crate::compiler::ProcedureParameterType::Scalar(logical_type.clone()),
            default_argument: ParameterDefault::None,
        }],
    };
    let options = CompileOptions {
        procedure_lookup: &lookup,
        sql_argument_type: &|sql, inputs, context| {
            assert_eq!(context, SqlOperandContext::ScalarFunction);
            assert!(sql.starts_with(b"CAST("));
            assert_eq!(inputs, [logical_type.clone(), logical_type.clone()]);
            Some(SqlArgumentType::HostOnly)
        },
        ..COMPILE_OPTIONS
    };
    for (operand, prepared, local_count, is_query) in [
        (
            "(SELECT s.amount FROM figures s WHERE s.id=local_key)",
            "SELECT (SELECT s.amount FROM figures s WHERE s.id=:0) AS 'subquery'",
            1,
            true,
        ),
        (
            "CASE WHEN local_key=2 THEN CONCAT('x', (SELECT s.amount FROM figures s WHERE s.id=local_key)) ELSE 'y' END",
            "SELECT CASE WHEN :0=2 THEN CONCAT('x', (SELECT s.amount FROM figures s WHERE s.id=:1)) ELSE 'y' END AS 'subquery'",
            2,
            true,
        ),
        ("local_key+@session+local_key", "?+@session+?", 2, false),
        ("input=>CONCAT(local_key,@session)", "CONCAT(?,@session)", 1, false),
        ("local_key / @session", "? / @session", 1, false),
        ("local_key IN (@session,'9')", "? IN (@session,'9')", 1, false),
        (
            "CASE local_key WHEN @session THEN 'hit' ELSE 'miss' END",
            "CASE ? WHEN @session THEN 'hit' ELSE 'miss' END",
            1,
            false,
        ),
        (
            "CAST(COALESCE(@session,local_key) AS SIGNED)",
            "CAST(COALESCE(@session,?) AS SIGNED)",
            1,
            false,
        ),
        (
            "CAST(ABS(local_key/3 - local_key) AS DECIMAL(8,4))",
            "CAST(ABS(?/3 - ?) AS DECIMAL(8,4))",
            2,
            false,
        ),
        (
            "input=>CAST(local_key/3 + local_key AS DECIMAL(14,6))",
            "CAST(?/3 + ? AS DECIMAL(14,6))",
            2,
            false,
        ),
    ] {
        let source = format!("BEGIN
            DECLARE local_key BIGINT DEFAULT 9;
            SET local_key=2;
            CALL consume({operand});
        END");
        let parsed = parse(source.as_bytes(), SqlMode::default(), ParseMode::Routine,
            StackBounds { low: 0, high: usize::MAX }).unwrap();
        let body = compile_routine(parsed.root(), source.as_bytes(), &[], None, options).unwrap().unwrap();
        let CommandKind::Call(ProcedureCall::Invoke { expression_arguments, .. }) = &body.sql_commands[0].kind else {
            panic!("expected a bound CALL");
        };
        assert_eq!(expression_arguments.len(), 1);
        assert_eq!(expression_arguments[0].sql, prepared.as_bytes());
        assert_eq!(expression_arguments[0].is_query, is_query);
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![]).unwrap();
        assert_eq!(runtime.step(frame, 100).unwrap(), Event::ClearDiagnostics);
        let Event::Sql(request) = runtime.step(frame, 100).unwrap() else {
            panic!("expected a host request");
        };
        assert!(request.ordered);
        assert_eq!(expression_arguments[0].input_count, local_count);
        for binding in 1..=expression_arguments[0].input_count {
            assert_eq!(runtime.evaluate_call_argument(request.id, binding, Default::default()), Ok(Ok(Value::Signed(2))));
        }
    }
}

#[test]
fn typed_subqueries_initialize_assign_and_return_current_values() {
    use crate::compiler::{CommandKind, compile_routine};
    use sql_decimal::{Decimal, DecimalType};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = b"BEGIN
        DECLARE amount DECIMAL(8,3) DEFAULT (SELECT 7.250);
        SET amount=(SELECT amount + 1);
        RETURN (SELECT amount + 2);
    END";
    let logical_type = LogicalType::decimal(DecimalType::new(8, 3).unwrap());
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let compiled = compile_routine(parsed.root(), source, &[], Some(logical_type.clone()), COMPILE_OPTIONS)
        .unwrap().unwrap();
    assert_eq!(compiled.sql_commands.len(), 3);
    for command in &compiled.sql_commands {
        assert!(matches!(command.kind, CommandKind::SqlValue { is_query: true, .. }));
        assert_eq!(command.outputs, std::slice::from_ref(&logical_type));
    }
    let decimal = |bytes: &[u8]| Value::Decimal(Arc::new(Decimal::from_sql_text(bytes).unwrap()));
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![]).unwrap();
    for (command, bindings, result) in [
        (0, vec![], decimal(b"7.250")),
        (1, vec![decimal(b"7.250")], decimal(b"8.250")),
        (2, vec![decimal(b"8.250")], decimal(b"10.250")),
    ] {
        let request = run_to_query(&mut runtime, frame);
        assert_eq!((request.command, request.bindings), (command, bindings));
        assert_eq!(runtime.resume(request.id, SqlReply::Values(vec![result]), WarningWindow::default()), Ok(None));
    }
    let Ok(Event::Complete(Ok(completion))) = runtime.step(frame, 100) else {
        panic!("expected the function to complete");
    };
    assert_eq!(completion.returned, Return::Value(decimal(b"10.250")));
}

#[test]
fn typed_nested_user_projections_bind_the_declared_destination() {
    use crate::compiler::{CommandKind, Parameter, QueryMode, compile_routine};
    use sql_decimal::DecimalType;
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = b"BEGIN
        DECLARE local_value DECIMAL(14,6) DEFAULT CASE WHEN @gate THEN amount/3 ELSE 0 END;
        SET local_value=CAST(local_value/3 + @gate AS DECIMAL(14,6));
        RETURN CASE WHEN @gate THEN local_value/3 ELSE 0 END;
    END";
    let argument = LogicalType::decimal(DecimalType::new(8, 3).unwrap());
    let output = LogicalType::decimal(DecimalType::new(14, 6).unwrap());
    let parameters = [Parameter { name: b"amount", logical_type: argument.clone(), output: false }];
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let options = CompileOptions {
        sql_argument_type: &|sql, _, context| {
            assert_eq!(context, SqlOperandContext::ScalarFunction);
            assert_eq!(sql, b"CASE WHEN @gate THEN ?/3 ELSE 0 END");
            Some(SqlArgumentType::HostOnly)
        },
        ..COMPILE_OPTIONS
    };
    let compiled = compile_routine(parsed.root(), source, &parameters, Some(output.clone()), options)
        .unwrap().unwrap();
    assert_eq!(compiled.sql_commands.len(), 3);
    for (command, (is_query, input)) in compiled.sql_commands.iter()
        .zip([(false, argument), (true, output.clone()), (true, output.clone())]) {
        assert!(matches!(command.kind, CommandKind::SqlValue {
            mode: QueryMode::Declared, is_query: query, .. } if query == is_query));
        assert_eq!(command.inputs, [input]);
        assert_eq!(command.outputs, std::slice::from_ref(&output));
    }
}

#[test]
fn complete_decimal_casts_bind_the_typed_destination() {
    use crate::compiler::{CommandKind, Parameter, QueryMode, compile_routine};
    use sql_decimal::DecimalType;
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = b"BEGIN
        DECLARE local_value DECIMAL(14,6) DEFAULT 0;
        SET local_value=CAST(amount/3 AS DECIMAL(14,6));
        RETURN CAST(ABS(local_value/3 - 3) AS DECIMAL(14,6));
    END";
    let argument = LogicalType::decimal(DecimalType::new(8, 3).unwrap());
    let output = LogicalType::decimal(DecimalType::new(14, 6).unwrap());
    let parameters = [Parameter { name: b"amount", logical_type: argument.clone(), output: false }];
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let options = CompileOptions {
        sql_argument_type: &|_, _, context| {
            assert_eq!(context, SqlOperandContext::ScalarFunction);
            Some(SqlArgumentType::HostOnly)
        },
        ..COMPILE_OPTIONS
    };
    assert!(compile_routine(parsed.root(), source, &parameters, Some(output.clone()), COMPILE_OPTIONS).unwrap().is_none());
    let compiled = compile_routine(parsed.root(), source, &parameters, Some(output.clone()), options).unwrap().unwrap();
    let [assignment, returned] = compiled.sql_commands.as_slice() else { panic!("expected typed assignment and RETURN") };
    for (command, input) in [(assignment, argument), (returned, output.clone())] {
        assert!(matches!(command.kind, CommandKind::SqlValue { mode: QueryMode::Declared, is_query: false, .. }));
        assert_eq!(command.inputs, [input]);
        assert_eq!(command.outputs, std::slice::from_ref(&output));
    }
    assert_eq!(assignment.sql, b"CAST(?/3 AS DECIMAL(14,6))");
    assert_eq!(returned.sql, b"CAST(ABS(?/3 - 3) AS DECIMAL(14,6))");
}

#[test]
fn assigned_function_results_use_current_local_values() {
    use crate::compiler::{PackageScope, Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = b"BEGIN
        DECLARE amount BIGINT DEFAULT read_value(x);
        SET amount=read_value(amount)+1;
        RETURN read_value(amount);
    END";
    let logical_type = LogicalType::BIGINT;
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let parameters = [Parameter { name: b"x", logical_type: logical_type.clone(), output: false }];
    let contexts = std::cell::RefCell::new(Vec::new());
    let options = CompileOptions {
        package_scope: Some(PackageScope {
            name_exists: &|name| name == b"read_value" || name.eq_ignore_ascii_case(b"length"),
            variable: &|_| None,
            cursor: &|_| PackageCursorLookup::Missing, can_cast: &|_, _| true,
        }),
        sql_argument_type: &|_, _, operand| {
            contexts.borrow_mut().push(operand);
            Some(SqlArgumentType::HostOnly)
        },
        ..COMPILE_OPTIONS
    };
    let shadowed = b"RETURN LENGTH('abc')";
    let shadowed_syntax = parse(shadowed, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    assert!(compile_routine(shadowed_syntax.root(), shadowed, &[], Some(logical_type.clone()), COMPILE_OPTIONS)
        .unwrap().is_some());
    assert!(compile_routine(shadowed_syntax.root(), shadowed, &[], Some(logical_type.clone()), options)
        .unwrap().is_none());
    let compiled = compile_routine(parsed.root(), source, &parameters, Some(logical_type), options).unwrap().unwrap();
    assert_eq!(*contexts.borrow(), [
        SqlOperandContext::ScalarFunction,
        SqlOperandContext::ScalarFunction,
        SqlOperandContext::ScalarFunction,
    ]);
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![Value::Signed(2)]).unwrap();
    for (sql, input, result) in [("read_value(?)", 2, 20), ("read_value(?)+1", 20, 201),
        ("read_value(?)", 201, 2010)] {
        let request = run_to_query(&mut runtime, frame);
        assert_eq!(compiled.sql_commands[request.command as usize].sql, sql.as_bytes());
        assert_eq!(request.bindings, [Value::Signed(input)]);
        assert_eq!(runtime.resume(request.id, SqlReply::Values(vec![Value::Signed(result)]),
            WarningWindow::default()), Ok(None));
    }
    let Ok(Event::Complete(Ok(completion))) = runtime.step(frame, 100) else {
        panic!("expected the function to complete");
    };
    assert_eq!(completion.returned, Return::Value(Value::Signed(2010)));
}

#[test]
fn builtin_variable_assignment_preserves_scope_and_keeps_sql_value_on_the_host() {
    use crate::compiler::{compile_routine, CommandKind, Parameter, SettingScope};
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let logical_type = LogicalType::DOUBLE;
    let parameters = [Parameter { name: b"x", logical_type: logical_type.clone(), output: false }];
    let options = CompileOptions {
        sql_argument_type: &|sql, inputs, operand| {
            assert_eq!(operand, SqlOperandContext::ScalarFunction);
            assert_eq!(sql, b"SIN(?)");
            assert_eq!(inputs, std::slice::from_ref(&logical_type));
            Some(SqlArgumentType::HostOnly)
        },
        ..COMPILE_OPTIONS
    };
    for (target, expected_name, expected_scope) in [
        ("@answer", "answer", SettingScope::User),
        ("SESSION sql_select_limit", "sql_select_limit", SettingScope::Session),
        ("sql_select_limit", "sql_select_limit", SettingScope::Session),
        ("GLOBAL sql_select_limit", "sql_select_limit", SettingScope::Global),
    ] {
        let source = format!("BEGIN SET {target}=SIN(x); END");
        let parsed = parse(source.as_bytes(), SqlMode::default(), ParseMode::Routine,
            StackBounds { low: 0, high: usize::MAX }).unwrap();
        let compiled = compile_routine(parsed.root(), source.as_bytes(), &parameters, None, options).unwrap().unwrap();
        let command = &compiled.sql_commands[0];
        assert!(matches!(
            &command.kind, CommandKind::SetVariableFromExpression { name, scope, .. }
                if name == expected_name.as_bytes() && *scope == expected_scope
        ));
        assert!(command.outputs.is_empty());
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![Value::Float64(1.0)]).unwrap();
        if expected_scope == SettingScope::User {
            assert_eq!(runtime.step(frame, 100).unwrap(), Event::ClearDiagnostics);
        }
        assert_eq!(run_to_query(&mut runtime, frame).bindings, [Value::Float64(1.0)]);
    }
}

#[test]
fn system_variable_read_after_function_assignment_uses_the_sql_host() {
    use crate::compiler::{compile_routine, CommandKind, QueryMode};
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let source = b"BEGIN SET SESSION sql_select_limit=ABS(-5); RETURN @@session.sql_select_limit; END";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let options = CompileOptions {
        sql_argument_type: &|sql, operands, context| {
            assert_eq!(sql, b"ABS(-5)");
            assert!(operands.is_empty());
            assert_eq!(context, SqlOperandContext::ScalarFunction);
            Some(SqlArgumentType::HostOnly)
        },
        ..COMPILE_OPTIONS
    };
    let logical_type = LogicalType::DOUBLE;
    let compiled = compile_routine(parsed.root(), source, &[], Some(logical_type), options).unwrap().unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![]).unwrap();
    let write = run_to_query(&mut runtime, frame);
    assert!(matches!(&compiled.sql_commands[write.command as usize].kind,
        CommandKind::SetVariableFromExpression { name, .. } if name == b"sql_select_limit"));
    assert_eq!(runtime.resume(write.id, SqlReply::Values(vec![]), WarningWindow::default()), Ok(None));
    let read = run_to_query(&mut runtime, frame);
    let command = &compiled.sql_commands[read.command as usize];
    assert!(matches!(command.kind, CommandKind::SqlValue { mode: QueryMode::Declared, .. }));
    assert_eq!(command.sql, b"@@session.sql_select_limit");
    assert_eq!(runtime.resume(read.id, SqlReply::Values(vec![Value::Float64(5.0)]),
        WarningWindow::default()), Ok(None));
    assert!(matches!(runtime.step(frame, 100), Ok(Event::Complete(Ok(Completion {
        returned: Return::Value(Value::Float64(5.0)), ..
    })))));
}

#[test]
fn setting_expressions_keep_sql_values_and_bindings_in_order() {
    use crate::compiler::{compile_routine, CommandKind, Parameter, SettingScope};
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let logical_type = LogicalType::INTEGER;
    let parameters = [Parameter { name: b"x", logical_type: logical_type.clone(), output: false }];
    let source = b"BEGIN SET SESSION sql_select_limit=x+2, sql_select_limit=(SELECT x+x); END";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let options = CompileOptions {
        sql_argument_type: &|sql, inputs, context| {
            assert_eq!(sql, b"?+2");
            assert_eq!(inputs, std::slice::from_ref(&logical_type));
            assert_eq!(context, SqlOperandContext::ScalarFunction);
            Some(SqlArgumentType::HostOnly)
        },
        ..COMPILE_OPTIONS
    };
    let compiled = compile_routine(parsed.root(), source, &parameters, None, options).unwrap().unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![Value::Signed(4)]).unwrap();
    for (query, bindings) in [(false, vec![Value::Signed(4)]), (true, vec![Value::Signed(4); 2])] {
        let request = run_to_query(&mut runtime, frame);
        let command = &compiled.sql_commands[request.command as usize];
        assert!(matches!(&command.kind,
            CommandKind::SetVariableFromExpression { name, scope: SettingScope::Session, is_query, .. }
                if name == b"sql_select_limit" && *is_query == query));
        assert_eq!(request.bindings, bindings);
        assert_eq!(runtime.resume(request.id, SqlReply::Values(vec![]), WarningWindow::default()), Ok(None));
    }
}

#[test]
fn setting_publishes_a_native_decimal_computation() {
    use crate::compiler::{CommandKind, Parameter, SettingScope, compile_routine};
    use sql_decimal::{Decimal, DecimalType};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = b"BEGIN SET @total=(amount+0.250)*1.00; END";
    let logical_type = LogicalType::decimal(DecimalType::new(8, 3).unwrap());
    let parameters = [Parameter { name: b"amount", logical_type, output: false }];
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let options = CompileOptions {
        sql_argument_type: &|_, _, _| panic!("exact DECIMAL arithmetic must bind locally"),
        ..COMPILE_OPTIONS
    };
    let compiled = compile_routine(parsed.root(), source, &parameters, None, options).unwrap().unwrap();
    let decimal = |text: &[u8]| Value::Decimal(Arc::new(Decimal::from_sql_text(text).unwrap()));
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![decimal(b"8.005")]).unwrap();
    assert_eq!(runtime.step(frame, 100).unwrap(), Event::ClearDiagnostics);
    let request = run_to_query(&mut runtime, frame);
    let command = &compiled.sql_commands[request.command as usize];
    assert!(matches!(&command.kind, CommandKind::Setting {
        name, scope: SettingScope::User, decimal_arithmetic: true, .. } if name == b"total"));
    assert_eq!(request.bindings, [decimal(b"8.25500")]);
}

#[test]
fn named_set_binds_complete_nested_sql_expressions() {
    use crate::compiler::{CommandKind, Parameter, SettingScope, compile_routine};
    use sql_decimal::DecimalType;
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let body = b"BEGIN
        SET @result=x/3+1.000, sql_select_limit=CAST(x/3 AS DECIMAL(8,4));
        SET @function=ABS(x/3-x), @choice=CASE WHEN x>0 THEN x/3 ELSE 0 END;
    END";
    let logical_type = LogicalType::decimal(DecimalType::new(8, 3).unwrap());
    let parameters = [Parameter { name: b"x", logical_type: logical_type.clone(), output: false }];
    let syntax = parse(body, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let options = CompileOptions {
        sql_argument_type: &|_, _, operand| {
            assert_eq!(operand, SqlOperandContext::ScalarFunction);
            Some(SqlArgumentType::HostOnly)
        },
        ..COMPILE_OPTIONS
    };
    let compiled = compile_routine(syntax.root(), body, &parameters, None, options).unwrap().unwrap();
    for (command, (scope, expression, count)) in compiled.sql_commands.iter().zip([
        (SettingScope::User, b"?/3+1.000".as_slice(), 1),
        (SettingScope::Session, b"CAST(?/3 AS DECIMAL(8,4))".as_slice(), 1),
        (SettingScope::User, b"ABS(?/3-?)".as_slice(), 2),
        (SettingScope::User, b"CASE WHEN ?>0 THEN ?/3 ELSE 0 END".as_slice(), 2),
    ]) {
        assert!(matches!(&command.kind, CommandKind::SetVariableFromExpression {
            scope: actual, is_query: false, .. } if *actual == scope));
        assert_eq!(command.sql, expression);
        assert_eq!(command.inputs, vec![logical_type.clone(); count]);
    }
    assert_eq!(compiled.sql_commands.len(), 4);
}

#[test]
fn named_set_preserves_query_types_for_nested_user_variable_reads() {
    use crate::compiler::{CommandKind, Parameter, SettingScope, compile_routine};
    use sql_decimal::DecimalType;
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let body = b"BEGIN
        SET @seen=CASE WHEN @gate THEN amount/3 ELSE amount END;
        SET sql_select_limit=CAST(amount/3+@gate AS UNSIGNED);
    END";
    let logical_type = LogicalType::decimal(DecimalType::new(8, 3).unwrap());
    let parameters = [Parameter { name: b"amount", logical_type: logical_type.clone(), output: false }];
    let parsed = parse(body, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let options = CompileOptions {
        sql_argument_type: &|_, _, _| panic!("synthetic SET queries retain their query type"),
        ..COMPILE_OPTIONS
    };
    let compiled = compile_routine(parsed.root(), body, &parameters, None, options).unwrap().unwrap();
    let [user, system] = compiled.sql_commands.as_slice() else { panic!("expected two SET commands") };
    assert!(matches!(&user.kind, CommandKind::SetUserVariableFromQuery { name, .. } if name == b"seen"));
    assert!(matches!(&system.kind, CommandKind::SetVariableFromExpression {
        name, scope: SettingScope::Session, is_query: true, .. } if name == b"sql_select_limit"));
    assert_eq!(user.sql, b"SELECT CASE WHEN @gate THEN :0/3 ELSE :1 END AS 'subquery'");
    assert_eq!(system.sql, b"SELECT CAST(:0/3+@gate AS UNSIGNED) AS 'subquery'");
    assert_eq!(user.inputs, [logical_type.clone(), logical_type.clone()]);
    assert_eq!(system.inputs, [logical_type]);
}

#[test]
fn system_variable_case_uses_the_host_unsigned_type() {
    use crate::compiler::{compile_routine, CommandKind};
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let source = b"BEGIN CASE @@session.sql_select_limit
        WHEN 9007199254740992 THEN RETURN 1;
        ELSE RETURN 2; END CASE; END";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let selector = LogicalType::UNSIGNED_BIGINT;
    let return_type = LogicalType::BIGINT;
    let options = CompileOptions {
        sql_argument_type: &|sql, inputs, context| {
            assert_eq!(sql, b"@@session.sql_select_limit");
            assert!(inputs.is_empty());
            assert_eq!(context, SqlOperandContext::CaseValue);
            Some(SqlArgumentType::Scalar(selector.clone()))
        },
        ..COMPILE_OPTIONS
    };
    let body = compile_routine(parsed.root(), source, &[], Some(return_type), options).unwrap().unwrap();
    assert_eq!(body.sql_commands[0].outputs, [selector.clone()]);
    assert_eq!(body.sql_commands[1].inputs[0], selector);
    assert!(matches!(body.sql_commands[1].kind, CommandKind::CaseCompare {
        host_results: [Some(0), None],
    }));
}

#[test]
fn stored_function_condition_evaluates_only_the_reached_branch() {
    use crate::compiler::{compile_routine, CommandKind, QueryMode};
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let source = b"BEGIN
        IF choose_branch(7) THEN DO visit_branch(1); ELSE DO visit_branch(2); END IF;
        RETURN 9;
    END";
    let logical_type = LogicalType::INTEGER;
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let options = CompileOptions {
        sql_argument_type: &|_, _, operand| {
            assert_eq!(operand, SqlOperandContext::ScalarFunction);
            Some(SqlArgumentType::HostOnly)
        },
        ..COMPILE_OPTIONS
    };
    let compiled = compile_routine(parsed.root(), source, &[], Some(logical_type), options).unwrap().unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![]).unwrap();
    let predicate = run_to_query(&mut runtime, frame);
    let command = &compiled.sql_commands[predicate.command as usize];
    assert_eq!(command.sql, b"choose_branch(7)");
    assert!(matches!(command.kind, CommandKind::SqlValue { mode: QueryMode::Predicate, .. }));
    assert_eq!(runtime.resume(predicate.id, SqlReply::Values(vec![Value::Null]),
        WarningWindow::default()), Ok(None));
    let discard = run_to_query(&mut runtime, frame);
    assert_eq!(compiled.sql_commands[discard.command as usize].sql, b"visit_branch(2)");
    assert_eq!(runtime.resume(discard.id, SqlReply::Values(vec![]),
        WarningWindow::default()), Ok(None));
    let Ok(Event::Complete(Ok(completion))) = runtime.step(frame, 100) else {
        panic!("expected the function to complete");
    };
    assert_eq!(completion.returned, Return::Value(Value::Signed(9)));
}

#[test]
fn simple_case_preserves_the_stored_function_type_and_skips_later_operands() {
    use crate::compiler::compile_routine;
    use sql_decimal::{Decimal, DecimalType};
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let source = b"CASE chosen_value() WHEN 7.250 THEN RETURN 1;
        WHEN skipped_value() THEN RETURN 2; ELSE RETURN 3; END CASE";
    let result_type = LogicalType::INTEGER;
    let operand_type = LogicalType::decimal(DecimalType::new(8, 3).unwrap());
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let options = CompileOptions {
        sql_argument_type: &|_, _, operand| {
            assert_eq!(operand, SqlOperandContext::CaseValue);
            Some(SqlArgumentType::Scalar(operand_type.clone()))
        },
        ..COMPILE_OPTIONS
    };
    let compiled = compile_routine(parsed.root(), source, &[], Some(result_type), options).unwrap().unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![]).unwrap();
    let selector = run_to_query(&mut runtime, frame);
    let command = &compiled.sql_commands[selector.command as usize];
    assert_eq!(command.sql, b"chosen_value()");
    let amount = Value::Decimal(Arc::new(Decimal::from_sql_text(b"7.250").unwrap()));
    assert_eq!(runtime.resume(selector.id, SqlReply::Values(vec![amount.clone()]),
        WarningWindow::default()), Ok(None));
    let comparison = run_to_query(&mut runtime, frame);
    let comparison_command = &compiled.sql_commands[comparison.command as usize];
    assert_eq!(comparison_command.inputs[0], operand_type);
    assert!(matches!(comparison_command.kind, crate::compiler::CommandKind::CaseCompare {
        host_results: [Some(command), None],
    } if command == selector.command));
    assert_eq!(comparison.bindings, [amount.clone(), amount]);
    assert_eq!(runtime.resume(comparison.id, SqlReply::Values(vec![Value::Signed(1)]),
        WarningWindow::default()), Ok(None));
    let Ok(Event::Complete(Ok(completion))) = runtime.step(frame, 100) else {
        panic!("expected CASE to return without evaluating another operand");
    };
    assert_eq!(completion.returned, Return::Value(Value::Signed(1)));
}

#[test]
fn simple_case_preserves_decimal_cast_metadata_with_a_session_selector() {
    use crate::compiler::{CommandKind, Parameter, QueryMode, compile_routine};
    use sql_decimal::DecimalType;
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = b"CASE @decision
        WHEN CAST(wanted/3 + wanted AS DECIMAL(14,6)) THEN RETURN 1;
        ELSE RETURN 0; END CASE";
    let decimal = LogicalType::decimal(DecimalType::new(14, 6).unwrap());
    let result_type = LogicalType::INTEGER;
    let parameters = [Parameter { name: b"wanted", logical_type: decimal.clone(), output: false }];
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let options = CompileOptions {
        sql_argument_type: &|sql, inputs, context| {
            assert_eq!(context, SqlOperandContext::CaseValue);
            assert_eq!(sql, b"CAST(?/3 + ? AS DECIMAL(14,6))");
            assert_eq!(inputs, [decimal.clone(), decimal.clone()]);
            Some(SqlArgumentType::Scalar(decimal.clone()))
        },
        ..COMPILE_OPTIONS
    };
    let compiled = compile_routine(parsed.root(), source, &parameters, Some(result_type), options).unwrap().unwrap();
    let [selector, candidate, comparison] = compiled.sql_commands.as_slice() else { panic!("expected CASE commands") };
    assert!(matches!(selector.kind, CommandKind::SqlValue { mode: QueryMode::CaseSelector, is_query: true, .. }));
    assert!(matches!(candidate.kind, CommandKind::SqlValue { mode: QueryMode::CaseOperand, is_query: false, .. }));
    assert_eq!(candidate.outputs, [decimal]);
    assert!(matches!(comparison.kind, CommandKind::CaseCompare { host_results: [None, Some(1)] }));
}

#[test]
fn repeat_iterate_reenters_the_sql_predicate_with_the_current_local() {
    use crate::compiler::compile_routine;
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = b"BEGIN
        DECLARE i INT DEFAULT 0;
        again: REPEAT
            SET i=i+1;
            IF i<3 THEN ITERATE again; END IF;
        UNTIL (SELECT i>=3) END REPEAT again;
        RETURN i;
    END";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let logical_type = LogicalType::INTEGER;
    let compiled = compile_routine(parsed.root(), source, &[], Some(logical_type), COMPILE_OPTIONS)
        .unwrap().unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![]).unwrap();
    for counter in 1..=3 {
        let request = run_to_query(&mut runtime, frame);
        assert_eq!(request.bindings, [Value::Signed(counter)]);
        let result = Value::Signed(i64::from(counter == 3));
        assert_eq!(runtime.resume(request.id, SqlReply::Values(vec![result]), WarningWindow::default()), Ok(None));
    }
    let Ok(Event::Complete(Ok(completion))) = runtime.step(frame, 100) else {
        panic!("expected the function to complete");
    };
    assert_eq!(completion.returned, Return::Value(Value::Signed(3)));
}

#[test]
fn compiled_predicate_warning_handler_observes_the_completed_branch() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = b"BEGIN
        DECLARE CONTINUE HANDLER FOR 1292 SET observed=result;
        SET result=1, observed=0;
        IF (SELECT 0) THEN SET result=7; ELSE SET result=8; END IF;
        SET result=result+10;
    END";
    let logical_type = LogicalType::INTEGER;
    let parameters = [b"result".as_slice(), b"observed"].map(|name| Parameter { name, logical_type: logical_type.clone(), output: true });
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let compiled = compile_routine(parsed.root(), source, &parameters, None, COMPILE_OPTIONS)
        .unwrap().unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![Value::Null; 2]).unwrap();
    let request = run_to_query(&mut runtime, frame);
    let warning = Condition {
        code: 0,
        mysql_errno: 1292,
        diagnostic_code: None,
        sqlstate: *b"22007",
        message: Box::from(&b"Incorrect INTEGER value"[..]),
        severity: Severity::Warning,
        internal: false,
    };
    assert_eq!(runtime.resume(
        request.id,
        SqlReply::Warnings { values: vec![Value::Signed(0)], conditions: vec![warning] },
        WarningWindow { first: 0, total: 1, reset: false },
    ), Ok(None));
    assert_eq!(runtime.step(frame, 100), Ok(Event::HandlerBoundary));
    assert_eq!(runtime.step(frame, 100), Ok(Event::HandlerExited));
    let Ok(Event::Complete(Ok(completion))) = runtime.step(frame, 100) else {
        panic!("expected the procedure to complete");
    };
    assert_eq!(completion.outputs, [Value::Signed(18), Value::Signed(8)]);
}

#[test]
fn handler_wrapped_iterate_has_a_first_use_error_even_when_unreachable() {
    use crate::compiler::{FirstUseError, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    for (handler, jump, rejected) in [
        ("CONTINUE", "ITERATE", true),
        ("CONTINUE", "LEAVE", false),
        ("EXIT", "ITERATE", false),
    ] {
        let sql = format!("BEGIN
          DECLARE {handler} HANDLER FOR SQLWARNING SET @iterated=2;
          SET @iterated=1;
          mark: WHILE 1=0 DO {jump} mark; END WHILE;
        END");
        let source = sql.as_bytes();
        let parsed = parse(
            source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
        ).unwrap();
        let body = compile_routine(parsed.root(), source, &[], None, COMPILE_OPTIONS)
            .unwrap().expect("the routine can be registered");
        assert_eq!(matches!(body.program, Err(FirstUseError::UnsupportedIteration)), rejected);
    }
}

#[test]
fn handler_wrapped_iterate_allows_later_create_diagnostics() {
    use crate::compiler::{CompileError, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = b"BEGIN
      DECLARE CONTINUE HANDLER FOR SQLWARNING SET @iterated=2;
      mark: WHILE 1=0 DO
        ITERATE mark;
      END WHILE;
      SET @iterated=label_probe_missing_value;
    END";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
    ).unwrap();
    assert!(matches!(
        compile_routine(parsed.root(), source, &[], None, COMPILE_OPTIONS),
        Err(CompileError::UnknownSource(name)) if name == b"label_probe_missing_value"
    ));
}

#[test]
fn bare_set_prefers_the_local_scope_and_can_use_a_runtime_value() {
    use crate::compiler::{CommandKind, Parameter, SettingScope, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{
        CharacterType, CollationCoercibility, TextCollation,
        TextType,
    };

    let source = b"BEGIN
      DECLARE sql_select_limit BIGINT DEFAULT 10;
      SET sql_select_limit=42, time_zone=requested, observed=sql_select_limit;
      SET TIME_ZONE=DEFAULT;
    END";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
    ).unwrap();
    let text = TextType::utf8mb4(TextCollation::Utf8mb4UnicodeCi, CollationCoercibility::Implicit);
    let parameters = [
        Parameter {
            name: b"requested",
            logical_type: LogicalType::varchar(CharacterType { max_chars: 32, text }),
            output: false,
        },
        Parameter {
            name: b"observed",
            logical_type: LogicalType::BIGINT,
            output: true,
        },
    ];
    let body = compile_routine(parsed.root(), source, &parameters, None, COMPILE_OPTIONS)
        .unwrap().expect("bare system targets should compile");
    let [set, reset] = body.sql_commands.as_slice() else {
        panic!("only the two session assignments should issue host requests");
    };
    assert!(matches!(&set.kind, CommandKind::Setting { name, scope: SettingScope::Session, is_default: false, .. }
        if name == b"time_zone"));
    assert!(matches!(&reset.kind, CommandKind::Setting { name, scope: SettingScope::Session, is_default: true, .. }
        if name.eq_ignore_ascii_case(b"time_zone")));

    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![Value::Text(Arc::from(&b"+05:30"[..]), text)]).unwrap();
    for command in 0..2 {
        let Event::Sql(request) = runtime.step(frame, 100).unwrap() else {
            panic!("expected a session assignment");
        };
        assert_eq!(request.command, command);
        if command == 0 {
            assert!(matches!(&request.bindings[..], [Value::Text(value, _)] if &**value == b"+05:30"));
        } else {
            assert!(request.bindings.is_empty());
        }
        runtime.resume(request.id, SqlReply::Values(vec![]), crate::WarningWindow::default()).unwrap();
    }
    let Event::Complete(Ok(completed)) = runtime.step(frame, 100).unwrap() else {
        panic!("expected the procedure output");
    };
    assert_eq!(completed.outputs, [Value::Signed(42)]);
}

#[test]
fn set_validates_the_system_target_before_its_value() {
    use crate::compiler::{CompileError, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let bind = |source: &[u8], return_type, in_trigger| {
        let parsed = parse(
            source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
        ).unwrap();
        compile_routine(parsed.root(), source, &[], return_type, CompileOptions { in_trigger, ..COMPILE_OPTIONS })
    };
    for source in [b"SET missing=also_missing".as_slice(), b"SET SESSION missing=1"] {
        assert!(matches!(bind(source, None, false), Err(CompileError::UnknownTarget(name)) if name == b"missing"));
    }
    assert!(matches!(bind(b"SET time_zone=missing", None, false),
        Err(CompileError::UnknownSource(name)) if name == b"missing"));
    let logical_type = LogicalType::BIGINT;
    assert!(matches!(bind(b"BEGIN SET autocommit=missing; RETURN 0; END", Some(logical_type), false),
        Err(CompileError::RestrictedAutocommit)));
    assert!(matches!(bind(b"SET autocommit=OFF", None, true), Err(CompileError::RestrictedAutocommit)));
    assert!(bind(b"BEGIN DECLARE v BIGINT; SET v=DEFAULT; END", None, false).unwrap().is_none());
}

#[test]
fn named_set_binds_numeric_literals_with_their_sql_types() {
    use crate::compiler::{CommandKind, SettingScope, compile_routine};
    use sql_decimal::{DecimalDisplay, DecimalType};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = b"SET @@GLOBAL.sql_select_limit=10000, @negative=-1,
                      @wide=18446744073709551615, @fraction=123.40";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
    ).unwrap();
    let body = compile_routine(parsed.root(), source, &[], None, COMPILE_OPTIONS)
        .unwrap().expect("numeric SET literals should compile");
    let [global, negative, wide, fraction] = body.sql_commands.as_slice() else {
        panic!("each assignment should have one host command");
    };
    let signed = LogicalType::BIGINT;
    assert!(matches!(&global.kind, CommandKind::Setting { name, scope: SettingScope::Global, is_default: false, .. }
        if name == b"sql_select_limit"));
    assert_eq!(global.inputs, [signed.clone()]);
    assert_eq!(negative.inputs, [signed]);
    assert_eq!(wide.inputs, [LogicalType::UNSIGNED_BIGINT]);
    assert_eq!(fraction.inputs, [LogicalType::decimal(DecimalType::new(5, 2).unwrap())]);

    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![]).unwrap();
    for command in 0..4 {
        let request = loop {
            match runtime.step(frame, 100).unwrap() {
                Event::CheckStatus | Event::ClearDiagnostics => {}
                Event::Sql(request) => break request,
                _ => panic!("each assignment should produce a host request"),
            }
        };
        assert_eq!(request.command, command);
        if command == 3 {
            assert!(matches!(&request.bindings[..], [Value::Decimal(value)]
                if value.to_sql_text() == "123.40" && value.display() == DecimalDisplay::FixedScale(2)));
        }
        runtime.resume(request.id, SqlReply::Values(vec![]), crate::WarningWindow::default()).unwrap();
    }
}

#[test]
fn mixed_set_preserves_assignment_order_and_skips_the_rest_after_an_error() {
    use crate::compiler::{CommandKind, Parameter, SettingScope, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = b"BEGIN
      DECLARE CONTINUE HANDLER FOR 1298 SET caught=1;
      DECLARE CONTINUE HANDLER FOR SQLWARNING SET caught=observed;
      SET caught=0;
      SET observed=1, @@session.time_zone='+05:30', observed=2, @seen=observed;
      SET SESSION time_zone=DEFAULT;
    END";
    let logical_type = LogicalType::BIGINT;
    let parameters = [
        Parameter { name: b"observed", logical_type: logical_type.clone(), output: true },
        Parameter { name: b"caught", logical_type, output: true },
    ];
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|error| panic!("SET routine failed to parse: {error:?}"));
    let body = compile_routine(parsed.root(), source, &parameters, None, COMPILE_OPTIONS)
        .unwrap().expect("SET should compile");
    let [session, user, default] = body.sql_commands.as_slice() else {
        panic!("each nonlocal assignment should have one host command");
    };
    assert!(matches!(&session.kind, CommandKind::Setting { name, scope: SettingScope::Session, is_default: false, .. }
        if name == b"time_zone"));
    assert!(matches!(&user.kind, CommandKind::Setting { name, scope: SettingScope::User, is_default: false, .. }
        if name == b"seen"));
    assert!(matches!(&default.kind, CommandKind::Setting { name, scope: SettingScope::Session, is_default: true, .. }
        if name == b"time_zone"));
    let program = Arc::new(body.program.unwrap());
    for (fail, warn) in [(false, false), (true, false), (false, true)] {
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::clone(&program), vec![]).unwrap();
        let mut commands = Vec::new();
        let mut cleared = false;
        loop {
            match runtime.step(frame, 100).unwrap() {
                Event::CheckStatus | Event::HandlerExited => {}
                Event::ClearDiagnostics => {
                    assert!(commands.is_empty() && !cleared);
                    cleared = true;
                }
                Event::HandlerBoundary => {
                    assert!(warn);
                    assert_eq!(commands, [0, 1]);
                    assert_eq!(runtime.capture_handler_warning_count(frame, 1).unwrap().condition.mysql_errno, 1265);
                }
                Event::Sql(request) => {
                    assert!(cleared);
                    commands.push(request.command);
                    let reply = match request.command {
                        0 => {
                            assert!(matches!(&request.bindings[..], [Value::Text(value, _)] if &**value == b"+05:30"));
                            if fail {
                                SqlReply::Failure {
                                    condition: Condition {
                                        code: 0,
                                        mysql_errno: 1298,
                                        diagnostic_code: None,
                                        sqlstate: *b"HY000",
                                        message: Box::from(&b"Unknown time zone"[..]),
                                        severity: Severity::Error,
                                        internal: false,
                                    },
                                    written: Vec::new(),
                                }
                            } else if warn {
                                SqlReply::Warnings {
                                    values: Vec::new(),
                                    conditions: vec![Condition {
                                        code: 0,
                                        mysql_errno: 1265,
                                        diagnostic_code: None,
                                        sqlstate: *b"01000",
                                        message: Box::from(&b"Data truncated"[..]),
                                        severity: Severity::Warning,
                                        internal: false,
                                    }],
                                }
                            } else {
                                SqlReply::Values(vec![])
                            }
                        }
                        1 => {
                            assert_eq!(request.bindings, [Value::Signed(2)]);
                            SqlReply::Values(vec![])
                        }
                        2 => {
                            assert!(request.bindings.is_empty());
                            SqlReply::Values(vec![])
                        }
                        _ => panic!("unexpected SET command"),
                    };
                    if let Some(event) = runtime.resume(request.id, reply, WarningWindow { first: 0, total: u32::from(warn), reset: false }).unwrap() {
                        assert!(fail && matches!(event, Event::HandlerBoundary));
                        assert_eq!(runtime.capture_handler_warning_count(frame, 1).unwrap().condition.mysql_errno, 1298);
                    }
                }
                Event::Complete(Ok(result)) => {
                    assert_eq!(commands, if fail { vec![0, 2] } else { vec![0, 1, 2] });
                    assert_eq!(result.outputs, if fail {
                        [Value::Signed(1), Value::Signed(1)]
                    } else {
                        [Value::Signed(2), Value::Signed(if warn { 2 } else { 0 })]
                    });
                    break;
                }
                event => panic!("unexpected SET event {event:?}"),
            }
        }
    }
}

#[test]
fn compiled_diagnostics_project_local_slots_and_request_the_active_condition() {
    use crate::compiler::{CommandKind, Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = b"BEGIN
      DECLARE which_condition BIGINT DEFAULT 1;
      DECLARE saved_errno BIGINT;
      DECLARE CONTINUE HANDLER FOR SQLEXCEPTION
        GET STACKED DIAGNOSTICS CONDITION which_condition
          saved_errno = MYSQL_ERRNO, @saved_state = RETURNED_SQLSTATE;
      SIGNAL SQLSTATE '45000' SET MYSQL_ERRNO=30001;
      GET CURRENT DIAGNOSTICS @condition_count = NUMBER;
      SET observed = saved_errno;
    END";
    let runtime_type = LogicalType::BIGINT;
    let parameters = [Parameter { name: b"observed", logical_type: runtime_type, output: true }];
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|error| panic!("diagnostics routine failed to parse: {error:?}"));
    let body = compile_routine(parsed.root(), source, &parameters, None, COMPILE_OPTIONS)
        .unwrap().expect("diagnostics have a compiled routine");
    let [stacked, current] = body.sql_commands.as_slice() else {
        panic!("each diagnostics statement should have one host command");
    };
    assert!(matches!(stacked.kind, CommandKind::Diagnostics { stacked: true, ref slots } if slots == &[1, 2]));
    assert!(matches!(current.kind, CommandKind::Diagnostics { stacked: false, ref slots } if slots.is_empty()));
    let sql = std::str::from_utf8(&stacked.sql).unwrap();
    assert!(sql.contains("CONDITION :1"), "{sql}");
    assert!(sql.contains(":2 = MYSQL_ERRNO, @saved_state = RETURNED_SQLSTATE"), "{sql}");

    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![]).unwrap();
    let mut requests = 0;
    loop {
        match runtime.step(frame, 100).unwrap() {
            Event::CheckStatus | Event::HandlerExited => {}
            Event::HandlerBoundary => assert_eq!(
                runtime.capture_handler_warning_count(frame, 1).unwrap().condition.mysql_errno,
                30001,
            ),
            Event::Sql(request) => {
                let values = if requests == 0 {
                    assert_eq!(request.bindings, [Value::Signed(1), Value::Null]);
                    assert_eq!(runtime.stacked_diagnostics(request.id).unwrap().unwrap().condition.sqlstate, *b"45000");
                    vec![Value::Signed(1), Value::Signed(30001)]
                } else {
                    assert!(request.bindings.is_empty());
                    assert!(runtime.stacked_diagnostics(request.id).unwrap().is_none());
                    vec![]
                };
                runtime.resume(request.id, SqlReply::Values(values), WarningWindow::default()).unwrap();
                requests += 1;
            }
            Event::Complete(Ok(result)) => {
                assert_eq!(requests, 2);
                assert_eq!(result.outputs, [Value::Signed(30001)]);
                break;
            }
            event => panic!("unexpected diagnostics event {event:?}"),
        }
    }
}

#[test]
fn time_casts_use_the_current_statement_date_and_report_zone_transition_errors() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{
        CalendarDate, DateRepresentation, Error, FractionalSecondsPrecision, Temporal,
        EvalContext, TemporalType, TimestampTimeZone,
    };

    struct Zone { offset: i32, reject_local: bool }
    impl TimestampTimeZone for Zone {
        fn offset_at_utc(&self, _: i64) -> Result<i32, row_data::Error> {
            Ok(self.offset)
        }
        fn offset_at_local(&self, _: i64) -> Result<i32, row_data::Error> {
            if self.reject_local { Err(row_data::Error::InvalidTemporal) } else { Ok(self.offset) }
        }
    }

    let precision = FractionalSecondsPrecision::new(6).unwrap();
    let param = Parameter {
        name: b"span",
        logical_type: LogicalType::temporal(TemporalType::Time(precision)),
        output: false,
    };
    let run = |source: &[u8], return_type, date_representation, zone: &Zone, duration| {
        let parsed = parse(
            source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
        ).unwrap();
        let compiled = compile_routine(
            parsed.root(), source, std::slice::from_ref(&param), Some(LogicalType::temporal(return_type)),
            CompileOptions { date_representation, overflow: OverflowPolicy::Clamp, ..COMPILE_OPTIONS },
        ).unwrap().unwrap();
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![Value::Temporal(Temporal::Time(duration))]).unwrap();
        let context = EvalContext {
            time_zone: Some(zone),
            statement_timestamp: Some(1_704_670_200_000_000),
            ..EvalContext::default()
        };
        let Event::Complete(result) = runtime.step_with_context(frame, 100, context).unwrap() else {
            panic!("TIME conversion should complete without host SQL");
        };
        result.map(|value| value.returned)
    };
    let utc = Zone { offset: 0, reject_local: false };
    let east = Zone { offset: 19_800, reject_local: false };
    let gap = Zone { offset: -14_400, reject_local: true };
    let timestamp = TemporalType::Timestamp(precision);
    let datetime = TemporalType::DateTime(precision);
    assert_eq!(
        run(b"RETURN NOW(6)", datetime, DateRepresentation::Epoch, &east, 0),
        Ok(Return::Value(Value::Temporal(Temporal::DateTime(Some(1_704_690_000_000_000))))),
    );
    assert_eq!(
        run(b"RETURN UTC_TIMESTAMP(6)", datetime, DateRepresentation::Epoch, &east, 0),
        Ok(Return::Value(Value::Temporal(Temporal::DateTime(Some(1_704_670_200_000_000))))),
    );
    assert_eq!(
        run(b"RETURN CAST(span AS DATE)", TemporalType::Date, DateRepresentation::Calendar, &east, -1_000_001),
        Ok(Return::Value(Value::Temporal(Temporal::CalendarDate(CalendarDate { year: 2024, month: 1, day: 7 })))),
    );
    assert_eq!(
        run(b"RETURN span", timestamp, DateRepresentation::Epoch, &utc, 176_462_345_678),
        Ok(Return::Value(Value::Temporal(Temporal::Timestamp(Some(1_704_762_062_345_678))))),
    );
    assert_eq!(
        run(b"RETURN span", timestamp, DateRepresentation::Calendar, &gap, 9_000_123_456),
        Err(Fault::Scalar(Error::UnexpectedTimeZoneTransition)),
    );
}

#[test]
fn compiles_real_assignments_into_integer_and_decimal_slots() {
    use crate::compiler::{compile_routine, Parameter};
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{Decimal, DecimalType};

    let decimal = LogicalType::decimal(DecimalType::new(16, 2).unwrap());
    let signed = LogicalType::BIGINT;
    let unsigned = LogicalType::UNSIGNED_BIGINT;
    let parameters = [
        Parameter { name: b"amount", logical_type: LogicalType::DOUBLE, output: false },
        Parameter { name: b"credit", logical_type: LogicalType::FLOAT, output: false },
        Parameter { name: b"cents", logical_type: decimal, output: true },
        Parameter { name: b"whole", logical_type: signed, output: true },
        Parameter { name: b"count_out", logical_type: unsigned, output: true },
    ];
    let source = b"PROCEDURE p(IN amount DOUBLE, IN credit FLOAT,
        OUT cents DECIMAL(16,2), OUT whole BIGINT, OUT count_out BIGINT UNSIGNED)
      BEGIN
        DECLARE rounded DECIMAL(16,2) DEFAULT amount;
        SET cents = rounded;
        SET whole = amount;
        SET count_out = credit;
      END";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored procedure should parse"));
    let body = compile_routine(parsed.root(), source, &parameters, None, COMPILE_OPTIONS)
        .unwrap()
        .unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![
        Value::Float64(1.005), Value::Float32(-0.5), Value::Null, Value::Null, Value::Null,
    ]).unwrap();
    assert_eq!(
        runtime.step(frame, 100),
        Ok(Event::Complete(Ok(Completion {
            returned: Return::FellThrough,
            outputs: vec![
                Value::Decimal(Arc::new(Decimal::from_sql_text(b"1.01").unwrap())),
                Value::Signed(1),
                Value::Unsigned(0),
            ],
            restore_diagnostics: false,
            consume_warning: false,
        }))),
    );
}

#[test]
fn fixed_float_declarations_honor_decimal_conversion_at_compile_time() {
    use crate::compiler::compile_routine;
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let source = b"BEGIN DECLARE held FLOAT(17,9) DEFAULT 1234567.123456789; RETURN held; END";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored function body should parse"));

    for (convert, expected) in [(false, 1_234_567.125), (true, 1_234_567.123_456_789)] {
        let options = CompileOptions { convert_real_type_to_decimal: convert, ..COMPILE_OPTIONS };
        let body = compile_routine(
            parsed.root(), source, &[], Some(LogicalType::DOUBLE), options,
        ).unwrap().unwrap();
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(body.program.unwrap()), Vec::new()).unwrap();
        assert!(matches!(
            runtime.step(frame, 100),
            Ok(Event::Complete(Ok(Completion {
                returned: Return::Value(Value::Float64(value)), ..
            }))) if value == expected
        ));
    }
}

#[test]
fn compiles_bit_declarations_and_preserves_the_value_domain() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::BitType;

    let flags = LogicalType::bit(BitType::declare(9).unwrap());
    let signed = LogicalType::BIGINT;
    let parameters = [
        Parameter { name: b"input_bits", logical_type: flags.clone(), output: false },
        Parameter { name: b"copied", logical_type: flags, output: true },
        Parameter { name: b"matched", logical_type: signed, output: true },
    ];
    let source = b"PROCEDURE p(IN input_bits BIT(9), OUT copied BIT(9), OUT matched BIGINT)
      BEGIN
        DECLARE same_bits BIT(9) DEFAULT input_bits;
        DECLARE sample_bits BIT(9) DEFAULT B'100000001';
        SET copied = same_bits;
        SET matched = same_bits = sample_bits;
      END";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored procedure should parse"));
    let body = compile_routine(parsed.root(), source, &parameters, None, COMPILE_OPTIONS)
        .unwrap()
        .unwrap();
    let program = Arc::new(body.program.unwrap());
    for (source, expected) in [
        (Value::Bit(257), Value::Signed(1)),
        (Value::Bit(1), Value::Signed(0)),
        (Value::Null, Value::Null),
    ] {
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::clone(&program), vec![source.clone(), Value::Null, Value::Null]).unwrap();
        assert_eq!(
            runtime.step(frame, 100),
            Ok(Event::Complete(Ok(Completion {
                returned: Return::FellThrough,
                outputs: vec![source, expected],
                restore_diagnostics: false,
                consume_warning: false,
            }))),
        );
    }
}

#[test]
fn bit_arithmetic_preserves_the_unsigned_operand_and_exact_decimal_result() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{BitType, Decimal, DecimalType};

    let bits = LogicalType::bit(BitType::declare(64).unwrap());
    let decimal = LogicalType::decimal(DecimalType::new(22, 2).unwrap());
    let signed = LogicalType::BIGINT;
    let parameters = [
        Parameter { name: b"flags_in", logical_type: bits.clone(), output: false },
        Parameter { name: b"delta", logical_type: signed, output: false },
        Parameter { name: b"flags_out", logical_type: bits, output: true },
        Parameter { name: b"exact_out", logical_type: decimal, output: true },
    ];
    let source = b"PROCEDURE p(IN flags_in BIT(64), IN delta BIGINT,
                                   OUT flags_out BIT(64), OUT exact_out DECIMAL(22,2))
      BEGIN
        SET flags_out = flags_in + delta;
        SET exact_out = flags_in + 0.10;
      END";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored procedure should parse"));
    let body = compile_routine(parsed.root(), source, &parameters, None, COMPILE_OPTIONS)
        .unwrap()
        .unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(
        Arc::new(body.program.unwrap()), vec![Value::Bit(u64::MAX), Value::Signed(-1), Value::Null, Value::Null],
    ).unwrap();
    assert_eq!(
        runtime.step(frame, 100),
        Ok(Event::Complete(Ok(Completion {
            returned: Return::FellThrough,
            outputs: vec![
                Value::Bit(u64::MAX - 1),
                Value::Decimal(Arc::new(Decimal::from_sql_text(b"18446744073709551615.10").unwrap())),
            ],
            restore_diagnostics: false,
            consume_warning: false,
        }))),
    );
}

#[test]
fn bit_predicates_keep_exact_magnitudes_and_compare_in_and_case_pairwise() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{BitType, Decimal, DecimalType};

    let bits = LogicalType::bit(BitType::declare(64).unwrap());
    let decimal = LogicalType::decimal(DecimalType::new(24, 2).unwrap());
    let signed = LogicalType::BIGINT;
    let parameters = [
        Parameter { name: b"a", logical_type: bits.clone(), output: false },
        Parameter { name: b"b", logical_type: signed.clone(), output: false },
        Parameter { name: b"c", logical_type: decimal, output: false },
        Parameter { name: b"d", logical_type: LogicalType::DOUBLE, output: false },
        Parameter { name: b"outs", logical_type: signed.clone(), output: true },
        Parameter { name: b"membership", logical_type: signed.clone(), output: true },
        Parameter { name: b"branch", logical_type: signed.clone(), output: true },
        Parameter { name: b"within_bounds", logical_type: signed, output: true },
        Parameter { name: b"chosen", logical_type: bits, output: true },
    ];
    let source = b"PROCEDURE p(IN a BIT(64), IN b BIGINT, IN c DECIMAL(24,2), IN d DOUBLE,
                          OUT outs BIGINT, OUT membership BIGINT, OUT branch BIGINT,
                          OUT within_bounds BIGINT, OUT chosen BIT(64))
        BEGIN
            SET outs = a <=> c;
            SET membership = a IN (b,d);
            CASE a WHEN b THEN SET branch=1; WHEN d THEN SET branch=2;
                ELSE SET branch=0; END CASE;
            SET within_bounds = a BETWEEN b AND c;
            SET chosen = CASE WHEN a IS NULL THEN NULL ELSE IFNULL(a,a) END;
        END";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored procedure should parse"));
    let body = compile_routine(parsed.root(), source, &parameters, None, COMPILE_OPTIONS)
        .unwrap()
        .unwrap();
    let program = Arc::new(body.program.unwrap());
    for (bit, integer, decimal, double, expected) in [
        (u64::MAX, i64::MAX, b"18446744073709551615.01".as_slice(), 0.0, [0, 0, 0, 1]),
        (1 << 53 | 1, 1 << 53, b"9007199254740993.00", 0.0, [1, 0, 0, 1]),
        (1 << 53 | 1, 1 << 53, b"9007199254740993.00", (1u64 << 53) as f64, [1, 1, 2, 1]),
    ] {
        let values = vec![
            Value::Bit(bit),
            Value::Signed(integer),
            Value::Decimal(Arc::new(Decimal::from_sql_text(decimal).unwrap())),
            Value::Float64(double),
            Value::Null, Value::Null, Value::Null, Value::Null, Value::Null,
        ];
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::clone(&program), values).unwrap();
        let outputs = expected.into_iter().map(Value::Signed).chain([Value::Bit(bit)]).collect();
        assert_eq!(
            runtime.step(frame, 100),
            Ok(Event::Complete(Ok(Completion {
                returned: Return::FellThrough,
                outputs,
                restore_diagnostics: false,
                consume_warning: false,
            }))),
        );
    }
}

#[test]
fn mixed_bit_choices_follow_case_and_ifnull_result_types() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};
    use scalar::{BitType, Decimal, DecimalType};

    let bit = LogicalType::bit(BitType::declare(64).unwrap());
    let signed = LogicalType::TINYINT;
    let decimal = LogicalType::decimal(DecimalType::new(24, 2).unwrap());
    let parameters = [
        Parameter { name: b"bit_in", logical_type: bit, output: false },
        Parameter { name: b"signed_in", logical_type: signed, output: false },
        Parameter { name: b"case_out", logical_type: decimal.clone(), output: true },
        Parameter { name: b"coalesce_out", logical_type: decimal.clone(), output: true },
        Parameter { name: b"ifnull_out", logical_type: decimal.clone(), output: true },
        Parameter { name: b"reverse_out", logical_type: decimal, output: true },
    ];
    let source = b"PROCEDURE p(IN bit_in BIT(64), IN signed_in TINYINT,
        OUT case_out DECIMAL(24,2), OUT coalesce_out DECIMAL(24,2),
        OUT ifnull_out DECIMAL(24,2), OUT reverse_out DECIMAL(24,2))
      BEGIN
        SET case_out = CASE WHEN bit_in IS NULL THEN signed_in ELSE bit_in END;
        SET coalesce_out = COALESCE(bit_in,signed_in);
        SET ifnull_out = IFNULL(bit_in,signed_in);
        SET reverse_out = IFNULL(signed_in,bit_in);
      END";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine, StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored procedure should parse"));
    let body = compile_routine(parsed.root(), source, &parameters, None, COMPILE_OPTIONS)
        .unwrap()
        .unwrap();
    let program = Arc::new(body.program.unwrap());
    for (bit_in, signed_in, selected) in [
        (Value::Bit(u64::MAX), Value::Signed(-1), b"18446744073709551615.00".as_slice()),
        (Value::Bit(u64::MAX), Value::Null, b"18446744073709551615.00"),
        (Value::Null, Value::Signed(-1), b"-1.00"),
    ] {
        let mut runtime = Runtime::default();
        let frame = runtime.enter(
            Arc::clone(&program), vec![bit_in, signed_in, Value::Null, Value::Null, Value::Null, Value::Null],
        ).unwrap();
        let expected = [selected, selected, b"-1.00", b"-1.00"]
            .into_iter()
            .map(|bytes| Value::Decimal(Arc::new(Decimal::from_sql_text(bytes).unwrap())))
            .collect();
        assert_eq!(
            runtime.step(frame, 100),
            Ok(Event::Complete(Ok(Completion {
                returned: Return::FellThrough,
                outputs: expected,
                restore_diagnostics: false,
                consume_warning: false,
            }))),
        );
    }
}

#[test]
fn compiles_and_runs_a_decimal_procedure_from_stored_source() {
    use crate::compiler::{compile_routine, Parameter};
    use sql_decimal::{Decimal, DecimalType};
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let parameter_type = DecimalType::new(12, 4).unwrap();
    let parameters = [
        Parameter { name: b"amount", logical_type: LogicalType::decimal(parameter_type), output: false },
        Parameter { name: b"result", logical_type: LogicalType::decimal(parameter_type), output: true },
    ];
    let stored_source = b"PROCEDURE p(IN amount DECIMAL(12,4), OUT result DECIMAL(12,4)) BEGIN
        DECLARE local_amount DECIMAL(5,2);
        SET LOCAL_amount = amount;
        SET result = local_amount;
    END";
    let parsed = parse(
        stored_source,
        SqlMode::default(),
        ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored procedure should parse"));
    let compiled = compile_routine(parsed.root(), stored_source, &parameters, None, COMPILE_OPTIONS)
        .expect("stored procedure should bind")
        .expect("stored procedure should be supported");
    let value = |text: &[u8]| Value::Decimal(Arc::new(Decimal::from_sql_text(text).unwrap()));
    let mut runtime = Runtime::default();
    let frame = runtime
        .enter(Arc::new(compiled.program.unwrap()), vec![value(b"12.3456"), Value::Null])
        .unwrap();
    assert_eq!(
        runtime.step(frame, 100),
        Ok(Event::Complete(Ok(Completion {
            returned: Return::FellThrough,
            outputs: vec![value(b"12.3500")],
            restore_diagnostics: false,
            consume_warning: false,
        }))),
    );
}

#[test]
fn compiled_enum_set_locals_preserve_labels_across_domains_and_sql() {
    use crate::compiler::{compile_routine, Parameter};
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{CharacterType, CollationCoercibility, EnumSetInner, EnumSetKind, EnumSetType, TextCollation, TextType};

    let collation = TextCollation::Utf8mb4UnicodeCi;
    let text = TextType::utf8mb4(collation, CollationCoercibility::Implicit);
    let result = Parameter {
        name: b"result",
        logical_type: LogicalType::varchar(CharacterType { max_chars: 20, text }),
        output: true,
    };
    let source = b"PROCEDURE p(OUT result VARCHAR(20)) BEGIN
        DECLARE left_label ENUM('z','a') DEFAULT 'z';
        DECLARE right_label ENUM('a','z');
        DECLARE members SET('z','a');
        SET right_label=left_label;
        SET members='a,z';
        INSERT INTO events VALUES(right_label, members);
        SET result=right_label;
    END";
    let definition = |_: &parser::Node, name: &[u8]| {
        let (kind, labels) = match name {
            b"left_label" => (EnumSetKind::Enum, [b"z", b"a"]),
            b"right_label" => (EnumSetKind::Enum, [b"a", b"z"]),
            b"members" => (EnumSetKind::Set, [b"z", b"a"]),
            _ => return None,
        };
        EnumSetType::new(kind, labels.into_iter().map(|value| Arc::from(value.as_slice())).collect(), collation)
    };
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let compiled = compile_routine(parsed.root(), source, &[result], None, CompileOptions {
        local_enum_set: &definition, ..COMPILE_OPTIONS
    }).unwrap().expect("enum/set locals should compile");
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![Value::Null]).unwrap();
    let query = run_to_query(&mut runtime, frame);
    let inner = |kind, numeric, label: &[u8]| Value::EnumSetInner(Arc::new(EnumSetInner {
        kind, numeric, label: Arc::from(label),
    }));
    assert_eq!(query.bindings, [
        inner(EnumSetKind::Enum, 2, b"z"),
        inner(EnumSetKind::Set, 3, b"z,a"),
    ]);
    assert_eq!(runtime.resume(query.id, SqlReply::Values(vec![]), WarningWindow::default()), Ok(None));
    assert_eq!(runtime.step(frame, 100), Ok(Event::Complete(Ok(Completion {
        returned: Return::FellThrough,
        outputs: vec![Value::Text(Arc::from(b"z".as_slice()), text)],
        restore_diagnostics: false,
        consume_warning: false,
    }))));
}

#[test]
fn independent_signatures_remap_enum_ordinals_and_set_bits_by_label() {
    use crate::compiler::{compile_routine, Parameter};
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{EnumSetKind, EnumSetType, TextCollation};

    let source = b"BEGIN SET result=category; END";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    for (kind, value, expected) in [
        (EnumSetKind::Enum, Value::Enum(1), Value::Enum(2)),
        (EnumSetKind::Set, Value::Set(1), Value::Set(2)),
    ] {
        let signature = |labels: [&[u8]; 2]| {
            LogicalType::enum_set(EnumSetType::new(kind,
                labels.into_iter().map(Arc::from).collect(), TextCollation::DEFAULT).unwrap())
        };
        let program = {
            let params = [
                Parameter { name: b"category", logical_type: signature([b"z", b"a"]), output: false },
                Parameter { name: b"result", logical_type: signature([b"a", b"z"]), output: true },
            ];
            compile_routine(parsed.root(), source, &params, None, COMPILE_OPTIONS)
                .unwrap().unwrap().program.unwrap()
        };
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(program), vec![value, Value::Null]).unwrap();
        let Ok(Event::Complete(Ok(result))) = runtime.step(frame, 100) else {
            panic!("the conversion should run locally");
        };
        assert_eq!(result.outputs, [expected]);
    }
}

#[test]
fn zero_addition_uses_enum_ordinals_and_rounded_set_masks_locally() {
    use crate::compiler::{compile_routine, Parameter};
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{EnumSetKind, EnumSetType, TextCollation};

    let text = TextCollation::Utf8mb4GeneralCi;
    let [category, members] = [
        EnumSetType::new(EnumSetKind::Enum, [b"9", b"0"].map(|label| Arc::from(label.as_slice())).to_vec(), text).unwrap(),
        EnumSetType::new(EnumSetKind::Set, (1..=64).map(|i: u8| Arc::from([i])).collect(), text).unwrap(),
    ].map(LogicalType::enum_set);
    let params = [
        Parameter { name: b"category", logical_type: category, output: false },
        Parameter { name: b"members", logical_type: members, output: false },
        Parameter { name: b"ordinal", logical_type: LogicalType::INTEGER, output: true },
        Parameter { name: b"mask_value", logical_type: LogicalType::UNSIGNED_BIGINT, output: true },
    ];
    let source = b"BEGIN SET ordinal=0+category; SET mask_value=members+0; END";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    for (category, members, overflow, expected) in [
        (Value::Enum(2), Value::Set(1), OverflowPolicy::Error, [Value::Signed(2), Value::Unsigned(1)]),
        (Value::Enum(0), Value::Set((1 << 63) + 1), OverflowPolicy::Error, [Value::Signed(0), Value::Unsigned(1 << 63)]),
        (Value::Null, Value::Null, OverflowPolicy::Error, [Value::Null, Value::Null]),
        (Value::Enum(1), Value::Set(u64::MAX), OverflowPolicy::Clamp, [Value::Signed(1), Value::Unsigned(u64::MAX)]),
    ] {
        let compiled = compile_routine(parsed.root(), source, &params, None, CompileOptions {
            overflow, ..COMPILE_OPTIONS
        }).unwrap().unwrap();
        assert!(compiled.sql_commands.is_empty());
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![category, members, Value::Null, Value::Null]).unwrap();
        assert!(matches!(runtime.step(frame, 100), Ok(Event::Complete(Ok(Completion { outputs, .. })))
            if outputs == expected));
    }
}

#[test]
fn nested_enum_set_assignment_uses_native_arithmetic_and_choice() {
    use crate::compiler::{compile_routine, Parameter};
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{EnumSetKind, EnumSetType, TextCollation};

    let integer = LogicalType::INTEGER;
    let category = LogicalType::enum_set(EnumSetType::new(EnumSetKind::Enum, [b"9", b"0"].map(|label| Arc::from(label.as_slice())).to_vec(),
        TextCollation::Utf8mb4GeneralCi).unwrap());
    let params = [
        Parameter { name: b"category", logical_type: category, output: false },
        Parameter { name: b"amount", logical_type: integer.clone(), output: false },
        Parameter { name: b"result", logical_type: integer, output: true },
    ];
    let source = b"BEGIN SET result=amount*100+COALESCE(category+2,8)-1; END";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let compiled = compile_routine(parsed.root(), source, &params, None, COMPILE_OPTIONS).unwrap().unwrap();
    assert!(compiled.sql_commands.is_empty());
    let program = Arc::new(compiled.program.unwrap());
    for (category, expected) in [(Value::Enum(2), 303), (Value::Null, 307)] {
        let mut runtime = Runtime::default();
        let frame = runtime.enter(program.clone(), vec![category, Value::Signed(3), Value::Null]).unwrap();
        assert!(matches!(runtime.step(frame, 100), Ok(Event::Complete(Ok(Completion { outputs, .. })))
            if outputs == [Value::Signed(expected)]));
    }
}

#[test]
fn enum_set_division_assignment_keeps_the_sql_operand_domains() {
    use crate::compiler::{compile_routine, CommandKind, Parameter, QueryMode};
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{EnumSetInner, EnumSetKind, EnumSetType, TextCollation};

    let integer = LogicalType::INTEGER;
    let collation = TextCollation::Utf8mb4GeneralCi;
    let [category, members] = [EnumSetKind::Enum, EnumSetKind::Set].map(|kind| {
        EnumSetType::new(kind, [b"z".as_slice(), b"a"].into_iter().map(Arc::from).collect(), collation).unwrap()
    }).map(LogicalType::enum_set);
    let params = [
        Parameter { name: b"category", logical_type: category, output: false },
        Parameter { name: b"members", logical_type: members, output: false },
        Parameter { name: b"result", logical_type: integer, output: true },
    ];
    let source = b"BEGIN SET result=COALESCE(category DIV 1,8)+members+0; SET result=result+1; END";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    assert!(compile_routine(parsed.root(), source, &params, None, COMPILE_OPTIONS).unwrap().is_none());
    let options = CompileOptions {
        sql_argument_type: &|sql, inputs, context| {
            assert_eq!(sql, b"COALESCE(? DIV 1,8)+?+0");
            assert!(matches!(inputs, [first, second]
                if matches!(first.as_enum_set_inner(), Some((EnumSetKind::Enum, _)))
                    && matches!(second.as_enum_set_inner(), Some((EnumSetKind::Set, _)))));
            assert_eq!(context, SqlOperandContext::ScalarFunction);
            Some(SqlArgumentType::HostOnly)
        },
        ..COMPILE_OPTIONS
    };
    let body = compile_routine(parsed.root(), source, &params, None, options).unwrap().unwrap();
    let [command] = body.sql_commands.as_slice() else { panic!("expected only the ENUM/SET computation to use SQL") };
    assert!(matches!(command.kind, CommandKind::SqlValue { mode: QueryMode::Declared, is_query: false, .. }));
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(body.program.unwrap()), vec![Value::Null, Value::Set(3), Value::Null]).unwrap();
    let query = run_to_query(&mut runtime, frame);
    assert_eq!(query.bindings, [Value::Null, Value::EnumSetInner(Arc::new(EnumSetInner {
        kind: EnumSetKind::Set, numeric: 3, label: Arc::from(&b"z,a"[..]),
    }))]);
    runtime.resume(query.id, SqlReply::Values(vec![Value::Signed(11)]), WarningWindow::default()).unwrap();
    assert!(matches!(runtime.step(frame, 100), Ok(Event::Complete(Ok(Completion { outputs, .. })))
        if outputs == [Value::Signed(12)]));
}

#[test]
fn compiled_enum_signature_converts_between_local_and_result_domains() {
    use crate::compiler::{compile_routine, Parameter};
    use parser::{parse, ParseMode, SqlMode, StackBounds};
    use scalar::{EnumSetKind, EnumSetType, TextCollation};

    let definition = |labels: [&[u8]; 2]| {
        EnumSetType::new(EnumSetKind::Enum, labels.into_iter().map(Arc::from).collect(),
            TextCollation::Utf8mb4GeneralCi).unwrap()
    };
    let category = LogicalType::enum_set(definition([b"z", b"a"]));
    let result_type = LogicalType::enum_set(definition([b"a", b"z"]));
    let parameter = Parameter { name: b"category", logical_type: category, output: false };
    let source = b"FUNCTION p(category ENUM('z','a')) RETURNS ENUM('a','z')
        BEGIN
            DECLARE local_value ENUM('z','a','m');
            SET local_value=category;
            RETURN local_value;
        END";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let compiled = compile_routine(parsed.root(), source, &[parameter], Some(result_type),
        CompileOptions {
            local_enum_set: &|_, _| EnumSetType::new(EnumSetKind::Enum,
                vec![Arc::from(&b"z"[..]), Arc::from(&b"a"[..]), Arc::from(&b"m"[..])],
                TextCollation::Utf8mb4GeneralCi),
            ..COMPILE_OPTIONS
        }).unwrap().expect("enum signature should compile");
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![Value::Enum(1)]).unwrap();
    assert_eq!(runtime.step(frame, 100), Ok(Event::Complete(Ok(Completion {
        returned: Return::Value(Value::Enum(2)),
        outputs: vec![],
        restore_diagnostics: false,
        consume_warning: false,
    }))));
}

#[test]
fn compiled_select_into_binds_scope_slots_and_consumes_the_reply() {
    use crate::compiler::{compile_routine, Parameter};
    use sql_decimal::{Decimal, DecimalType};
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let decimal_type = DecimalType::new(5, 2).unwrap();
    let parameters = [
        Parameter { name: b"threshold", logical_type: LogicalType::decimal(decimal_type), output: false },
        Parameter { name: b"answer", logical_type: LogicalType::decimal(decimal_type), output: true },
    ];
    let source = b"PROCEDURE p(IN threshold DECIMAL(5,2), OUT answer DECIMAL(5,2)) BEGIN
        DECLARE amount DECIMAL(10,4);
        SELECT f.amount INTO amount FROM figures f WHERE f.id = threshold;
        SET answer = amount;
    END";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored procedure should parse"));
    let compiled = compile_routine(parsed.root(), source, &parameters, None, COMPILE_OPTIONS)
        .unwrap()
        .expect("SELECT INTO should compile");
    assert_eq!(compiled.sql_commands[0].sql, b"SELECT f.amount FROM figures f WHERE f.id = :0");
    assert_eq!(compiled.sql_commands[0].inputs, [LogicalType::decimal(decimal_type)]);
    assert_eq!(compiled.sql_commands[0].outputs, [LogicalType::decimal(DecimalType::new(10, 4).unwrap())]);
    let value = |text: &[u8]| Value::Decimal(Arc::new(Decimal::from_sql_text(text).unwrap()));
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![value(b"2"), Value::Null]).unwrap();
    let query = run_to_query(&mut runtime, frame);
    assert_eq!((query.command, query.bindings), (0, vec![value(b"2")]));
    assert_eq!(
        runtime.resume(query.id, SqlReply::Values(vec![value(b"12.3456")]), WarningWindow::default()),
        Ok(None),
    );
    assert_eq!(
        runtime.step(frame, 100),
        Ok(Event::Complete(Ok(Completion {
            returned: Return::FellThrough,
            outputs: vec![value(b"12.35")],
            restore_diagnostics: false,
            consume_warning: false,
        }))),
    );
}

#[test]
fn repeat_iterate_checks_until_before_reentering_the_body() {
    use crate::compiler::{compile_routine, Parameter};
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let parameters = [Parameter {
        name: b"result",
        logical_type: LogicalType::INTEGER,
        output: true,
    }];
    let source = b"PROCEDURE p(OUT result INT) BEGIN
        SET result = 0;
        again: REPEAT
            IF result = 0 THEN
                SET result = 1;
                ITERATE AGAIN;
            END IF;
            SET result = 99;
            LEAVE again;
        UNTIL result = 1 END REPEAT again;
    END";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored procedure should parse"));
    let compiled = compile_routine(parsed.root(), source, &parameters, None, COMPILE_OPTIONS)
        .expect("stored procedure should bind")
        .expect("labeled repeat should compile");
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![Value::Null]).unwrap();
    assert_eq!(
        runtime.step(frame, 100),
        Ok(Event::Complete(Ok(Completion {
            returned: Return::FellThrough,
            outputs: vec![Value::Signed(1)],
            restore_diagnostics: false,
            consume_warning: false,
        }))),
    );
}

#[test]
fn compiled_membership_returns_signed_truth_and_stops_on_a_match() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let logical_type = LogicalType::BIGINT;
    let parameters = [
        Parameter { name: b"needle", logical_type: logical_type.clone(), output: false },
        Parameter { name: b"bound", logical_type: logical_type.clone(), output: false },
        Parameter { name: b"result", logical_type, output: true },
    ];
    let source = b"PROCEDURE p(IN needle BIGINT, IN bound BIGINT, OUT result BIGINT) BEGIN
        DECLARE member BIGINT DEFAULT needle NOT IN (1, bound + 1, NULL);
        SET result = member;
    END";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored procedure should parse"));
    let compiled = compile_routine(parsed.root(), source, &parameters, None, COMPILE_OPTIONS)
        .expect("membership should bind")
        .expect("membership should compile without a SQL host");
    assert!(compiled.sql_commands.is_empty());
    let program = Arc::new(compiled.program.unwrap());
    for (needle, bound, expected) in [
        (1, i64::MAX, Value::Signed(0)),
        (2, 1, Value::Signed(0)),
        (2, 3, Value::Null),
    ] {
        let mut runtime = Runtime::default();
        let frame = runtime
            .enter(Arc::clone(&program), vec![Value::Signed(needle), Value::Signed(bound), Value::Null])
            .unwrap();
        assert_eq!(
            runtime.step(frame, 100),
            Ok(Event::Complete(Ok(Completion {
                returned: Return::FellThrough,
                outputs: vec![expected],
                restore_diagnostics: false,
                consume_warning: false,
            }))),
        );
    }
}

#[test]
fn compiled_integer_casts_and_bitwise_assignment_keep_runtime_bits() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let logical_type = LogicalType::BIGINT;
    let parameters = [
        Parameter { name: b"source", logical_type: logical_type.clone(), output: false },
        Parameter { name: b"result", logical_type, output: true },
    ];
    let source = b"PROCEDURE p(IN source BIGINT, OUT result BIGINT) BEGIN
        DECLARE bits BIGINT UNSIGNED DEFAULT CAST(source AS UNSIGNED);
        SET result = CAST(bits >> 1 AS SIGNED);
    END";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored procedure should parse"));
    let compiled = compile_routine(parsed.root(), source, &parameters, None, COMPILE_OPTIONS)
        .expect("integer casts should bind")
        .expect("integer bit expressions should compile without a SQL host");
    assert!(compiled.sql_commands.is_empty());
    let program = Arc::new(compiled.program.unwrap());
    for (source, expected) in [
        (Value::Signed(-1), Value::Signed(i64::MAX)),
        (Value::Signed(20), Value::Signed(10)),
        (Value::Null, Value::Null),
    ] {
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::clone(&program), vec![source, Value::Null]).unwrap();
        assert_eq!(
            runtime.step(frame, 100),
            Ok(Event::Complete(Ok(Completion {
                returned: Return::FellThrough,
                outputs: vec![expected],
                restore_diagnostics: false,
                consume_warning: false,
            }))),
        );
    }
}

#[test]
fn oversized_membership_uses_the_legacy_compiler() {
    use crate::compiler::{Parameter, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let logical_type = LogicalType::BIGINT;
    let parameters = [Parameter { name: b"needle", logical_type: logical_type.clone(), output: false }];
    let source = format!(
        "FUNCTION f(needle BIGINT) RETURNS BIGINT BEGIN RETURN needle IN ({}1); END",
        "1,".repeat(65_535)
    );
    let parsed = parse(
        source.as_bytes(), SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored function should parse"));
    assert!(
        compile_routine(parsed.root(), source.as_bytes(), &parameters, Some(logical_type), COMPILE_OPTIONS)
            .expect("the evaluator limit should not reject the function")
            .is_none()
    );
}

#[test]
fn compiled_case_without_else_returns_case_not_found() {
    use crate::compiler::compile_routine;
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let source = b"PROCEDURE p() BEGIN
        DECLARE result INT DEFAULT 0;
        CASE 1
            WHEN 2 THEN SET result = 99;
        END CASE;
    END";
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored procedure should parse"));
    let compiled = compile_routine(parsed.root(), source, &[], None, COMPILE_OPTIONS)
        .expect("stored procedure should bind")
        .expect("CASE should compile");
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![]).unwrap();
    assert_eq!(runtime.step(frame, 100), Ok(Event::Complete(Err(Fault::CaseNotFound))));
}

fn local(slot: Slot) -> Arc<PhysicalExpr> {
    PhysicalExpr::input(scalar::InputSlot(slot))
}

fn literal(value: Value) -> Arc<PhysicalExpr> {
    PhysicalExpr::constant(value)
}

fn loop_and_query() -> Arc<Program> {
    let condition = PhysicalExpr::try_new(PhysicalExprKind::Binary(
        BinaryOp::Compare(Comparison::Lt), local(0), local(1),
    )).unwrap();
    let increment = PhysicalExpr::try_new(PhysicalExprKind::Binary(
        BinaryOp::AddSigned, local(0), literal(Value::Signed(1)),
    )).unwrap();
    Arc::new(
        Program::prepare(
            vec![
                Instruction::Branch {
                    condition,
                    otherwise: 3,
                },
                Instruction::Assign {
                    slot: 0,
                    expression: increment,
                },
                Instruction::Jump(0),
                Instruction::Sql {
                    command: 42,
                    bindings: Box::new([local(0)]),
                    outputs: Box::new([2]),
                },
                Instruction::Return(Some(local(0))),
            ],

            vec![2],
            3,
        )
        .unwrap(),
    )
}

fn run_to_query(runtime: &mut Runtime, frame: FrameId) -> SqlRequest {
    loop {
        match runtime.step(frame, 100).unwrap() {
            Event::CheckStatus => {}
            Event::Sql(request) => return request,
            event => panic!("expected SQL request, got {event:?}"),
        }
    }
}

#[test]
fn compiled_cursor_captures_its_binding_at_open() {
    use crate::compiler::compile_routine;
    use parser::{parse, ParseMode, SqlMode, StackBounds};

    let source = "PROCEDURE p() BEGIN
        DECLARE minimum INT DEFAULT 1;
        DECLARE `游A` CURSOR FOR SELECT n FROM figures WHERE n >= minimum;
        SET minimum = 3;
        OPEN `游a`;
        CLOSE `游A`;
    END".as_bytes();
    let parsed = parse(
        source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX },
    ).unwrap_or_else(|_| panic!("stored procedure should parse"));
    let compiled = compile_routine(parsed.root(), source, &[], None, COMPILE_OPTIONS)
        .expect("cursor should bind")
        .expect("cursor should compile");
    let mut runtime = Runtime::default();
    let commands = compiled.sql_commands;
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![]).unwrap();
    let opened = run_to_query(&mut runtime, frame);
    assert_eq!(commands[opened.command as usize].sql, b"SELECT n FROM figures WHERE n >= :0");
    assert_eq!(opened.bindings, [Value::Signed(3)]);
    runtime.resume(opened.id, SqlReply::Values(vec![]), WarningWindow::default()).unwrap();
    let closed = run_to_query(&mut runtime, frame);
    assert_ne!(opened.command, closed.command);
    assert!(closed.bindings.is_empty());
}

#[test]
fn cursor_declaration_binds_the_name_and_preserves_the_query() {
    use crate::compiler::{PackageCursorDeclaration, bind_package_cursor_declaration};
    use parser::routine::block_declarations;
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = b"PROCEDURE p() BEGIN DECLARE LiveRows CURSOR FOR SELECT id FROM records; END";
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let [syntax] = block_declarations(parsed.root()) else {
        panic!("expected one cursor declaration");
    };
    match bind_package_cursor_declaration(syntax, 64, |_| false) {
        PackageCursorDeclaration::Bound { name, query } => {
            assert_eq!(name, b"LiveRows");
            let span = query.span();
            assert_eq!(&source[span.start..span.end], b"SELECT id FROM records");
        }
        _ => panic!("expected a bound cursor declaration"),
    }
    assert!(matches!(
        bind_package_cursor_declaration(syntax, 64, |name| name.eq_ignore_ascii_case(b"liverows")),
        PackageCursorDeclaration::Duplicate(b"LiveRows"),
    ));
    assert!(matches!(
        bind_package_cursor_declaration(syntax, 7, |_| panic!("overlong names must not reach the catalog")),
        PackageCursorDeclaration::NameTooLong(b"LiveRows"),
    ));

    let source = "PROCEDURE p() BEGIN DECLARE `游标` CURSOR FOR SELECT 1; END".as_bytes();
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let [syntax] = block_declarations(parsed.root()) else {
        panic!("expected one cursor declaration");
    };
    assert!(matches!(
        bind_package_cursor_declaration(syntax, 64, |_| false),
        PackageCursorDeclaration::Bound { name, .. } if name == "游标".as_bytes(),
    ));
}

#[test]
fn package_cursor_requests_do_not_use_routine_cursor_state() {
    use crate::compiler::{CommandKind, PackageCursor, PackageScope, compile_routine};
    use parser::{ParseMode, SqlMode, StackBounds, parse};

    let source = "PROCEDURE p() BEGIN
        DECLARE observed INT;
        OPEN `游标`;
        FETCH `游标` INTO observed;
        CLOSE `游标`;
    END".as_bytes();
    let parsed = parse(source, SqlMode::default(), ParseMode::Routine,
        StackBounds { low: 0, high: usize::MAX }).unwrap();
    let options = CompileOptions {
        package_scope: Some(PackageScope {
            name_exists: &|_| false,
            variable: &|_| None,
            cursor: &|name| {
                assert_eq!(name, "游标".as_bytes());
                PackageCursorLookup::Found(PackageCursor { index: 8, in_body: true })
            },
            can_cast: &|_, _| false,
        }),
        ..COMPILE_OPTIONS
    };
    let compiled = compile_routine(parsed.root(), source, &[], None, options).unwrap().unwrap();
    assert_eq!(compiled.cursor_slots, 0);
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(compiled.program.unwrap()), vec![]).unwrap();
    for (action, values) in [
        (CursorAction::Open, vec![]),
        (CursorAction::Fetch, vec![Value::Signed(7)]),
        (CursorAction::Close, vec![]),
    ] {
        let request = run_to_query(&mut runtime, frame);
        let command = &compiled.sql_commands[request.command as usize];
        assert!(matches!(command.kind, CommandKind::PackageCursor(kind, PackageCursor { index: 8, in_body: true })
            if kind == action));
        assert_eq!(command.route_position.is_some(), action == CursorAction::Open);
        runtime.resume(request.id, SqlReply::Values(values), WarningWindow::default()).unwrap();
    }
}

#[test]
fn native_loop_yields_one_query_and_resumes_with_its_owned_result() {
    let mut runtime = Runtime::default();
    let frame = runtime
        .enter(
            loop_and_query(),
            vec![Value::Signed(0), Value::Signed(10000)],
        )
        .unwrap();
    let query = run_to_query(&mut runtime, frame);
    assert_eq!(query.command, 42);
    assert_eq!(query.bindings, [Value::Signed(10000)]);

    let bytes = Value::Binary(Arc::from([0, 255]));
    assert_eq!(
        runtime.resume(query.id, SqlReply::Values(vec![bytes.clone()]), WarningWindow::default()),
        Ok(None)
    );
    assert_eq!(
        runtime.step(frame, 100),
        Ok(Event::Complete(Ok(Completion {
            returned: Return::Value(Value::Signed(10000)),
            outputs: vec![bytes],
            restore_diagnostics: false,
            consume_warning: false,
        }))),
    );
}

#[test]
fn reentry_keeps_the_parent_suspended_and_replies_are_frame_scoped() {
    let mut runtime = Runtime::default();
    let program = loop_and_query();
    let parent = runtime
        .enter(program.clone(), vec![Value::Signed(0), Value::Signed(1)])
        .unwrap();
    let parent_query = run_to_query(&mut runtime, parent);
    let child = runtime
        .enter(program, vec![Value::Signed(0), Value::Signed(2)])
        .unwrap();
    let child_query = run_to_query(&mut runtime, child);

    assert_eq!(
        runtime.resume(parent_query.id, SqlReply::Values(vec![Value::Null]), WarningWindow::default()),
        Err(ProtocolError::InvalidFrame)
    );
    assert_eq!(
        runtime.resume(child_query.id, SqlReply::Values(vec![]), WarningWindow::default()),
        Err(ProtocolError::InvalidOutputCount)
    );
    assert_eq!(runtime.step(child, 100), Err(ProtocolError::WrongReply));
    assert_eq!(
        runtime.cancel(child),
        Ok(Event::Complete(Err(Fault::Cancelled)))
    );
    assert_eq!(
        runtime.resume(child_query.id, SqlReply::Values(vec![Value::Null]), WarningWindow::default()),
        Err(ProtocolError::InvalidFrame)
    );
    assert_eq!(
        runtime.resume(parent_query.id, SqlReply::Values(vec![Value::Null]), WarningWindow::default()),
        Ok(None)
    );
    assert_eq!(
        runtime.step(parent, 100),
        Ok(Event::Complete(Ok(Completion {
            returned: Return::Value(Value::Signed(1)),
            outputs: vec![Value::Null],
            restore_diagnostics: false,
            consume_warning: false,
        }))),
    );
}

#[test]
fn distinguishing_null_return_from_absent_return() {
    for (instructions, expected) in [
        (vec![], Return::FellThrough),
        (vec![Instruction::Return(None)], Return::Procedure),
        (
            vec![Instruction::Return(Some(literal(Value::Null)))],
            Return::Value(Value::Null),
        ),
    ] {
        let program = Program::prepare(instructions, vec![], 2).unwrap();
        let mut runtime = Runtime::default();
        let frame = runtime.enter(Arc::new(program), vec![]).unwrap();
        assert_eq!(
            runtime.step(frame, 1),
            Ok(Event::Complete(Ok(Completion {
                returned: expected,
                outputs: vec![],
                restore_diagnostics: false,
                consume_warning: false,
            }))),
        );
    }
}

#[test]
fn host_conditions_preserve_identity_and_message() {
    let mut runtime = Runtime::default();
    let frame = runtime
        .enter(loop_and_query(), vec![Value::Signed(0), Value::Signed(1)])
        .unwrap();
    let query = run_to_query(&mut runtime, frame);
    let condition = || Condition {
        code: -1,
        diagnostic_code: None,
        mysql_errno: 1644,
        sqlstate: *b"45000",
        message: Box::from(b"host condition".as_slice()),
        severity: Severity::Error,
        internal: false,
    };
    assert_eq!(
        runtime.resume(query.id, SqlReply::Failure { condition: condition(), written: vec![] },
            WarningWindow::default()),
        Ok(Some(Event::Complete(Err(Fault::Sql(condition()))))),
    );
    assert_eq!(runtime.step(frame, 100), Err(ProtocolError::InvalidFrame));
}

#[test]
fn a_query_without_a_row_leaves_its_destinations_unchanged() {
    let mut runtime = Runtime::default();
    let frame = runtime
        .enter(
            loop_and_query(),
            vec![Value::Signed(0), Value::Signed(1), Value::Signed(7)],
        )
        .unwrap();
    let query = run_to_query(&mut runtime, frame);
    assert_eq!(
        runtime.resume(query.id, SqlReply::Unchanged(None), WarningWindow::default()),
        Ok(None)
    );
    assert_eq!(
        runtime.step(frame, 100),
        Ok(Event::Complete(Ok(Completion {
            returned: Return::Value(Value::Signed(1)),
            outputs: vec![Value::Signed(7)],
            restore_diagnostics: false,
            consume_warning: false,
        }))),
    );
}

fn after_handling(runtime: &mut Runtime, frame: FrameId) -> Result<Event, ProtocolError> {
    loop {
        let event = runtime.step(frame, 100)?;
        if !matches!(event, Event::HandlerBoundary | Event::HandlerExited) {
            return Ok(event);
        }
    }
}

fn duplicate_key() -> Condition {
    Condition {
        code: -5024,
        diagnostic_code: None,
        mysql_errno: 1062,
        sqlstate: *b"23000",
        message: Box::from(b"duplicate key".as_slice()),
        severity: Severity::Error,
        internal: false,
    }
}

#[test]
fn inner_handler_takes_precedence_and_the_next_statement_resumes() {
    let program = Program::prepare(
        vec![
            Instruction::Sql {
                command: 1,
                bindings: Box::new([]),
                outputs: Box::new([]),
            },
            Instruction::Return(Some(local(0))),
            Instruction::Assign {
                slot: 0,
                expression: literal(Value::Null),
            },
            Instruction::EndHandler,
            Instruction::Assign {
                slot: 0,
                expression: literal(Value::Signed(1)),
            },
            Instruction::EndHandler,
        ],

        vec![],
        2,
    )
    .unwrap()
    .with_handlers(vec![
        Handler {
            protected: 0..1,
            depth: 1,
            entry: 2,
            body_end: 4,
            resume: 1,
            conditions: Box::new([Matcher::ErrorNumber(1062)]),
        },
        Handler {
            protected: 0..1,
            depth: 2,
            entry: 4,
            body_end: 6,
            resume: 1,
            conditions: Box::new([Matcher::Exception]),
        },
    ])
    .unwrap();

    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(program), vec![]).unwrap();
    let request = run_to_query(&mut runtime, frame);
    assert_eq!(
        runtime.resume(request.id, SqlReply::Failure { condition: duplicate_key(), written: vec![] },
            WarningWindow::default()),
        Ok(Some(Event::HandlerBoundary))
    );
    assert_eq!(
        after_handling(&mut runtime, frame),
        Ok(Event::Complete(Ok(Completion {
            returned: Return::Value(Value::Signed(1)),
            outputs: vec![],
            restore_diagnostics: false,
            consume_warning: false,
        })))
    );
}

#[test]
fn resignal_keeps_the_condition_and_an_exit_handler_skips_the_body() {
    let program = Program::prepare(
        vec![
            Instruction::Raise(duplicate_key()),
            Instruction::Return(Some(literal(Value::Null))),
            Instruction::Resignal(Resignal::default()),
            Instruction::EndHandler,
            Instruction::Assign {
                slot: 0,
                expression: literal(Value::Signed(1)),
            },
            Instruction::EndHandler,
            Instruction::Return(Some(local(0))),
        ],

        vec![],
        2,
    )
    .unwrap()
    .with_handlers(vec![
        Handler {
            protected: 0..1,
            depth: 1,
            entry: 4,
            body_end: 6,
            resume: 6,
            conditions: Box::new([Matcher::SqlState(*b"23000")]),
        },
        Handler {
            protected: 0..1,
            depth: 2,
            entry: 2,
            body_end: 4,
            resume: 1,
            conditions: Box::new([Matcher::ErrorNumber(1062)]),
        },
    ])
    .unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(program), vec![]).unwrap();
    assert_eq!(
        after_handling(&mut runtime, frame),
        Ok(Event::Complete(Ok(Completion {
            returned: Return::Value(Value::Signed(1)),
            outputs: vec![],
            restore_diagnostics: false,
            consume_warning: false,
        })))
    );
}

#[test]
fn stacked_diagnostics_are_scoped_to_the_pending_handler_request() {
    let program = Program::prepare(
        vec![
            Instruction::Signal(Signal {
                sqlstate: *b"01000",
                mysql_errno: Some(30029),
                message: Some(Box::from(&b"raised warning"[..])),
            }),
            Instruction::Return(None),
            Instruction::Sql {
                command: 1,
                bindings: Box::new([]),
                outputs: Box::new([]),
            },
            Instruction::EndHandler,
        ],

        vec![],
        2,
    )
    .unwrap()
    .with_handlers(vec![Handler {
        protected: 0..1,
        depth: 1,
        entry: 2,
        body_end: 4,
        resume: 1,
        conditions: Box::new([Matcher::Warning]),
    }])
    .unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(program), vec![]).unwrap();
    assert_eq!(runtime.step(frame, 20), Ok(Event::HandlerBoundary));
    runtime.capture_handler_warning_count(frame, 3).unwrap();
    let Ok(Event::Sql(request)) = runtime.step(frame, 20) else {
        panic!("the handler should issue its diagnostics request");
    };
    let stacked = runtime.stacked_diagnostics(request.id).unwrap().unwrap();
    assert_eq!(stacked.count, 5);
    assert_eq!(stacked.condition.mysql_errno, 30029);
    assert_eq!(&*stacked.condition.message, b"raised warning");
    runtime.resume(request.id, SqlReply::Values(vec![]), WarningWindow::default()).unwrap();
    assert_eq!(runtime.stacked_diagnostics(request.id), Err(ProtocolError::WrongReply));
}

#[test]
fn deferred_warnings_fire_at_the_statement_end_while_still_readable() {
    let request = |command| Instruction::Sql {
        command,
        bindings: Box::new([]),
        outputs: Box::new([]),
    };
    let program = Program::prepare(
        vec![
            request(10),
            request(11),
            Instruction::ApplyDeferredWarnings,
            Instruction::Return(None),
            Instruction::Assign { slot: 0, expression: literal(Value::Signed(9)) },
            Instruction::EndHandler,
        ],
        vec![0],
        1,
    )
    .unwrap()
    .with_handlers(vec![Handler {
        protected: 0..3,
        depth: 0,
        entry: 4,
        body_end: 6,
        resume: 3,
        conditions: Box::new([Matcher::ErrorNumber(33000)]),
    }])
    .unwrap()
    .with_warning_scopes(vec![WarningScope { request: 0, start: 0, end: 2 }])
    .unwrap();
    let program = Arc::new(program);
    for (window, caught) in [
        (WarningWindow { first: 0, total: 1, reset: false }, true),
        (WarningWindow { first: 1, total: 65, reset: false }, false),
        (WarningWindow { first: 0, total: 0, reset: true }, false),
    ] {
        let mut runtime = Runtime::default();
        let frame = runtime.enter(program.clone(), vec![]).unwrap();
        let Event::Sql(first) = runtime.step(frame, 10).unwrap() else {
            panic!("expected the condition request");
        };
        let warning = Condition {
            code: 0,
            diagnostic_code: None,
            mysql_errno: 33000,
            sqlstate: *b"01000",
            message: Box::from(&b"first warning"[..]),
            severity: Severity::Warning,
            internal: false,
        };
        assert_eq!(
            runtime.resume(
                first.id,
                SqlReply::Warnings { values: vec![], conditions: vec![warning] },
                WarningWindow { first: 0, total: 1, reset: false },
            ),
            Ok(None),
        );
        let Event::Sql(second) = runtime.step(frame, 10).unwrap() else {
            panic!("expected the body request before the handler");
        };
        assert_eq!(second.command, 11);
        assert_eq!(runtime.resume(second.id, SqlReply::Values(vec![]), window), Ok(None));
        if caught {
            assert_eq!(runtime.step(frame, 10), Ok(Event::HandlerBoundary));
            assert_eq!(runtime.step(frame, 10), Ok(Event::HandlerExited));
        }
        assert_eq!(
            runtime.step(frame, 10),
            Ok(Event::Complete(Ok(Completion {
                returned: Return::Procedure,
                outputs: vec![if caught { Value::Signed(9) } else { Value::Null }],
                restore_diagnostics: false,
                consume_warning: false,
            }))),
        );
    }
}

#[test]
fn sqlwarning_and_sqlexception_use_severity_independently_of_sqlstate() {
    let mut warning = duplicate_key();
    warning.severity = Severity::Warning;
    let program = Program::prepare(
        vec![
            Instruction::Sql {
                command: 1,
                bindings: Box::new([]),
                outputs: Box::new([]),
            },
            Instruction::Return(Some(local(0))),
            Instruction::Assign {
                slot: 0,
                expression: literal(Value::Null),
            },
            Instruction::EndHandler,
            Instruction::Assign {
                slot: 0,
                expression: literal(Value::Signed(1)),
            },
            Instruction::EndHandler,
        ],

        vec![],
        2,
    )
    .unwrap()
    .with_handlers(vec![
        Handler {
            protected: 0..1,
            depth: 1,
            entry: 2,
            body_end: 4,
            resume: 1,
            conditions: Box::new([Matcher::Exception]),
        },
        Handler {
            protected: 0..1,
            depth: 1,
            entry: 4,
            body_end: 6,
            resume: 1,
            conditions: Box::new([Matcher::Warning]),
        },
    ])
    .unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(program), vec![]).unwrap();
    let request = run_to_query(&mut runtime, frame);
    assert_eq!(
        runtime.resume(request.id, SqlReply::Unchanged(Some(warning)), WarningWindow::default()),
        Ok(Some(Event::HandlerBoundary))
    );
    assert_eq!(
        after_handling(&mut runtime, frame),
        Ok(Event::Complete(Ok(Completion {
            returned: Return::Value(Value::Signed(1)),
            outputs: vec![],
            restore_diagnostics: false,
            consume_warning: false,
        })))
    );
}

#[test]
fn arithmetic_overflow_reaches_stacked_diagnostics() {
    let expression = PhysicalExpr::try_new(PhysicalExprKind::Binary(
        BinaryOp::AddSigned, local(0), literal(Value::Signed(1)),
    )).unwrap();
    let program = Program::prepare(
        vec![
            Instruction::Assign { slot: 0, expression },
            Instruction::Return(Some(local(0))),
            Instruction::EndHandler,
        ],
        vec![],
        1,
    ).unwrap().with_handlers(vec![Handler {
        protected: 0..1,
        depth: 1,
        entry: 2,
        body_end: 3,
        resume: 1,
        conditions: Box::new([Matcher::Exception]),
    }]).unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(program), vec![Value::Signed(i64::MAX)]).unwrap();

    assert_eq!(runtime.step(frame, 10), Ok(Event::HandlerBoundary));
    let stacked = runtime.capture_handler_warning_count(frame, 0).unwrap();
    assert_eq!(stacked.count, 1);
    assert_eq!(stacked.condition.mysql_errno, 1690);
    assert_eq!(stacked.condition.sqlstate, *b"22003");
    assert_eq!(
        &*stacked.condition.message,
        b"BIGINT value is out of range in ''(9223372036854775807 + 1)''",
    );
    assert_eq!(after_handling(&mut runtime, frame), Ok(Event::Complete(Ok(Completion {
        returned: Return::Value(Value::Signed(i64::MAX)),
        outputs: vec![],
        restore_diagnostics: false,
        consume_warning: false,
    }))));
}

#[test]
fn cursor_transitions_follow_host_completion_and_stop_invalid_fetches() {
    let cursor = |action, command, outputs: Box<[Slot]>| Instruction::Cursor {
        slot: 1,
        action,
        command,
        bindings: Box::new([]),
        outputs,
    };
    let program = Program::prepare(
        vec![
            cursor(CursorAction::Open, 1, Box::new([])),
            cursor(CursorAction::Fetch, 2, Box::new([0])),
            cursor(CursorAction::Close, 3, Box::new([])),
            cursor(CursorAction::Fetch, 4, Box::new([0])),
        ],

        vec![0],
        2,
    )
    .unwrap();
    let mut runtime = Runtime::default();
    let frame = runtime.enter(Arc::new(program), vec![]).unwrap();
    for (command, reply) in [(1, vec![]), (2, vec![Value::Signed(42)]), (3, vec![])] {
        let request = run_to_query(&mut runtime, frame);
        assert_eq!(request.command, command);
        assert_eq!(
            runtime.resume(request.id, SqlReply::Values(reply), WarningWindow::default()),
            Ok(None)
        );
    }
    assert_eq!(
        runtime.step(frame, 100),
        Ok(Event::Complete(Err(Fault::Cursor(CursorError::NotOpen))))
    );
}
