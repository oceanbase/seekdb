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
use charset::TextCollation;
use sql_types::Oid;
use std::sync::Arc;

#[test]
fn borrowed_values_have_explicit_null_order_and_can_outlive_input_buffers() {
    let owned = {
        let row_bytes = vec![0, 255];
        let declaration = SqlType::varbinary(2);
        let view = ScalarValueView::try_bytes(&declaration, &row_bytes).unwrap();
        assert_eq!(
            view.compare_for_ordering(ScalarValueView::Null(&SqlType::NULL), NullOrder::First),
            Ok(Ordering::Greater)
        );
        assert_eq!(
            view.compare_for_ordering(ScalarValueView::Null(&SqlType::NULL), NullOrder::Last),
            Ok(Ordering::Less)
        );
        let other = ScalarValueView::try_bytes(&declaration, &[0, 254]).unwrap();
        assert_eq!(view.compare(other), Ok(Ordering::Greater));
        view.into_owned()
    };

    assert_eq!(owned, ScalarValue::binary(Arc::from([0, 255])));
    assert_eq!(
        ScalarValueView::Null(&SqlType::NULL)
            .compare_for_ordering(ScalarValueView::Null(&SqlType::NULL), NullOrder::Last),
        Ok(Ordering::Equal)
    );
}

#[test]
fn sql_ordering_preserves_case_and_varchar_padding() {
    let text_type = TextCollation::C;
    let t = SqlType::varchar(2, text_type);
    let left = ScalarValueView::try_bytes(&t, b"A ").unwrap();
    let right = ScalarValueView::try_bytes(&t, b"a").unwrap();
    assert_eq!(
        left.compare_for_ordering(right, NullOrder::First),
        Ok(Ordering::Less)
    );
    assert_ne!(left.into_owned(), right.into_owned());
}

#[test]
fn floating_values_order_nan_after_numbers_and_treat_signed_zero_as_equal() {
    assert_eq!(
        ScalarValue::float(-0.0)
            .view()
            .compare(ScalarValue::float(0.0).view()),
        Ok(Ordering::Equal)
    );
    assert_eq!(
        ScalarValue::double(f64::NAN)
            .view()
            .compare(ScalarValue::double(f64::INFINITY).view()),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        ScalarValue::double(f64::NAN)
            .view()
            .compare(ScalarValue::double(-f64::NAN).view()),
        Ok(Ordering::Equal)
    );
}

#[test]
fn truth_preserves_boolean_identity_and_rejects_other_i8_values() {
    for truth in [Truth::True, Truth::False, Truth::Unknown] {
        let value = ScalarValue::from(truth);
        assert_eq!(value.to_logical_type(), Oid::BOOL.sql_type());
        assert_eq!(value.truth(), Ok(truth));
    }
    for n in [-1, 2, 127] {
        assert_eq!(
            ScalarValueView::signed_with_type(&Oid::BOOL.sql_type(), n),
            Err(Error::TypeMismatch)
        );
    }
}
