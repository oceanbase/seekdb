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
use crate::{TextCollation};
use std::mem::size_of;
use std::sync::Arc;

const TEXT: TextCollation = TextCollation::Utf8mb4GeneralCi;

#[test]
fn declarations_are_compact_and_thread_safe() {
    fn assert_thread_safe<T: Send + Sync>() {}
    assert_thread_safe::<LogicalType>();
    assert_eq!(size_of::<LogicalTypeId>(), 1);
    assert_eq!(size_of::<PhysicalType>(), 1);
    assert_eq!(size_of::<LogicalType>(), size_of::<usize>());
    assert_eq!(size_of::<Option<LogicalType>>(), size_of::<usize>());
    assert_eq!(size_of::<crate::ColumnDesc>(), size_of::<usize>() + 8);
}

#[test]
fn payload_width_excludes_null_bits_and_logical_parameters() {
    assert_eq!(LogicalType::NULL.physical_type(), PhysicalType::Null);
    assert_eq!(LogicalType::DATE.physical_type().fixed_width(), Some(4));
    assert_eq!(LogicalType::YEAR.physical_type().fixed_width(), Some(2));
    assert_eq!(LogicalType::I64.physical_type().fixed_width(), Some(8));
    for text in [LogicalType::char(10, TEXT), LogicalType::varchar(10, TEXT)] {
        assert_eq!(text.physical_type(), PhysicalType::Bytes);
        assert_eq!(text.physical_type().fixed_width(), None);
    }
}

#[test]
fn decimal_precision_selects_the_smallest_safe_signed_coefficient() {
    for (range, physical, bytes) in [
        (1..=9, PhysicalType::I32, 4),
        (10..=18, PhysicalType::I64, 8),
        (19..=38, PhysicalType::I128, 16),
        (39..=65, PhysicalType::I256, 32),
    ] {
        for precision in range {
            for scale in [0, precision.min(30)] {
                let decimal = LogicalType::decimal(precision, scale).unwrap();
                assert_eq!(decimal.physical_type(), physical);
                assert_eq!(physical.fixed_width(), Some(bytes));
            }
        }
    }
}

#[test]
fn integer_identity_is_independent_of_execution_width() {
    for (width, signed, unsigned) in [
        (8, Id::I8, Id::U8),
        (16, Id::I16, Id::U16),
        (24, Id::I24, Id::U24),
        (32, Id::I32, Id::U32),
        (64, Id::I64, Id::U64),
    ] {
        for (integer_type, id, layout) in [
            (
                Id::from_integer_bits(width, false).unwrap(),
                signed,
                PhysicalType::I64,
            ),
            (
                Id::from_integer_bits(width, true).unwrap(),
                unsigned,
                PhysicalType::U64,
            ),
        ] {
            let logical = LogicalType::integer(integer_type).unwrap();
            assert_eq!(logical.id(), id);
            assert_eq!(logical.integer_id(), Some(integer_type));
            assert_eq!(logical.physical_type(), layout);
        }
    }
    let width = LogicalType::declare_bit(64).unwrap().bit_width().unwrap();
    let bit = LogicalType::bit(width).unwrap();
    assert_eq!(bit.id(), Id::Bit);
    assert_eq!(bit.physical_type(), PhysicalType::U64);
    assert_eq!(bit.bit_width(), Some(width));
    assert!(!bit.is_integer());
}

#[test]
fn logical_type_preserves_length_and_text_metadata_for_the_same_kind() {
    let first = LogicalType::varchar(20, TEXT);
    let other = LogicalType::varchar(20, TEXT);
    assert_eq!(first, other);
    assert_ne!(first, LogicalType::varchar(21, TEXT));
    assert_ne!(first, LogicalType::char(20, TEXT));
    assert_ne!(first, LogicalType::varchar(20, TextCollation::Utf8mb4Bin));
    assert_eq!(first.max_chars(), Some(20));
    assert_eq!(first.max_bytes(), Some(80));
    assert_eq!(first.collation(), Some(TEXT));
    assert_eq!(LogicalType::varchar(u32::MAX, TEXT).max_bytes(), None);
}

#[test]
fn char_and_varchar_preserve_kind_length_and_collation() {
    for max_chars in [0, 20, u32::MAX] {
        for (t, id) in [
            (LogicalType::char(max_chars, TEXT), Id::Char),
            (LogicalType::varchar(max_chars, TEXT), Id::Varchar),
        ] {
            assert_eq!(t.id(), id);
            assert_eq!(t.max_chars(), Some(max_chars));
            assert_eq!(t.collation(), Some(TEXT));
        }
    }
}

