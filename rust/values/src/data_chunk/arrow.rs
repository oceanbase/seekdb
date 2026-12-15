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

use super::{DataChunk, DataChunkWriter, Vector, VectorRepr};
use crate::{ScalarValue, ScalarValueView};
use arrow_array::builder::BinaryBuilder;
use arrow_array::types::{Int16Type, Int32Type, Int64Type, Int8Type};
use arrow_array::{
    new_null_array, Array, ArrayRef, BinaryArray, Decimal128Array, Decimal256Array, Decimal32Array,
    Decimal64Array, Float32Array, Float64Array, Int16Array, Int32Array, Int64Array, Int8Array,
    NullArray, RecordBatch, RecordBatchOptions, StringArray,
};
use arrow_schema::{ArrowError, DataType, Field, Schema, SchemaRef};
use charset::{CharacterSet, TextCollation};
use std::sync::Arc;
use types::postgres::Oid;
use types::RowLayout;
use types::{CollationCoercibility, LogicalType};

fn invalid(message: &str) -> ArrowError {
    ArrowError::InvalidArgumentError(message.into())
}

const TYPE_OID: &str = "seekdb.sql.type_oid";
const TYPMOD: &str = "seekdb.sql.typmod";
const COLLATION_OID: &str = "seekdb.sql.collation_oid";
const COERCIBILITY: &str = "seekdb.sql.coercibility";

/// Declarations for which the Arrow mapping would conflate different
/// SQL types. Do not infer these from an integer width or a string buffer.
fn catalog_mapping(t: &LogicalType) -> Option<DataType> {
    match t.oid() {
        Oid::BOOL => Some(DataType::Int8),
        Oid::OID | Oid::REGPROC | Oid::REGTYPE => Some(DataType::Int64),
        Oid::BYTEA if ScalarValue::needs_byte_declaration(t) => Some(DataType::Binary),
        _ if t.is_text() && ScalarValue::needs_byte_declaration(t) => Some(DataType::Utf8),
        _ => None,
    }
}

fn catalog_declaration(field: &Field) -> Result<LogicalType, ArrowError> {
    let metadata = field.metadata();
    let invalid_id = || invalid("invalid catalog type metadata");
    let read = |name: &str| metadata.get(name).ok_or_else(invalid_id);
    let oid = |name| {
        read(name)?
            .parse::<u32>()
            .map(Oid)
            .map_err(|_| invalid_id())
    };
    let declaration = LogicalType::from_catalog(
        oid(TYPE_OID)?,
        read(TYPMOD)?.parse().map_err(|_| invalid_id())?,
        oid(COLLATION_OID)?,
    )
    .ok_or_else(invalid_id)?;
    let bytes = matches!(field.data_type(), DataType::Utf8 | DataType::Binary);
    if catalog_mapping(&declaration).as_ref() != Some(field.data_type())
        || metadata.keys().any(|key| {
            key.starts_with("seekdb.sql.")
                && !matches!(key.as_str(), TYPE_OID | TYPMOD | COLLATION_OID)
                && !(bytes && key == COERCIBILITY)
        })
    {
        return Err(invalid("Arrow field conflicts with catalog declaration"));
    }
    if bytes {
        field_coercibility(field)?;
    }
    Ok(declaration)
}

fn concrete<A: Array + 'static>(array: &ArrayRef) -> Result<&A, ArrowError> {
    array
        .as_any()
        .downcast_ref()
        .ok_or_else(|| invalid("unexpected Arrow array implementation"))
}

fn decimal_type(declaration: &LogicalType) -> Result<DataType, ArrowError> {
    use types::PhysicalType;
    let (precision, scale) = declaration
        .decimal_parts()
        .ok_or_else(|| invalid("NUMERIC has no supported fixed precision and scale"))?;
    Ok(match declaration.physical_type() {
        Some(PhysicalType::I32) => DataType::Decimal32(precision, scale as i8),
        Some(PhysicalType::I64) => DataType::Decimal64(precision, scale as i8),
        Some(PhysicalType::I128) => DataType::Decimal128(precision, scale as i8),
        Some(PhysicalType::I256) => DataType::Decimal256(precision, scale as i8),
        _ => return Err(invalid("unsupported decimal coefficient width")),
    })
}

fn check_text_width(strings: &StringArray, declaration: &LogicalType) -> Result<(), ArrowError> {
    for s in strings.iter().flatten() {
        ScalarValue::validate_bytes(declaration, s.as_bytes())
            .map_err(|_| invalid("Arrow string violates SQL declaration"))?;
    }
    Ok(())
}

