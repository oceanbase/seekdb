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
use std::mem::size_of;
use std::sync::Arc;

const TEXT: TextCollation = TextCollation::C;

#[test]
fn declarations_are_compact_and_thread_safe() {
    fn assert_thread_safe<T: Send + Sync>() {}
    assert_thread_safe::<LogicalType>();
    assert_eq!(size_of::<LogicalTypeId>(), 1);
    assert_eq!(size_of::<PhysicalType>(), 1);
    #[cfg(target_pointer_width = "64")]
    assert!(size_of::<LogicalType>() <= 16);
}

#[test]
fn payload_width_excludes_null_bits_and_logical_parameters() {
    assert_eq!(LogicalType::NULL.physical_type(), Some(PhysicalType::Null));
    assert_eq!(
        LogicalType::DATE.physical_type().unwrap().fixed_width(),
        Some(4)
    );
    assert_eq!(
        LogicalType::YEAR.physical_type().unwrap().fixed_width(),
        Some(2)
    );
    assert_eq!(
        LogicalType::I64.physical_type().unwrap().fixed_width(),
        Some(8)
    );
    for text in [LogicalType::char(10, TEXT), LogicalType::varchar(10, TEXT)] {
        assert_eq!(text.physical_type(), Some(PhysicalType::Bytes));
        assert_eq!(text.physical_type().unwrap().fixed_width(), None);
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
                assert_eq!(decimal.physical_type(), Some(physical));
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
            assert_eq!(logical.physical_type(), Some(layout));
        }
    }
    let width = LogicalType::declare_bit(64).unwrap().bit_width().unwrap();
    let bit = LogicalType::bit(width).unwrap();
    assert_eq!(bit.id(), Id::Bit);
    assert_eq!(bit.physical_type(), Some(PhysicalType::U64));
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
    assert_eq!(first.collation(), Some(TextCollation::C));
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
                assert_eq!(t.physical_type(), Some(physical));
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
        assert_eq!(logical_type.physical_type(), Some(layout));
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
        assert_eq!(logical_type.physical_type(), Some(PhysicalType::Bytes));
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
            assert_eq!(retained.physical_type(), Some(layout));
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
        declared(Id::Enum, [b"A", b"b"], TEXT),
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

#[test]
fn independently_built_declarations_are_interchangeable_hash_keys() {
    use std::collections::HashMap;
    use LogicalType as T;
    use PhysicalType as P;

    fn declarations() -> [(LogicalType, Id, P); 38] {
        [
            (T::NULL, Id::Null, P::Null),
            (T::I8, Id::I8, P::I64),
            (T::I16, Id::I16, P::I64),
            (T::I24, Id::I24, P::I64),
            (T::I32, Id::I32, P::I64),
            (T::I64, Id::I64, P::I64),
            (T::U8, Id::U8, P::U64),
            (T::U16, Id::U16, P::U64),
            (T::U24, Id::U24, P::U64),
            (T::U32, Id::U32, P::U64),
            (T::U64, Id::U64, P::U64),
            (T::bit(64).unwrap(), Id::Bit, P::U64),
            (T::decimal(12, 2).unwrap(), Id::Decimal, P::I64),
            (T::F32, Id::F32, P::F32),
            (T::F64, Id::F64, P::F64),
            (T::UNSIGNED_F32, Id::UnsignedF32, P::F32),
            (T::UNSIGNED_F64, Id::UnsignedF64, P::F64),
            (T::DATE, Id::Date, P::I32),
            (T::datetime(6).unwrap(), Id::DateTime, P::I64),
            (T::time(6).unwrap(), Id::Time, P::I64),
            (T::timestamp(6).unwrap(), Id::Timestamp, P::I64),
            (T::YEAR, Id::Year, P::U16),
            (T::char(20, TEXT), Id::Char, P::Bytes),
            (T::varchar(20, TEXT), Id::Varchar, P::Bytes),
            (T::binary(20), Id::Binary, P::Bytes),
            (T::varbinary(20), Id::Varbinary, P::Bytes),
            (T::text(Id::TinyText, TEXT).unwrap(), Id::TinyText, P::Bytes),
            (T::text(Id::Text, TEXT).unwrap(), Id::Text, P::Bytes),
            (
                T::text(Id::MediumText, TEXT).unwrap(),
                Id::MediumText,
                P::Bytes,
            ),
            (T::text(Id::LongText, TEXT).unwrap(), Id::LongText, P::Bytes),
            (T::blob(Id::TinyBlob).unwrap(), Id::TinyBlob, P::Bytes),
            (T::blob(Id::Blob).unwrap(), Id::Blob, P::Bytes),
            (T::blob(Id::MediumBlob).unwrap(), Id::MediumBlob, P::Bytes),
            (T::blob(Id::LongBlob).unwrap(), Id::LongBlob, P::Bytes),
            (T::JSON, Id::Json, P::Bytes),
            (T::GEOMETRY, Id::Geometry, P::Bytes),
            (domain(Id::Enum, [b"a", b"b"], TEXT), Id::Enum, P::U16),
            (domain(Id::Set, [b"a", b"b"], TEXT), Id::Set, P::U64),
        ]
    }

    let by_declaration: HashMap<_, _> = declarations()
        .into_iter()
        .map(|(declaration, id, _)| (declaration, id))
        .collect();
    assert_eq!(by_declaration.len(), 38);
    for (declaration, id, physical) in declarations() {
        assert_eq!(declaration.id(), id);
        assert_eq!(id.physical_type(), (id != Id::Decimal).then_some(physical));
        assert_eq!(declaration.physical_type(), Some(physical));
        assert_eq!(by_declaration.get(&declaration), Some(&id));
        assert_eq!(declaration.text_collation(), id.is_text().then_some(TEXT));
        assert_eq!(declaration.labels().is_some(), id.is_enum_or_set());
        assert_eq!(declaration.is_integer(), id.integer_bits().is_some());
        assert_eq!(declaration.is_lob(), id.is_blob() || id.is_text_lob());
    }
    for other in [
        T::varchar(21, TEXT),
        T::time(0).unwrap(),
        T::decimal(12, 3).unwrap(),
        T::computed_floating(Id::F32, Some(0)).unwrap(),
        domain(Id::Enum, [b"b", b"a"], TEXT),
    ] {
        assert!(!by_declaration.contains_key(&other));
    }
}

