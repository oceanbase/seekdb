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
use std::sync::Arc;
fn binary(bytes: &[u8]) -> ScalarView<'_> {
    ScalarView::Binary(
        bytes,
        BinaryKind::String {
            fixed: false,
            declaration: sql_types::BinaryStringType {
                max_bytes: 2,
                coercibility: CollationCoercibility::Coercible,
            },
        },
    )
}
use crate::{CalendarDate, CalendarDateTime};
use sql_types::{CollationCoercibility, TextCollation};

#[test]
fn borrowed_values_have_explicit_null_order_and_can_outlive_input_buffers() {
    let owned = {
        let row_bytes = vec![0, 255];
        let view = binary(&row_bytes);
        assert_eq!(
            view.compare_for_ordering(ScalarView::Null(&LogicalType::NULL), NullOrder::First),
            Ok(Ordering::Greater)
        );
        assert_eq!(
            view.compare_for_ordering(ScalarView::Null(&LogicalType::NULL), NullOrder::Last),
            Ok(Ordering::Less)
        );
        assert_eq!(view.compare(binary(&[0, 254])), Ok(Ordering::Greater));
        view.into_owned()
    };

    assert_eq!(owned, TypedValue::binary(Arc::from([0, 255])));
    assert_eq!(
        ScalarView::Null(&LogicalType::NULL)
            .compare_for_ordering(ScalarView::Null(&LogicalType::NULL), NullOrder::Last),
        Ok(Ordering::Equal)
    );
}

#[test]
fn sql_ordering_can_equate_distinct_text_bytes() {
    let text_type = TextType {
        collation: TextCollation::Utf8mb4GeneralCi,
        coercibility: CollationCoercibility::Implicit,
    };
    let left = ScalarView::Text(b"A ", text_type, TextKind::Varchar(2));
    let right = ScalarView::Text(b"a", text_type, TextKind::Varchar(2));
    assert_eq!(
        left.compare_for_ordering(right, NullOrder::First),
        Ok(Ordering::Equal)
    );
    assert_ne!(left.into_owned(), right.into_owned());
}

#[test]
fn floating_values_order_nan_after_numbers_and_treat_signed_zero_as_equal() {
    assert_eq!(
        TypedValue::float(-0.0)
            .view()
            .compare(TypedValue::float(0.0).view()),
        Ok(Ordering::Equal)
    );
    assert_eq!(
        TypedValue::double(f64::NAN)
            .view()
            .compare(TypedValue::double(f64::INFINITY).view()),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        TypedValue::double(f64::NAN)
            .view()
            .compare(TypedValue::double(-f64::NAN).view()),
        Ok(Ordering::Equal)
    );
}

#[test]
fn calendar_zero_values_and_nulls_have_separate_ordering() {
    let zero = ScalarView::Temporal(Temporal::Date(None), TemporalType::Date);
    let before_epoch = ScalarView::Temporal(Temporal::Date(Some(-1)), TemporalType::Date);
    assert_eq!(zero.compare(before_epoch), Ok(Ordering::Less));
    assert_eq!(
        zero.compare_for_ordering(ScalarView::Null(&LogicalType::NULL), NullOrder::First),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        Temporal::Time(-1).compare(Temporal::Time(0)),
        Some(Ordering::Less)
    );
    let zero_month = CalendarDate {
        year: 2026,
        month: 0,
        day: 15,
    };
    let invalid_day = CalendarDate {
        year: 2026,
        month: 2,
        day: 31,
    };
    assert_eq!(
        Temporal::CalendarDate(zero_month).compare(Temporal::CalendarDate(invalid_day)),
        Some(Ordering::Less)
    );
    let datetime = CalendarDateTime {
        date: invalid_day,
        ..CalendarDateTime::default()
    };
    let later = CalendarDateTime {
        microsecond: 1,
        ..datetime
    };
    assert_eq!(
        Temporal::CalendarDateTime(datetime).compare(Temporal::CalendarDateTime(later)),
        Some(Ordering::Less)
    );
}