fn binary(field: &Field) -> Result<LogicalType, ArrowError> {
    let metadata = field.metadata();
    field_coercibility(field)?;
    let kind = metadata.get("seekdb.sql.type").map(String::as_str);
    match (kind, metadata.get("seekdb.sql.max_bytes")) {
        (None, None) => Ok(LogicalType::BYTEA),
        (Some("VARBINARY"), Some(width)) => width
            .parse()
            .map(LogicalType::varbinary)
            .map_err(|_| invalid("invalid SQL binary length")),
        _ => Err(invalid("invalid SQL declaration for Arrow Binary")),
    }
}

/// Combine bound SQL declarations and caller-owned labels only at the Arrow boundary.
pub fn schema(layout: &RowLayout, names: &[impl AsRef<str>]) -> Result<SchemaRef, ArrowError> {
    make_arrow_schema(layout, names, None)
}

/// Collation precedence belongs to the output expression. Pass ranks in
/// projection order, and reuse the schema across all batches.
pub fn schema_with_coercibility(
    layout: &RowLayout,
    names: &[impl AsRef<str>],
    ranks: &[CollationCoercibility],
) -> Result<SchemaRef, ArrowError> {
    if ranks.len() != layout.len() {
        return Err(invalid(
            "SQL result and collation ranks have different widths",
        ));
    }
    make_arrow_schema(layout, names, Some(ranks))
}

fn make_arrow_schema(
    layout: &RowLayout,
    names: &[impl AsRef<str>],
    ranks: Option<&[CollationCoercibility]>,
) -> Result<SchemaRef, ArrowError> {
    if names.len() != layout.len() {
        return Err(invalid("SQL result and Arrow names have different widths"));
    }
    let fields = names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let desc = layout
                .column(i)
                .ok_or_else(|| invalid("missing SQL column"))?;
            let mut metadata = std::collections::HashMap::new();
            if let Some(arrow_type) = catalog_mapping(&desc.logical_type) {
                let t = &desc.logical_type;
                // Expression widths outside PostgreSQL's typmod range and LOB
                // limits would be lost if reconstructed from catalog fields.
                if LogicalType::from_catalog(t.oid(), t.typmod(), t.collation_oid()).as_ref()
                    != Some(t)
                {
                    return Err(invalid(
                        "Arrow catalog metadata cannot represent the SQL bound",
                    ));
                }
                metadata.insert(TYPE_OID.into(), t.oid().to_string());
                metadata.insert(TYPMOD.into(), t.typmod().to_string());
                metadata.insert(COLLATION_OID.into(), t.collation_oid().to_string());
                if matches!(arrow_type, DataType::Utf8 | DataType::Binary) {
                    let default = if arrow_type == DataType::Binary {
                        CollationCoercibility::Coercible
                    } else {
                        CollationCoercibility::Implicit
                    };
                    metadata.insert(
                        COERCIBILITY.into(),
                        (ranks.map_or(default, |r| r[i]) as u8).to_string(),
                    );
                }
                return Ok(
                    Field::new(name.as_ref(), arrow_type, desc.nullable).with_metadata(metadata)
                );
            }
            let declaration = &desc.logical_type;
            let arrow_type = match declaration.oid() {
                _ if declaration.is_null() => DataType::Null,
                Oid::NUMERIC => decimal_type(declaration)?,
                Oid::INT2 => DataType::Int16,
                Oid::INT4 => DataType::Int32,
                Oid::INT8 => DataType::Int64,
                Oid::FLOAT4 => DataType::Float32,
                Oid::FLOAT8 => DataType::Float64,
                Oid::BYTEA if let Some(b) = declaration.binary_width() => {
                    metadata.insert("seekdb.sql.type".into(), "VARBINARY".into());
                    metadata.insert("seekdb.sql.max_bytes".into(), b.to_string());
                    metadata.insert(
                        COERCIBILITY.into(),
                        (ranks.map_or(CollationCoercibility::Coercible, |r| r[i]) as u8)
                            .to_string(),
                    );
                    DataType::Binary
                }
                Oid::BPCHAR | Oid::VARCHAR if let Some(c) = declaration.max_chars() => {
                    let collation = desc
                        .logical_type
                        .text_collation()
                        .ok_or_else(|| invalid("missing text rule"))?;
                    if collation.charset() != CharacterSet::Utf8mb4 {
                        return Err(invalid("Arrow Utf8 requires a UTF-8 declaration"));
                    }
                    let kind = if declaration.is_char() {
                        "CHAR"
                    } else {
                        "VARCHAR"
                    };
                    metadata.insert("seekdb.sql.type".into(), kind.into());
                    metadata.insert("seekdb.sql.max_chars".into(), c.to_string());
                    metadata.insert(
                        "seekdb.sql.charset".into(),
                        collation.charset().sql_name().into(),
                    );
                    metadata.insert("seekdb.sql.collation".into(), collation.sql_name().into());
                    metadata.insert(
                        COERCIBILITY.into(),
                        (ranks.map_or(CollationCoercibility::Implicit, |r| r[i]) as u8).to_string(),
                    );
                    DataType::Utf8
                }
                _ => return Err(invalid("SQL declaration has no lossless Arrow mapping")),
            };
            Ok(Field::new(name.as_ref(), arrow_type, desc.nullable).with_metadata(metadata))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Arc::new(Schema::new(fields)))
}

