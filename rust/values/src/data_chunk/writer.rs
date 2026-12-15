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

use super::{DataChunk, Vector};
use crate::{Error, ScalarValue, ScalarValueView};
use arrow_array::builder::{ArrayBuilder, BinaryBuilder};
use arrow_array::types::{Decimal128Type, Decimal256Type, Decimal32Type, Decimal64Type, DecimalType};
use arrow_array::{
    ArrayRef, Float32Array, Float64Array, Int32Array, Int64Array, PrimitiveArray, UInt16Array,
    UInt32Array, UInt64Array,
};
use arrow_buffer::{i256, BooleanBufferBuilder, NullBuffer};
use std::sync::Arc;
use types::{LogicalType, PhysicalType};

// Allocate validity bits only after the first NULL.
#[derive(Default)]
struct Validity(Option<BooleanBufferBuilder>);
impl Validity {
    fn with_nulls(count: usize, capacity: usize) -> Self {
        if count == 0 {
            return Self::default();
        }
        let mut bits = BooleanBufferBuilder::new(capacity);
        bits.append_n(count, false);
        Self(Some(bits))
    }
    fn fill(&mut self, len: usize) -> &mut BooleanBufferBuilder {
        self.0.get_or_insert_with(|| {
            let mut bits = BooleanBufferBuilder::new(len);
            bits.append_n(len, true);
            bits
        })
    }
    fn append(&mut self, row_index: usize, valid: bool) {
        if !valid || self.0.is_some() {
            self.fill(row_index).append(valid)
        }
    }
    fn build(self) -> Option<NullBuffer> {
        self.0.map(|mut bits| NullBuffer::new(bits.finish()))
    }
}

/// A column is private until every logical row has a value and the data chunk is sealed.
pub struct DataChunkWriter {
    row_count: usize,
    columns: Vec<Output>,
}

enum Output {
    Write(VectorWriter),
    Ready(Vector),
}

pub struct VectorWriter {
    row_count: usize,
    declaration: Option<LogicalType>,
    values: ColumnBuffer,
}

/// A single mutable buffer per physical width. The SQL declaration stays on
/// the writer. Only DECIMAL needs additional Arrow metadata when sealing.
enum ColumnBuffer {
    Nulls(usize),
    Single(ScalarValue),
    Record(Box<RecordWriter>),
    Bytes(Box<BinaryBuilder>),
    I32(Vec<i32>, Validity),
    I64(Vec<i64>, Validity),
    I128(Vec<i128>, Validity),
    I256(Vec<i256>, Validity),
    U16(Vec<u16>, Validity),
    U32(Vec<u32>, Validity),
    U64(Vec<u64>, Validity),
    F32(Vec<f32>, Validity),
    F64(Vec<f64>, Validity),
}

/// Child writers share a row count, including the zero-field case. Parent
/// validity is independent of whether all children happen to be NULL.
struct RecordWriter {
    fields: DataChunkWriter,
    validity: Validity,
    rows: usize,
}

impl RecordWriter {
    fn new(
        declaration: &LogicalType,
        row_count: usize,
        nulls: usize,
        capacity: usize,
    ) -> Result<Self, Error> {
        let types = declaration.fields().ok_or(Error::TypeMismatch)?;
        let mut fields = DataChunkWriter::with_types(
            row_count,
            types.iter().map(|field| Some(&field.logical_type)),
        );
        for i in 0..types.len() {
            fields.column(i)?.values = ColumnBuffer::Nulls(nulls);
        }
        Ok(Self {
            fields,
            validity: Validity::with_nulls(nulls, capacity),
            rows: nulls,
        })
    }

    fn append(&mut self, value: ScalarValueView<'_>) -> Result<(), Error> {
        for i in 0..self.fields.column_count() {
            let out = self.fields.column(i)?;
            if value.is_null() {
                out.set_null(self.rows)?;
            } else {
                out.set_view(self.rows, value.field(i)?)?;
            }
        }
        // Only seal rows completely written by every child.
        self.validity.append(self.rows, !value.is_null());
        self.rows += 1;
        Ok(())
    }

    fn finish(self, declaration: &LogicalType) -> Result<Vector, Error> {
        let fields = self.fields.finish_rows(self.rows)?;
        Vector::record(declaration, fields, self.validity.build())
    }
}

