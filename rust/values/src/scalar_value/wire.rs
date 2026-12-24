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

//! Logical scalar payloads for the component boundary. Preserve NaNs, signed
//! zero and runtime layouts without exposing inline lengths or pointers.
use super::*;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Cow;

// Borrow on encode. The byte fields use MessagePack bin even when the SQL
// representation is an array or a stored value with additional metadata.
#[derive(Serialize, Deserialize)]
enum Payload<'a> {
    Null,
    Signed(i64),
    Single(u32),
    Double(u64),
    Member(Oid),
    Numeric(String),
    Text(#[serde(borrow)] Cow<'a, str>),
    Bytes(#[serde(borrow, with = "serde_bytes")] Cow<'a, [u8]>),
    Typed(
        Cow<'a, ValueLayout>,
        #[serde(borrow, with = "serde_bytes")] Cow<'a, [u8]>,
    ),
    Stored(i32, #[serde(borrow, with = "serde_bytes")] Cow<'a, [u8]>),
}

impl Serialize for ScalarValue {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match &self.0 {
            Repr::Null => Payload::Null,
            Repr::Signed(n) => Payload::Signed(*n),
            Repr::Float32(n) => Payload::Single(n.to_bits()),
            Repr::Float64(n) => Payload::Double(n.to_bits()),
            Repr::NamedEnum(oid) => Payload::Member(*oid),
            Repr::Decimal(n) => Payload::Numeric(n.to_sql_text()),
            Repr::InlineBytes { bytes, len } => {
                Payload::Bytes(Cow::Borrowed(&bytes[..*len as usize]))
            }
            Repr::SharedBytes(bytes) => match std::str::from_utf8(bytes) {
                Ok(text) => Payload::Text(text.into()),
                Err(_) => Payload::Bytes(Cow::Borrowed(bytes)),
            },
            Repr::TypedBytes(data) => {
                Payload::Typed(Cow::Borrowed(&data.0), Cow::Borrowed(&data.1))
            }
            Repr::StoredBytes(storage, bytes) => Payload::Stored(storage.0, Cow::Borrowed(bytes)),
        }
        .serialize(s)
    }
}

impl<'de> Deserialize<'de> for ScalarValue {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(match Payload::deserialize(d)? {
            Payload::Null => Repr::Null,
            Payload::Signed(n) => Repr::Signed(n),
            Payload::Single(n) => Repr::Float32(f32::from_bits(n)),
            Payload::Double(n) => Repr::Float64(f64::from_bits(n)),
            Payload::Member(oid) => Repr::NamedEnum(oid),
            Payload::Numeric(n) => Repr::Decimal(Arc::new(
                Decimal::postgres_input(&n)
                    .map_err(|_| serde::de::Error::custom("invalid numeric"))?,
            )),
            Payload::Text(text) => return Ok(Self::binary(text.as_bytes().into())),
            Payload::Bytes(bytes) => return Ok(Self::binary(bytes.into())),
            Payload::Typed(layout, bytes) => {
                Repr::TypedBytes(Arc::new((layout.into_owned(), bytes.into())))
            }
            Payload::Stored(size, bytes) => Repr::StoredBytes(ByteStorage(size), bytes.into()),
        }))
    }
}
