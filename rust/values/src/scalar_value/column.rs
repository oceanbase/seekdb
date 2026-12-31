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

//! Serialize the owned value metadata needed by a byte-backed Arrow column.

use super::{Repr, ScalarValue, ValueLayout};
use crate::{
    record::{Descriptor, LayoutChange},
    Decimal, Error,
};
use sql_types::{Oid, SqlType};
use std::sync::Arc;

/// A fallible, unpublished byte range. Record descriptors are written
/// directly into it, then the length is filled into the reserved header.
pub trait ColumnBytes {
    type Failure: From<Error>;
    fn append_bytes(&mut self, bytes: &[u8]) -> Result<(), Self::Failure>;
    fn written(&mut self) -> &mut [u8];
}

impl ScalarValue {
    /// A raw byte payload alone cannot reconstruct these per-value layouts.
    pub fn has_column_descriptor(&self) -> bool {
        matches!(&self.0, Repr::TypedBytes(_))
    }

    /// A signed storage width matches the scalar representation. Zero is a
    /// freshly formed byte string. It does not affect equality or ordering.
    pub fn column_storage_width(&self) -> i32 {
        match &self.0 {
            Repr::StoredBytes(storage, _) => storage.0,
            _ => 0,
        }
    }

    pub fn from_column_bytes(
        declaration: &SqlType,
        bytes: &[u8],
        storage: i32,
    ) -> Result<Self, Error> {
        if storage == 0 {
            return Self::from_bytes(declaration.base_type(), bytes);
        }
        if storage == i32::MIN {
            return Err(Error::InvalidRow);
        }
        Self::stored_bytes(
            declaration.base_type(),
            bytes.into(),
            storage.unsigned_abs() as usize,
            storage < 0,
        )
    }

    pub fn encode_column_record<B: ColumnBytes>(&self, output: &mut B) -> Result<(), B::Failure> {
        let value = self.as_bytes()?.ok_or(Error::TypeMismatch)?;
        let start = output.written().len();
        output.append_bytes(&[1, 0, 0, 0, 0, 0])?;
        let kind = match &self.0 {
            Repr::TypedBytes(typed) => match &typed.0 {
                ValueLayout::Record(declaration) => {
                    serialize(output, declaration)?;
                    1
                }
                ValueLayout::NamedRecord(layout) => {
                    serialize(output, &(layout.oid, &*layout.slots))?;
                    2
                }
                ValueLayout::PriorLayout(change) => {
                    serialize(
                        output,
                        &(
                            change.record,
                            change.attribute,
                            change.prior,
                            change.current,
                        ),
                    )?;
                    3
                }
                ValueLayout::Array(oid) => {
                    output.append_bytes(&oid.0.to_le_bytes())?;
                    4
                }
                ValueLayout::ForwardedRecord(record) => {
                    let nested = record
                        .nested
                        .iter()
                        .map(|field| {
                            (
                                &field.path,
                                field.descriptor.oid,
                                &*field.descriptor.slots,
                                field.version_mismatch,
                            )
                        })
                        .collect::<Vec<_>>();
                    serialize(output, &(&record.ty, nested))?;
                    7
                }
                ValueLayout::EmptyVector => 5,
                ValueLayout::RecordArray(declarations) => {
                    serialize(output, declarations)?;
                    6
                }
            },
            _ => 0,
        };
        let header = output.written().get_mut(start..).ok_or(Error::InvalidRow)?;
        let length = header.len().checked_sub(6).ok_or(Error::InvalidRow)?;
        let size = u32::try_from(length).map_err(|_| Error::InvalidRow)?;
        header[1] = kind;
        header[2..6].copy_from_slice(&size.to_le_bytes());
        output.append_bytes(value)
    }

