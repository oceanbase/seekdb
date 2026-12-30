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

//! Range values across input, scalar dispatch, sort and index codecs.
use row_store::{KeyFormat, KeyOrder};
use sql_function::{
    conversion::input_value, with_standalone_context, CallDescription, FunctionError,
    FunctionManager,
};
use sql_types::{
    postgres::{builtins::procedure, routines::NullBehavior},
    Oid,
};
use values::{NullOrder, ScalarValue};

#[test]
fn range_index_keys_agree_with_sql_order_without_changing_display_scale() {
    for (oid, literals) in [
        (
            Oid::NUM_RANGE,
            [
                "empty",
                "(,1.00)",
                "[1.00,2.00)",
                "[1,2)",
                "[1,2]",
                "(1,2]",
                "[10,)",
            ],
        ),
        (
            Oid::NUM_MULTIRANGE,
            [
                "{}",
                "{(,1)}",
                "{[1,2)}",
                "{[1.0,2.00)}",
                "{[1,2),[4,5)}",
                "{(1,2]}",
                "{[10,)}",
            ],
        ),
        (
            Oid::NUM_RANGE_ARRAY,
            [
                "{}",
                "{empty}",
                r#"{"[1.00,2.00)",NULL}"#,
                r#"{"[1,2)",NULL}"#,
                r#"{"[2,3)"}"#,
                r#"{"[10,)"}"#,
                "{NULL}",
            ],
        ),
        (
            Oid::NUM_MULTIRANGE_ARRAY,
            [
                "{}",
                r#"{"{}"}"#,
                r#"{"{[1,2),[4.00,5)}"}"#,
                r#"{"{[1.0,2.00),[4,5)}"}"#,
                r#"{"{[2,3)}"}"#,
                r#"{"{[10,)}"}"#,
                "{NULL}",
            ],
        ),
    ] {
        let ty = oid.sql_type();
        let format = KeyFormat::new(&ty, KeyOrder::default());
        let rows = literals.map(|literal| {
            let value = input_value(None, literal.to_owned(), &ty).unwrap();
            let mut key = Vec::new();
            format.append(&mut key, &value).unwrap();
            assert_eq!(value.as_bytes().unwrap().unwrap(), literal.as_bytes());
            (value, key)
        });
        for [(a, left), (b, right)] in rows.array_windows() {
            let order = physical_expr::compare_for_ordering(
                a.view(&ty).unwrap(),
                b.view(&ty).unwrap(),
                NullOrder::Last,
            )
            .unwrap();
            assert_eq!(left.cmp(right), order);
        }
        assert_eq!(rows[2].1, rows[3].1);
    }
}

#[test]
fn range_containment_distinguishes_null_elements_from_empty_ranges() {
    let contains = FunctionManager::prepare(CallDescription {
        function_oid: procedure::RANGE_CONTAINS_ELEM,
        operator_oid: None,
        variadic_array: false,
        argument_types: Box::new([Oid::INT4_RANGE.sql_type(), Oid::INT4.sql_type()]),
        return_type: Oid::BOOL.sql_type(),
        input_collation: None,
        null_behavior: NullBehavior::Strict,
    })
    .unwrap();
    with_standalone_context(|ctx| {
        for (raw, expected) in [("empty", values::Truth::False), ("(,)", values::Truth::True)] {
            let range = input_value(Some(&ctx), raw.into(), &Oid::INT4_RANGE.sql_type()).unwrap();
            let evaluate = |item| contains.invoke(&[range.clone(), item], &ctx).unwrap();
            assert!(evaluate(ScalarValue::NULL).is_null());
            assert_eq!(evaluate(ScalarValue::bigint(1)).truth().unwrap(), expected);
        }
    });
}

#[test]
fn calendar_range_probes_compare_session_input_with_stored_bounds() {
    use sql_function::{with_input_context, RangeProbe};
    use sql_types::postgres::DateOrder;
    use variables::{Key, TimeZone, Value};

    let Value::TimeZone(TimeZone::Named { zone, .. }) =
        Key::TimeZone.parse("Asia/Shanghai").unwrap()
    else {
        panic!("expected a named time zone");
    };
    with_input_context(DateOrder::Dmy, &zone, None, |ctx| {
        for (oid, local, inside, outside) in [
            (
                Oid::TSTZ_RANGE,
                "[01/02/2024 00:00,01/02/2024 02:00)",
                "[2024-01-31 17:00+00,2024-01-31 17:15+00)",
                "[2024-02-01 01:00+00,2024-02-01 01:15+00)",
            ),
            (
                Oid::DATE_RANGE,
                "[01/02/2024,03/02/2024)",
                "[2024-02-02,2024-02-03)",
                "[2024-01-03,2024-01-04)",
            ),
        ] {
            let ty = oid.sql_type();
            let bound = input_value(Some(&ctx), local.into(), &ty).unwrap();
            // The planner must pass the bound value to the probe without parsing it again.
            let literal = query::Expr::Literal(Box::new(query::Literal {
                bytes: bound.as_bytes().unwrap().unwrap().into(),
                return_type: ty.clone(),
                form: query::LiteralForm::Temporal,
            }));
            let planned = optimizer::query_optimizer::constant_value(&literal).unwrap();
            assert_eq!(planned.as_bytes().unwrap(), bound.as_bytes().unwrap());
            let probe = RangeProbe::new(procedure::RANGE_OVERLAPS, oid, &planned).unwrap();
            for (raw, expected) in [(inside, true), (outside, false)] {
                let stored = input_value(None, raw.into(), &ty).unwrap();
                assert_eq!(probe.matches(&stored).unwrap(), expected, "{raw}");
            }
        }
    });
}

