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

use column_batch::{ColumnWriter, RowSet, VectorCache, VectorRef};
use sql_function::{with_standalone_context, FunctionInput};
use sql_types::{LobSize, Oid, SqlType};
use values::ScalarValue;

#[test]
fn a_shared_blob_is_decoded_once_per_declaration_and_position() {
    let cache = VectorCache::new(0);
    let medium = SqlType::blob(LobSize::Medium);
    let long = SqlType::blob(LobSize::Long);
    let mut writer = ColumnWriter::new(&medium, 2, &cache).unwrap();
    writer
        .append(&ScalarValue::binary(vec![1; 65536].into()))
        .unwrap();
    writer
        .append(&ScalarValue::binary(vec![2; 65536].into()))
        .unwrap();
    let vector = writer.seal().unwrap();
    let result = Oid::INT4.sql_type();
    let rows = RowSet::All;
    for arity in [3, 12] {
        let mut views = vec![VectorRef::new(&vector, &long, &rows, 2).unwrap(); arity];
        views[0] = VectorRef::new(&vector, &medium, &rows, 2).unwrap();
        let input = FunctionInput::new(&views, &rows, 2, &cache).unwrap();
        let mut output = ColumnWriter::for_rows(&result, 2, RowSet::All, &cache).unwrap();
        with_standalone_context(|context| {
            let retained = input.read(1, context.control)?;
            let shared = retained[1].as_bytes()?.unwrap();
            assert_eq!(shared[0], 2);
            for argument in &retained[2..] {
                assert!(std::ptr::eq(argument.as_bytes()?.unwrap(), shared));
            }
            input.for_each_row(context.control, &mut output, |position, arguments| {
                let first = arguments[1].as_bytes()?.unwrap();
                assert_eq!(first[0] as usize, position + 1);
                for value in &arguments[2..] {
                    assert!(std::ptr::eq(value.as_bytes()?.unwrap(), first));
                }
                Ok(ScalarValue::integer(i32::from(first[0])))
            })
        })
        .unwrap();
        let column = output.seal().unwrap();
        assert_eq!(column.read(&result, 1).unwrap().as_i64().unwrap(), Some(2));
    }
}

#[test]
fn an_alias_with_a_narrower_declaration_must_still_validate_the_bytes() {
    let cache = VectorCache::new(0);
    let rows = RowSet::All;
    let wide = SqlType::varbinary(2);
    let narrow = SqlType::varbinary(1);
    let mut writer = ColumnWriter::new(&wide, 1, &cache).unwrap();
    writer
        .append(&ScalarValue::binary(vec![1, 2].into()))
        .unwrap();
    let vector = writer.seal().unwrap();
    let result = Oid::INT4.sql_type();
    for arity in [3, 12] {
        let mut views = vec![VectorRef::new(&vector, &narrow, &rows, 1).unwrap(); arity];
        views[0] = VectorRef::new(&vector, &wide, &rows, 1).unwrap();
        let input = FunctionInput::new(&views, &rows, 1, &cache).unwrap();
        let mut output = ColumnWriter::for_rows(&result, 1, RowSet::All, &cache).unwrap();
        let error = with_standalone_context(|context| {
            assert!(matches!(
                input.read(0, context.control),
                Err(sql_function::FunctionError::TypeMismatch)
            ));
            input.for_each_row(context.control, &mut output, |_, _| {
                panic!("invalid argument reached the function body")
            })
        })
        .unwrap_err();
        assert!(matches!(error, sql_function::FunctionError::TypeMismatch));
    }
}

#[test]
fn independently_resolved_domains_share_a_decoded_payload() {
    let cache = VectorCache::new(0);
    let rows = RowSet::All;
    let declarations: Vec<_> = (0..12)
        .map(|_| SqlType::domain(Oid(1000000), Oid::BYTEA.sql_type()).unwrap())
        .collect();
    let mut writer = ColumnWriter::new(&declarations[0], 1, &cache).unwrap();
    writer
        .append(&ScalarValue::binary(vec![7; 65536].into()))
        .unwrap();
    let vector = writer.seal().unwrap();
    let result = Oid::INT4.sql_type();
    let views = declarations
        .iter()
        .map(|declaration| VectorRef::new(&vector, declaration, &rows, 1).unwrap())
        .collect::<Vec<_>>();
    let input = FunctionInput::new(&views, &rows, 1, &cache).unwrap();
    let mut output = ColumnWriter::for_rows(&result, 1, RowSet::All, &cache).unwrap();
    with_standalone_context(|context| {
        input.for_each_row(context.control, &mut output, |_, arguments| {
            let first = arguments[0].as_bytes()?.unwrap();
            for value in &arguments[1..] {
                assert!(std::ptr::eq(value.as_bytes()?.unwrap(), first));
            }
            Ok(ScalarValue::integer(7))
        })
    })
    .unwrap();
    assert_eq!(
        output
            .seal()
            .unwrap()
            .read(&result, 0)
            .unwrap()
            .as_i64()
            .unwrap(),
        Some(7)
    );
}

