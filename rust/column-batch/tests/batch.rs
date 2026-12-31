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

use column_batch::{ColumnWriter, DataChunk, RowSet, Vector, VectorCache};
use sql_types::{ColumnDesc, Oid, RowLayout};
use values::{Decimal, ScalarValue};

#[test]
fn coexisting_results_keep_their_buffers_after_filtering_and_slicing() {
    let cache = VectorCache::new(1024);
    let ty = Oid::TEXT.sql_type();
    let layout = RowLayout::new(vec![ColumnDesc::new(ty.clone(), true)]);
    let payload = vec![b'x'; 768];
    let stored = ScalarValue::stored_bytes(&ty, payload.clone().into(), 125, true).unwrap();
    let plain = ScalarValue::binary(payload.into());
    let mut writer = ColumnWriter::new(&ty, 3, &cache).unwrap();
    writer.append_at(0, &stored).unwrap();
    writer.append_at(2, &plain).unwrap();
    let mut batch = DataChunk::default();
    batch
        .replace(
            &layout,
            3,
            [writer.seal().unwrap()],
            RowSet::Selection(vec![0, 2].into()),
        )
        .unwrap();
    let receiver = VectorCache::new(0);
    let (copied, written) = batch.copy_to(&layout, &receiver).unwrap();
    // Values, three i64 offsets, two storage widths and one validity byte.
    assert_eq!(written, 2 * 768 + 24 + 8 + 1);
    let (contiguous, written) = copied.compact(&layout, &receiver).unwrap();
    assert_eq!(written, 0);
    drop(contiguous);
    assert_eq!(copied.logical_len(), 2);
    assert_eq!(
        copied.columns()[0].read(&ty, 0).unwrap().stored_size(),
        Some(125)
    );
    assert!(copied.columns()[0].read(&ty, 0).unwrap().is_pglz());
    assert_eq!(
        copied.columns()[0].read(&ty, 1).unwrap().stored_size(),
        None
    );
    let slice = batch.columns()[0].slice(0, 2);
    batch.clear();
    let mut second = ColumnWriter::new(&ty, 2, &cache).unwrap();
    second.append(&plain).unwrap();
    let second = second.seal().unwrap();
    assert_eq!(slice.read(&ty, 0).unwrap().stored_size(), Some(125));
    assert!(slice.read(&ty, 0).unwrap().is_pglz());
    assert!(slice.read(&ty, 1).unwrap().is_null());
    assert_eq!(second.read(&ty, 0).unwrap().stored_size(), None);
    drop((slice, second));
    assert_eq!(cache.stats().active_bytes, 0);
    assert!(receiver.stats().active_bytes > 0);
    assert_eq!(
        copied.columns()[0]
            .read(&ty, 1)
            .unwrap()
            .as_bytes()
            .unwrap(),
        plain.as_bytes().unwrap()
    );
    drop(copied);
    assert_eq!(receiver.stats().active_bytes, 0);
    assert!(cache.idle_bytes() <= 1024);
}

#[test]
fn numeric_and_runtime_descriptors_survive_materialization() {
    let cache = VectorCache::new(4096);
    let ty = Oid::NUMERIC.sql_type();
    let numbers = ["-Infinity", "NaN", "Infinity", "-56431.29600", "0.000"]
        .map(|text| Decimal::from_sql_text(text.as_bytes()).unwrap());
    let mut writer = ColumnWriter::new(&ty, numbers.len(), &cache).unwrap();
    for value in &numbers {
        writer
            .append(&ScalarValue::decimal_with_type(&ty, value.clone()).unwrap())
            .unwrap();
    }
    let column = writer.seal().unwrap();
    for (index, number) in numbers.iter().enumerate() {
        assert_eq!(
            column.read(&ty, index).unwrap().as_decimal().unwrap(),
            Some(number)
        );
    }

    let ty = Oid::TEXT.sql_type();
    let value = ScalarValue::binary(b"{1}".as_slice().into());
    let tagged = ScalarValue::record_array(value.into_bytes().unwrap(), vec![Oid::INT4.sql_type()]);
    let mut writer = ColumnWriter::new(&ty, 1, &cache).unwrap();
    // The TEXT codec uses storage metadata. A polymorphic array uses tagged bytes.
    writer
        .append(&ScalarValue::binary(b"{1}".as_slice().into()))
        .unwrap();
    assert!(matches!(writer.seal().unwrap(), Vector::Array(_)));
    let array_type = Oid::RECORD_ARRAY.sql_type();
    let mut writer = ColumnWriter::new(&array_type, 1, &cache).unwrap();
    writer.append(&tagged).unwrap();
    let column = writer.seal().unwrap();
    let restored = column.read(&array_type, 0).unwrap();
    assert_eq!(restored.record_array_types(), tagged.record_array_types());
    assert_eq!(restored.as_bytes().unwrap(), tagged.as_bytes().unwrap());
}