#[test]
fn timestamp_range_text_round_trips_in_the_session_zone() {
    use sql_function::{conversion::convert_value, with_input_context};
    use sql_types::postgres::DateOrder;
    use variables::{Key, TimeZone, Value};

    let Value::TimeZone(TimeZone::Named { zone, .. }) =
        Key::TimeZone.parse("Asia/Shanghai").unwrap()
    else {
        panic!("expected a named time zone");
    };
    with_input_context(DateOrder::Ymd, &zone, None, |ctx| {
        let text = Oid::TEXT.sql_type();
        for (oid, raw) in [
            (Oid::TSTZ_RANGE, "[2024-01-01 00:00+00,)"),
            (Oid::TSTZ_MULTIRANGE, "{(,2024-01-01 00:00+00]}"),
            (
                Oid::TSTZ_RANGE_ARRAY,
                r#"[0:1]={"[2024-01-01 00:00+00,)",NULL}"#,
            ),
            (
                Oid::TSTZ_MULTIRANGE_ARRAY,
                r#"{"{(,2024-01-01 00:00+00]}","{}"}"#,
            ),
        ] {
            let ty = oid.sql_type();
            let value = input_value(Some(&ctx), raw.to_owned(), &ty).unwrap();
            let output = convert_value(&ctx, value.clone(), &ty, &text).unwrap();
            let rendered = std::str::from_utf8(output.as_bytes().unwrap().unwrap()).unwrap();
            assert!(rendered.contains("2024-01-01 08:00:00+08"), "{rendered}");
            if oid.is_true_array() {
                let domain_array =
                    sql_types::SqlType::named_array(Oid(80001), Oid(80000), Some(oid)).unwrap();
                let via_domain = convert_value(&ctx, value.clone(), &domain_array, &text).unwrap();
                assert_eq!(via_domain.as_bytes().unwrap(), output.as_bytes().unwrap());
                let stored = std::str::from_utf8(value.as_bytes().unwrap().unwrap()).unwrap();
                let array = sql_types::postgres::Array::parse(stored, oid).unwrap();
                let element = domain_array.array_storage_element().unwrap();
                let first = sql::array_element(array.elements[0].as_deref().unwrap(), element).unwrap();
                let local = convert_value(&ctx, first, &element.sql_type(), &text).unwrap();
                let start = std::str::from_utf8(local.as_bytes().unwrap().unwrap()).unwrap();
                assert!(start.contains("2024-01-01 08:00:00+08"), "{start}");
                assert_eq!(domain_array.array_element_oid(), Some(Oid(80000)));
            }
            let restored = convert_value(&ctx, output, &text, &ty).unwrap();
            assert_eq!(restored.as_bytes().unwrap(), value.as_bytes().unwrap());
        }
    });
}

#[test]
fn record_text_decodes_range_domain_arrays_once() {
    use physical_expr::record;
    use sql_function::with_input_context;
    use sql_types::{
        postgres::{DateOrder, DateStyle},
        SqlType,
    };
    use variables::{Key, TimeZone, Value};

    let Value::TimeZone(TimeZone::Named { zone, .. }) =
        Key::TimeZone.parse("America/New_York").unwrap()
    else {
        panic!("expected a named time zone");
    };
    with_input_context(DateOrder::Ymd, &zone, None, |ctx| {
        for (oid, raw) in [
            (
                Oid::TSTZ_RANGE_ARRAY,
                r#"[0:1]={"[2024-03-10 06:30+00,2024-03-10 07:30+00)",NULL}"#,
            ),
            (
                Oid::TSTZ_MULTIRANGE_ARRAY,
                r#"{"{[2024-03-10 06:30+00,2024-03-10 07:30+00)}","{}"}"#,
            ),
        ] {
            let fields = [SqlType::named_array(Oid(80001), Oid(80000), Some(oid)).unwrap()];
            let array = input_value(Some(&ctx), raw.into(), &oid.sql_type()).unwrap();
            let stored = record::construct(vec![array], &fields).unwrap();
            let bytes = stored.as_bytes().unwrap().unwrap();
            let external = values::record::output(
                std::str::from_utf8(bytes).unwrap(),
                &[oid],
                false,
                DateStyle::Iso,
                Some(&zone),
            )
            .unwrap();
            assert!(external.contains("01:30:00-05") && external.contains("03:30:00-04"));
            let text = ScalarValue::from_bytes(&Oid::TEXT.sql_type(), external.as_bytes()).unwrap();
            let decoded = record::normalize::<physical_expr::Error>(
                &text,
                &fields,
                Some(&ctx),
                |_, _| Ok(()),
            )
            .unwrap();
            assert_eq!(decoded.as_bytes().unwrap().unwrap(), bytes);
        }
    });
}

