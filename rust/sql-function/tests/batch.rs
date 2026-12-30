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
