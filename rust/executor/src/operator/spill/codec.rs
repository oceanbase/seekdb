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

//! A versioned row codec for spilled rows.
//!
//! Spilled rows are encoded as a header, a null bitmap and one tagged
//! payload per non-null column. Every runtime layout of `ScalarValue` is
//! rebuilt exactly: typed bytes (arrays, records) carry their own layout
//! tag, stored bytes keep their raw size and pglz flag, and decimals keep
//! scale and coefficient. Only layouts without a stored form (named record
//! and prior-layout descriptors) are rejected instead of being degraded.

use std::hash::{Hash, Hasher};

use physical_expr::Error;
use sql_types::{Oid, RowLayout, SqlType};
use values::{Decimal, ScalarValue, ScalarValueView};

const CODEC_VERSION: u8 = 1;

const TAG_SIGNED: u8 = 0;
const TAG_FLOAT32: u8 = 1;
const TAG_FLOAT64: u8 = 2;
const TAG_NAMED_ENUM: u8 = 3;
const TAG_DECIMAL: u8 = 4;
const TAG_TEXT: u8 = 5;
const TAG_BINARY: u8 = 6;
// Tag 7 was the native text of the former C host; it left with it.
const TAG_STORED: u8 = 8;
const TAG_ARRAY: u8 = 9;
const TAG_EMPTY_VECTOR: u8 = 10;
const TAG_RECORD_ARRAY: u8 = 11;
const TAG_RECORD: u8 = 12;

const DECIMAL_FINITE: u8 = 0;
const DECIMAL_NAN: u8 = 1;
const DECIMAL_INFINITY: u8 = 2;
const DECIMAL_NEGATIVE_INFINITY: u8 = 3;

#[derive(Clone)]
pub(crate) struct RowCodec {
    layout: RowLayout,
    schema_hash: u64,
}

impl RowCodec {
    pub fn new(layout: RowLayout) -> Self {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for column in layout.columns() {
            column.sql_type.hash(&mut hasher);
            column.nullable.hash(&mut hasher);
        }
        Self {
            layout,
            schema_hash: hasher.finish(),
        }
    }

    pub fn encode(&self, row: &[ScalarValue], out: &mut Vec<u8>) -> Result<(), Error> {
        if row.len() != self.layout.len() {
            return Err(Error::SpillSchemaMismatch);
        }
        let columns = u16::try_from(row.len()).map_err(|_| Error::SpillUnsupported)?;
        out.push(CODEC_VERSION);
        out.extend_from_slice(&self.schema_hash.to_le_bytes());
        out.extend_from_slice(&columns.to_le_bytes());
        let mut bitmap = vec![0u8; row.len().div_ceil(8)];
        for (slot, value) in row.iter().enumerate() {
            if value.is_null() {
                bitmap[slot / 8] |= 1 << (slot % 8);
            }
        }
        out.extend_from_slice(&bitmap);
        for (slot, value) in row.iter().enumerate() {
            if value.is_null() {
                continue;
            }
            let declaration = &self.layout.columns()[slot].sql_type;
            encode_value(declaration, value, out)?;
        }
        Ok(())
    }

    pub fn decode(&self, bytes: &[u8]) -> Result<Vec<ScalarValue>, Error> {
        let mut cursor = Cursor { bytes, pos: 0 };
        if cursor.u8()? != CODEC_VERSION {
            return Err(Error::SpillSchemaMismatch);
        }
        if cursor.u64()? != self.schema_hash {
            return Err(Error::SpillSchemaMismatch);
        }
        let count = cursor.u16()? as usize;
        if count != self.layout.len() {
            return Err(Error::SpillSchemaMismatch);
        }
        let bitmap = cursor.take(count.div_ceil(8))?.to_vec();
        let mut row = Vec::with_capacity(count);
        for slot in 0..count {
            if bitmap[slot / 8] & (1 << (slot % 8)) != 0 {
                row.push(ScalarValue::NULL);
                continue;
            }
            let declaration = &self
                .layout
                .column(slot)
                .ok_or(Error::SpillSchemaMismatch)?
                .sql_type;
            row.push(decode_value(declaration, &mut cursor)?);
        }
        if cursor.pos != bytes.len() {
            return Err(Error::SpillSchemaMismatch);
        }
        Ok(row)
    }
}