#[test]
fn array_to_string_renders_each_range_bound_in_its_own_offset() {
    use sql_function::with_input_context;
    use sql_types::postgres::DateOrder;
    use variables::{Key, TimeZone, Value};

    let Value::TimeZone(TimeZone::Named { zone, .. }) = Key::TimeZone.parse("America/New_York").unwrap()
    else {
        panic!("expected a named time zone");
    };
    with_input_context(DateOrder::Ymd, &zone, None, |ctx| {
        let array = Oid::TSTZ_RANGE_ARRAY.sql_type();
        let text = Oid::TEXT.sql_type();
        let join = FunctionManager::prepare(CallDescription {
            function_oid: procedure::ARRAY_TO_STRING_NULL,
            operator_oid: None,
            variadic_array: false,
            argument_types: Box::new([array.clone(), text.clone(), text.clone()]),
            return_type: text.clone(),
            input_collation: None,
            null_behavior: NullBehavior::CalledOnNullInput,
        }).unwrap();
        let args = [
            input_value(Some(&ctx), r#"{"[2024-03-10 06:30+00,2024-03-10 07:30+00)",NULL,empty}"#.into(), &array).unwrap(),
            input_value(Some(&ctx), "|".into(), &text).unwrap(),
            input_value(Some(&ctx), "missing".into(), &text).unwrap(),
        ];
        let output = join.invoke(&args, &ctx).unwrap();
        assert_eq!(
            output.as_bytes().unwrap().unwrap(),
            br#"["2024-03-10 01:30:00-05","2024-03-10 03:30:00-04")|missing|empty"#,
        );
    });
}

#[test]
fn variadic_range_array_preserves_null_members_and_utc_bounds() {
    let prepare = |function_oid, array: Oid, result: Oid| {
        FunctionManager::prepare(CallDescription {
            function_oid,
            operator_oid: None,
            variadic_array: true,
            argument_types: Box::new([array.sql_type()]),
            return_type: result.sql_type(),
            input_collation: None,
            null_behavior: NullBehavior::Strict,
        })
        .unwrap()
    };
    with_standalone_context(|ctx| {
        let ty = Oid::INT4_RANGE_ARRAY.sql_type();
        let constructor = prepare(procedure::INT4_MULTIRANGE_2, ty.oid(), Oid::INT4_MULTIRANGE);
        assert!(constructor
            .invoke(&[ScalarValue::NULL], &ctx)
            .unwrap()
            .is_null());
        let array = input_value(Some(&ctx), r#"{"[1,2)",NULL}"#.into(), &ty).unwrap();
        let Err(FunctionError::Function(error)) = constructor.invoke(&[array], &ctx) else {
            panic!("a NULL range member must be rejected");
        };
        assert_eq!(error.state, sql_error::SqlState::NULL_VALUE_NOT_ALLOWED);

        let ty = Oid::TSTZ_RANGE_ARRAY.sql_type();
        let constructor = prepare(procedure::TSTZ_MULTIRANGE_2, ty.oid(), Oid::TSTZ_MULTIRANGE);
        let ranges = input_value(Some(&ctx),
            r#"{"[2024-01-01 08:00+08,2024-01-01 10:00+08)","[2024-01-01 02:00+00,2024-01-01 03:00+00)"}"#.into(), &ty).unwrap();
        let merged = constructor.invoke(&[ranges], &ctx).unwrap();
        let expected = input_value(
            None,
            "{[2024-01-01 00:00+00,2024-01-01 03:00+00)}".into(),
            &Oid::TSTZ_MULTIRANGE.sql_type(),
        )
        .unwrap();
        assert_eq!(merged.as_bytes().unwrap(), expected.as_bytes().unwrap());
    });
}

#[test]
fn sort_uses_the_bound_layout_for_named_ranges() {
    use sql_types::{postgres::range::RangeOrder, SqlType};

    let sort = |order: RangeOrder, left: &[ScalarValue], right: &[ScalarValue]| {
        let oid = Oid(80001);
        let ty = SqlType::resolved_range(oid, Oid(80000), order, None).unwrap();
        let make =
            |args| sql_function::construct_range(oid, ty.range_order().unwrap(), args).unwrap();
        let (a, b) = (make(left), make(right));
        assert!(physical_expr::compare_for_ordering(
            a.view(&ty).unwrap(),
            b.view(&ty).unwrap(),
            NullOrder::Last,
        )
        .unwrap()
        .is_lt());
    };
    let int = ScalarValue::integer;
    sort(Oid::INT4.into(), &[int(2), int(3)], &[int(10), int(11)]);

    let pair = |raw: &[u8]| {
        ScalarValue::from_bytes(&SqlType::composite(Oid(80000)).unwrap(), raw).unwrap()
    };
    sort(
        RangeOrder::Record([Oid::INT4.into(), Oid::INT4.into()].into()),
        &[pair(b"(1,2)"), pair(b"(4,1)")],
        &[pair(b"(1,10)"), pair(b"(2,1)")],
    );
}