#[test]
fn precision_scale_and_sign_survive_round_trips() {
    let decimal = LogicalType::declare_decimal(38, 10).unwrap();
    let logical_type = decimal;
    assert_eq!(logical_type.id(), Id::Decimal);
    assert_eq!(logical_type.decimal_parts(), Some((38, 10)));
    assert_ne!(logical_type, LogicalType::declare_decimal(38, 9).unwrap());
    for (signed, unsigned, physical) in [
        (Id::F32, Id::UnsignedF32, PhysicalType::F32),
        (Id::F64, Id::UnsignedF64, PhysicalType::F64),
    ] {
        for id in [signed, unsigned] {
            let computed = LogicalType::computed_floating(id, Some(2)).unwrap();
            let fixed = LogicalType::declare_floating(id, 8, Some(2)).unwrap();
            assert_ne!(computed, fixed);
            assert_eq!(computed.floating_fixed_digits(), None);
            assert_eq!(fixed.floating_fixed_digits(), Some(8));
            for t in [computed, fixed] {
                assert_eq!(t.id(), id);
                assert_eq!(t.physical_type(), physical);
                assert_eq!(t.floating_scale(), Some(2));
            }
        }
    }
    for (n, id) in [(24, Id::F32), (25, Id::F64), (53, Id::F64)] {
        assert_eq!(
            LogicalType::declare_floating(Id::F32, n, None)
                .unwrap()
                .id(),
            id
        );
        assert_eq!(
            LogicalType::declare_floating(Id::UnsignedF32, n, None)
                .unwrap()
                .id(),
            Id::UnsignedF32
        );
    }
    assert!(LogicalType::declare_floating(Id::F32, 54, None).is_err());
    for (p, s) in [(0, 0), (256, 0), (32, 31), (5, 6)] {
        assert!(LogicalType::declare_floating(Id::F64, p, Some(s)).is_err());
    }
    let fsp = crate::LogicalType::check_fractional_seconds(6).unwrap();
    for (temporal, id, layout) in [
        (
            crate::LogicalType::time(u64::from(fsp)).unwrap(),
            Id::Time,
            PhysicalType::I64,
        ),
        (
            crate::LogicalType::timestamp(u64::from(fsp)).unwrap(),
            Id::Timestamp,
            PhysicalType::I64,
        ),
        (
            crate::LogicalType::datetime(u64::from(fsp)).unwrap(),
            Id::DateTime,
            PhysicalType::I64,
        ),
        (crate::LogicalType::DATE, Id::Date, PhysicalType::I32),
        (crate::LogicalType::YEAR, Id::Year, PhysicalType::U16),
    ] {
        let logical_type = temporal;
        assert_eq!(logical_type.id(), id);
        assert_eq!(
            logical_type.fractional_seconds_precision(),
            (!matches!(id, Id::Date | Id::Year)).then_some(6)
        );
        assert_eq!(logical_type.physical_type(), layout);
    }
}

#[test]
fn byte_layout_keeps_distinct_sql_kinds_and_limits() {
    for t in [
        LogicalType::binary(u32::MAX),
        LogicalType::varbinary(u32::MAX),
    ] {
        assert_eq!(t.max_bytes(), Some(u32::MAX));
        assert_eq!(t.collation(), None);
        assert!(t.is_binary_string());
    }
    for (text, blob) in [
        (Id::TinyText, Id::TinyBlob),
        (Id::Text, Id::Blob),
        (Id::MediumText, Id::MediumBlob),
        (Id::LongText, Id::LongBlob),
    ] {
        let t = LogicalType::text(text, TEXT).unwrap();
        let b = LogicalType::blob(blob).unwrap();
        assert_eq!(t.id(), text);
        assert_eq!(b.id(), blob);
        assert_eq!(t.max_bytes(), b.max_bytes());
        assert_eq!(t.collation(), Some(TEXT));
        assert_eq!(b.collation(), None);
        assert!(LogicalType::blob(text).is_none());
        assert!(LogicalType::text(blob, TEXT).is_none());
    }
    for logical_type in [LogicalType::JSON, LogicalType::GEOMETRY] {
        assert_eq!(logical_type.physical_type(), PhysicalType::Bytes);
        assert!(logical_type.text_collation().is_none());
        assert!(!logical_type.is_binary_string());
    }
}