/// Values whose runtime layout the codec cannot rebuild from the column
/// declaration: named records and prior-layout descriptors carry a catalog
/// descriptor that has no stored form here yet.
fn unsupported_layout(value: &ScalarValue) -> bool {
    value.named_record().is_some() || value.prior_layout().is_some()
}

fn push_len(out: &mut Vec<u8>, len: usize) -> Result<(), Error> {
    let len = u32::try_from(len).map_err(|_| Error::SpillUnsupported)?;
    out.extend_from_slice(&len.to_le_bytes());
    Ok(())
}

fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Error> {
    push_len(out, bytes.len())?;
    out.extend_from_slice(bytes);
    Ok(())
}

fn push_type(out: &mut Vec<u8>, ty: &SqlType) -> Result<(), Error> {
    let json = serde_json::to_vec(ty).map_err(|_| Error::SpillUnsupported)?;
    push_bytes(out, &json)
}

fn encode_value(
    declaration: &SqlType,
    value: &ScalarValue,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    if unsupported_layout(value) {
        return Err(Error::SpillUnsupported);
    }
    // Typed bytes carry their own layout tag; rebuild that tag rather
    // than the column declaration on the way back.
    if let Some(oid) = value.array_type() {
        let bytes = value.as_bytes()?.ok_or(Error::InvalidRow)?;
        out.push(TAG_ARRAY);
        out.extend_from_slice(&oid.0.to_le_bytes());
        return push_bytes(out, bytes);
    }
    if value.is_empty_vector() {
        out.push(TAG_EMPTY_VECTOR);
        return Ok(());
    }
    if let Some(types) = value.record_array_types() {
        let bytes = value.as_bytes()?.ok_or(Error::InvalidRow)?;
        out.push(TAG_RECORD_ARRAY);
        let json = serde_json::to_vec(&types).map_err(|_| Error::SpillUnsupported)?;
        push_bytes(out, &json)?;
        return push_bytes(out, bytes);
    }
    if let Some(ty) = value.record_type() {
        let bytes = value.as_bytes()?.ok_or(Error::InvalidRow)?;
        out.push(TAG_RECORD);
        push_type(out, ty)?;
        return push_bytes(out, bytes);
    }
    // A stored value keeps its raw size and pglz flag. The bytes are the
    // decoded ones, as the engine keeps them (the flag and the compressed
    // size only record how the row stored the value), so the type
    // validation on decode sees plain bytes.
    if value.is_pglz() || value.stored_size().is_some() {
        let bytes = value.as_bytes()?.ok_or(Error::InvalidRow)?;
        let size = value.stored_size().ok_or(Error::InvalidRow)?;
        let size = u32::try_from(size).map_err(|_| Error::SpillUnsupported)?;
        out.push(TAG_STORED);
        out.extend_from_slice(&size.to_le_bytes());
        out.push(u8::from(value.is_pglz()));
        return push_bytes(out, bytes);
    }
    let view = value
        .view(declaration)
        .map_err(|_| Error::SpillUnsupported)?;
    match view {
        ScalarValueView::Null(_) => return Err(Error::InvalidRow),
        ScalarValueView::Signed { value, .. } => {
            out.push(TAG_SIGNED);
            out.extend_from_slice(&value.to_le_bytes());
        }
        ScalarValueView::Float32 { value, .. } => {
            out.push(TAG_FLOAT32);
            out.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        ScalarValueView::Float64 { value, .. } => {
            out.push(TAG_FLOAT64);
            out.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        ScalarValueView::Decimal { value, .. } => {
            // Finite values keep scale and the exact coefficient; the
            // special classes have no coefficient to carry.
            out.push(TAG_DECIMAL);
            if !value.is_finite() {
                let class = if value.is_nan() {
                    DECIMAL_NAN
                } else if value.is_negative() {
                    DECIMAL_NEGATIVE_INFINITY
                } else {
                    DECIMAL_INFINITY
                };
                out.push(class);
            } else {
                out.push(DECIMAL_FINITE);
                out.extend_from_slice(&value.scale().to_le_bytes());
                let coefficient = value.signed_bytes();
                push_bytes(out, &coefficient)?;
            }
        }
        ScalarValueView::NamedEnum { member, .. } => {
            out.push(TAG_NAMED_ENUM);
            out.extend_from_slice(&member.0.to_le_bytes());
        }
        ScalarValueView::Text { bytes, .. } => {
            out.push(TAG_TEXT);
            push_bytes(out, bytes)?;
        }
        ScalarValueView::Binary { bytes, .. } => {
            out.push(TAG_BINARY);
            push_bytes(out, bytes)?;
        }
    }
    Ok(())
}

fn take_bytes<'a>(cursor: &mut Cursor<'a>) -> Result<&'a [u8], Error> {
    let len = cursor.u32()? as usize;
    cursor.take(len)
}

