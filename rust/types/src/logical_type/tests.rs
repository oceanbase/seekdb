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

const TEXT: TextCollation = TextCollation::C;

#[test]
fn declarations_are_compact_and_thread_safe() {
    fn assert_thread_safe<T: Send + Sync>() {}
    assert_thread_safe::<LogicalType>();
    assert_eq!(size_of::<Oid>(), 4);
    assert_eq!(size_of::<IntegerWidth>(), 1);
    assert_eq!(size_of::<PhysicalType>(), 1);
    assert_eq!(size_of::<LogicalType>(), 8);
    assert_eq!(size_of::<Option<LogicalType>>(), 8);
    assert!(size_of::<crate::ColumnDesc>() <= 16);
}

#[test]
fn payload_width_excludes_null_bits_and_logical_parameters() {
    assert_eq!(LogicalType::NULL.physical_type(), Some(PhysicalType::Null));
    assert_eq!(
        LogicalType::F32.physical_type().unwrap().fixed_width(),
        Some(4)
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
    for (width, oid) in [
        (IntegerWidth::I16, Oid::INT2),
        (IntegerWidth::I32, Oid::INT4),
        (IntegerWidth::I64, Oid::INT8),
    ] {
        let logical = LogicalType::integer(width).unwrap();
        assert_eq!(logical.oid(), oid);
        assert_eq!(logical.integer_width(), Some(width));
        assert_eq!(logical.physical_type(), Some(PhysicalType::I64));
        assert_eq!(logical.integer_bounds(), Some(width.bounds()));
    }
    for width in [
        IntegerWidth::I8,
        IntegerWidth::I24,
        IntegerWidth::U8,
        IntegerWidth::U16,
        IntegerWidth::U24,
        IntegerWidth::U32,
        IntegerWidth::U64,
    ] {
        assert!(LogicalType::integer(width).is_none());
        assert!(crate::cast::CastDeclaration::Integer(width)
            .bind()
            .is_none());
    }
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
            (LogicalType::char(max_chars, TEXT), true),
            (LogicalType::varchar(max_chars, TEXT), false),
        ] {
            assert_eq!(t.is_char(), id);
            assert_eq!(t.is_varchar(), !id);
            assert_eq!(t.max_chars(), Some(max_chars));
            assert_eq!(t.collation(), Some(TEXT));
        }
    }
}

#[test]
fn precision_and_scale_select_registered_types() {
    let decimal = LogicalType::declare_decimal(38, 10).unwrap();
    let logical_type = decimal;
    assert!(logical_type.is_decimal());
    assert_eq!(logical_type.decimal_parts(), Some((38, 10)));
    assert_ne!(logical_type, LogicalType::declare_decimal(38, 9).unwrap());
    assert_eq!(
        LogicalType::declare_floating(LogicalType::F32, 24, None),
        Ok(LogicalType::F32)
    );
    assert_eq!(
        LogicalType::declare_floating(LogicalType::F32, 25, None),
        Ok(LogicalType::F64)
    );
    assert!(LogicalType::declare_floating(LogicalType::F32, 54, None).is_err());
    assert!(LogicalType::declare_floating(LogicalType::F64, 9, Some(2)).is_err());
}