/// Read binding metadata from a retained field, without changing the logical type.
pub fn field_coercibility(field: &Field) -> Result<CollationCoercibility, ArrowError> {
    match field.metadata().get(COERCIBILITY) {
        Some(s) => s
            .parse::<u8>()
            .ok()
            .and_then(|n| CollationCoercibility::try_from(n).ok())
            .ok_or_else(|| invalid("invalid SQL coercibility")),
        None if *field.data_type() == DataType::Binary => Ok(CollationCoercibility::Coercible),
        None => Err(invalid("missing SQL coercibility")),
    }
}

fn character(field: &Field) -> Result<LogicalType, ArrowError> {
    let m = field.metadata();
    if m.get("seekdb.sql.charset")
        .and_then(|s| CharacterSet::from_sql_name(s.as_bytes()))
        != Some(CharacterSet::Utf8mb4)
    {
        return Err(invalid("Arrow Utf8 requires a UTF-8 declaration"));
    }
    let collation = m
        .get("seekdb.sql.collation")
        .and_then(|s| TextCollation::from_catalog_name(s.as_bytes()))
        .ok_or_else(|| invalid("invalid SQL collation"))?;
    if collation.charset() != CharacterSet::Utf8mb4 {
        return Err(invalid("SQL collation does not match Arrow Utf8"));
    }
    let max_chars = m
        .get("seekdb.sql.max_chars")
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| invalid("invalid SQL character length"))?;
    field_coercibility(field)?;
    match m.get("seekdb.sql.type").map(String::as_str) {
        Some("CHAR") => Ok(LogicalType::char(max_chars, collation)),
        Some("VARCHAR") => Ok(LogicalType::varchar(max_chars, collation)),
        _ => Err(invalid("invalid SQL declaration for Arrow Utf8")),
    }
}

impl DataChunk {
    pub fn to_arrow(&self, schema: SchemaRef) -> Result<RecordBatch, ArrowError> {
        if schema.fields.len() != self.column_count() {
            return Err(invalid("column count differs from Arrow schema"));
        }
        let arrays = self
            .columns
            .iter()
            .zip(schema.fields.iter())
            .map(|(col, field)| col.to_arrow(field))
            .collect::<Result<Vec<_>, ArrowError>>()?;
        RecordBatch::try_new_with_options(
            schema,
            arrays,
            &RecordBatchOptions::new().with_row_count(Some(self.row_count)),
        )
    }

    /// Restore the SQL declaration per vector. Names and nullability belong
    /// to the result schema retained by the caller.
    pub fn from_arrow(input: &RecordBatch) -> Result<Self, ArrowError> {
        let mut out = DataChunkWriter::new(input.num_rows(), input.num_columns());
        for (slot, array) in input.columns().iter().enumerate() {
            let column = Vector::from_arrow(array, input.schema_ref().field(slot))?;
            out.attach(slot, column)
                .map_err(|_| invalid("invalid Arrow column length"))?;
        }
        out.finish()
            .map_err(|_| invalid("invalid Arrow batch dimensions"))
    }
}

