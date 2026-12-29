use super::{short, Output, Scalar};
use bytes::{BufMut, BytesMut};
use pgwire::{api::results::FieldFormat, error::PgWireResult};
use postgres_types::Type;
use sql_types::postgres::{Int4Range, Oid};
use values::ScalarValue;

const EMPTY: u8 = 1;
const LOWER_INCLUSIVE: u8 = 2;
const UPPER_INCLUSIVE: u8 = 4;
const LOWER_INFINITE: u8 = 8;
const UPPER_INFINITE: u8 = 16;

fn subtype() -> Scalar {
    Scalar::new(Oid::INT4.sql_type(), Type::INT4)
}

pub(super) fn receive(mut bytes: &[u8]) -> PgWireResult<ScalarValue> {
    let flags = *bytes.split_off_first().ok_or_else(short)?;
    let mut bound = |infinite| -> PgWireResult<Option<i32>> {
        if flags & (EMPTY | infinite) != 0 {
            return Ok(None);
        }
        let len = u32::from_be_bytes(super::take(&mut bytes)?) as usize;
        let raw = bytes.split_off(..len).ok_or_else(short)?;
        subtype()
            .in_binary(raw)?
            .as_i64()
            .map(|value| value.map(|n| n as i32))
            .map_err(|_| super::invalid())
    };
    let lo = bound(LOWER_INFINITE)?;
    let hi = bound(UPPER_INFINITE)?;
    if !bytes.is_empty() {
        return Err(short());
    }
    let range = if flags & EMPTY != 0 {
        Int4Range::EMPTY
    } else {
        Int4Range::from_bounds(
            lo,
            hi,
            flags & LOWER_INCLUSIVE != 0,
            flags & UPPER_INCLUSIVE != 0,
        )
        .map_err(|e| super::query_error(sql::int4_range_error(e)))?
    };
    Ok(ScalarValue::binary(range.to_string().into_bytes().into()))
}

pub(super) fn send(text: &str, cx: &Output<'_>, out: &mut BytesMut) -> error::Result<()> {
    let range = Int4Range::parse(text).ok_or_else(sql_error::invalid_row)?;
    let Some((lo, hi)) = range.bounds() else {
        out.put_u8(EMPTY);
        return Ok(());
    };
    let mut flags = if lo.is_some() {
        LOWER_INCLUSIVE
    } else {
        LOWER_INFINITE
    };
    if hi.is_none() {
        flags |= UPPER_INFINITE;
    }
    out.put_u8(flags);
    for n in [lo, hi].into_iter().flatten() {
        super::super::types::sized(out, |out| {
            subtype().write(&ScalarValue::integer(n), FieldFormat::Binary, cx, out)
        })?;
    }
    Ok(())
}
