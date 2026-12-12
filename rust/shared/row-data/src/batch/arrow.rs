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

//! Positional exchange with Arrow. The caller owns the result names and SQL
//! metadata and can reuse one Arrow schema for all batches of a query.

use super::{Batch, BatchWriter, ColumnData, ColumnReader, NumberArray};
use crate::{RowLayout, Value, ValueRef};
use arrow_array::{
    Array, ArrayRef, BinaryArray, Float32Array, Float64Array, Int16Array, Int32Array, Int64Array,
    Int8Array, NullArray, RecordBatch, RecordBatchOptions, StringArray, UInt16Array, UInt32Array,
    UInt64Array, UInt8Array,
};
use arrow_schema::{ArrowError, DataType, Field, Schema, SchemaRef};
use sql_types::{
    CharacterSet, CharacterType, CollationCoercibility, FloatingWidth, IntegerType, IntegerWidth,
    SqlType, TextCollation, TextType,
};
use std::sync::Arc;

fn invalid(message: &str) -> ArrowError {
    ArrowError::InvalidArgumentError(message.into())
}

fn check_offsets<'a>(lengths: impl Iterator<Item = &'a [u8]>) -> Result<(), ArrowError> {
    let mut offset = 0i32;
    for bytes in lengths {
        offset = i32::try_from(bytes.len())
            .ok()
            .and_then(|n| offset.checked_add(n))
            .ok_or_else(|| invalid("variable-width column exceeds 32-bit Arrow offsets"))?;
    }
    Ok(())
}

fn check_binary_declaration(field: &Field, array: &BinaryArray) -> Result<(), ArrowError> {
    let metadata = field.metadata();
    if ["seekdb.sql.charset", "seekdb.sql.collation"]
        .into_iter()
        .any(|key| {
            metadata
                .get(key)
                .is_some_and(|s| !s.eq_ignore_ascii_case("binary"))
        })
    {
        return Err(invalid("Arrow Binary requires binary collation"));
    }
    let Some(kind) = metadata.get("seekdb.sql.type") else {
        return Ok(());
    };
    let fixed = match kind.as_str() {
        "BINARY" => true,
        "VARBINARY" => false,
        _ => return Err(invalid("invalid SQL declaration for Arrow Binary")),
    };
    let width = metadata
        .get("seekdb.sql.max_bytes")
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| invalid("invalid SQL binary length"))? as usize;
    if array
        .iter()
        .flatten()
        .any(|s| s.len() > width || (fixed && s.len() != width))
    {
        return Err(invalid("binary value does not fit the declared SQL width"));
    }
    Ok(())
}

fn check_declaration(field: &Field, array: &ArrayRef) -> Result<(), ArrowError> {
    if let Some(bytes) = array.as_any().downcast_ref::<BinaryArray>() {
        check_binary_declaration(field, bytes)?;
    }
    let Some(bits) = field.metadata().get("seekdb.sql.integer_bits") else {
        return Ok(());
    };
    let in_range = match (bits.as_str(), array.data_type()) {
        ("24", DataType::Int32) => array
            .as_any()
            .downcast_ref::<Int32Array>()
            .is_some_and(|a| {
                a.iter()
                    .flatten()
                    .all(|n| (-8_388_608..=8_388_607).contains(&n))
            }),
        ("24", DataType::UInt32) => array
            .as_any()
            .downcast_ref::<UInt32Array>()
            .is_some_and(|a| a.iter().flatten().all(|n| n <= 16_777_215)),
        _ => false,
    };
    if in_range {
        Ok(())
    } else {
        Err(invalid("array does not fit declared SQL integer width"))
    }
}

