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
use sql_types::Oid;

#[test]
fn a_typed_null_and_an_inline_integer_retain_their_declarations() {
    let value = ScalarValue::bigint(-7);
    assert_eq!(value.to_logical_type(), Oid::INT8.sql_type());
    assert_eq!(value.as_i64(), Ok(Some(-7)));
    let null = ScalarValue::null(Oid::INT8.sql_type());
    assert_eq!(null.to_logical_type(), value.to_logical_type());
    assert_eq!(null.as_i64(), Ok(None));
    #[cfg(target_pointer_width = "64")]
    {
        // A typed NULL retains the full declaration without a separate allocation.
        assert!(size_of::<ScalarValue>() <= 24);
        assert!(size_of::<Option<ScalarValue>>() <= 24);
        assert!(size_of::<ScalarValueView<'_>>() <= 32);
    }
}

#[test]
fn checked_construction_rejects_out_of_range_values_and_unregistered_widths() {
    for id in [
        IntegerWidth::I8,
        IntegerWidth::I24,
        IntegerWidth::U8,
        IntegerWidth::U16,
        IntegerWidth::U24,
        IntegerWidth::U32,
        IntegerWidth::U64,
    ] {
        assert_eq!(ScalarValue::signed_integer(id, 1), Err(Error::TypeMismatch));
    }
    assert!(ScalarValue::signed_integer(IntegerWidth::I16, 32768).is_err());
    assert!(ScalarValue::signed_integer(IntegerWidth::I32, i64::MIN).is_err());
    assert_eq!(ScalarValue::bigint(-1).view().integer_bits(), Ok(u64::MAX));
    assert_ne!(ScalarValue::integer(7), ScalarValue::bigint(7));
}

#[test]
fn byte_boundary_roundtrips_keep_limits_and_collation() {
    use charset::TextCollation;
    let text = TextCollation::C;
    for (t, limit) in [
        (SqlType::varchar(20, text), 8),
        (SqlType::varbinary(32), 10),
        (SqlType::blob(LobSize::Normal), 12),
    ] {
        for len in [limit - 1, limit, limit + 1] {
            let bytes = vec![b'x'; len];
            let v = ScalarValue::from_bytes(&t, &bytes).unwrap();
            assert_eq!(v.to_logical_type(), t);
            assert_eq!(v.as_bytes(), Ok(Some(bytes.as_slice())));
            assert_eq!(v.retained_payload_bytes() == 0, len <= limit);
            assert_eq!(v.view().into_owned(), v);
        }
    }
}

#[test]
fn failed_row_assignments_preserve_the_original_value_and_declared_limit() {
    use crate::Row;
    use sql_types::{ColumnDesc, RowLayout};
    let text = SqlType::varchar(20, charset::TextCollation::DEFAULT);
    let layout = RowLayout::new(vec![ColumnDesc::new(text.clone(), true)]);
    let wider = SqlType::varchar(80, charset::TextCollation::DEFAULT);
    let short = ScalarValue::from_bytes(&wider, b"ok").unwrap();
    assert!(!short.view().matches_declaration(&text));
    assert!(!short.view().matches_declaration(&SqlType::varbinary(80)));
    let mut row = Row::nulls(&layout);
    row.set_with_layout(&layout, 0, short).unwrap();
    let original = row.clone();
    let long = ScalarValue::from_bytes(&wider, &[b'x'; 21]).unwrap();
    assert_eq!(
        row.set_with_layout(&layout, 0, long.clone()),
        Err(Error::TypeMismatch)
    );
    assert_eq!(row.set(0, long), Err(Error::TypeMismatch));
    assert_eq!(
        row.set_with_layout(&layout, 1, ScalarValue::NULL),
        Err(Error::MissingInput)
    );
    assert_eq!(row, original);
    assert_eq!(row.values()[0].to_logical_type(), text);
    row.set_with_layout(&layout, 0, ScalarValue::NULL).unwrap();
    assert_eq!(row.values()[0].to_logical_type(), text);
}

#[test]
fn long_values_retain_their_sql_attributes_and_share_only_the_bytes() {
    use charset::TextCollation;
    use std::sync::Arc;

    let payload: Arc<[u8]> = Arc::from("A中🙂 repeated   ".as_bytes());
    let len = payload.len() as u32;
    for declaration in [
        SqlType::char(30, TextCollation::C),
        SqlType::varchar(40, TextCollation::C),
        SqlType::text(LobSize::Long, TextCollation::C),
        SqlType::varbinary(len),
        SqlType::varbinary(u32::MAX),
        SqlType::blob(LobSize::Medium),
    ] {
        let value = ScalarValue::bytes(&declaration, payload.clone()).unwrap();
        assert_eq!(value.view().to_logical_type(), declaration);
        assert_eq!(value.view().into_owned(), value);
        let rebound = value.clone().with_type(&declaration).unwrap();
        assert!(Arc::ptr_eq(&rebound.into_bytes().unwrap(), &payload));
        assert!(Arc::ptr_eq(&value.into_bytes().unwrap(), &payload));
    }
    assert_eq!(Arc::strong_count(&payload), 1);
}

#[test]
fn named_enums_compare_by_rank_and_hash_by_member_identity() {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let declaration = |oid| {
        SqlType::named_enum(
            oid,
            [
                (Oid(13072), "queued".into()),
                (Oid(13075), "running".into()),
                (Oid(13074), "done".into()),
            ],
        )
        .unwrap()
    };
    let state = declaration(Oid(13070));
    let other = declaration(Oid(14070));
    let running = ScalarValue::named_enum(&state, Oid(13075)).unwrap();
    let done = ScalarValue::named_enum(&state, Oid(13074)).unwrap();
    let foreign = ScalarValue::named_enum(&other, Oid(13075)).unwrap();
    assert!(ScalarValue::named_enum(&state, Oid(13073)).is_err());
    assert_eq!(
        running.view().compare(done.view()),
        Ok(std::cmp::Ordering::Less)
    );
    assert_eq!(
        running.view().compare(foreign.view()),
        Err(Error::TypeMismatch)
    );
    assert_eq!(running.clone().with_type(&other), Err(Error::TypeMismatch));
    let mut wanted = DefaultHasher::new();
    (state.oid(), Oid(13075)).hash(&mut wanted);
    let mut hash = DefaultHasher::new();
    running.view().hash_named_enum(&mut hash).unwrap();
    assert_eq!(hash.finish(), wanted.finish());
    assert_eq!(running.view().named_enum_label(), Ok("running"));
    assert_eq!(running.view().into_owned(), running);
}

#[test]
fn catalog_identity_survives_owned_and_borrowed_scalar_reads() {
    for (builtin, n) in [
        (Oid::BOOL, 1),
        (Oid::OID, i64::from(u32::MAX)),
        (Oid::REGTYPE, 23),
        (Oid::REGPROC, 100),
        (Oid::INT4, -1),
    ] {
        let t = builtin.sql_type();
        let view = ScalarValueView::signed_with_type(&t, n).unwrap();
        let owned = ScalarValue::bigint(n).with_type(&t).unwrap();
        assert_eq!(view.into_owned(), owned);
        assert_eq!(owned.to_logical_type(), t);
        let null = ScalarValue::NULL.with_type(&t).unwrap();
        assert_eq!(null.to_logical_type(), t);
        assert!(null.is_null());
    }
    for (oid, n) in [(Oid::BOOL, 2), (Oid::OID, -1), (Oid::REGPROC, i64::MAX)] {
        assert_eq!(
            ScalarValueView::signed_with_type(&oid.sql_type(), n),
            Err(Error::TypeMismatch)
        );
    }
    for declaration in [
        Oid::TEXT.sql_type(),
        Oid::NAME.sql_type(),
        Oid::VARCHAR.sql_type(),
        Oid::BPCHAR.declared(20).unwrap(),
        Oid::VARCHAR.declared(20).unwrap(),
        Oid::BYTEA.sql_type(),
    ] {
        for bytes in [b"A".as_slice(), "A中🙂 repeated".as_bytes()] {
            let value = ScalarValue::from_bytes(&declaration, bytes).unwrap();
            assert_eq!(value.view().to_logical_type(), declaration);
            assert_eq!(value.view().into_owned(), value);
            let null = ScalarValue::NULL.with_type(&declaration).unwrap();
            assert_eq!(null.to_logical_type(), declaration);
            assert_eq!(null.as_bytes(), Ok(None));
        }
    }
}

#[test]
fn changing_a_text_collation_keeps_the_lob_byte_limit() {
    for tier in [
        LobSize::Tiny,
        LobSize::Normal,
        LobSize::Medium,
        LobSize::Long,
    ] {
        let c = SqlType::text(tier, charset::TextCollation::C);
        let default = c.with_collation_oid(Oid::DEFAULT_COLLATION).unwrap();
        for bytes in [b"x".as_slice(), b"longer than inline"] {
            let original = ScalarValue::from_bytes(&c, bytes).unwrap();
            let retagged = original.clone().with_type(&default).unwrap();
            assert_eq!(retagged.to_logical_type(), default);
            assert_eq!(retagged.view().into_owned().to_logical_type(), default);
            assert_eq!(retagged.as_bytes(), original.as_bytes());
            assert_eq!(retagged.to_logical_type().max_bytes(), c.max_bytes());
        }
        if tier == LobSize::Tiny {
            assert_eq!(
                ScalarValue::from_bytes(&default, &[b'x'; 256]),
                Err(Error::TypeMismatch)
            );
        }
    }
}
