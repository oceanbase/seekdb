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
use std::sync::Arc;

#[test]
fn borrowed_values_have_explicit_null_order_and_can_outlive_input_buffers() {
    let owned = {
        let row_bytes = vec![0, 255];
        let declaration = LogicalType::varbinary(2);
        let view = ScalarValueView::try_bytes(&declaration, &row_bytes).unwrap();
        assert_eq!(
            view.compare_for_ordering(ScalarValueView::Null(&LogicalType::NULL), NullOrder::First),
            Ok(Ordering::Greater)
        );
        assert_eq!(
            view.compare_for_ordering(ScalarValueView::Null(&LogicalType::NULL), NullOrder::Last),
            Ok(Ordering::Less)
        );
        let other = ScalarValueView::try_bytes(&declaration, &[0, 254]).unwrap();
        assert_eq!(view.compare(other), Ok(Ordering::Greater));
        view.into_owned()
    };

    assert_eq!(owned, ScalarValue::binary(Arc::from([0, 255])));
    assert_eq!(
        ScalarValueView::Null(&LogicalType::NULL)
            .compare_for_ordering(ScalarValueView::Null(&LogicalType::NULL), NullOrder::Last),
        Ok(Ordering::Equal)
    );
}

#[test]
fn sql_ordering_preserves_case_and_varchar_padding() {
    let text_type = TextCollation::C;
    let t = LogicalType::varchar(2, text_type);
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
fn infinity_epoch_and_null_have_separate_ordering() {
    let zero = ScalarValueView::Temporal {
        value: Temporal::infinity(&::types::LogicalType::DATE, true).unwrap(),
        precision: 0,
    };
    let before_epoch = ScalarValueView::Temporal {
        value: Temporal::date(-1).unwrap(),
        precision: 0,
    };
    assert_eq!(zero.compare(before_epoch), Ok(Ordering::Less));
    assert_eq!(
        zero.compare_for_ordering(ScalarValueView::Null(&LogicalType::NULL), NullOrder::First),
        Ok(Ordering::Greater)
    );
    assert_eq!(Temporal::time(-1), Err(crate::Error::TemporalOutOfRange));
}