#[test]
fn invalid_declarations_preserve_diagnostic_priority() {
    assert_eq!(
        LogicalType::decimal(0, 0),
        Err(DecimalDeclarationError::ZeroPrecision)
    );
    assert_eq!(
        LogicalType::decimal(0, 31),
        Err(DecimalDeclarationError::ZeroPrecision)
    );
    assert_eq!(
        LogicalType::declare_decimal(0, 1),
        Err(DecimalDeclarationError::ScaleExceedsPrecision)
    );
    use FloatingDeclarationError::*;
    for (id, precision, scale, error) in [
        (Id::I32, 256, Some(31), BinaryPrecision),
        (Id::F64, 256, Some(31), ScaleTooLarge),
        (Id::F32, 256, Some(2), DisplayWidth),
        (Id::UnsignedF32, 2, Some(3), ScaleExceedsPrecision),
    ] {
        assert_eq!(
            LogicalType::declare_floating(id, precision, scale),
            Err(error)
        );
    }
    for build in [
        LogicalType::time,
        LogicalType::datetime,
        LogicalType::timestamp,
    ] {
        for precision in 0..=6 {
            assert_eq!(
                build(precision).unwrap().fractional_seconds_precision(),
                Some(precision as u8)
            );
        }
        assert!(build(7).is_none());
    }
    for build in [LogicalType::enumeration, LogicalType::set] {
        assert!(build(vec![Arc::from(&b"ok"[..]), Arc::from(&b"\xff"[..])], TEXT).is_none());
    }
}

#[test]
fn builtin_identity_does_not_depend_on_the_execution_carrier() {
    for &builtin in Builtin::ALL {
        let declaration = builtin.logical_type();
        assert_eq!(declaration.builtin(), Some(builtin));
        assert!(declaration.type_info().is_none());
        assert_eq!(
            LogicalType::from_catalog(
                declaration.oid(),
                declaration.typmod(),
                declaration.collation_oid()
            ),
            Some(declaration)
        );
    }
    let oid = Builtin::Oid.logical_type();
    let regtype = Builtin::Regtype.logical_type();
    assert_ne!(oid, regtype);
    assert_eq!(oid.physical_type(), regtype.physical_type());
    assert_eq!(LogicalType::I64.oid(), Oid(20));
    assert_ne!(Builtin::Bool.logical_type(), LogicalType::I8);
    assert!(LogicalType::from_catalog(Oid::INVALID, -1, Oid::INVALID).is_none());
    assert!(LogicalType::from_catalog(Oid(23), 4, Oid::INVALID).is_none());
    assert!(LogicalType::from_catalog(Oid(23), -1, Oid(100)).is_none());
}

#[test]
fn numeric_modifiers_are_lossless_across_the_catalog_domain() {
    for precision in 1..=1000 {
        for scale in -1000..=1000 {
            let spec = NumericSpec { precision, scale };
            assert_eq!(NumericSpec::from_typmod(spec.typmod().unwrap()), Some(spec));
        }
    }
    for invalid in [
        -2,
        0,
        3,
        4,
        65540 + 1001,
        65540 + 2048,
        (1001 << 16) + 4,
        i32::MAX,
    ] {
        assert!(LogicalType::from_catalog(Oid(1700), invalid, Oid::INVALID).is_none());
    }
    let dynamic = Builtin::Numeric.logical_type();
    assert!(dynamic.is_dynamic_numeric());
    assert_eq!(dynamic.physical_type(), Some(PhysicalType::Bytes));
    let fixed = LogicalType::numeric(9, 2).unwrap();
    assert_eq!(fixed.typmod(), 589830);
    assert_eq!(fixed, LogicalType::decimal(9, 2).unwrap());
    assert_eq!(fixed.without_typmod(), dynamic);
    for (precision, scale, width) in [
        (1, -1000, PhysicalType::I32),
        (3, 5, PhysicalType::I32),
        (76, 0, PhysicalType::I256),
        (77, 0, PhysicalType::Bytes),
    ] {
        let declaration = LogicalType::numeric(precision, scale).unwrap();
        assert_eq!(declaration.scale(), scale);
        assert_eq!(declaration.physical_type(), Some(width));
        assert!(!declaration.is_dynamic_numeric());
        assert!(declaration.decimal_parts().is_none());
    }
}