impl RowLayout {
    /// Combine bound SQL declarations and caller-owned labels only at the Arrow boundary.
    pub fn arrow_schema(&self, names: &[impl AsRef<str>]) -> Result<SchemaRef, ArrowError> {
        if names.len() != self.len() {
            return Err(invalid("SQL result and Arrow names have different widths"));
        }
        let fields = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let desc = self.column(i).unwrap();
                let mut metadata = std::collections::HashMap::new();
                let ty = match desc.ty {
                    SqlType::Null => DataType::Null,
                    SqlType::Integer(integer) => {
                        use IntegerWidth::*;
                        if matches!(
                            integer,
                            IntegerType::Signed(Bits24) | IntegerType::Unsigned(Bits24)
                        ) {
                            metadata.insert("seekdb.sql.integer_bits".into(), "24".into());
                        }
                        match integer {
                            IntegerType::Signed(Bits8) => DataType::Int8,
                            IntegerType::Signed(Bits16) => DataType::Int16,
                            IntegerType::Signed(Bits24 | Bits32) => DataType::Int32,
                            IntegerType::Signed(Bits64) => DataType::Int64,
                            IntegerType::Unsigned(Bits8) => DataType::UInt8,
                            IntegerType::Unsigned(Bits16) => DataType::UInt16,
                            IntegerType::Unsigned(Bits24 | Bits32) => DataType::UInt32,
                            IntegerType::Unsigned(Bits64) => DataType::UInt64,
                        }
                    }
                    SqlType::Floating(f)
                        if f == sql_types::FloatingType::SINGLE
                            || f == sql_types::FloatingType::DOUBLE =>
                    {
                        match f.width {
                            FloatingWidth::Single => DataType::Float32,
                            FloatingWidth::Double => DataType::Float64,
                        }
                    }
                    SqlType::Binary(b) | SqlType::Varbinary(b) => {
                        let kind = if matches!(desc.ty, SqlType::Binary(_)) {
                            "BINARY"
                        } else {
                            "VARBINARY"
                        };
                        metadata.insert("seekdb.sql.type".into(), kind.into());
                        metadata.insert(
                            "seekdb.sql.charset".into(),
                            CharacterSet::Binary.sql_name().into(),
                        );
                        metadata.insert(
                            "seekdb.sql.collation".into(),
                            CharacterSet::Binary.sql_name().into(),
                        );
                        metadata.insert("seekdb.sql.max_bytes".into(), b.max_bytes.to_string());
                        metadata.insert(
                            "seekdb.sql.coercibility".into(),
                            (b.coercibility as u8).to_string(),
                        );
                        DataType::Binary
                    }
                    SqlType::Varchar(c) | SqlType::Char(c) => {
                        let collation = c.text.collation;
                        let kind = if matches!(desc.ty, SqlType::Char(_)) {
                            "CHAR"
                        } else {
                            "VARCHAR"
                        };
                        metadata.insert("seekdb.sql.type".into(), kind.into());
                        metadata.insert("seekdb.sql.max_chars".into(), c.max_chars.to_string());
                        metadata.insert(
                            "seekdb.sql.charset".into(),
                            collation.charset().sql_name().into(),
                        );
                        metadata.insert("seekdb.sql.collation".into(), collation.sql_name().into());
                        metadata.insert(
                            "seekdb.sql.coercibility".into(),
                            (c.text.coercibility as u8).to_string(),
                        );
                        DataType::Utf8
                    }
                    _ => return Err(invalid("SQL declaration has no lossless Arrow mapping")),
                };
                Ok(Field::new(name.as_ref(), ty, desc.nullable).with_metadata(metadata))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Arc::new(Schema::new(fields)))
    }
}

fn character(field: &Field) -> Result<CharacterType, ArrowError> {
    let m = field.metadata();
    if m.get("seekdb.sql.charset")
        .and_then(|s| CharacterSet::from_sql_name(s.as_bytes()))
        != Some(CharacterSet::Utf8mb4)
        || !matches!(
            m.get("seekdb.sql.type").map(String::as_str),
            Some("VARCHAR" | "CHAR")
        )
    {
        return Err(invalid(
            "Arrow UTF8 requires a bound SQL character declaration",
        ));
    }
    let collation = m
        .get("seekdb.sql.collation")
        .and_then(|s| TextCollation::from_sql_name(s.as_bytes()))
        .ok_or_else(|| invalid("invalid SQL collation"))?;
    let max_chars = m
        .get("seekdb.sql.max_chars")
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| invalid("invalid SQL character length"))?;
    let coercibility = m
        .get("seekdb.sql.coercibility")
        .and_then(|s| s.parse::<u8>().ok())
        .and_then(|n| CollationCoercibility::try_from(n).ok())
        .ok_or_else(|| invalid("invalid SQL coercibility"))?;
    Ok(CharacterType {
        max_chars,
        text: TextType::utf8mb4(collation, coercibility),
    })
}