// Inference is confined to the Arrow boundary. Never infer SQL semantics
// from an internal primitive array or the field name.
fn declaration(field: &Field) -> Result<LogicalType, ArrowError> {
    if [TYPE_OID, TYPMOD, COLLATION_OID]
        .iter()
        .any(|key| field.metadata().contains_key(key))
    {
        return catalog_declaration(field);
    }
    // Reserved SQL attributes must be understood before inferring a type
    // from the Arrow layout. Other producers' metadata is independent.
    let allowed: &[&str] = match field.data_type() {
        DataType::Binary => &[COERCIBILITY, "seekdb.sql.type", "seekdb.sql.max_bytes"],
        DataType::Utf8 => &[
            COERCIBILITY,
            "seekdb.sql.type",
            "seekdb.sql.max_chars",
            "seekdb.sql.charset",
            "seekdb.sql.collation",
        ],
        _ => &[],
    };
    if field
        .metadata()
        .keys()
        .any(|key| key.starts_with("seekdb.sql.") && !allowed.contains(&key.as_str()))
    {
        return Err(invalid("unsupported SQL type modifier"));
    }
    let declaration = match field.data_type() {
        DataType::Null => LogicalType::NULL,
        DataType::Decimal32(p, s)
        | DataType::Decimal64(p, s)
        | DataType::Decimal128(p, s)
        | DataType::Decimal256(p, s) => {
            let declared = LogicalType::decimal(
                *p,
                u8::try_from(*s).map_err(|_| invalid("negative decimal scale"))?,
            )
            .map_err(|_| invalid("invalid SQL decimal declaration"))?;
            if &decimal_type(&declared)? != field.data_type() {
                return Err(invalid("noncanonical SQL decimal coefficient width"));
            }
            declared
        }
        DataType::Int16 => LogicalType::I16,
        DataType::Int32 => LogicalType::I32,
        DataType::Int64 => LogicalType::I64,
        DataType::Float32 => LogicalType::F32,
        DataType::Float64 => LogicalType::F64,
        DataType::Binary => binary(field)?,
        DataType::Utf8 => character(field)?,
        _ => return Err(invalid("unsupported Arrow to SQL payload mapping")),
    };
    Ok(declaration)
}

impl Vector {
    /// A non-contiguous selection or broadcast must become a physical array
    /// for RecordBatch. Gather visible rows before any fallible conversion.
    fn visible_array(&self) -> Result<ArrayRef, ArrowError> {
        let value = match self.repr() {
            VectorRepr::Flat(array) => return Ok(array.clone()),
            VectorRepr::Selected { array, .. } => {
                let indices = self.selection().expect("selected indices");
                return self.gather(array, indices);
            }
            VectorRepr::Record { .. } => return Err(invalid("record exchange is unsupported")),
            VectorRepr::Constant(value) => value.view(),
        };
        let mut output = DataChunkWriter::with_types(
            self.row_count(),
            std::iter::once(Some(self.logical_type())),
        );
        let writer = output
            .column(0)
            .map_err(|_| invalid("missing output column"))?;
        for row_index in 0..self.row_count() {
            writer
                .set_view(row_index, value)
                .map_err(|_| invalid("cannot materialize SQL constant"))?;
        }
        let chunk = output
            .finish()
            .map_err(|_| invalid("incomplete SQL column"))?;
        chunk.columns[0]
            .array()
            .cloned()
            .ok_or_else(|| invalid("missing constant values"))
    }

    fn gather(&self, array: &ArrayRef, indices: &[usize]) -> Result<ArrayRef, ArrowError> {
        use types::PhysicalType::*;
        // Downcast once per selection. Never touch a NULL's payload. A
        // primitive collect needs the original decimal precision and scale.
        macro_rules! take {
            ($source:ty) => {{
                let source = concrete::<$source>(array)?;
                let output = indices
                    .iter()
                    .map(|&i| source.is_valid(i).then(|| source.value(i)))
                    .collect::<$source>()
                    .with_data_type(source.data_type().clone());
                Arc::new(output)
            }};
        }
        let decimal = self.logical_type().is_decimal();
        let layout = self
            .physical_type()
            .ok_or_else(|| invalid("unsupported selection layout"))?;
        Ok(match layout {
            I32 => take!(Decimal32Array),
            I64 if decimal => take!(Decimal64Array),
            I128 => take!(Decimal128Array),
            I256 => take!(Decimal256Array),
            I64 => take!(Int64Array),
            F32 => take!(Float32Array),
            F64 => take!(Float64Array),
            Bytes => {
                let source = concrete::<BinaryArray>(array)?;
                let mut output = BinaryBuilder::with_capacity(indices.len(), 0);
                for &i in indices {
                    if source.is_null(i) {
                        output.append_null();
                    } else {
                        let bytes = source.value(i);
                        if bytes.len() > i32::MAX as usize - output.values_slice().len() {
                            return Err(invalid("binary selection exceeds i32 offsets"));
                        }
                        output.append_value(bytes);
                    }
                }
                Arc::new(output.finish())
            }
            Null | U32 => return Err(invalid("unsupported selection layout")),
        })
    }

