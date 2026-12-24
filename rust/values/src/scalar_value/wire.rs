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

#[derive(Serialize, Deserialize)]
enum Payload {
    Null,
    Signed(i64),
    Single(u32),
    Double(u64),
    Member(Oid),
    Numeric(String),
    Text(String),
    Bytes(Arc<[u8]>),
    Typed(Arc<(ValueLayout, Arc<[u8]>)>),
    Stored(i32, Arc<[u8]>),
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
            Repr::InlineBytes { bytes, len } => Payload::Bytes(bytes[..*len as usize].into()),
            Repr::SharedBytes(bytes) => match std::str::from_utf8(bytes) {
                Ok(text) => Payload::Text(text.into()),
                Err(_) => Payload::Bytes(bytes.clone()),
            },
            Repr::TypedBytes(data) => Payload::Typed(data.clone()),
            Repr::StoredBytes(storage, bytes) => Payload::Stored(storage.0, bytes.clone()),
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
            Payload::Text(text) => return Ok(Self::binary(text.into_bytes().into())),
            Payload::Bytes(bytes) => return Ok(Self::binary(bytes)),
            Payload::Typed(data) => Repr::TypedBytes(data),
            Payload::Stored(size, bytes) => Repr::StoredBytes(ByteStorage(size), bytes),
        }))
    }
}