#[test]
fn byte_layout_keeps_distinct_sql_kinds_and_limits() {
    let binary = LogicalType::varbinary(u32::MAX);
    assert_eq!(binary.max_bytes(), Some(u32::MAX));
    assert_eq!(binary.collation(), None);
    assert_eq!(binary.oid(), Oid::BYTEA);
    assert!(binary.is_binary_string());
    for (text, blob) in [
        (LobSize::Tiny, LobSize::Tiny),
        (LobSize::Normal, LobSize::Normal),
        (LobSize::Medium, LobSize::Medium),
        (LobSize::Long, LobSize::Long),
    ] {
        let t = LogicalType::text(text, TEXT);
        let b = LogicalType::blob(blob);
        assert_eq!(t.lob_size(), Some(text));
        assert_eq!(b.lob_size(), Some(blob));
        assert_eq!(t.max_bytes(), b.max_bytes());
        assert_eq!(t.collation(), Some(TEXT));
        assert_eq!(b.collation(), None);
        assert!(t.is_text_lob() && !t.is_blob());
        assert!(b.is_blob() && !b.is_text_lob());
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
fn independently_built_declarations_are_interchangeable_hash_keys() {
    use std::collections::HashMap;
    use LogicalType as T;
    use PhysicalType as P;

    fn declarations() -> [(LogicalType, P); 21] {
        [
            (T::NULL, P::Null),
            (T::BOOL, P::I64),
            (T::I16, P::I64),
            (T::I32, P::I64),
            (T::I64, P::I64),
            (T::decimal(12, 2).unwrap(), P::I64),
            (T::F32, P::F32),
            (T::F64, P::F64),
            (T::TEXT, P::Bytes),
            (T::BYTEA, P::Bytes),
            (T::char(20, TEXT), P::Bytes),
            (T::varchar(20, TEXT), P::Bytes),
            (T::varbinary(20), P::Bytes),
            (T::text(LobSize::Tiny, TEXT), P::Bytes),
            (T::text(LobSize::Normal, TEXT), P::Bytes),
            (T::text(LobSize::Medium, TEXT), P::Bytes),
            (T::text(LobSize::Long, TEXT), P::Bytes),
            (T::blob(LobSize::Tiny), P::Bytes),
            (T::blob(LobSize::Normal), P::Bytes),
            (T::blob(LobSize::Medium), P::Bytes),
            (T::blob(LobSize::Long), P::Bytes),
        ]
    }

    let by_declaration: HashMap<_, _> = declarations().into_iter().collect();
    assert_eq!(by_declaration.len(), declarations().len());
    for (declaration, physical) in declarations() {
        assert_eq!(declaration.physical_type(), Some(physical));
        assert_eq!(by_declaration.get(&declaration), Some(&physical));
        assert_eq!(
            declaration.text_collation(),
            declaration.is_text().then_some(TEXT)
        );
        assert_eq!(
            declaration.is_integer(),
            declaration.integer_bits().is_some()
        );
        assert_eq!(
            declaration.is_lob(),
            declaration.is_blob() || declaration.is_text_lob()
        );
    }
    for other in [
        T::varchar(21, TEXT),
        T::varbinary(21),
        T::decimal(12, 3).unwrap(),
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
}

#[test]
fn builtin_identity_does_not_depend_on_the_execution_carrier() {
    for &builtin in Oid::BUILTINS {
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
    let oid = Oid::OID.logical_type();
    let regtype = Oid::REGTYPE.logical_type();
    assert_ne!(oid, regtype);
    assert_eq!(oid.integer_width(), regtype.integer_width());
    assert_eq!(oid.physical_type(), regtype.physical_type());
    assert_eq!(LogicalType::I64.oid(), Oid(20));
    assert_eq!(LogicalType::BOOL.oid(), Oid(16));
    assert_eq!(LogicalType::NULL.oid(), Oid::INVALID);
    assert!(LogicalType::NULL.builtin().is_none());
    assert!(Oid(u32::MAX).declared(0).is_none());
    assert!(LogicalType::from_catalog(Oid(u32::MAX), -1, Oid::INVALID).is_none());
    assert!(LogicalType::from_catalog(Oid::INVALID, -1, Oid::INVALID).is_none());
    assert!(LogicalType::from_catalog(Oid(23), 4, Oid::INVALID).is_none());
    assert!(LogicalType::from_catalog(Oid(23), -1, Oid(100)).is_none());
}

#[test]
fn numeric_modifiers_are_lossless_across_the_catalog_domain() {
    for precision in 1..=1000 {
        for scale in -1000..=1000 {
            let spec = NumericSpec { precision, scale };
            let modifier = spec.typmod().unwrap();
            assert_eq!(NumericSpec::from_typmod(modifier), Some(spec));
            let packed = LogicalType::from_catalog(Oid(1700), modifier, Oid::INVALID).unwrap();
            assert_eq!(packed.numeric_spec(), Some(spec));
            assert_eq!(packed.typmod(), modifier);
            assert_eq!(packed, LogicalType::numeric(precision, scale).unwrap());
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
    let dynamic = Oid::NUMERIC.logical_type();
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
    let label = Oid::VARCHAR.declared(20).unwrap();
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
        assert!(Oid::VARCHAR.declared(width).is_none());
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
fn enum_cache_charge_includes_the_definition_and_label_bytes() {
    let make =
        |label: &str| LogicalType::named_enum(Oid(13070), [(Oid(13072), label.into())]).unwrap();
    let short = make("a");
    let bytes = short.named_enum_heap_bytes().unwrap();
    assert!(bytes > short.enum_members().unwrap().heap_bytes());
    assert_eq!(short.clone().named_enum_heap_bytes(), Some(bytes));
    assert_eq!(make("中文").named_enum_heap_bytes(), Some(bytes + 5));
    assert_eq!(LogicalType::I64.named_enum_heap_bytes(), None);
    assert_eq!(LogicalType::row([short]).named_enum_heap_bytes(), None);
}

#[test]
fn anonymous_records_require_shape_even_when_oids_are_equal() {
    assert!(LogicalType::from_catalog(Oid::RECORD, -1, Oid::INVALID).is_none());
    let first = LogicalType::row([LogicalType::row([LogicalType::I32])]);
    let other = LogicalType::row([LogicalType::row([LogicalType::F32])]);
    assert_ne!(first, other);
    assert_eq!(first.oid(), other.oid());
    assert_eq!(first.physical_type(), None);
    assert!(first.has_value_layout());
    assert_eq!(
        first.bind_field("f1").unwrap().1.bind_field("f1"),
        Ok((0, &LogicalType::I32))
    );
    assert_eq!(first.bind_field("no"), Err(FieldError::Missing));
    assert_eq!(LogicalType::row([]).fields(), Some([].as_slice()));
    assert!(LogicalType::row([]).has_value_layout());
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
    assert!(!opaque.has_value_layout());
    let nested = LogicalType::row([LogicalType::I64, LogicalType::row([opaque])]);
    assert_eq!(nested.physical_type(), None);
    assert!(!nested.has_value_layout());
    for oid in [Oid::RECORD, Oid::INVALID, Oid(20)] {
        assert!(LogicalType::opaque(oid, -1, Oid::INVALID).is_none());
        assert!(LogicalType::named_enum(oid, []).is_none());
    }
}

#[test]
fn a_catalog_collation_does_not_erase_column_length_limits() {
    for tier in [
        LobSize::Tiny,
        LobSize::Normal,
        LobSize::Medium,
        LobSize::Long,
    ] {
        let column = LogicalType::text(tier, TEXT);
        let declared = column.with_collation_oid(Oid::DEFAULT_COLLATION).unwrap();
        assert_eq!(declared.lob_size(), Some(tier));
        assert_eq!(declared.builtin(), Some(Oid::TEXT));
        assert_eq!(declared.max_bytes(), column.max_bytes());
        assert_eq!(declared.collation_oid(), Oid(100));
        assert_eq!(declared.with_collation_oid(Oid::C_COLLATION), Some(column));
    }
}

#[test]
fn catalog_and_direct_builtins_normalize_to_the_same_declaration() {
    use std::collections::HashSet;
    for &builtin in Oid::BUILTINS {
        let original = builtin.logical_type();
        let mut variants = HashSet::from([original.clone()]);
        let restored = LogicalType::from_catalog(builtin, -1, builtin.default_collation()).unwrap();
        assert!(!variants.insert(restored));
        if builtin.default_collation() != Oid::INVALID {
            for collation in [Oid::INVALID, Oid::DEFAULT_COLLATION, Oid::C_COLLATION] {
                let other = original.with_collation_oid(collation).unwrap();
                assert_eq!(other.collation_oid(), collation);
                assert_eq!(
                    other.with_collation_oid(builtin.default_collation()),
                    Some(original.clone())
                );
                variants.insert(other);
            }
            assert_eq!(variants.len(), 3);
        }
    }
}

#[test]
fn shared_definitions_survive_moves_and_independent_reconstruction() {
    use std::collections::HashSet;
    let make = || {
        LogicalType::row([
            LogicalType::named_enum(Oid(u32::MAX), [(Oid(20001), "ok".into())]).unwrap(),
            LogicalType::opaque(Oid(22000), i32::MIN, Oid(u32::MAX)).unwrap(),
            LogicalType::varchar(20, TEXT),
        ])
    };
    let row = make();
    let copied = row.clone();
    assert!(std::ptr::eq(
        row.fields().unwrap(),
        copied.fields().unwrap()
    ));
    drop(row);
    let copy = std::thread::spawn(move || {
        let fields = copied.fields().unwrap();
        assert_eq!(
            fields[0]
                .logical_type
                .enum_members()
                .unwrap()
                .label(Oid(20001)),
            Some("ok")
        );
        assert_eq!(fields[1].logical_type.typmod(), i32::MIN);
        assert_eq!(fields[1].logical_type.collation_oid(), Oid(u32::MAX));
        assert_eq!(fields[2].logical_type.max_chars(), Some(20));
        copied
    })
    .join()
    .unwrap();
    assert!(HashSet::from([copy]).contains(&make()));
}

#[test]
fn shared_record_owns_its_nested_enum_across_threads() {
    let domain = LogicalType::named_enum(Oid(13070), [(Oid(13072), "ready".into())]).unwrap();
    let row = LogicalType::row([LogicalType::row([domain])]);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let retained = row.clone();
            scope.spawn(move || {
                for _ in 0..1000 {
                    let copy = retained.clone();
                    let (_, nested) = copy.bind_field("f1").unwrap();
                    assert_eq!(
                        nested
                            .bind_field("f1")
                            .unwrap()
                            .1
                            .enum_members()
                            .unwrap()
                            .label(Oid(13072)),
                        Some("ready")
                    );
                }
            });
        }
        drop(row);
    });
}