#[test]
fn strict_addition_skips_inactive_and_null_inputs() {
    use column_batch::Vector;
    use sql_function::{execute, CallDescription, FunctionManager};
    use sql_types::postgres::{builtins::procedure, routines::NullBehavior};

    let cache = VectorCache::new(4096);
    let declaration = Oid::INT4.sql_type();
    let add = FunctionManager::prepare(CallDescription {
        function_oid: procedure::INT4PL,
        operator_oid: None,
        variadic_array: false,
        argument_types: Box::new([declaration.clone(), declaration.clone()]),
        return_type: declaration.clone(),
        input_collation: None,
        null_behavior: NullBehavior::Strict,
    })
    .unwrap();
    let mut writer = ColumnWriter::new(&declaration, 4, &cache).unwrap();
    for input in [Some(6), Some(i32::MAX), None, Some(-3)] {
        writer
            .append(&input.map_or(ScalarValue::NULL, ScalarValue::integer))
            .unwrap();
    }
    let left = writer.seal().unwrap();
    let right = Vector::Constant(ScalarValue::integer(1));
    with_standalone_context(|context| {
        let run = |rows| {
            execute(
                &add,
                &context,
                [(&left, &declaration), (&right, &declaration)],
                &declaration,
                &rows,
                4,
                &cache,
            )
        };
        let output = run(RowSet::Selection(vec![0, 2, 3].into())).unwrap();
        for (position, expected) in [Some(7), None, None, Some(-2)].into_iter().enumerate() {
            assert_eq!(
                output
                    .read(&declaration, position)
                    .unwrap()
                    .as_i64()
                    .unwrap(),
                expected
            );
        }
        assert!(run(RowSet::All).is_err());
    });
}