#[test]
fn signed_coefficients_round_trip_across_byte_and_word_boundaries() {
    let cache = VectorCache::new(8192);
    let numeric = Oid::NUMERIC.sql_type();
    let mut numbers = Vec::new();
    for bit in [7, 8, 15, 31, 32, 63, 64, 95, 119] {
        for delta in [-1, 0, 1] {
            for sign in [-1, 1] {
                let integer = ((1i128 << bit) + delta) * sign;
                numbers.push(Decimal::from_sql_text(integer.to_string().as_bytes()).unwrap());
            }
        }
    }
    let mut writer = ColumnWriter::new(&numeric, numbers.len(), &cache).unwrap();
    for number in &numbers {
        writer
            .append(&ScalarValue::decimal_with_type(&numeric, number.clone()).unwrap())
            .unwrap();
    }
    let column = writer.seal().unwrap();
    for (index, number) in numbers.iter().enumerate() {
        assert_eq!(
            column.read(&numeric, index).unwrap().as_decimal().unwrap(),
            Some(number)
        );
    }
}

#[test]
fn consecutive_filters_compose_positions_without_resurrecting_rows() {
    use column_batch::VectorRef;
    let cache = VectorCache::new(8192);
    let bytes = Oid::BYTEA.sql_type();
    let boolean = Oid::BOOL.sql_type();
    let layout = RowLayout::new(vec![
        ColumnDesc::new(bytes.clone(), true),
        ColumnDesc::new(boolean.clone(), true),
    ]);
    let mut payload = ColumnWriter::new(&bytes, 10, &cache).unwrap();
    let mut predicate = ColumnWriter::new(&boolean, 10, &cache).unwrap();
    for index in 0..10 {
        payload
            .append(&ScalarValue::binary(vec![0xff, index].into()))
            .unwrap();
        predicate
            .append(&ScalarValue::boolean(index % 2 == 1))
            .unwrap();
    }
    let mut input = DataChunk::default();
    input
        .replace(
            &layout,
            10,
            [payload.seal().unwrap(), predicate.seal().unwrap()],
            RowSet::All,
        )
        .unwrap();
    input.select(RowSet::Range(1..10)).unwrap();
    let (sliced, _) = input.compact(&layout, &cache).unwrap();
    input
        .select(RowSet::Selection(vec![1, 2, 5, 9].into()))
        .unwrap();
    assert!(input.select(RowSet::Range(1..4)).is_err());
    assert!(input.select(RowSet::All).is_err());
    assert!(input.materializer(&layout).unwrap().retain(4).is_err());
    let accepted = input
        .rows()
        .filter(10, &cache, |position| {
            Ok::<_, column_batch::BatchError>(matches!(position, 2 | 9))
        })
        .unwrap();
    input.select(accepted).unwrap();
    let argument = VectorRef::new(&input.columns()[0], &bytes, input.rows(), 10).unwrap();
    assert_eq!(argument.bytes(1).unwrap().unwrap(), &[0xff, 9]);
    let (gathered, _) = input.compact(&layout, &cache).unwrap();
    input.clear();
    assert_eq!(gathered.logical_len(), 2);
    assert_eq!(gathered.physical_len(), 2);
    for (ordinal, physical) in [2, 9].into_iter().enumerate() {
        for (slot, declaration) in [&bytes, &boolean].into_iter().enumerate() {
            assert_eq!(
                gathered.columns()[slot].read(declaration, ordinal).unwrap(),
                sliced.columns()[slot]
                    .read(declaration, physical - 1)
                    .unwrap()
            );
        }
    }
}