fn decode_value(declaration: &SqlType, cursor: &mut Cursor<'_>) -> Result<ScalarValue, Error> {
    let tag = cursor.u8()?;
    match tag {
        TAG_SIGNED => Ok(ScalarValue::bigint(cursor.i64()?)),
        TAG_FLOAT32 => Ok(ScalarValue::float(f32::from_bits(cursor.u32()?))),
        TAG_FLOAT64 => Ok(ScalarValue::double(f64::from_bits(cursor.u64()?))),
        TAG_DECIMAL => {
            let decimal = match cursor.u8()? {
                DECIMAL_FINITE => {
                    let scale = cursor.u16()?;
                    let bytes = take_bytes(cursor)?;
                    Decimal::from_signed_bytes(bytes, scale).map_err(Error::Decimal)?
                }
                DECIMAL_NAN => Decimal::from_sql_text(b"NaN").map_err(Error::Decimal)?,
                DECIMAL_INFINITY => Decimal::from_sql_text(b"Infinity").map_err(Error::Decimal)?,
                DECIMAL_NEGATIVE_INFINITY => {
                    Decimal::from_sql_text(b"-Infinity").map_err(Error::Decimal)?
                }
                _ => return Err(Error::SpillSchemaMismatch),
            };
            ScalarValue::decimal_with_type(declaration, decimal).map_err(Error::from)
        }
        TAG_NAMED_ENUM => {
            let member = Oid(cursor.u32()?);
            ScalarValue::named_enum(declaration, member).map_err(Error::from)
        }
        TAG_TEXT | TAG_BINARY => {
            let bytes = take_bytes(cursor)?;
            ScalarValue::bytes(declaration, bytes.into()).map_err(Error::from)
        }
        TAG_STORED => {
            let size = cursor.u32()? as usize;
            let pglz = cursor.u8()? != 0;
            let bytes = take_bytes(cursor)?;
            ScalarValue::stored_bytes(declaration, bytes.into(), size, pglz).map_err(Error::from)
        }
        TAG_ARRAY => {
            let oid = Oid(cursor.u32()?);
            let bytes = take_bytes(cursor)?;
            Ok(ScalarValue::polymorphic_array(bytes.into(), oid))
        }
        TAG_EMPTY_VECTOR => Ok(ScalarValue::empty_vector()),
        TAG_RECORD_ARRAY => {
            let types: Vec<SqlType> = serde_json::from_slice(take_bytes(cursor)?)
                .map_err(|_| Error::SpillSchemaMismatch)?;
            let bytes = take_bytes(cursor)?;
            Ok(ScalarValue::record_array(bytes.into(), types))
        }
        TAG_RECORD => {
            let ty: SqlType = serde_json::from_slice(take_bytes(cursor)?)
                .map_err(|_| Error::SpillSchemaMismatch)?;
            let bytes = take_bytes(cursor)?;
            ScalarValue::bytes(declaration, bytes.into())
                .map_err(Error::from)?
                .with_record_type(&ty)
                .map_err(Error::from)
        }
        _ => Err(Error::SpillUnsupported),
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(Error::SpillSchemaMismatch)?;
        let bytes = self
            .bytes
            .get(self.pos..end)
            .ok_or(Error::SpillSchemaMismatch)?;
        self.pos = end;
        Ok(bytes)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, Error> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, Error> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, Error> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn i64(&mut self) -> Result<i64, Error> {
        Ok(self.u64()? as i64)
    }
}