    fn to_arrow(&self, field: &Field) -> Result<ArrayRef, ArrowError> {
        let expected = declaration(field)?;
        let integer = |t: &LogicalType| matches!(t.oid(), Oid::INT2 | Oid::INT4 | Oid::INT8);
        if &expected != self.logical_type() && !(integer(&expected) && integer(self.logical_type()))
        {
            return Err(invalid("Arrow field does not match SQL declaration"));
        }
        if self.is_empty() || matches!(self.repr(), VectorRepr::Constant(v) if v.view().is_null()) {
            return Ok(new_null_array(field.data_type(), self.row_count()));
        }
        let array = self.visible_array()?;
        macro_rules! narrow {
            ($source:ty, $target:ty) => {
                Arc::new(
                    concrete::<$source>(&array)?.try_unary::<_, $target, _>(|n| {
                        n.try_into()
                            .map_err(|_| invalid("integer exceeds Arrow width"))
                    })?,
                )
            };
        }
        Ok(match field.data_type() {
            DataType::Int8 => narrow!(Int64Array, Int8Type),
            DataType::Int16 => narrow!(Int64Array, Int16Type),
            DataType::Int32 => narrow!(Int64Array, Int32Type),
            DataType::Utf8 => {
                let strings =
                    StringArray::try_from_binary(concrete::<BinaryArray>(&array)?.clone())?;
                check_text_width(&strings, &expected)?;
                Arc::new(strings)
            }
            _ if array.data_type() == field.data_type() => array,
            _ => return Err(invalid("unsupported SQL to Arrow payload mapping")),
        })
    }

    fn from_arrow(array: &ArrayRef, field: &Field) -> Result<Self, ArrowError> {
        let declaration = declaration(field)?;
        if array.data_type() != field.data_type()
            || (!field.is_nullable() && array.null_count() > 0)
        {
            return Err(invalid("invalid Arrow field type or nullability"));
        }
        macro_rules! widen {
            ($source:ty, $target:ty) => {
                Arc::new(
                    concrete::<$source>(array)?
                        .try_unary::<_, $target, ArrowError>(|v| Ok(v.into()))?,
                )
            };
        }
        macro_rules! decimal {
            ($source:ty, $precision:expr) => {{
                concrete::<$source>(array)?.validate_decimal_precision(*$precision)?;
                array.clone()
            }};
        }
        let data: ArrayRef = match field.data_type() {
            DataType::Null => {
                concrete::<NullArray>(array)?;
                return Ok(Self::constant(ScalarValue::NULL, array.len()));
            }
            DataType::Int8 => widen!(Int8Array, Int64Type),
            DataType::Int16 => widen!(Int16Array, Int64Type),
            DataType::Int32 => widen!(Int32Array, Int64Type),
            DataType::Binary => {
                let bytes = concrete::<BinaryArray>(array)?;
                if declaration
                    .binary_width()
                    .is_some_and(|width| bytes.iter().flatten().any(|s| s.len() > width as usize))
                {
                    return Err(invalid("binary value exceeds SQL width"));
                }
                array.clone()
            }
            DataType::Utf8 => {
                let strings = concrete::<StringArray>(array)?;
                check_text_width(strings, &declaration)?;
                Arc::new(BinaryArray::from(strings.clone()))
            }
            DataType::Decimal32(p, _) => decimal!(Decimal32Array, p),
            DataType::Decimal64(p, _) => decimal!(Decimal64Array, p),
            DataType::Decimal128(p, _) => decimal!(Decimal128Array, p),
            DataType::Decimal256(p, _) => decimal!(Decimal256Array, p),
            _ => array.clone(),
        };
        if declaration.is_signed_integer() && catalog_mapping(&declaration).is_some() {
            for n in concrete::<Int64Array>(&data)?.iter().flatten() {
                ScalarValueView::signed_with_type(&declaration, n)
                    .map_err(|_| invalid("integer outside catalog type domain"))?;
            }
        }
        Self::flat(declaration, data, array.len())
            .map_err(|_| invalid("incompatible Arrow array implementation"))
    }
}

#[cfg(test)]
mod tests;