#[test]
fn mapped_output_requires_one_result_for_each_destination() {
    let cache = VectorCache::new(1024);
    let text = Oid::TEXT.sql_type();
    let destinations = RowSet::Selection(vec![0, 3, 5].into());
    let make = || ColumnWriter::for_rows(&text, 6, destinations.clone(), &cache).unwrap();
    let mut duplicate = ColumnWriter::new(&text, 2, &cache).unwrap();
    duplicate.append_at(0, &ScalarValue::NULL).unwrap();
    assert!(duplicate.append_at(0, &ScalarValue::NULL).is_err());
    assert!(duplicate.seal_written().is_err());
    let mut short = make();
    short.append(&ScalarValue::NULL).unwrap();
    assert!(short.seal().is_err());
    let mut mapped = make();
    mapped
        .append(&ScalarValue::binary(b"".as_slice().into()))
        .unwrap();
    mapped
        .append(&ScalarValue::binary(b"value".as_slice().into()))
        .unwrap();
    mapped.append(&ScalarValue::NULL).unwrap();
    let column = mapped.seal().unwrap();
    assert_eq!(
        column.read(&text, 0).unwrap().as_bytes().unwrap(),
        Some(b"".as_slice())
    );
    assert_eq!(
        column.read(&text, 3).unwrap().as_bytes().unwrap(),
        Some(b"value".as_slice())
    );
    for index in [1, 2, 4, 5] {
        assert!(column.is_null(index).unwrap());
    }
    let mut zero = DataChunk::default();
    let empty = RowLayout::new(vec![]);
    zero.replace(&empty, 6, [], destinations).unwrap();
    assert_eq!(zero.compact(&empty, &cache).unwrap().0.physical_len(), 3);
    for bad in [&[1, 1], &[2, 0], &[3, 6]] {
        assert!(!RowSet::Selection(bad.to_vec().into()).is_valid(6));
    }
}

#[test]
fn record_array_preserves_an_unresolved_null_descriptor() {
    let cache = VectorCache::new(4096);
    let declaration = Oid::RECORD_ARRAY.sql_type();
    let fields = vec![
        sql_types::SqlType::anonymous_record(vec![("a".into(), Oid::INT4.sql_type())]).unwrap(),
        sql_types::SqlType::anonymous_record(vec![]).unwrap(),
    ];
    let value = ScalarValue::record_array(b"{(1),NULL}".as_slice().into(), fields);
    let mut output = ColumnWriter::new(&declaration, 1, &cache).unwrap();
    output.append(&value).unwrap();
    let restored = output.seal().unwrap().read(&declaration, 0).unwrap();
    assert_eq!(restored.record_array_types(), value.record_array_types());
    assert_eq!(restored.as_bytes(), value.as_bytes());

    // An externally supplied array can have the right Arrow type and an
    // invalid descriptor. Both the borrowed and owned reads must reject it.
    let invalid = [1u8, 0, 1, 0, 0, 0, b'x', b'{', b'}'];
    let imported = Vector::Array(std::sync::Arc::new(arrow_array::LargeBinaryArray::from(
        vec![Some(invalid.as_slice())],
    )));
    let view = column_batch::VectorRef::new(&imported, &declaration, &RowSet::All, 1).unwrap();
    assert!(view.bytes(0).is_err());
    assert!(view.read(0).is_err());
}

