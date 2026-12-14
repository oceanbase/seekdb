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
use crate::{CollationCoercibility, TextCollation, TypeHandle, TypeTable};
use std::mem::size_of;
use std::sync::Arc;

const TEXT: TextType = TextType::utf8mb4(
    TextCollation::Utf8mb4GeneralCi,
    CollationCoercibility::Implicit,
);

#[test]
fn declarations_are_compact_and_thread_safe() {
    fn assert_thread_safe<T: Send + Sync>() {}
    assert_thread_safe::<LogicalType>();
    assert_eq!(size_of::<LogicalTypeId>(), 1);
    assert_eq!(size_of::<PhysicalType>(), 1);
    assert_eq!(size_of::<LogicalType>(), size_of::<usize>());
    assert_eq!(size_of::<Option<LogicalType>>(), size_of::<usize>());
    assert_eq!(size_of::<TypeHandle>(), 4);
    assert_eq!(
        size_of::<crate::column::ExpressionType>(),
        size_of::<usize>() + 8
    );
}

#[test]
fn payload_width_excludes_null_bits_and_logical_parameters() {
    assert_eq!(LogicalType::NULL.physical_type(), PhysicalType::Null);
    assert_eq!(LogicalType::DATE.physical_type().fixed_width(), Some(4));
    assert_eq!(LogicalType::YEAR.physical_type().fixed_width(), Some(2));
    assert_eq!(LogicalType::BIGINT.physical_type().fixed_width(), Some(8));
    let decimal = LogicalType::decimal(DecimalType::declare(65, 9).unwrap());
    assert_eq!(decimal.physical_type(), PhysicalType::BigDecimal);
    assert_eq!(decimal.physical_type().fixed_width(), None);
    let character = CharacterType {
        max_chars: 10,
        text: TEXT,
    };
    for text in [
        LogicalType::char(character),
        LogicalType::varchar(character),
    ] {
        assert_eq!(text.physical_type(), PhysicalType::Utf8);
        assert_eq!(text.physical_type().fixed_width(), None);
    }
}

#[test]
fn integer_identity_is_independent_of_execution_width() {
    use IntegerWidth::*;
    for (width, signed, unsigned) in [
        (Bits8, Id::TinyInt, Id::UnsignedTinyInt),
        (Bits16, Id::SmallInt, Id::UnsignedSmallInt),
        (Bits24, Id::MediumInt, Id::UnsignedMediumInt),
        (Bits32, Id::Integer, Id::UnsignedInteger),
        (Bits64, Id::BigInt, Id::UnsignedBigInt),
    ] {
        for (integer_type, id, layout) in [
            (IntegerType::Signed(width), signed, PhysicalType::I64),
            (IntegerType::Unsigned(width), unsigned, PhysicalType::U64),
        ] {
            let logical = LogicalType::integer(integer_type);
            assert_eq!(logical.id(), id);
            assert_eq!(logical.as_integer(), Some(integer_type));
            assert_eq!(logical.physical_type(), layout);
            let handle = TypeTable::default().intern(&logical).unwrap();
            assert_eq!(TypeTable::default().get(handle), Some(&logical));
        }
    }
    let width = BitType::declare(64).unwrap();
    let bit = LogicalType::bit(width);
    assert_eq!(bit.id(), Id::Bit);
    assert_eq!(bit.physical_type(), PhysicalType::U64);
    assert_eq!(bit.as_bit(), Some(width));
    assert!(!bit.is_integer());
}

#[test]
fn interning_preserves_length_and_text_metadata_for_the_same_kind() {
    let mut table = TypeTable::default();
    let varchar = |max_chars, text| LogicalType::varchar(CharacterType { max_chars, text });
    let a = varchar(20, TEXT);
    let b = varchar(21, TEXT);
    let c = varchar(
        20,
        TextType {
            collation: TextCollation::Utf8mb4Bin,
            ..TEXT
        },
    );
    let d = varchar(
        20,
        TextType {
            coercibility: CollationCoercibility::Explicit,
            ..TEXT
        },
    );
    let original = table.intern(&a).unwrap();
    assert_eq!(table.intern(&a), Some(original));
    for logical_type in [b, c, d] {
        assert_eq!(logical_type.id(), a.id());
        assert_ne!(logical_type, a);
        let handle = table.intern(&logical_type).unwrap();
        assert_ne!(handle, original);
        assert_eq!(table.get(handle), Some(&logical_type));
    }
    assert_eq!(table.get(original), Some(&a));
    assert_eq!(a.as_character().unwrap().max_chars, 20);
    assert_eq!(a.text_type(), Some(TEXT));
    assert!(a.as_text_lob().is_none());
    assert!(a.as_binary().is_none());
    assert_ne!(a.id(), LogicalType::char(a.as_character().unwrap()).id());
}