#[test]
fn enum_set_types_preserve_labels_beyond_their_original_plan() {
    for (kind, id) in [(Id::Enum, Id::Enum), (Id::Set, Id::Set)] {
        let retained = {
            let declaration = domain(kind, [b"z", b"a"], TEXT);
            declaration.clone()
        };
        let first_label = Arc::downgrade(&retained.labels().unwrap()[0]);
        std::thread::spawn(move || {
            assert_eq!(retained.id(), id);
            let definition = retained.labels().unwrap();
            assert_eq!(retained.id(), kind);
            assert_eq!(retained.collation(), Some(TEXT));
            assert_eq!(definition[0].as_ref(), b"z");
            assert_eq!(definition[1].as_ref(), b"a");
            let layout = match kind {
                Id::Enum => PhysicalType::U16,
                Id::Set => PhysicalType::U64,
                _ => unreachable!(),
            };
            assert_eq!(retained.physical_type(), layout);
        })
        .join()
        .unwrap();
        assert!(first_label.upgrade().is_none());
    }
}

fn domain(kind: Id, labels: [&[u8]; 2], collation: TextCollation) -> LogicalType {
    let labels = labels.into_iter().map(Arc::from).collect();
    (if kind == Id::Enum {
        LogicalType::enumeration
    } else {
        LogicalType::set
    })(labels, collation)
    .unwrap()
}

#[test]
fn domain_identity_uses_ordered_labels_kind_and_collation_across_plans() {
    let declared = domain;
    let original = declared(Id::Enum, [b"a", b"b"], TEXT);
    let equal = declared(Id::Enum, [b"a", b"b"], TEXT);
    let shared = original.clone();
    assert!(std::ptr::eq(
        original.labels().unwrap(),
        shared.labels().unwrap(),
    ));
    assert_eq!(original, equal);
    for different in [
        declared(Id::Set, [b"a", b"b"], TEXT),
        declared(Id::Enum, [b"b", b"a"], TEXT),
        declared(Id::Enum, [b"a", b"c"], TEXT),
        declared(Id::Enum, [b"a", b"b"], TextCollation::Utf8mb4Bin),
    ] {
        assert_ne!(original, different);
    }
}

#[test]
fn validates_declarations_in_sql_diagnostic_order() {
    assert_eq!(
        LogicalType::declare_decimal(0, 0).unwrap(),
        LogicalType::decimal(10, 0).unwrap()
    );
    assert_eq!(
        LogicalType::declare_decimal(65, 30).unwrap(),
        LogicalType::decimal(65, 30).unwrap()
    );
    assert_eq!(
        LogicalType::declare_decimal(u64::MAX, 31),
        Err(DecimalDeclarationError::PrecisionTooLarge)
    );
    assert_eq!(
        LogicalType::declare_decimal(5, 31),
        Err(DecimalDeclarationError::ScaleTooLarge)
    );
    assert_eq!(
        LogicalType::declare_decimal(5, 6),
        Err(DecimalDeclarationError::ScaleExceedsPrecision)
    );
}

#[test]
fn integer_and_bit_domains_include_the_full_unsigned_word() {
    for width in [8, 16, 24, 32, 64] {
        for unsigned in [false, true] {
            let id = Id::from_integer_bits(width, unsigned).unwrap();
            let t = LogicalType::integer(id).unwrap();
            let limit = 1_i128 << width;
            assert_eq!(t.integer_bits(), Some(width));
            assert_eq!(
                t.integer_bounds(),
                Some(if unsigned {
                    (0, limit - 1)
                } else {
                    (-limit / 2, limit / 2 - 1)
                })
            );
        }
    }
    assert_eq!(
        LogicalType::I24.integer_bounds(),
        Some((-8_388_608, 8_388_607))
    );
    assert_eq!(LogicalType::U24.integer_bounds(), Some((0, 16_777_215)));
    assert_eq!(LogicalType::DATE.integer_bounds(), None);
    assert_eq!(LogicalType::declare_bit(0), LogicalType::bit(1));
    assert!(LogicalType::bit(0).is_none());
    assert!(LogicalType::bit(65).is_none());
    assert_eq!(LogicalType::bit_max(64), Some(u64::MAX));
}

#[test]
fn enum_ordinal_bounds_are_independent_of_set_mask_width() {
    let item = Arc::<[u8]>::from(b"x".as_slice());
    for n in [0, 1, 64, 65, 65535, 65536] {
        let labels = vec![item.clone(); n];
        assert_eq!(
            LogicalType::enumeration(labels.clone(), TextCollation::DEFAULT).is_some(),
            (1..=65535).contains(&n)
        );
        assert_eq!(
            LogicalType::set(labels, TextCollation::DEFAULT).is_some(),
            (1..=64).contains(&n)
        );
    }
}