#[test]
fn segmented_content_commits_lengths_after_complete_multibyte_characters() {
    let cache = VectorCache::new(8192);
    let text = Oid::TEXT.sql_type();
    let positions = RowSet::Selection(vec![1, 3, 4, 8].into());
    let mut writer = ColumnWriter::for_rows(&text, 10, positions, &cache).unwrap();
    let mut content = writer.take_content().unwrap();
    content.append(&[0xc3]).unwrap();
    content.append(&[0xa9]).unwrap();
    writer.commit_content(content, [Some(2), None]).unwrap();
    let mut content = writer.take_content().unwrap();
    content.append(b"x").unwrap();
    writer.commit_content(content, [Some(0), Some(1)]).unwrap();
    let result = writer.seal().unwrap();
    for index in 0..10 {
        let expected = match index {
            1 => Some("é".as_bytes()),
            4 => Some("".as_bytes()),
            8 => Some("x".as_bytes()),
            _ => None,
        };
        assert_eq!(
            result.read(&text, index).unwrap().as_bytes().unwrap(),
            expected
        );
    }
    let mut invalid = ColumnWriter::new(&text, 1, &cache).unwrap();
    let mut bytes = invalid.take_content().unwrap();
    bytes.append(&[0xc3]).unwrap();
    assert!(invalid.commit_content(bytes, [Some(1)]).is_err());
    assert!(invalid.seal().is_err());
    let mut left = ColumnWriter::new(&text, 1, &cache).unwrap();
    let mut right = ColumnWriter::new(&text, 1, &cache).unwrap();
    let foreign = left.take_content().unwrap();
    let _unfinished = right.take_content().unwrap();
    assert!(right.commit_content(foreign, [Some(0)]).is_err());
    assert!(left.seal_written().is_err());
    assert!(right.seal().is_err());
}