    /// Borrow the record bytes without allocating a copy. Imported columns
    /// undergo the same envelope and descriptor checks as a full decode.
    pub fn column_record_payload<'a>(
        declaration: &SqlType,
        input: &'a [u8],
    ) -> Result<&'a [u8], Error> {
        Ok(Self::record_parts(declaration, input)?.1)
    }

    fn record_parts<'a>(
        declaration: &SqlType,
        input: &'a [u8],
    ) -> Result<(Option<ValueLayout>, &'a [u8]), Error> {
        let ([1, kind, a, b, c, d], rest) =
            input.split_first_chunk::<6>().ok_or(Error::InvalidRow)?
        else {
            return Err(Error::InvalidRow);
        };
        let length = u32::from_le_bytes([*a, *b, *c, *d]) as usize;
        let (descriptor, value) = rest.split_at_checked(length).ok_or(Error::InvalidRow)?;
        Self::validate_bytes(declaration.base_type(), value)?;
        let layout = match *kind {
            0 if descriptor.is_empty() => return Ok((None, value)),
            1 => ValueLayout::Record(deserialize(descriptor)?),
            2 => {
                let (oid, fields): (Oid, Vec<Option<(String, SqlType)>>) = deserialize(descriptor)?;
                ValueLayout::NamedRecord(Descriptor {
                    oid,
                    slots: fields.into(),
                })
            }
            3 => {
                let (record, attribute, prior, current) = deserialize(descriptor)?;
                ValueLayout::PriorLayout(LayoutChange {
                    record,
                    attribute,
                    prior,
                    current,
                })
            }
            4 => ValueLayout::Array(Oid(u32::from_le_bytes(
                descriptor.try_into().map_err(|_| Error::InvalidRow)?,
            ))),
            5 if descriptor.is_empty() && value == b"{}" => ValueLayout::EmptyVector,
            6 => ValueLayout::RecordArray(deserialize(descriptor)?),
            7 => {
                type Field = (Vec<usize>, Oid, Vec<Option<(String, SqlType)>>, bool);
                let (ty, fields): (Option<SqlType>, Vec<Field>) = deserialize(descriptor)?;
                let nested = fields
                    .into_iter()
                    .map(
                        |(path, oid, slots, version_mismatch)| crate::record::FieldDescriptor {
                            path,
                            descriptor: Descriptor {
                                oid,
                                slots: slots.into(),
                            },
                            version_mismatch,
                        },
                    )
                    .collect();
                ValueLayout::ForwardedRecord(Box::new(super::ForwardedRecord { ty, nested }))
            }
            _ => return Err(Error::InvalidRow),
        };
        Ok((Some(layout), value))
    }

    pub fn decode_column_record(declaration: &SqlType, input: &[u8]) -> Result<Self, Error> {
        let (layout, value) = Self::record_parts(declaration, input)?;
        Ok(match layout {
            None => Self::copy_bytes(value),
            Some(layout) => Self(Repr::TypedBytes(Arc::new((layout, value.into())))),
        })
    }

    pub fn encode_column_numeric<B: ColumnBytes>(&self, output: &mut B) -> Result<(), B::Failure> {
        let value = self.as_decimal()?.ok_or(Error::TypeMismatch)?;
        if value.is_finite() {
            output.append_bytes(&[1, 0])?;
            output.append_bytes(&value.scale().to_le_bytes())?;
            write_coefficient(output, value)
        } else {
            let kind = if value.is_nan() {
                3
            } else if value.is_negative() {
                1
            } else {
                2
            };
            output.append_bytes(&[1, kind])
        }
    }

    pub fn decode_column_numeric(declaration: &SqlType, input: &[u8]) -> Result<Self, Error> {
        let value = match input {
            [1, 0, lo, hi, coefficient @ ..]
                if !coefficient.is_empty()
                    && coefficient.len()
                        <= (Decimal::MAX_INTEGER_DIGITS
                            + usize::from(u16::from_le_bytes([*lo, *hi])))
                            / 2
                            + 1 =>
            {
                let big_endian = coefficient.iter().copied().rev().collect::<Vec<_>>();
                Decimal::from_signed_bytes(&big_endian, u16::from_le_bytes([*lo, *hi]))
            }
            [1, 1] => Decimal::from_sql_text(b"-Infinity"),
            [1, 2] => Decimal::from_sql_text(b"Infinity"),
            [1, 3] => Ok(Decimal::nan()),
            _ => return Err(Error::InvalidRow),
        }
        .map_err(|_| Error::InvalidRow)?;
        Self::decimal_with_type(declaration.base_type(), value)
    }
}

/// Stream the same minimal signed little-endian bytes as BigInt. A
/// negative coefficient needs the carry from lower words, including zeros.
fn write_coefficient<B: ColumnBytes>(output: &mut B, value: &Decimal) -> Result<(), B::Failure> {
    let negative = value.is_negative();
    let extension = if negative { 0xff } else { 0 };
    let mut carry = negative;
    let mut words = value.coefficient().iter_u32_digits().peekable();
    while let Some(word) = words.next() {
        let signed = if negative {
            let (bits, overflow) = (!word).overflowing_add(u32::from(carry));
            carry = overflow;
            bits
        } else {
            word
        };
        let bytes = signed.to_le_bytes();
        if words.peek().is_some() {
            output.append_bytes(&bytes)?;
            continue;
        }
        let mut size = bytes.len();
        while size > 1 && bytes[size - 1] == extension && (bytes[size - 2] >= 128) == negative {
            size -= 1;
        }
        output.append_bytes(&bytes[..size])?;
        if (bytes[size - 1] >= 128) != negative {
            output.append_bytes(&[extension])?;
        }
        return Ok(());
    }
    output.append_bytes(&[0])
}

fn serialize<B: ColumnBytes>(
    output: &mut B,
    value: &impl serde::Serialize,
) -> Result<(), B::Failure> {
    // serde_json uses io::Write. Keep the resource diagnostic if the
    // account denies a growth request while encoding a descriptor.
    struct Writer<'a, B: ColumnBytes> {
        output: &'a mut B,
        failure: Option<B::Failure>,
    }
    impl<B: ColumnBytes> std::io::Write for Writer<'_, B> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.output.append_bytes(bytes).map_err(|error| {
                self.failure = Some(error);
                std::io::ErrorKind::OutOfMemory
            })?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = Writer {
        output,
        failure: None,
    };
    serde_json::to_writer(&mut writer, value)
        .map_err(|_| writer.failure.unwrap_or_else(|| Error::InvalidRow.into()))
}

fn deserialize<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, Error> {
    serde_json::from_slice(bytes).map_err(|_| Error::InvalidRow)
}