impl ColumnBuffer {
    fn start(
        declaration: &LogicalType,
        row_count: usize,
        nulls: usize,
        capacity: usize,
    ) -> Result<Self, Error> {
        macro_rules! allocate {
            ($width:ident) => {{
                let mut data = Vec::with_capacity(capacity);
                data.resize(nulls, Default::default());
                Self::$width(data, Validity::with_nulls(nulls, capacity))
            }};
        }
        Ok(
            match declaration.physical_type().ok_or(Error::TypeMismatch)? {
                PhysicalType::Null => return Err(Error::TypeMismatch),
                PhysicalType::Struct => Self::Record(Box::new(RecordWriter::new(
                    declaration,
                    row_count,
                    nulls,
                    capacity,
                )?)),
                PhysicalType::Bytes => {
                    let mut data = BinaryBuilder::with_capacity(capacity, 0);
                    data.append_nulls(nulls);
                    Self::Bytes(Box::new(data))
                }
                PhysicalType::I32 => allocate!(I32),
                PhysicalType::I64 => allocate!(I64),
                PhysicalType::I128 => allocate!(I128),
                PhysicalType::I256 => allocate!(I256),
                PhysicalType::U16 => allocate!(U16),
                PhysicalType::U32 => allocate!(U32),
                PhysicalType::U64 => allocate!(U64),
                PhysicalType::F32 => allocate!(F32),
                PhysicalType::F64 => allocate!(F64),
            },
        )
    }

    fn append(
        &mut self,
        row_count: usize,
        declaration: &LogicalType,
        value: ScalarValueView<'_>,
    ) -> Result<(), Error> {
        if let Self::Nulls(nulls) = self {
            let capacity = row_count.min(64).max(*nulls + 1);
            let mut data = Self::start(declaration, row_count, *nulls, capacity)?;
            data.append_value(declaration, value)?;
            *self = data;
            Ok(())
        } else {
            self.append_value(declaration, value)
        }
    }

    fn append_value(
        &mut self,
        declaration: &LogicalType,
        value: ScalarValueView<'_>,
    ) -> Result<(), Error> {
        use ScalarValueView as View;
        // Validate before touching either the values or the validity buffer.
        macro_rules! push {
            ($data:ident, $mask:ident, $encoded:expr) => {{
                let encoded = $encoded;
                $mask.append($data.len(), !value.is_null());
                $data.push(encoded);
            }};
        }
        macro_rules! coefficient {
            ($decimal:ident, $arrow:ty, $read:ident) => {{
                let (precision, scale) = declaration.decimal_parts().ok_or(Error::TypeMismatch)?;
                let n = $decimal
                    .$read(scale)
                    .and_then(|n| n.try_into().ok())
                    .ok_or(Error::TypeMismatch)?;
                if !<$arrow>::is_valid_decimal_precision(n, precision) {
                    return Err(Error::TypeMismatch);
                }
                n
            }};
        }
        match self {
            Self::I32(data, mask) => push!(
                data,
                mask,
                match value {
                    View::Temporal { value, .. } => value.encoded() as i32,
                    View::Decimal { value, .. } =>
                        coefficient!(value, Decimal32Type, coefficient_128),
                    View::Null(_) => 0,
                    _ => return Err(Error::TypeMismatch),
                }
            ),
            Self::I64(data, mask) => push!(
                data,
                mask,
                match value {
                    View::Signed { value, .. } => value,
                    View::Temporal { value, .. } => value.encoded(),
                    View::Decimal { value, .. } =>
                        coefficient!(value, Decimal64Type, coefficient_128),
                    View::Null(_) => 0,
                    _ => return Err(Error::TypeMismatch),
                }
            ),
            Self::I128(data, mask) => push!(
                data,
                mask,
                match value {
                    View::Decimal { value, .. } =>
                        coefficient!(value, Decimal128Type, coefficient_128),
                    View::Null(_) => 0,
                    _ => return Err(Error::TypeMismatch),
                }
            ),
            Self::I256(data, mask) => push!(
                data,
                mask,
                match value {
                    View::Decimal { value, .. } =>
                        coefficient!(value, Decimal256Type, coefficient_256),
                    View::Null(_) => i256::ZERO,
                    _ => return Err(Error::TypeMismatch),
                }
            ),
            Self::U16(data, mask) => push!(
                data,
                mask,
                match value {
                    View::Temporal { value, .. } => value.encoded() as u16,
                    View::Enum { index, .. } => index,
                    View::Null(_) => 0,
                    _ => return Err(Error::TypeMismatch),
                }
            ),
            Self::U32(data, mask) => push!(
                data,
                mask,
                match value {
                    View::NamedEnum { member, .. } => member.0,
                    View::Null(_) => 0,
                    _ => return Err(Error::TypeMismatch),
                }
            ),
            Self::U64(data, mask) => push!(
                data,
                mask,
                match value {
                    View::Unsigned { value, .. }
                    | View::Bit { value, .. }
                    | View::Set { mask: value, .. } => value,
                    View::Null(_) => 0,
                    _ => return Err(Error::TypeMismatch),
                }
            ),
            Self::F32(data, mask) => push!(
                data,
                mask,
                match value {
                    View::Float32 { value, .. } => value,
                    View::Null(_) => 0.0,
                    _ => return Err(Error::TypeMismatch),
                }
            ),
            Self::F64(data, mask) => push!(
                data,
                mask,
                match value {
                    View::Float64 { value, .. } => value,
                    View::Null(_) => 0.0,
                    _ => return Err(Error::TypeMismatch),
                }
            ),
            Self::Record(record) => record.append(value)?,
            Self::Bytes(data) => match value {
                View::Null(_) => data.append_null(),
                View::Decimal { value, .. } if declaration.is_dynamic_numeric() => {
                    let bytes = value.encode_dynamic().ok_or(Error::TypeMismatch)?;
                    if bytes.len() > i32::MAX as usize - data.values_slice().len() {
                        return Err(Error::TypeMismatch);
                    }
                    data.append_value(bytes);
                }
                View::Binary { bytes, .. }
                | View::Text { bytes, .. }
                | View::Json(bytes)
                | View::Geometry(bytes) => {
                    ScalarValue::validate_bytes(declaration, bytes)?;
                    if bytes.len() > i32::MAX as usize - data.values_slice().len() {
                        return Err(Error::TypeMismatch);
                    }
                    data.append_value(bytes);
                }
                _ => return Err(Error::TypeMismatch),
            },
            Self::Single(_) | Self::Nulls(_) => return Err(Error::InvalidRow),
        }
        Ok(())
    }
}