#[test]
fn duplicate_columns_share_payloads_across_selection_and_row_delivery() {
    let cache = VectorCache::new(4096);
    let text = Oid::TEXT.sql_type();
    let layout = RowLayout::new(vec![ColumnDesc::new(text.clone(), true); 2]);
    let mut writer = ColumnWriter::new(&text, 3, &cache).unwrap();
    let value = ScalarValue::binary(vec![b'x'; 8192].into());
    writer.append_at(2, &value).unwrap();
    let column = writer.seal().unwrap();
    let mut chunk = DataChunk::default();
    chunk
        .replace(
            &layout,
            3,
            [column.clone(), column],
            RowSet::Selection(vec![0, 2].into()),
        )
        .unwrap();
    let (compact, copied) = chunk.compact(&layout, &cache).unwrap();
    assert_eq!(copied, 8192 + 24 + 8 + 1);
    // Distinct slices share the allocation but have different values.
    let mut slices = DataChunk::default();
    slices
        .replace(
            &layout,
            1,
            [
                chunk.columns()[0].slice(0, 1),
                chunk.columns()[0].slice(2, 1),
            ],
            RowSet::All,
        )
        .unwrap();
    let (dense, _) = slices.copy_to(&layout, &cache).unwrap();
    assert_eq!(
        dense.materializer(&layout).unwrap().retain(0).unwrap(),
        [ScalarValue::NULL, value.clone()]
    );
    let mut writer = ColumnWriter::for_rows(&text, 3, chunk.rows().clone(), &cache).unwrap();
    writer.append_from(&dense.columns()[1], 0).unwrap();
    writer.append_from(&dense.columns()[0], 0).unwrap();
    let selected = writer.seal().unwrap();
    assert_eq!(selected.read(&text, 0).unwrap(), value);
    assert!(selected.is_null(1).unwrap() && selected.is_null(2).unwrap());
    for (batch, position) in [(&chunk, 2), (&compact, 1)] {
        assert_eq!(batch.buffer_bytes(), batch.columns()[0].buffer_bytes());
        let row = batch
            .materializer(&layout)
            .unwrap()
            .retain(position)
            .unwrap();
        assert_eq!(row, [value.clone(), value.clone()]);
        let payload = |index: usize| row[index].as_bytes().unwrap().unwrap().as_ptr();
        assert_eq!(payload(0), payload(1));
    }

    assert!(chunk.broadcast(&layout).is_err());
    chunk.select(RowSet::Range(2..3)).unwrap();
    let mut shared = DataChunk::default();
    let collector = column_batch::RowCollector::new(&layout, &cache, 2);
    let (collector, _) = collector.append(&chunk).unwrap();
    assert_eq!(collector.append_bytes(&chunk), chunk.buffer_bytes());
    let (collector, bytes) = collector.append(&chunk).unwrap();
    assert!(bytes < 3 * 8192);
    collector.finish(&mut shared).unwrap();
    let row = shared.materializer(&layout).unwrap().retain(1).unwrap();
    let payload = |index: usize| row[index].as_bytes().unwrap().unwrap().as_ptr();
    assert_eq!(payload(0), payload(1));

    let collector = column_batch::RowCollector::new(&layout, &cache, 2);
    let (collector, _) = collector.append(&chunk).unwrap();
    let mut changed = DataChunk::default();
    changed
        .replace(
            &layout,
            1,
            [
                column_batch::Vector::Constant(ScalarValue::NULL),
                column_batch::Vector::Constant(value.clone()),
            ],
            RowSet::All,
        )
        .unwrap();
    assert!(collector.append_bytes(&changed) >= 2 * 8192);
    let (collector, _) = collector.append(&changed).unwrap();
    collector.finish(&mut shared).unwrap();
    let row = shared.materializer(&layout).unwrap().retain(0).unwrap();
    assert_eq!(row, [value.clone(), value.clone()]);
    let row = shared.materializer(&layout).unwrap().retain(1).unwrap();
    assert_eq!(row, [ScalarValue::NULL, value]);

    // An outer join binding can select a nonzero physical position. Both
    // output slots still refer to one payload throughout an inner batch.
    chunk.broadcast(&layout).unwrap();
    assert_eq!(chunk.physical_len(), 1);
    let [Vector::Constant(left), Vector::Constant(right)] = chunk.columns() else {
        panic!("expected a constant binding");
    };
    assert!(left.shares_payload(right));
    let mut product = DataChunk::default();
    product.replace(&layout, 8, chunk.columns().iter().cloned(), RowSet::All).unwrap();
    assert_eq!(product.value(&layout, 7, 1).unwrap(), row[1]);

    // Only the first slot changes ownership at an Append boundary.
    let triple = RowLayout::new(vec![ColumnDesc::new(text, true); 3]);
    let first = shared.columns()[0].clone();
    let last = shared.columns()[1].clone();
    let mut step = DataChunk::default();
    step.replace(
        &triple,
        2,
        [first.clone(), first.clone(), first.clone()],
        RowSet::Range(0..1),
    )
    .unwrap();
    let subset = step
        .materializer(&triple)
        .unwrap()
        .retain_range(0, 1..3)
        .unwrap();
    assert!(subset[0].shares_payload(&subset[1]));
    let mut constants = DataChunk::default();
    constants
        .replace(
            &triple,
            1,
            vec![column_batch::Vector::Constant(subset[0].clone()); 3],
            RowSet::All,
        )
        .unwrap();
    assert_eq!(
        constants.retained_metadata_bytes(None)
            - constants.retained_metadata_bytes(Some(&constants)),
        subset[0].retained_payload_bytes()
    );
    let collector = column_batch::RowCollector::new(&triple, &cache, 2);
    let (collector, _) = collector.append(&step).unwrap();
    step.replace(&triple, 2, [first, last.clone(), last], RowSet::Range(1..2))
        .unwrap();
    let (collector, _) = collector.append(&step).unwrap();
    collector.finish(&mut shared).unwrap();
    let row = shared.materializer(&triple).unwrap().retain(1).unwrap();
    assert!(row[0].is_null());
    let payload = |index: usize| row[index].as_bytes().unwrap().unwrap().as_ptr();
    assert_eq!(payload(1), payload(2));
}

#[test]
fn splitting_a_shared_fixed_column_accounts_for_full_writers() {
    let cache = VectorCache::new(0);
    let integer = Oid::INT8.sql_type();
    let layout = RowLayout::new(vec![ColumnDesc::new(integer.clone(), true); 10]);
    let column = |n| {
        let mut writer = ColumnWriter::new(&integer, 1, &cache).unwrap();
        writer.append_at(0, &ScalarValue::bigint(n)).unwrap();
        writer.seal().unwrap()
    };
    let mut chunk = DataChunk::default();
    chunk
        .replace(&layout, 1, vec![column(1); 10], RowSet::All)
        .unwrap();
    let collector = column_batch::RowCollector::new(&layout, &cache, 1024);
    let (collector, _) = collector.append(&chunk).unwrap();
    assert!(collector.append_bytes(&chunk) < 1024);
    chunk
        .replace(&layout, 1, (0..10).map(column), RowSet::All)
        .unwrap();
    assert!(collector.append_bytes(&chunk) >= 9 * 8192);
}