impl Batch {
    pub fn to_arrow(&self, schema: SchemaRef) -> Result<RecordBatch, ArrowError> {
        if schema.fields.len() != self.width() {
            return Err(invalid("column count differs from Arrow schema"));
        }
        let arrays = self
            .columns
            .iter()
            .zip(schema.fields.iter())
            .map(|(col, field)| {
                let a = col.to_arrow(field)?;
                check_declaration(field, &a)?;
                Ok(a)
            })
            .collect::<Result<Vec<_>, ArrowError>>()?;
        RecordBatch::try_new_with_options(
            schema,
            arrays,
            &RecordBatchOptions::new().with_row_count(Some(self.rows)),
        )
    }

    /// The caller retains the boundary schema when SQL declarations or result
    /// names are required. Only lossless payload mappings are accepted.
    pub fn from_arrow(input: &RecordBatch) -> Result<Self, ArrowError> {
        let mut out = BatchWriter::new(input.num_rows(), input.num_columns());
        for (slot, array) in input.columns().iter().enumerate() {
            check_declaration(input.schema_ref().field(slot), array)?;
            let column = ColumnReader::from_arrow(array, input.schema_ref().field(slot))?;
            out.attach(slot, column)
                .map_err(|_| invalid("invalid Arrow column length"))?;
        }
        out.finish()
            .map_err(|_| invalid("invalid Arrow batch dimensions"))
    }
}