pub type I64Output<'a> = NumericOutput<'a, i64>;

pub struct NumericOutput<'a, T> {
    pub values: &'a mut [T],
    validity: &'a mut Validity,
}

impl<T> NumericOutput<'_, T> {
    pub fn set_valid(&mut self, row_index: usize, valid: bool) -> Result<(), Error> {
        if row_index >= self.values.len() {
            return Err(Error::InvalidRow);
        }
        if !valid || self.validity.0.is_some() {
            self.validity
                .fill(self.values.len())
                .set_bit(row_index, valid);
        }
        Ok(())
    }
}

impl DataChunkWriter {
    pub fn new(row_count: usize, column_count: usize) -> Self {
        Self::with_types(row_count, std::iter::repeat_n(None, column_count))
    }

    /// Keep the inline declaration until the first non-null write. Forwarded,
    /// constant and all-null columns never allocate a payload buffer.
    pub fn with_types<'a>(
        row_count: usize,
        types: impl Iterator<Item = Option<&'a LogicalType>>,
    ) -> Self {
        let columns = types
            .map(|logical_type| {
                Output::Write(VectorWriter {
                    row_count,
                    values: ColumnBuffer::Nulls(0),
                    declaration: logical_type.cloned(),
                })
            })
            .collect();
        Self { row_count, columns }
    }

    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    pub fn column(&mut self, column_index: usize) -> Result<&mut VectorWriter, Error> {
        match self
            .columns
            .get_mut(column_index)
            .ok_or(Error::MissingInput)?
        {
            Output::Write(writer) => Ok(writer),
            Output::Ready(_) => Err(Error::InvalidRow),
        }
    }

    pub fn attach(&mut self, column_index: usize, column: Vector) -> Result<(), Error> {
        if column.row_count() != self.row_count || self.column(column_index)?.written() != 0 {
            return Err(Error::InvalidRow);
        }
        if self
            .column(column_index)?
            .logical_type()
            .is_some_and(|t| t != column.logical_type())
        {
            return Err(Error::TypeMismatch);
        }
        self.columns[column_index] = Output::Ready(column);
        Ok(())
    }

    pub fn forward(&mut self, out: usize, input: &DataChunk, src: usize) -> Result<(), Error> {
        self.attach(out, input.column(src)?.clone())
    }

    pub fn finish(self) -> Result<DataChunk, Error> {
        let row_count = self.row_count;
        self.finish_rows(row_count)
    }

    /// Seal a short read when the cursor reaches EOF before the requested capacity.
    pub fn finish_rows(self, row_count: usize) -> Result<DataChunk, Error> {
        if row_count > self.row_count {
            return Err(Error::InvalidRow);
        }
        let columns = self
            .columns
            .into_iter()
            .map(|out| {
                let mut column = match out {
                    Output::Write(writer) if writer.written() < row_count => {
                        return Err(Error::InvalidRow)
                    }
                    Output::Write(writer) => writer.finish()?,
                    Output::Ready(column) => column,
                };
                if column.row_count() != row_count {
                    column.slice(0, row_count)?;
                }
                Ok(column)
            })
            .collect::<Result<_, _>>()?;
        Ok(DataChunk { row_count, columns })
    }
}