#[test]
fn stored_offsets_follow_the_declaration_across_all_null_batches() {
    use arrow_schema::DataType;
    use column_batch::{arrow_data_type, MAX_ROWS};
    use sql_types::SqlType;

    let cache = VectorCache::new(64 * 1024);
    let bound = (i32::MAX as usize / MAX_ROWS) as u32;
    for (declaration, expected) in [
        (SqlType::varbinary(bound), DataType::Binary),
        (SqlType::varbinary(bound + 1), DataType::LargeBinary),
        (Oid::TEXT.sql_type(), DataType::LargeBinary),
        (SqlType::varbinary(3), DataType::Binary),
    ] {
        let wanted = arrow_data_type(&declaration);
        let DataType::Struct(fields) = wanted else {
            panic!("missing storage fields")
        };
        assert_eq!(fields[0].data_type(), &expected);
        for size in [1, MAX_ROWS, 13] {
            let mut writer = ColumnWriter::new(&declaration, size, &cache).unwrap();
            for _ in 0..size {
                writer.append(&ScalarValue::NULL).unwrap();
            }
            let Vector::Array(array) = writer.seal().unwrap() else {
                panic!("missing array")
            };
            assert_eq!(array.data_type(), wanted);
            assert_eq!(array.null_count(), size);
        }
    }
    assert_eq!(cache.stats().active_bytes, 0);
}

#[test]
fn projected_types_round_trip_through_slices_and_sparse_materialization() {
    use arrow_schema::DataType;
    use column_batch::{arrow_data_type, VectorRef};
    use sql_types::SqlType;

    let cache = VectorCache::new(8192);
    let round_trip = |declaration: SqlType, value: ScalarValue| {
        let layout = RowLayout::new(vec![ColumnDesc::new(declaration.clone(), true)]);
        let mut writer = ColumnWriter::new(&declaration, 4, &cache).unwrap();
        writer.append_at(1, &value).unwrap();
        writer.append_at(3, &value).unwrap();
        let vector = writer.seal().unwrap().slice(1, 3);
        assert_eq!(
            vector.read(&declaration, 0).unwrap(),
            value,
            "{declaration:?}"
        );
        assert!(vector.read(&declaration, 1).unwrap().is_null());
        let mut batch = DataChunk::default();
        batch
            .replace(&layout, 3, [vector], RowSet::Selection(vec![0, 2].into()))
            .unwrap();
        let (dense, _) = batch.copy_to(&layout, &cache).unwrap();
        drop(batch);
        assert_eq!(dense.physical_len(), 2);
        let column = &dense.columns()[0];
        let Vector::Array(array) = column else {
            panic!("materialized column is missing")
        };
        assert_eq!(array.data_type(), arrow_data_type(&declaration));
        // These declarations have the same physical type but expose different
        // SQL payloads after a slice and a sparse copy.
        let base = declaration.base_type();
        if matches!(base.oid(), Oid::NUMERIC | Oid::VARBIT | Oid::RECORD_ARRAY) {
            assert_eq!(array.data_type(), &DataType::LargeBinary);
            let view = VectorRef::new(column, &declaration, &RowSet::All, 2).unwrap();
            if base.is_decimal() {
                assert!(view.bytes(0).is_err());
            } else {
                assert_eq!(view.bytes(0).unwrap(), value.as_bytes().unwrap());
            }
            assert_eq!(
                view.read(1).unwrap().record_array_types(),
                value.record_array_types()
            );
        }
        for i in 0..2 {
            assert_eq!(
                column.read(&declaration, i).unwrap(),
                value,
                "{declaration:?}"
            );
        }
    };
    for &oid in Oid::BUILTINS {
        let declaration = oid.sql_type();
        if !declaration.supports_projection() {
            continue;
        }
        let value = match oid {
            // Unresolved polymorphic and trigger types have no scalar payload.
            _ if declaration.is_null()
                || (oid.pseudo()
                    && !declaration.is_binary_string()
                    && declaration.text_collation().is_none()) =>
            {
                ScalarValue::NULL
            }
            Oid::BOOL => ScalarValue::boolean(true),
            Oid::FLOAT4 => ScalarValue::float(-2.5),
            Oid::FLOAT8 => ScalarValue::double(0.125),
            Oid::NUMERIC => ScalarValue::decimal_with_type(
                &declaration,
                Decimal::from_sql_text(b"3.1400").unwrap(),
            )
            .unwrap(),
            _ if declaration.is_integer() => ScalarValue::bigint(1),
            Oid::INT2_VECTOR | Oid::OID_VECTOR => ScalarValue::empty_vector(),
            _ => {
                // Exercise the binary carrier. Parsing the SQL literal belongs
                // to the type's input function, outside the column codec.
                let bytes = match oid {
                    Oid::CHAR => vec![0xff],
                    Oid::BIT | Oid::VARBIT => b"1".to_vec(),
                    Oid::UUID | Oid::MACADDR | Oid::MACADDR8 => vec![0; oid.len_bytes() as usize],
                    _ => b"{}".to_vec(),
                };
                ScalarValue::from_bytes(&declaration, &bytes)
                    .unwrap_or_else(|error| panic!("{declaration:?}: {error:?}"))
            }
        };
        round_trip(declaration, value);
    }
    let records = SqlType::domain(Oid(80003), Oid::RECORD_ARRAY.sql_type()).unwrap();
    round_trip(
        records,
        ScalarValue::record_array(b"{1}".as_slice().into(), vec![Oid::INT4.sql_type()]),
    );
    let declaration = SqlType::named_enum(Oid(80001), [(Oid(80002), "blue".into())]).unwrap();
    let value = ScalarValue::named_enum(&declaration, Oid(80002)).unwrap();
    round_trip(declaration, value);
    assert_eq!(cache.stats().active_bytes, 0);
}