#[test]
fn varchar_collation_is_local_to_each_use() {
    let label = Builtin::Varchar.declared(20).unwrap();
    assert_eq!(
        (label.oid(), label.typmod(), label.collation_oid()),
        (Oid(1043), 24, Oid(100))
    );
    let collated = label.with_collation_oid(Oid(950)).unwrap();
    assert_eq!(collated, LogicalType::varchar(20, TEXT));
    assert_ne!(label, collated);
    assert_eq!(collated.without_typmod().collation_oid(), Oid(950));
    assert_eq!(
        label
            .with_collation_oid(Oid::INVALID)
            .unwrap()
            .collation_oid(),
        Oid::INVALID
    );
    assert!(label.with_collation_oid(Oid(999)).is_none());
    assert!(LogicalType::I32.with_collation_oid(Oid(950)).is_none());
    for width in [0, 10_485_761, u32::MAX] {
        assert!(Builtin::Varchar.declared(width).is_none());
    }
}

#[test]
fn named_enums_distinguish_type_member_and_order() {
    let state = |oid| {
        LogicalType::named_enum(
            oid,
            [
                (Oid(13072), "queued".into()),
                (Oid(13075), "running".into()),
                (Oid(13074), "done".into()),
            ],
        )
        .unwrap()
    };
    let first = state(Oid(13070));
    assert_ne!(first, state(Oid(14000)));
    assert_eq!(first.physical_type(), Some(PhysicalType::U32));
    let second = first.clone();
    let members = first.enum_members().unwrap();
    assert!(std::ptr::eq(members, second.enum_members().unwrap()));
    let running = members.oid("running").unwrap();
    let done = members.oid("done").unwrap();
    assert!(running > done);
    assert_eq!(members.rank(running), Some(1));
    assert_eq!(members.rank(done), Some(2));
    assert_eq!(members.label(done), Some("done"));
    assert_eq!(members.label(Oid(13070)), None);
    assert_eq!(members.oid("unknown"), None);
    for (member, label) in [(1, "b"), (2, "a"), (0, "x"), (2, "a\0b")] {
        assert!(LogicalType::named_enum(
            Oid(13070),
            [(Oid(1), "a".into()), (Oid(member), label.into())]
        )
        .is_none());
    }
}

#[test]
fn anonymous_records_require_shape_even_when_oids_are_equal() {
    assert!(LogicalType::from_catalog(Oid::RECORD, -1, Oid::INVALID).is_none());
    let first = LogicalType::row([LogicalType::row([LogicalType::I32])]);
    let other = LogicalType::row([LogicalType::row([LogicalType::DATE])]);
    assert_ne!(first, other);
    assert_eq!(first.oid(), other.oid());
    assert_eq!(first.physical_type(), Some(PhysicalType::Struct));
    assert_eq!(
        first.bind_field("f1").unwrap().1.bind_field("f1"),
        Ok((0, &LogicalType::I32))
    );
    assert_eq!(first.bind_field("no"), Err(FieldError::Missing));
    assert_eq!(LogicalType::row([]).fields(), Some([].as_slice()));
    let duplicate = LogicalType::record([
        RecordField::new("x", LogicalType::I32),
        RecordField::new("x", LogicalType::I64),
    ]);
    assert_eq!(duplicate.bind_field("x"), Err(FieldError::Ambiguous));
    let opaque = LogicalType::opaque(Oid(40000), 12345, Oid(123)).unwrap();
    assert_eq!(
        (opaque.oid(), opaque.typmod(), opaque.collation_oid()),
        (Oid(40000), 12345, Oid(123))
    );
    assert_eq!(opaque.physical_type(), None);
    assert_eq!(LogicalType::row([opaque]).physical_type(), None);
    for oid in [Oid::RECORD, Oid::INVALID, Oid(20)] {
        assert!(LogicalType::opaque(oid, -1, Oid::INVALID).is_none());
        assert!(LogicalType::named_enum(oid, []).is_none());
    }
}

#[test]
fn a_catalog_collation_does_not_erase_native_length_limits() {
    for tier in [Id::TinyText, Id::Text, Id::MediumText, Id::LongText] {
        let native = LogicalType::text(tier, TEXT).unwrap();
        let declared = native.with_collation_oid(Oid::DEFAULT_COLLATION).unwrap();
        assert_eq!(declared.id(), tier);
        assert_eq!(declared.builtin(), Some(Builtin::Text));
        assert_eq!(declared.max_bytes(), native.max_bytes());
        assert_eq!(declared.collation_oid(), Oid(100));
        assert_eq!(declared.with_collation_oid(Oid::C_COLLATION), Some(native));
    }
}