macro_rules! numeric_output {
    ($method:ident, $native_type:ty, $kind:ident) => {
        /// Borrow an exclusive initialized output. The kernel marks SQL NULLs with set_valid.
        pub fn $method(&mut self) -> Option<NumericOutput<'_, $native_type>> {
            if !matches!(self.values, ColumnBuffer::Nulls(0)) {
                return None;
            }
            // A raw slice cannot enforce a narrower integer or unsigned
            // float declaration on each store. Use checked writes for those.
            let declaration = self.declaration.get_or_insert(LogicalType::$kind);
            if declaration != &LogicalType::$kind {
                return None;
            }
            self.values = ColumnBuffer::$kind(
                vec![<$native_type>::default(); self.row_count],
                Validity::default(),
            );
            let ColumnBuffer::$kind(values, validity) = &mut self.values else {
                unreachable!()
            };
            Some(NumericOutput { values, validity })
        }
    };
}

impl VectorWriter {
    fn written(&self) -> usize {
        match &self.values {
            ColumnBuffer::Nulls(n) => *n,
            ColumnBuffer::Bytes(data) => data.len(),
            ColumnBuffer::Record(record) => record.rows,
            ColumnBuffer::I32(data, _) => data.len(),
            ColumnBuffer::I64(data, _) => data.len(),
            ColumnBuffer::I128(data, _) => data.len(),
            ColumnBuffer::I256(data, _) => data.len(),
            ColumnBuffer::U16(data, _) => data.len(),
            ColumnBuffer::U32(data, _) => data.len(),
            ColumnBuffer::U64(data, _) => data.len(),
            ColumnBuffer::F32(data, _) => data.len(),
            ColumnBuffer::F64(data, _) => data.len(),
            ColumnBuffer::Single(_) => 1,
        }
    }

    pub fn logical_type(&self) -> Option<&LogicalType> {
        self.declaration.as_ref()
    }

    pub fn set(&mut self, row_index: usize, value: ScalarValue) -> Result<(), Error> {
        if self.row_count == 1
            && row_index == 0
            && self.written() == 0
            && matches!(
                value.view(),
                ScalarValueView::Text { .. }
                    | ScalarValueView::Binary { .. }
                    | ScalarValueView::Json(_)
                    | ScalarValueView::Geometry(_)
            )
        {
            let t = self
                .declaration
                .get_or_insert_with(|| value.to_logical_type());
            let value = value.with_type(t)?;
            if let ScalarValueView::Text { bytes, .. } | ScalarValueView::Binary { bytes, .. } =
                value.view()
            {
                ScalarValue::validate_bytes(t, bytes)?;
            }
            self.values = ColumnBuffer::Single(value);
            return Ok(());
        }
        self.set_view(row_index, value.view())
    }

    /// Append in logical order. A borrowed cursor may advance after this call.
    pub fn set_view(&mut self, row_index: usize, value: ScalarValueView<'_>) -> Result<(), Error> {
        if row_index != self.written() || row_index >= self.row_count {
            return Err(Error::InvalidRow);
        }
        if self.declaration.is_none() && value.value_kind() != types::ValueKind::Null {
            self.declaration = Some(value.to_logical_type());
        }
        if let ColumnBuffer::Nulls(n) = &mut self.values {
            if value.is_null() {
                *n += 1;
                return Ok(());
            }
        }
        let declaration = self.declaration.as_ref().ok_or(Error::TypeMismatch)?;
        let converted;
        let value = if value.is_null()
            || value.matches_declaration(declaration)
            || (declaration.value_kind() == types::ValueKind::Decimal
                && matches!(value, ScalarValueView::Decimal { .. }))
        {
            value
        } else {
            converted = value.into_owned().with_type(declaration)?;
            converted.view()
        };
        self.values.append(self.row_count, declaration, value)
    }