#[test]
fn char_and_varchar_preserve_kind_length_and_collation() {
    for max_chars in [0, 20, u32::MAX] {
        let declaration = CharacterType {
            max_chars,
            text: TEXT,
        };
        for (logical_type, id) in [
            (LogicalType::char(declaration), Id::Char),
            (LogicalType::varchar(declaration), Id::Varchar),
        ] {
            assert_eq!(logical_type.id(), id);
            assert_eq!(logical_type.as_character(), Some(declaration));
            assert_eq!(logical_type.text_type(), Some(TEXT));
            assert!(logical_type.as_enum_set_inner().is_none());
        }
    }
}

#[test]
fn precision_scale_and_sign_survive_round_trips() {
    let decimal = DecimalType::declare(38, 10).unwrap();
    let logical_type = LogicalType::decimal(decimal);
    assert_eq!(logical_type.id(), Id::Decimal);
    assert_eq!(logical_type.as_decimal(), Some(decimal));
    assert_ne!(
        logical_type,
        LogicalType::decimal(DecimalType::declare(38, 9).unwrap())
    );
    for (width, signed, unsigned) in [
        (FloatingWidth::Single, Id::Float, Id::UnsignedFloat),
        (FloatingWidth::Double, Id::Double, Id::UnsignedDouble),
    ] {
        let computed = FloatingType::computed(width, Some(2));
        let fixed = FloatingType::declare(width, false, 8, Some(2)).unwrap();
        for (declaration, id) in [
            (computed, signed),
            (fixed, signed),
            (
                FloatingType::declare(width, true, 8, Some(2)).unwrap(),
                unsigned,
            ),
        ] {
            let logical_type = LogicalType::floating(declaration);
            assert_eq!(logical_type.id(), id);
            assert_eq!(logical_type.as_floating(), Some(declaration));
            assert_eq!(
                logical_type.physical_type(),
                match width {
                    FloatingWidth::Single => PhysicalType::F32,
                    FloatingWidth::Double => PhysicalType::F64,
                }
            );
        }
        assert_ne!(
            LogicalType::floating(computed),
            LogicalType::floating(fixed)
        );
    }
    let fsp = FractionalSecondsPrecision::new(6).unwrap();
    for (temporal, id, layout) in [
        (TemporalType::Time(fsp), Id::Time, PhysicalType::I64),
        (
            TemporalType::Timestamp(fsp),
            Id::Timestamp,
            PhysicalType::I64,
        ),
        (TemporalType::DateTime(fsp), Id::DateTime, PhysicalType::I64),
        (TemporalType::Date, Id::Date, PhysicalType::I32),
        (TemporalType::Year, Id::Year, PhysicalType::U16),
    ] {
        let logical_type = LogicalType::temporal(temporal);
        assert_eq!(logical_type.id(), id);
        assert_eq!(logical_type.as_temporal(), Some(temporal));
        assert_eq!(logical_type.physical_type(), layout);
    }
}