#[test]
fn selected_string_calls_keep_domains_storage_and_binary_contents_distinct() {
    use column_batch::Vector;
    use sql_function::{execute, CallDescription, FunctionError, FunctionManager};
    use sql_types::postgres::{builtins::procedure::*, routines::NullBehavior};

    let cache = VectorCache::new(4096);
    let text = Oid::TEXT.sql_type();
    let domain = SqlType::domain(Oid(1000000), text.clone()).unwrap();
    let binary = Oid::BYTEA.sql_type();
    let mut strings = ColumnWriter::new(&domain, 4, &cache).unwrap();
    let mut bytes = ColumnWriter::new(&binary, 4, &cache).unwrap();
    let wide = "é".repeat(32768);
    for (value, encoded) in [
        (
            ScalarValue::stored_bytes(&text, wide.as_bytes().into(), 37, true).unwrap(),
            Some(0xe9),
        ),
        (ScalarValue::from_bytes(&text, b"skip").unwrap(), Some(0)),
        (ScalarValue::NULL, None),
        (ScalarValue::from_bytes(&text, b"a").unwrap(), Some(0x61)),
    ] {
        strings.append(&value).unwrap();
        bytes
            .append(&encoded.map_or(ScalarValue::NULL, |byte| ScalarValue::binary([byte].into())))
            .unwrap();
    }
    let strings = strings.seal().unwrap();
    let bytes = bytes.seal().unwrap();
    let rows = RowSet::Selection(vec![0, 2, 3].into());
    with_standalone_context(|context| {
        let run = |function_oid, args: &[(&Vector, &SqlType)], result: Oid| {
            let function = FunctionManager::prepare(CallDescription {
                function_oid,
                operator_oid: None,
                variadic_array: false,
                argument_types: args
                    .iter()
                    .map(|(_, declaration)| (*declaration).clone())
                    .collect(),
                return_type: result.sql_type(),
                input_collation: None,
                null_behavior: NullBehavior::Strict,
            })
            .unwrap();
            execute(
                &function,
                &context,
                args.iter().copied(),
                &result.sql_type(),
                &rows,
                4,
                &cache,
            )
        };
        let input = (&strings, &domain);
        let pattern = Vector::Constant(ScalarValue::from_bytes(&text, b"_").unwrap());
        for (function, arguments, result, expected) in [
            (OCTET_LENGTH_TEXT, vec![input], Oid::INT4, [65536, 1]),
            (LENGTH_TEXT, vec![input], Oid::INT4, [32768, 1]),
            (PG_COLUMN_SIZE, vec![input], Oid::INT4, [37, 5]),
            (TEXTEQ, vec![input, input], Oid::BOOL, [1, 1]),
            (TEXTLIKE, vec![input, (&pattern, &text)], Oid::BOOL, [0, 1]),
            (BYTEAEQ, vec![(&bytes, &binary); 2], Oid::BOOL, [1, 1]),
        ] {
            let output = run(function, &arguments, result).unwrap();
            for (position, value) in [Some(expected[0]), None, None, Some(expected[1])]
                .into_iter()
                .enumerate()
            {
                assert_eq!(
                    output
                        .read(&result.sql_type(), position)
                        .unwrap()
                        .as_i64()
                        .unwrap(),
                    value
                );
            }
        }

        // Text and bytea can use the same Arrow layout. A text operation
        // must still validate the source declaration before using its length.
        assert!(matches!(
            run(OCTET_LENGTH_TEXT, &[(&bytes, &text)], Oid::INT4),
            Err(FunctionError::TypeMismatch)
        ));
        let name = Oid::NAME.sql_type();
        let convert = |encoding: &[u8]| {
            let encoding = Vector::Constant(ScalarValue::from_bytes(&name, encoding).unwrap());
            run(
                CONVERT_FROM,
                &[(&bytes, &binary), (&encoding, &name)],
                Oid::TEXT,
            )
        };
        let converted = convert(b"LATIN1").unwrap();
        assert_eq!(
            converted.read(&text, 0).unwrap().as_bytes().unwrap(),
            Some("é".as_bytes())
        );
        assert!(matches!(
            convert(b"UTF8"),
            Err(FunctionError::Function(report)) if report.state == sql_error::SqlState::CHARACTER_NOT_IN_REPERTOIRE
        ));
    });
}

#[test]
fn strict_aggregate_transitions_seed_from_the_first_non_null_and_share_the_batch_cache() {
    use sql_function::{FunctionContext, FunctionManager};
    use sql_types::postgres::{builtins::procedure::*, routines::AggregateDefinition};

    let cache = VectorCache::new(4096);
    with_standalone_context(|context| {
        let reduce = |transition, state_type, first: ScalarValue, second: ScalarValue| {
            let aggregate = FunctionManager::prepare_aggregate(
                AggregateDefinition {
                    transition,
                    transition_strict: true,
                    final_function: Oid::INVALID,
                    state_type,
                    result_type: state_type,
                    initial_value: None,
                },
                true,
            )
            .unwrap();
            let mut state = aggregate.initial.clone();
            for (position, value) in [ScalarValue::NULL, first, ScalarValue::NULL, second]
                .iter()
                .enumerate()
            {
                let context = FunctionContext {
                    batch_row: Some((position, &cache)),
                    ..context
                };
                state = aggregate.advance_inputs(state, Some(value), None, Some(&context))?;
            }
            aggregate.finish(state)
        };
        for (transition, expected) in [(INT4PL, 17), (INT4AND, 2), (INT4OR, 15), (INT4XOR, 13)] {
            let result = reduce(
                transition,
                Oid::INT4,
                ScalarValue::integer(11),
                ScalarValue::integer(6),
            );
            assert_eq!(result.unwrap().as_i64().unwrap(), Some(expected));
        }
        assert!(reduce(
            INT4PL,
            Oid::INT4,
            ScalarValue::integer(i32::MAX),
            ScalarValue::integer(1)
        )
        .is_err());
        let bits = |bytes: &[u8]| ScalarValue::binary(bytes.into());
        for (transition, expected) in [(BITAND, b"0010"), (BITOR, b"1111"), (BITXOR, b"1101")] {
            let result = reduce(transition, Oid::BIT, bits(b"1011"), bits(b"0110"));
            assert_eq!(result.unwrap().as_bytes().unwrap().unwrap(), expected);
        }
        assert_eq!(cache.stats().active_bytes, 0);
    });
}