    pub fn set_named_enum(
        &mut self,
        row_index: usize,
        member: types::postgres::Oid,
    ) -> Result<(), Error> {
        if row_index != self.written() || row_index >= self.row_count {
            return Err(Error::InvalidRow);
        }
        let t = self.declaration.as_ref().ok_or(Error::TypeMismatch)?;
        let value = ScalarValueView::named_enum(t, member)?;
        self.values.append(self.row_count, t, value)
    }

    pub fn set_i64(&mut self, row_index: usize, value: i64) -> Result<(), Error> {
        self.set(row_index, ScalarValue::bigint(value))
    }
    pub fn set_null(&mut self, row_index: usize) -> Result<(), Error> {
        self.set(row_index, ScalarValue::NULL)
    }
    pub fn set_bytes(&mut self, row_index: usize, value: &[u8]) -> Result<(), Error> {
        let Some(declaration) = self.declaration.as_ref() else {
            return self.set(row_index, ScalarValue::binary(value.into()));
        };
        if declaration.physical_type() != Some(PhysicalType::Bytes)
            || declaration.value_kind() == types::ValueKind::Decimal
        {
            return Err(Error::TypeMismatch);
        }
        if row_index != self.written() || row_index >= self.row_count {
            return Err(Error::InvalidRow);
        }
        self.values.append(
            self.row_count,
            declaration,
            ScalarValueView::from_bytes(declaration, value),
        )
    }

    numeric_output!(i64_output, i64, I64);
    numeric_output!(u64_output, u64, U64);
    numeric_output!(f32_output, f32, F32);
    numeric_output!(f64_output, f64, F64);

    fn finish(self) -> Result<Vector, Error> {
        let row_count = self.written();
        let declaration = self.declaration.unwrap_or(LogicalType::NULL);
        let decimal = declaration.decimal_parts();
        macro_rules! decimal_array {
            ($array:ty, $data:ident, $mask:ident) => {{
                let (precision, scale) = decimal.ok_or(Error::TypeMismatch)?;
                Arc::new(
                    PrimitiveArray::<$array>::new($data.into(), $mask.build())
                        .with_precision_and_scale(precision, scale as i8)
                        .map_err(|_| Error::TypeMismatch)?,
                )
            }};
        }
        let array: ArrayRef = match self.values {
            ColumnBuffer::Nulls(_) => {
                return Ok(Vector::constant(ScalarValue::null(declaration), row_count))
            }
            ColumnBuffer::Single(value) => return Ok(Vector::constant(value, row_count)),
            ColumnBuffer::Record(record) => return record.finish(&declaration),
            ColumnBuffer::Bytes(mut data) => Arc::new(data.finish()),
            ColumnBuffer::I32(data, mask) if decimal.is_some() => {
                decimal_array!(Decimal32Type, data, mask)
            }
            ColumnBuffer::I64(data, mask) if decimal.is_some() => {
                decimal_array!(Decimal64Type, data, mask)
            }
            ColumnBuffer::I128(data, mask) => decimal_array!(Decimal128Type, data, mask),
            ColumnBuffer::I256(data, mask) => decimal_array!(Decimal256Type, data, mask),
            ColumnBuffer::I32(data, mask) => Arc::new(Int32Array::new(data.into(), mask.build())),
            ColumnBuffer::I64(data, mask) => Arc::new(Int64Array::new(data.into(), mask.build())),
            ColumnBuffer::U16(data, mask) => Arc::new(UInt16Array::new(data.into(), mask.build())),
            ColumnBuffer::U32(data, mask) => Arc::new(UInt32Array::new(data.into(), mask.build())),
            ColumnBuffer::U64(data, mask) => Arc::new(UInt64Array::new(data.into(), mask.build())),
            ColumnBuffer::F32(data, mask) => Arc::new(Float32Array::new(data.into(), mask.build())),
            ColumnBuffer::F64(data, mask) => Arc::new(Float64Array::new(data.into(), mask.build())),
        };
        Vector::flat(declaration, array, row_count)
    }
}