#[test]
fn byte_layout_keeps_distinct_sql_kinds_and_limits() {
    let binary = BinaryStringType {
        max_bytes: u32::MAX,
        coercibility: CollationCoercibility::Coercible,
    };
    for (logical_type, id) in [
        (LogicalType::binary(binary), Id::Binary),
        (LogicalType::varbinary(binary), Id::Varbinary),
    ] {
        assert_eq!(logical_type.id(), id);
        assert_eq!(logical_type.as_binary(), Some(binary));
        assert_eq!(logical_type.physical_type(), PhysicalType::Bytes);
        assert!(logical_type.text_type().is_none());
    }
    for (kind, text, blob) in [
        (LobKind::Tiny, Id::TinyText, Id::TinyBlob),
        (LobKind::Regular, Id::Text, Id::Blob),
        (LobKind::Medium, Id::MediumText, Id::MediumBlob),
        (LobKind::Long, Id::LongText, Id::LongBlob),
    ] {
        let lob = TextLobType { kind, text: TEXT };
        let logical_type = LogicalType::text(lob);
        assert_eq!(logical_type.id(), text);
        assert_eq!(logical_type.as_text_lob(), Some(lob));
        assert_eq!(logical_type.physical_type(), PhysicalType::Utf8);
        assert_eq!(LogicalType::blob(kind).physical_type(), PhysicalType::Bytes);
        assert_eq!(logical_type.text_type(), Some(TEXT));
        assert!(logical_type.as_character().is_none());
        assert_eq!(LogicalType::blob(kind).id(), blob);
        assert_eq!(LogicalType::blob(kind).as_blob(), Some(kind));
    }
    for logical_type in [LogicalType::JSON, LogicalType::GEOMETRY] {
        assert_eq!(logical_type.physical_type(), PhysicalType::Bytes);
        assert!(logical_type.text_type().is_none());
        assert!(!logical_type.is_binary_string());
    }
}

#[test]
fn enum_set_types_preserve_labels_beyond_their_original_plan() {
    for (kind, id, inner) in [
        (EnumSetKind::Enum, Id::Enum, Id::EnumInner),
        (EnumSetKind::Set, Id::Set, Id::SetInner),
    ] {
        let retained = {
            let mut table = TypeTable::default();
            let declaration = domain(kind, [b"z", b"a"], TEXT.collation);
            let handle = table.intern(&declaration).unwrap();
            table.get(handle).unwrap().clone()
        };
        let first_label = Arc::downgrade(&retained.as_enum_set().unwrap().labels()[0]);
        std::thread::spawn(move || {
            assert_eq!(retained.id(), id);
            let definition = retained.as_enum_set().unwrap();
            assert_eq!(definition.kind(), kind);
            assert_eq!(definition.collation(), TEXT.collation);
            assert_eq!(definition.labels()[0].as_ref(), b"z");
            assert_eq!(definition.labels()[1].as_ref(), b"a");
            let layout = match kind {
                EnumSetKind::Enum => PhysicalType::U16,
                EnumSetKind::Set => PhysicalType::U64,
            };
            assert_eq!(retained.physical_type(), layout);
        })
        .join()
        .unwrap();
        assert!(first_label.upgrade().is_none());

        let value = LogicalType::enum_set_inner(kind, TEXT);
        assert_eq!(value.id(), inner);
        assert_eq!(value.physical_type(), PhysicalType::LabeledU64);
        assert_eq!(value.as_enum_set_inner(), Some((kind, TEXT)));
        assert!(value.as_enum_set().is_none());
        assert!(value.text_type().is_none());
    }
}

fn domain(kind: EnumSetKind, labels: [&[u8]; 2], collation: TextCollation) -> LogicalType {
    let labels = labels.into_iter().map(Arc::from).collect();
    LogicalType::enum_set(EnumSetType::new(kind, labels, collation).unwrap())
}

#[test]
fn interning_uses_ordered_labels_kind_and_collation_across_plans() {
    let declared = |kind, labels, collation| {
        let mut table = TypeTable::default();
        let handle = table.intern(&domain(kind, labels, collation)).unwrap();
        table.get(handle).unwrap().clone()
    };
    let original = declared(EnumSetKind::Enum, [b"a", b"b"], TEXT.collation);
    let equal = declared(EnumSetKind::Enum, [b"a", b"b"], TEXT.collation);
    let mut table = TypeTable::default();
    let handle = table.intern(&original).unwrap();
    let shared = table.get(handle).unwrap();
    assert!(std::ptr::eq(
        original.as_enum_set().unwrap(),
        shared.as_enum_set().unwrap(),
    ));
    assert_eq!(original, equal);
    assert_eq!(table.intern(&equal), Some(handle));
    for different in [
        declared(EnumSetKind::Set, [b"a", b"b"], TEXT.collation),
        declared(EnumSetKind::Enum, [b"b", b"a"], TEXT.collation),
        declared(EnumSetKind::Enum, [b"a", b"c"], TEXT.collation),
        declared(EnumSetKind::Enum, [b"a", b"b"], TextCollation::Utf8mb4Bin),
    ] {
        assert_ne!(original, different);
        assert_ne!(table.intern(&different).unwrap(), handle);
    }
}