#[test]
fn imports_check_the_declared_type_and_storage_marker_before_use() {
    use arrow_array::{Int32Array, Int64Array, LargeBinaryArray, StructArray};
    use arrow_schema::DataType;
    use column_batch::{arrow_data_type, VectorRef};
    use std::sync::Arc;

    let mut batch = DataChunk::default();
    let empty = RowLayout::new(Vec::new());
    batch.replace(&empty, 3, [], RowSet::All).unwrap();
    assert_eq!(batch.logical_len(), 3);
    let layout = RowLayout::new(vec![ColumnDesc::new(Oid::INT4.sql_type(), true)]);
    let wrong = Vector::Array(Arc::new(Int64Array::from(vec![None::<i64>])));
    assert!(batch.replace(&layout, 1, [wrong], RowSet::All).is_err());
    assert_eq!(batch.logical_len(), 0);
    let identifiers = Vector::Array(Arc::new(Int64Array::from(vec![-1, i64::from(u32::MAX)])));
    assert!(identifiers.read(&Oid::OID.sql_type(), 0).is_err());
    assert_eq!(identifiers.read(&Oid::INT8.sql_type(), 0).unwrap().as_i64().unwrap(), Some(-1));
    assert_eq!(identifiers.read(&Oid::OID.sql_type(), 1).unwrap().as_i64().unwrap(), Some(i64::from(u32::MAX)));
    let declaration = Oid::TEXT.sql_type();
    let DataType::Struct(fields) = arrow_data_type(&declaration) else {
        panic!("expected storage fields")
    };
    let malformed = Vector::Array(Arc::new(StructArray::new(
        fields.clone(),
        vec![
            Arc::new(LargeBinaryArray::from(vec![b"x".as_slice()])),
            Arc::new(Int32Array::from(vec![i32::MIN])),
        ],
        None,
    )));
    let view = VectorRef::new(&malformed, &declaration, &RowSet::All, 1).unwrap();
    assert!(view.read(0).is_err());
    assert!(view.bytes(0).is_err());
}
