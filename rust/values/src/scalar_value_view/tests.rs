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
fn binary(bytes: &[u8]) -> ScalarValueView<'_> {
    ScalarValueView::Binary {
        bytes,
        kind: BinaryKind::String {
            fixed: false,
            declaration: 2,
        },
    }
}
use crate::{CalendarDate, CalendarDateTime};
use charset::TextCollation;

#[test]
fn borrowed_values_have_explicit_null_order_and_can_outlive_input_buffers() {
    let owned = {
        let row_bytes = vec![0, 255];
        let view = binary(&row_bytes);
        assert_eq!(
            view.compare_for_ordering(ScalarValueView::Null(&LogicalType::NULL), NullOrder::First),
            Ok(Ordering::Greater)
        );
        assert_eq!(
            view.compare_for_ordering(ScalarValueView::Null(&LogicalType::NULL), NullOrder::Last),
            Ok(Ordering::Less)
        );
        assert_eq!(view.compare(binary(&[0, 254])), Ok(Ordering::Greater));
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
fn sql_ordering_can_equate_distinct_text_bytes() {
    let text_type = TextCollation::Utf8mb4GeneralCi;
    let left = ScalarValueView::Text {
        bytes: b"A ",
        collation: text_type,
        kind: TextKind::Varchar(2),
    };
    let right = ScalarValueView::Text {
        bytes: b"a",
        collation: text_type,
        kind: TextKind::Varchar(2),
    };
    assert_eq!(
        left.compare_for_ordering(right, NullOrder::First),
        Ok(Ordering::Equal)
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
fn calendar_zero_values_and_nulls_have_separate_ordering() {
    let zero = ScalarValueView::Temporal {
        value: Temporal::Date(None),
        precision: 0,
    };
    let before_epoch = ScalarValueView::Temporal {
        value: Temporal::Date(Some(-1)),
        precision: 0,
    };
    assert_eq!(zero.compare(before_epoch), Ok(Ordering::Less));
    assert_eq!(
        zero.compare_for_ordering(ScalarValueView::Null(&LogicalType::NULL), NullOrder::First),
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
