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
use sql_types::LobSize;

#[test]
fn a_null_and_an_inline_integer_borrow_their_declarations() {
    let declaration = Oid::INT8.sql_type();
    let value = ScalarValue::bigint(-7);
    assert_eq!(
        value.view(&declaration).unwrap().to_sql_type(),
        declaration
    );
    assert_eq!(value.as_i64(), Ok(Some(-7)));
    let null = ScalarValue::NULL;
    assert_eq!(
        null.view(&declaration),
        Ok(ScalarValueView::Null(&declaration))
    );
    assert_eq!(null.as_i64(), Ok(None));
    #[cfg(target_pointer_width = "64")]
    {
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
    assert_eq!(
        ScalarValue::bigint(-1)
            .view(&Oid::INT8.sql_type())
            .unwrap()
            .integer_bits(),
        Ok(u64::MAX)
    );
    assert_eq!(ScalarValue::integer(7), ScalarValue::bigint(7));
}

#[test]
fn byte_boundary_roundtrips_keep_limits_and_collation() {
    use charset::TextCollation;
    let text = TextCollation::C;
    for t in [
        SqlType::varchar(20, text),
        SqlType::varbinary(32),
        SqlType::blob(LobSize::Normal),
    ] {
        let limit = INLINE_BYTE_CAPACITY;
        for len in [limit - 1, limit, limit + 1] {
            let bytes = vec![b'x'; len];
            let v = ScalarValue::from_bytes(&t, &bytes).unwrap();
            let view = v.view(&t).unwrap();
            assert_eq!(view.to_sql_type(), t);
            assert_eq!(v.as_bytes(), Ok(Some(bytes.as_slice())));
            assert_eq!(v.retained_payload_bytes() == 0, len <= limit);
            assert_eq!(view.into_owned(), v);
        }
    }
}

#[test]
fn failed_row_assignments_preserve_the_original_value_and_declared_limit() {
    use crate::{Row, RowAccess};
    use sql_types::{ColumnDesc, RowLayout};
    let text = SqlType::varchar(20, charset::TextCollation::DEFAULT);
    let layout = RowLayout::new(vec![ColumnDesc::new(text.clone(), true)]);
    let wider = SqlType::varchar(80, charset::TextCollation::DEFAULT);
    let short = ScalarValue::from_bytes(&wider, b"ok").unwrap();
    let mut row = Row::nulls(&layout);
    row.set_with_layout(&layout, 0, short).unwrap();
    let original = row.clone();
    let long = ScalarValue::from_bytes(&wider, &[b'x'; 21]).unwrap();
    assert_eq!(
        row.set_with_layout(&layout, 0, long),
        Err(Error::TypeMismatch)
    );
    assert_eq!(
        row.set_with_layout(&layout, 1, ScalarValue::NULL),
        Err(Error::MissingInput)
    );
    assert_eq!(row, original);
    assert_eq!(
        row.value(0, &text).unwrap().as_bytes(),
        Ok(Some(b"ok".as_slice()))
    );
    row.set_with_layout(&layout, 0, ScalarValue::NULL).unwrap();
    assert_eq!(row.value(0, &text), Ok(ScalarValueView::Null(&text)));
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
        let view = value.view(&declaration).unwrap();
        assert_eq!(view.to_sql_type(), declaration);
        assert_eq!(view.into_owned(), value);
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
        running
            .view(&state)
            .unwrap()
            .compare(done.view(&state).unwrap()),
        Ok(std::cmp::Ordering::Less)
    );
    assert_eq!(
        running
            .view(&state)
            .unwrap()
            .compare(foreign.view(&other).unwrap()),
        Err(Error::TypeMismatch)
    );
    assert_eq!(
        running.validate_type(&Oid::INT4.sql_type()),
        Err(Error::TypeMismatch)
    );
    let mut wanted = DefaultHasher::new();
    (state.oid(), Oid(13075)).hash(&mut wanted);
    let mut hash = DefaultHasher::new();
    let view = running.view(&state).unwrap();
    view.hash_named_enum(&mut hash).unwrap();
    assert_eq!(hash.finish(), wanted.finish());
    assert_eq!(view.named_enum_label(), Ok("running"));
    assert_eq!(view.into_owned(), running);
}

#[test]
fn catalog_identity_survives_owned_and_borrowed_scalar_reads() {
    for (builtin, n) in [
        (Oid::BOOL, 1),
        (Oid::OID, i64::from(u32::MAX)),
        (Oid::REGTYPE, 23),
        (Oid::REGPROC, 100),
        (Oid::REGPROCEDURE, 2202),
        (Oid::REGOPERATOR, 2204),
        (Oid::INT4, -1),
    ] {
        let t = builtin.sql_type();
        let view = ScalarValueView::signed_with_type(&t, n).unwrap();
        let owned = ScalarValue::bigint(n).with_type(&t).unwrap();
        assert_eq!(view.into_owned(), owned);
        assert_eq!(owned.view(&t), Ok(view));
        assert_eq!(ScalarValue::NULL.view(&t), Ok(ScalarValueView::Null(&t)));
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
            let view = value.view(&declaration).unwrap();
            assert_eq!(view.to_sql_type(), declaration);
            assert_eq!(view.into_owned(), value);
            let null = ScalarValue::NULL.view(&declaration).unwrap();
            assert_eq!(null, ScalarValueView::Null(&declaration));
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
            original.validate_type(&default).unwrap();
            let view = original.view(&default).unwrap();
            assert_eq!(view.to_sql_type(), default);
            assert_eq!(view.into_owned(), original);
            assert_eq!(view.as_bytes(), original.as_bytes());
            assert_eq!(view.to_sql_type().max_bytes(), c.max_bytes());
        }
        if tier == LobSize::Tiny {
            assert_eq!(
                ScalarValue::from_bytes(&default, &[b'x'; 256]),
                Err(Error::TypeMismatch)
            );
        }
    }
}

#[test]
fn retained_record_charges_the_descriptor_even_for_null_fields() {
    let fields: Vec<_> = (1..=100)
        .map(|index| (format!("field_{index}"), Oid::INT4.sql_type()))
        .collect();
    let names: usize = fields.iter().map(|(name, _)| name.capacity()).sum();
    let entries = fields.capacity() * size_of::<(String, SqlType)>();
    let layout = SqlType::anonymous_record(fields).unwrap();
    let bytes = format!("({})", ",".repeat(99));
    let value = ScalarValue::binary(bytes.as_bytes().into()).with_record_type(&layout).unwrap();
    assert!(value.retained_payload_bytes() >= entries + names + bytes.len());
    let nested = SqlType::anonymous_record(vec![
        ("a".to_owned(), layout.clone()),
        ("b".to_owned(), layout.clone()),
    ]).unwrap();
    assert!(nested.record_heap_bytes() > layout.record_heap_bytes());
    assert!(nested.record_heap_bytes() < 2 * layout.record_heap_bytes());
}
