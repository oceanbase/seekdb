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
use types::{Oid, RecordField};

#[test]
fn present_null_fields_and_null_parents_are_distinct() {
    let declaration = SqlType::row([SqlType::I32]);
    let absent = ScalarValue::null(declaration.clone());
    let present = ScalarValue::record(&declaration, vec![ScalarValue::NULL]).unwrap();
    assert!(absent.is_null());
    assert!(!present.is_null());
    assert_ne!(present, absent);
    for value in [&present, &absent] {
        let field = value.view().field(0).unwrap();
        assert_eq!(field.to_logical_type(), SqlType::I32);
        assert_eq!(field.as_i64(), Ok(None));
        assert_eq!(value.view().field(1), Err(Error::MissingInput));
    }
    let present = ScalarValue::record(&declaration, vec![ScalarValue::integer(42)]).unwrap();
    assert_eq!(present.view().field(0).unwrap().as_i64(), Ok(Some(42)));
}

#[test]
fn opaque_fields_cannot_be_hidden_inside_a_present_record() {
    let opaque = SqlType::opaque(Oid(16001), -1, Oid::INVALID).unwrap();
    let inner = SqlType::row([opaque]);
    let outer = SqlType::row([inner.clone()]);
    assert_eq!(
        ScalarValue::record(&outer, vec![ScalarValue::null(inner)]),
        Err(Error::TypeMismatch)
    );
}

#[test]
fn nested_record_carries_numeric_text_and_enum_declarations() {
    let amount = SqlType::numeric(9, 2).unwrap();
    let label = Oid::VARCHAR
        .declared(20)
        .unwrap()
        .with_collation_oid(Oid::C_COLLATION)
        .unwrap();
    let state = SqlType::named_enum(Oid(13070), [(Oid(13075), "running".into())]).unwrap();
    let item = SqlType::row([amount.clone(), label.clone(), state.clone()]);
    let total = SqlType::numeric(10, 2).unwrap();
    let outer = SqlType::record([
        RecordField::new("item", item.clone()),
        RecordField::new("total", total.clone()),
    ]);
    let value = ScalarValue::record(
        &item,
        vec![
            ScalarValue::decimal_with_type(
                &amount,
                crate::Decimal::from_sql_text(b"123.45").unwrap(),
            )
            .unwrap(),
            ScalarValue::from_bytes(&label, b"A").unwrap(),
            ScalarValue::named_enum(&state, Oid(13075)).unwrap(),
        ],
    )
    .unwrap();
    let valid = ScalarValue::record(
        &outer,
        vec![
            value,
            ScalarValue::decimal_with_type(
                &total,
                crate::Decimal::from_sql_text(b"246.90").unwrap(),
            )
            .unwrap(),
        ],
    )
    .unwrap();
    let nested_null =
        ScalarValue::record(&outer, vec![ScalarValue::NULL, ScalarValue::NULL]).unwrap();
    let empty = ScalarValue::null(outer.clone());
    let (index, bound) = outer.bind_field("item").unwrap();
    let selected = valid.view().field(index).unwrap();
    assert_eq!(selected.to_logical_type(), *bound);
    assert_eq!(selected.field(0).unwrap().to_logical_type(), amount);
    assert_eq!(selected.field(1).unwrap().to_logical_type(), label);
    assert_eq!(selected.field(2).unwrap().named_enum_label(), Ok("running"));
    assert_eq!(valid.view().field(1).unwrap().to_logical_type(), total);
    for value in [nested_null, empty] {
        let child = value.view().field(index).unwrap().field(1).unwrap();
        assert!(child.is_null());
        assert_eq!(child.to_logical_type(), label);
    }
    assert_eq!(valid.view().into_owned(), valid);
}

#[test]
fn empty_record_shape_and_child_validation_are_explicit() {
    let empty = SqlType::row([]);
    let record = ScalarValue::record(&empty, vec![]).unwrap();
    let ScalarValueView::Record { value, .. } = record.view() else {
        panic!("expected a present empty record");
    };
    assert!(value.is_empty());
    assert_eq!(record.view().field(0), Err(Error::MissingInput));
    let one = SqlType::row([SqlType::I32]);
    assert!(ScalarValue::record(&one, vec![]).is_err());
    assert!(ScalarValue::record(&one, vec![ScalarValue::bigint(1)]).is_err());
    let nested = SqlType::row([one.clone()]);
    assert!(ScalarValue::record(&nested, vec![record]).is_err());
    let present = ScalarValue::record(&one, vec![ScalarValue::NULL]).unwrap();
    assert!(present.with_type(&empty).is_err());
}