impl ColumnReader {
    fn to_arrow(&self, field: &Field) -> Result<ArrayRef, ArrowError> {
        let ty = field.data_type();
        if self.indices.is_none() {
            let direct: Option<ArrayRef> = match (ty, self.data.as_ref()) {
                (DataType::Int64, ColumnData::Numeric(NumberArray::Signed(a))) => {
                    Some(Arc::new(a.slice(self.start, self.len)))
                }
                (DataType::UInt64, ColumnData::Numeric(NumberArray::Unsigned(a))) => {
                    Some(Arc::new(a.slice(self.start, self.len)))
                }
                (DataType::Float32, ColumnData::Numeric(NumberArray::Float32(a))) => {
                    Some(Arc::new(a.slice(self.start, self.len)))
                }
                (DataType::Float64, ColumnData::Numeric(NumberArray::Float64(a))) => {
                    Some(Arc::new(a.slice(self.start, self.len)))
                }
                _ => None,
            };
            if let Some(array) = direct {
                return Ok(array);
            }
        }
        if let (DataType::Binary, ColumnData::Binary(array), None) =
            (ty, self.data.as_ref(), &self.indices)
        {
            return Ok(Arc::new(array.slice(self.start, self.len)));
        }
        macro_rules! narrow {
            ($array:ty, $variant:ident, $native:ty) => {{
                let values = (0..self.len)
                    .map(|i| match self.get(i) {
                        Ok(ValueRef::$variant(x)) => Ok(Some(
                            <$native>::try_from(x)
                                .map_err(|_| invalid("integer exceeds Arrow width"))?,
                        )),
                        Ok(ValueRef::Null) => Ok(None),
                        _ => Err(invalid("SQL integer payload mismatch")),
                    })
                    .collect::<Result<Vec<_>, ArrowError>>()?;
                Arc::new(<$array>::from(values)) as ArrayRef
            }};
        }
        macro_rules! array {
            ($array:ty, $variant:ident) => {{
                let values = (0..self.len)
                    .map(|row| match self.get(row) {
                        Ok(ValueRef::$variant(x)) => Ok(Some(x)),
                        Ok(ValueRef::Null) => Ok(None),
                        _ => Err(invalid("SQL payload does not match Arrow field type")),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Arc::new(values.into_iter().collect::<$array>()) as ArrayRef
            }};
        }
        Ok(match ty {
            DataType::Int64 => array!(Int64Array, Signed),
            DataType::Int8 => narrow!(Int8Array, Signed, i8),
            DataType::Int16 => narrow!(Int16Array, Signed, i16),
            DataType::Int32 => narrow!(Int32Array, Signed, i32),
            DataType::UInt8 => narrow!(UInt8Array, Unsigned, u8),
            DataType::UInt16 => narrow!(UInt16Array, Unsigned, u16),
            DataType::UInt32 => narrow!(UInt32Array, Unsigned, u32),
            DataType::UInt64 => array!(UInt64Array, Unsigned),
            DataType::Float32 => array!(Float32Array, Float32),
            DataType::Float64 => array!(Float64Array, Float64),
            DataType::Binary => {
                let values = (0..self.len)
                    .map(|i| match self.get(i) {
                        Ok(ValueRef::Binary(b)) => Ok(Some(b)),
                        Ok(ValueRef::Null) => Ok(None),
                        _ => Err(invalid("invalid SQL binary payload")),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                check_offsets(values.iter().flatten().copied())?;
                Arc::new(BinaryArray::from(values))
            }
            DataType::Utf8 => {
                let c = character(field)?;
                if let (ColumnData::Utf8(array, src), None) = (self.data.as_ref(), &self.indices) {
                    if src.text == c.text && src.max_chars <= c.max_chars {
                        return Ok(Arc::new(array.slice(self.start, self.len)));
                    }
                }
                let values = (0..self.len)
                    .map(|i| match self.get(i) {
                        Ok(ValueRef::Text(bytes, t)) if t == c.text => {
                            let s = std::str::from_utf8(bytes)
                                .map_err(|_| invalid("invalid UTF8 in SQL text"))?;
                            if s.chars().count() > c.max_chars as usize {
                                return Err(invalid("text exceeds SQL character length"));
                            }
                            Ok(Some(s))
                        }
                        Ok(ValueRef::Null) => Ok(None),
                        _ => Err(invalid("SQL text metadata mismatch")),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                check_offsets(values.iter().flatten().map(|s| s.as_bytes()))?;
                Arc::new(StringArray::from(values))
            }
            DataType::Null if (0..self.len).all(|i| matches!(self.get(i), Ok(ValueRef::Null))) => {
                Arc::new(NullArray::new(self.len))
            }
            _ => return Err(invalid("unsupported SQL to Arrow payload mapping")),
        })
    }

    fn from_arrow(array: &ArrayRef, field: &Field) -> Result<Self, ArrowError> {
        let len = array.len();
        macro_rules! downcast {
            ($ty:ty) => {
                array
                    .as_any()
                    .downcast_ref::<$ty>()
                    .ok_or_else(|| invalid("unexpected Arrow array implementation"))?
            };
        }
        macro_rules! widen {
            ($array:ty, $wide:ty, $variant:ident) => {
                ColumnData::Numeric(NumberArray::$variant(
                    downcast!($array)
                        .iter()
                        .map(|v| v.map(Into::into))
                        .collect::<$wide>(),
                ))
            };
        }
        let data = match array.data_type() {
            DataType::Int64 => {
                ColumnData::Numeric(NumberArray::Signed(downcast!(Int64Array).clone()))
            }
            DataType::Null => ColumnData::Constant(Value::Null),
            DataType::Int8 => widen!(Int8Array, Int64Array, Signed),
            DataType::Int16 => widen!(Int16Array, Int64Array, Signed),
            DataType::Int32 => widen!(Int32Array, Int64Array, Signed),
            DataType::UInt8 => widen!(UInt8Array, UInt64Array, Unsigned),
            DataType::UInt16 => widen!(UInt16Array, UInt64Array, Unsigned),
            DataType::UInt32 => widen!(UInt32Array, UInt64Array, Unsigned),
            DataType::UInt64 => {
                ColumnData::Numeric(NumberArray::Unsigned(downcast!(UInt64Array).clone()))
            }
            DataType::Float32 => {
                ColumnData::Numeric(NumberArray::Float32(downcast!(Float32Array).clone()))
            }
            DataType::Float64 => {
                ColumnData::Numeric(NumberArray::Float64(downcast!(Float64Array).clone()))
            }
            DataType::Binary => ColumnData::Binary(downcast!(BinaryArray).clone()),
            DataType::Utf8 => {
                let c = character(field)?;
                let strings = downcast!(StringArray);
                if strings
                    .iter()
                    .flatten()
                    .any(|s| s.chars().count() > c.max_chars as usize)
                {
                    return Err(invalid("Arrow string exceeds SQL character length"));
                }
                ColumnData::Utf8(strings.clone(), c)
            }
            _ => return Err(invalid("unsupported Arrow to SQL payload mapping")),
        };
        Ok(Self::new(data, len))
    }
}
