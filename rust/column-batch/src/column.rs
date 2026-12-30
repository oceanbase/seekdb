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

use crate::{ArrayRef, BatchError, BufferWriter, DataChunk, RowSet, Vector, VectorCache, MAX_ROWS};
use arrow_array::{
    Array, BinaryArray, BooleanArray, Float32Array, Float64Array, Int16Array, Int32Array,
    Int64Array, LargeBinaryArray, NullArray, StructArray, UInt32Array,
};
use arrow_buffer::{BooleanBuffer, NullBuffer, OffsetBuffer, ScalarBuffer};
use arrow_schema::{DataType, Field, Fields};
use sql_types::{Oid, SqlType};
use std::sync::Arc;
use values::{Error, ScalarValue};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Null,
    Bool,
    Signed16,
    Signed32,
    Signed64,
    Float32,
    Float64,
    Enum,
    StoredBytes { large: bool },
    Bytes { large: bool },
    Numeric,
    Record,
}

impl Encoding {
    fn for_type(declaration: &SqlType) -> Result<Self, Error> {
        // Some catalog declarations (e.g. arrays of named ranges) only
        // have type metadata. Carry their typed NULLs in a NullArray.
        // The writer rejects every non-null value for this encoding.
        if !declaration.supports_projection() {
            return Ok(Self::Null);
        }
        let ty = declaration.base_type();
        let large = || {
            ty.max_bytes()
                .is_none_or(|bytes| u64::from(bytes) * MAX_ROWS as u64 > i32::MAX as u64)
        };
        Ok(match ty.oid() {
            _ if ty.is_null() => Self::Null,
            Oid::BOOL => Self::Bool,
            Oid::INT2 => Self::Signed16,
            Oid::INT4 => Self::Signed32,
            Oid::FLOAT4 => Self::Float32,
            Oid::FLOAT8 => Self::Float64,
            Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::BYTEA => {
                Self::StoredBytes { large: large() }
            }
            _ if ty.is_integer() => Self::Signed64,
            _ if ty.is_named_enum() => Self::Enum,
            _ if ty.is_decimal() => Self::Numeric,
            // Any type that can carry a runtime layout uses tagged bytes.
            Oid::CHAR
            | Oid::NAME
            | Oid::BIT
            | Oid::VARBIT
            | Oid::UUID
            | Oid::MACADDR
            | Oid::MACADDR8 => Self::Bytes { large: large() },
            _ => Self::Record,
        })
    }

    fn offset_width(self) -> usize {
        match self {
            Self::StoredBytes { large: false } | Self::Bytes { large: false } => 4,
            Self::StoredBytes { large: true }
            | Self::Bytes { large: true }
            | Self::Numeric
            | Self::Record => 8,
            _ => 0,
        }
    }

    fn fixed_width(self) -> usize {
        match self {
            Self::Signed16 => 2,
            Self::Signed32 | Self::Float32 | Self::Enum => 4,
            Self::Signed64 | Self::Float64 => 8,
            _ => 0,
        }
    }

    fn binary_type(self) -> DataType {
        if self.offset_width() == 4 {
            DataType::Binary
        } else {
            DataType::LargeBinary
        }
    }

    fn stored_fields(self) -> Fields {
        // Only the offset width changes the physical fields. Reuse the
        // immutable Arrow metadata on sealing and on every edge check.
        static SMALL: std::sync::OnceLock<Fields> = std::sync::OnceLock::new();
        static LARGE: std::sync::OnceLock<Fields> = std::sync::OnceLock::new();
        let fields = if self.offset_width() == 4 {
            &SMALL
        } else {
            &LARGE
        };
        fields
            .get_or_init(|| {
                vec![
                    Field::new("value", self.binary_type(), false),
                    Field::new("storage", DataType::Int32, false),
                ]
                .into()
            })
            .clone()
    }

    fn data_type(self) -> DataType {
        match self {
            Self::Null => DataType::Null,
            Self::Bool => DataType::Boolean,
            Self::Signed16 => DataType::Int16,
            Self::Signed32 => DataType::Int32,
            Self::Signed64 => DataType::Int64,
            Self::Float32 => DataType::Float32,
            Self::Float64 => DataType::Float64,
            Self::Enum => DataType::UInt32,
            Self::StoredBytes { .. } => DataType::Struct(self.stored_fields()),
            _ => self.binary_type(),
        }
    }
}

pub fn arrow_data_type(declaration: &SqlType) -> Result<DataType, Error> {
    Encoding::for_type(declaration).map(Encoding::data_type)
}

impl values::ColumnBytes for BufferWriter {
    type Failure = BatchError;

    fn append_bytes(&mut self, bytes: &[u8]) -> Result<(), Self::Failure> {
        self.extend(bytes)
    }

    fn written(&mut self) -> &mut [u8] {
        self.bytes_mut()
    }
}

/// A variable output can temporarily lend its unpublished content buffer
/// to a synchronous producer. The producer can only append to the prefix.
pub struct Content {
    values: BufferWriter,
    start: usize,
    owner: Arc<()>,
}

impl Content {
    pub fn append(&mut self, bytes: &[u8]) -> Result<(), BatchError> {
        self.values.extend(bytes)
    }
}

/// A column being built in physical row order. Gaps, including any trailing
/// unselected rows, are initialized as SQL NULL before the Arrow array is sealed.
pub struct ColumnWriter<'a> {
    declaration: &'a SqlType,
    encoding: Encoding,
    capacity: usize,
    len: usize,
    nullable: bool,
    failure: Option<BatchError>,
    pending: Option<Arc<()>>,
    destinations: Option<RowSet>,
    produced: usize,
    validity: BufferWriter,
    values: BufferWriter,
    offsets: Option<BufferWriter>,
    storage: Option<BufferWriter>,
    prefix: super::cache::Prefix,
}

impl<'a> ColumnWriter<'a> {
    pub fn new(
        declaration: &'a SqlType,
        capacity: usize,
        cache: &VectorCache,
    ) -> Result<Self, BatchError> {
        if capacity > MAX_ROWS {
            return Err(Error::InvalidRow.into());
        }
        let encoding = Encoding::for_type(declaration)?;
        let bitmap_len = capacity.div_ceil(8);
        let mut validity = cache.borrow(bitmap_len)?;
        validity.resize(bitmap_len)?;
        let mut values = cache.borrow(if encoding == Encoding::Bool {
            bitmap_len
        } else {
            capacity * encoding.fixed_width()
        })?;
        if encoding == Encoding::Bool {
            values.resize(bitmap_len)?;
        }
        let offsets = if encoding.offset_width() > 0 {
            let mut offsets = cache.borrow((capacity + 1) * encoding.offset_width())?;
            offsets.resize(encoding.offset_width())?;
            Some(offsets)
        } else {
            None
        };
        let storage = matches!(encoding, Encoding::StoredBytes { .. })
            .then(|| cache.borrow(capacity * 4))
            .transpose()?;
        Ok(Self {
            declaration,
            encoding,
            capacity,
            len: 0,
            nullable: false,
            failure: None,
            pending: None,
            destinations: None,
            produced: 0,
            validity,
            values,
            offsets,
            storage,
            prefix: Default::default(),
        })
    }

    /// Assign the logical outputs of a call to immutable physical positions.
    /// A dense call can use RowSet::All with capacity equal to its row count.
    pub fn for_rows(
        declaration: &'a SqlType,
        capacity: usize,
        destinations: RowSet,
        cache: &VectorCache,
    ) -> Result<Self, BatchError> {
        if !DataChunk::valid_rows(&destinations, capacity) {
            return Err(Error::InvalidRow.into());
        }
        let mut writer = Self::new(declaration, capacity, cache)?;
        writer.destinations = Some(destinations);
        Ok(writer)
    }

    pub fn sql_type(&self) -> &'a SqlType {
        self.declaration
    }

    pub fn append_at(&mut self, index: usize, value: &ScalarValue) -> Result<(), BatchError> {
        self.write(self.destinations.is_none().then_some(index), value)
    }

    pub fn append(&mut self, value: &ScalarValue) -> Result<(), BatchError> {
        let index = match &self.destinations {
            Some(rows) => rows.position(self.produced, self.capacity),
            None => Some(self.len),
        };
        self.write(index, value)
    }

    /// A compact copy stays within the same SQL declaration. Borrow
    /// large fields directly from the source until the append completes.
    pub(super) fn append_from(&mut self, vector: &Vector, index: usize) -> Result<(), BatchError> {
        if let Vector::Array(array) = vector {
            if matches!(
                self.encoding,
                Encoding::Bytes { .. } | Encoding::StoredBytes { .. }
            ) {
                if self.len >= self.capacity || index >= array.len() {
                    return Err(Error::InvalidRow.into());
                }
                if array.is_null(index) {
                    return self.append(&ScalarValue::NULL);
                }
                let (bytes, width) = byte_field(array.as_ref(), index, self.encoding)?;
                ScalarValue::validate_bytes(self.declaration.base_type(), bytes)?;
                self.prefix.resume(&mut self.values);
                self.values
                    .append_bytes(bytes, self.capacity - self.len - 1)?;
                self.validity.bytes_mut()[self.len / 8] |= 1 << (self.len % 8);
                self.finish_value(width, self.values.len())?;
                self.suspend_prefix();
                self.produced += 1;
                return Ok(());
            }
        }
        self.append(&vector.read(self.declaration, index)?)
    }

    fn write(&mut self, index: Option<usize>, value: &ScalarValue) -> Result<(), BatchError> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let Some(index) = index.filter(|&index| index >= self.len && index < self.capacity) else {
            let error = BatchError::Value(Error::InvalidRow);
            self.failure = Some(error);
            return Err(error);
        };
        self.prefix.resume(&mut self.values);
        let result = self.fill_to(index).and_then(|_| self.push(value));
        self.failure = result.err();
        if result.is_ok() {
            self.suspend_prefix();
            self.produced += 1;
        }
        result
    }

    fn suspend_prefix(&mut self) {
        if self.offsets.is_some() {
            self.prefix.suspend(&mut self.values);
        }
    }

    fn fill_to(&mut self, index: usize) -> Result<(), BatchError> {
        while self.len < index {
            self.push(&ScalarValue::NULL)?;
        }
        Ok(())
    }

    fn push(&mut self, value: &ScalarValue) -> Result<(), BatchError> {
        if self.len >= self.capacity {
            return Err(Error::InvalidRow.into());
        }
        if value.is_null() {
            self.nullable = true;
            self.values.extend(&[0; 8][..self.encoding.fixed_width()])?;
        } else {
            value.validate_type(self.declaration)?;
            match self.encoding {
                Encoding::Null => return Err(Error::TypeMismatch.into()),
                Encoding::Signed16 => self.values.extend(&(signed(value)? as i16).to_ne_bytes())?,
                Encoding::Signed32 => self.values.extend(&(signed(value)? as i32).to_ne_bytes())?,
                Encoding::Signed64 => self.values.extend(&signed(value)?.to_ne_bytes())?,
                Encoding::Enum => self.values.extend(
                    &value
                        .enum_member()
                        .ok_or(Error::TypeMismatch)?
                        .0
                        .to_ne_bytes(),
                )?,
                Encoding::Float32 => self.values.extend(&float32(value)?.to_ne_bytes())?,
                Encoding::Float64 => self
                    .values
                    .extend(&value.as_float()?.ok_or(Error::TypeMismatch)?.to_ne_bytes())?,
                Encoding::Bool => {
                    if signed(value)? != 0 {
                        let index = self.len;
                        self.values.bytes_mut()[index / 8] |= 1 << (index % 8);
                    }
                }
                Encoding::Bytes { .. } | Encoding::StoredBytes { .. } => {
                    // The last position cannot use any speculative capacity.
                    let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
                    self.values
                        .append_bytes(bytes, self.capacity - self.len - 1)?;
                }
                Encoding::Numeric => value.encode_column_numeric(&mut self.values)?,
                Encoding::Record => value.encode_column_record(&mut self.values)?,
            }
            self.validity.bytes_mut()[self.len / 8] |= 1 << (self.len % 8);
        }
        self.finish_value(value.column_storage_width(), self.values.len())
    }

    fn finish_value(&mut self, width: i32, position: usize) -> Result<(), BatchError> {
        if let Some(storage) = &mut self.storage {
            storage.extend(&width.to_ne_bytes())?;
        }
        if let Some(offsets) = &mut self.offsets {
            if self.encoding.offset_width() == 4 {
                offsets.extend(
                    &i32::try_from(position)
                        .map_err(|_| BatchError::CapacityOverflow)?
                        .to_ne_bytes(),
                )?;
            } else {
                offsets.extend(
                    &i64::try_from(position)
                        .map_err(|_| BatchError::CapacityOverflow)?
                        .to_ne_bytes(),
                )?;
            }
        }
        self.len += 1;
        if self.len == self.capacity && self.offsets.is_some() {
            self.values.trim_spare()?;
        }
        Ok(())
    }

    /// While detached the writer cannot accept values or be published.
    /// Dropping a failed producer therefore discards this whole column.
    pub fn take_content(&mut self) -> Result<Content, BatchError> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if !matches!(self.encoding, Encoding::StoredBytes { .. }) {
            return Err(Error::TypeMismatch.into());
        }
        self.prefix.resume(&mut self.values);
        let owner = Arc::new(());
        self.pending = Some(owner.clone());
        self.failure = Some(BatchError::Closed);
        Ok(Content {
            start: self.values.len(),
            values: self.values.take(),
            owner,
        })
    }

    pub fn commit_content(
        &mut self,
        content: Content,
        lengths: impl IntoIterator<Item = Option<usize>>,
    ) -> Result<(), BatchError> {
        if !self
            .pending
            .take()
            .is_some_and(|owner| Arc::ptr_eq(&owner, &content.owner))
        {
            return Err(Error::InvalidRow.into());
        }
        let mut offset = content.start;
        self.values = content.values;
        for length in lengths {
            let position = match &self.destinations {
                Some(rows) => rows
                    .position(self.produced, self.capacity)
                    .ok_or(Error::InvalidRow)?,
                None => self.len,
            };
            if position >= self.capacity || position < self.len {
                return Err(Error::InvalidRow.into());
            }
            while self.len < position {
                self.nullable = true;
                self.finish_value(0, offset)?;
            }
            if let Some(bytes) = length {
                let end = offset
                    .checked_add(bytes)
                    .ok_or(BatchError::CapacityOverflow)?;
                let payload = self
                    .values
                    .as_ref()
                    .get(offset..end)
                    .ok_or(Error::InvalidRow)?;
                ScalarValue::validate_bytes(self.declaration.base_type(), payload)?;
                self.validity.bytes_mut()[self.len / 8] |= 1 << (self.len % 8);
                offset = end;
            } else {
                self.nullable = true;
            }
            self.finish_value(0, offset)?;
            self.produced += 1;
        }
        if offset != self.values.len() {
            return Err(Error::InvalidRow.into());
        }
        self.failure = None;
        self.suspend_prefix();
        Ok(())
    }

    pub fn seal(mut self) -> Result<Vector, BatchError> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        self.prefix.resume(&mut self.values);
        self.fill_to(self.capacity)?;
        self.seal_written()
    }

    /// Logical output bytes. Filling holes before a resumed selection
    /// does not consume the next batch's delivery target.
    pub fn bytes_written(&self) -> usize {
        self.bytes_for(self.produced)
    }

    // Detaching an alias allocates the entire fixed region. Only the
    // data portion of a variable-length buffer grows as rows arrive.
    pub(super) fn detached_bytes(&self) -> usize {
        self.bytes_for(self.capacity)
    }

    fn bytes_for(&self, rows: usize) -> usize {
        let bitmap = rows.div_ceil(8);
        let data = if self.offsets.is_some() {
            self.values.len() + self.prefix.len() + (rows + 1) * self.encoding.offset_width()
        } else if self.encoding == Encoding::Bool {
            bitmap
        } else {
            rows * self.encoding.fixed_width()
        };
        data + bitmap + self.storage.as_ref().map_or(0, |_| 4 * rows)
    }

    pub fn seal_written(self) -> Result<Vector, BatchError> {
        self.finish(false)
    }

    /// A retained cursor prefix can outlive an arbitrary number of later
    /// pulls. Release unused fixed regions before lending it to Arrow.
    pub(super) fn seal_retained(self) -> Result<Vector, BatchError> {
        self.finish(true)
    }

    fn finish(mut self, retain: bool) -> Result<Vector, BatchError> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if self.destinations.as_ref().is_some_and(|rows| {
            self.produced != rows.len(self.capacity) || self.len != self.capacity
        }) {
            return Err(Error::InvalidRow.into());
        }
        self.prefix.resume(&mut self.values);
        self.validity.resize(self.len.div_ceil(8))?;
        if self.encoding == Encoding::Bool {
            self.values.resize(self.len.div_ceil(8))?;
        } else if self.offsets.is_some() {
            self.values.trim_spare()?;
        }
        if retain && self.len < self.capacity {
            if self.nullable {
                self.validity.trim_spare()?;
            }
            if let Some(offsets) = &mut self.offsets {
                offsets.trim_spare()?;
            } else {
                self.values.trim_spare()?;
            }
            if let Some(storage) = &mut self.storage {
                storage.trim_spare()?;
            }
        }
        let Self {
            len,
            encoding,
            nullable,
            validity,
            values,
            offsets,
            storage,
            ..
        } = self;
        let nulls = nullable.then(|| NullBuffer::new(BooleanBuffer::new(validity.seal(), 0, len)));
        let values = values.seal();
        macro_rules! primitive {
            ($array:ident) => {
                Arc::new($array::new(ScalarBuffer::new(values, 0, len), nulls))
            };
        }
        let array: ArrayRef = match encoding {
            Encoding::Null => Arc::new(NullArray::new(len)),
            Encoding::Bool => {
                Arc::new(BooleanArray::new(BooleanBuffer::new(values, 0, len), nulls))
            }
            Encoding::Signed16 => primitive!(Int16Array),
            Encoding::Signed32 => primitive!(Int32Array),
            Encoding::Signed64 => primitive!(Int64Array),
            Encoding::Float32 => primitive!(Float32Array),
            Encoding::Float64 => primitive!(Float64Array),
            Encoding::Enum => primitive!(UInt32Array),
            _ => {
                let offsets = offsets.ok_or(Error::InvalidRow)?.seal();
                let (value_nulls, parent_nulls) = if storage.is_some() {
                    (None, nulls)
                } else {
                    (nulls, None)
                };
                let value: ArrayRef = if encoding.offset_width() == 4 {
                    Arc::new(
                        BinaryArray::try_new(
                            OffsetBuffer::new(ScalarBuffer::new(offsets, 0, len + 1)),
                            values,
                            value_nulls,
                        )
                        .map_err(|_| Error::InvalidRow)?,
                    )
                } else {
                    Arc::new(
                        LargeBinaryArray::try_new(
                            OffsetBuffer::new(ScalarBuffer::new(offsets, 0, len + 1)),
                            values,
                            value_nulls,
                        )
                        .map_err(|_| Error::InvalidRow)?,
                    )
                };
                match storage {
                    None => value,
                    Some(storage) => {
                        let storage = Arc::new(Int32Array::new(
                            ScalarBuffer::new(storage.seal(), 0, len),
                            None,
                        ));
                        Arc::new(
                            StructArray::try_new(
                                encoding.stored_fields(),
                                vec![value, storage],
                                parent_nulls,
                            )
                            .map_err(|_| Error::InvalidRow)?,
                        )
                    }
                }
            }
        };
        Ok(Vector::Array(array))
    }
}

fn signed(value: &ScalarValue) -> Result<i64, Error> {
    value.as_i64()?.ok_or(Error::TypeMismatch)
}

fn float32(value: &ScalarValue) -> Result<f32, Error> {
    match value.view(&Oid::FLOAT4.sql_type())? {
        values::ScalarValueView::Float32 { value, .. } => Ok(value),
        _ => Err(Error::TypeMismatch),
    }
}

fn downcast<T: Array + 'static>(array: &dyn Array) -> Result<&T, Error> {
    array.as_any().downcast_ref().ok_or(Error::TypeMismatch)
}

fn binary(array: &dyn Array, index: usize, encoding: Encoding) -> Result<&[u8], Error> {
    if encoding.offset_width() == 4 {
        Ok(downcast::<BinaryArray>(array)?.value(index))
    } else {
        Ok(downcast::<LargeBinaryArray>(array)?.value(index))
    }
}

fn byte_field(array: &dyn Array, index: usize, encoding: Encoding) -> Result<(&[u8], i32), Error> {
    if matches!(encoding, Encoding::StoredBytes { .. }) {
        let [value, storage] = downcast::<StructArray>(array)?.columns() else {
            return Err(Error::InvalidRow);
        };
        let width = downcast::<Int32Array>(storage.as_ref())?.value(index);
        if width == i32::MIN {
            return Err(Error::InvalidRow);
        }
        Ok((binary(value.as_ref(), index, encoding)?, width))
    } else {
        Ok((binary(array, index, encoding)?, 0))
    }
}

pub(super) fn bytes<'a>(
    array: &'a dyn Array,
    declaration: &SqlType,
    index: usize,
) -> Result<Option<&'a [u8]>, Error> {
    if index >= array.len() {
        return Err(Error::InvalidRow);
    }
    if array.data_type() == &DataType::Null || array.is_null(index) {
        return Ok(None);
    }
    let encoding = Encoding::for_type(declaration)?;
    match encoding {
        Encoding::StoredBytes { .. } | Encoding::Bytes { .. } => {
            byte_field(array, index, encoding).map(|(value, _)| Some(value))
        }
        Encoding::Record => {
            ScalarValue::column_record_payload(declaration, binary(array, index, encoding)?)
                .map(Some)
        }
        _ => Err(Error::TypeMismatch),
    }
}

pub(super) fn read(
    array: &dyn Array,
    declaration: &SqlType,
    index: usize,
) -> Result<ScalarValue, Error> {
    if index >= array.len() {
        return Err(Error::InvalidRow);
    }
    if array.data_type() == &DataType::Null || array.is_null(index) {
        return Ok(ScalarValue::NULL);
    }
    let encoding = Encoding::for_type(declaration)?;
    Ok(match encoding {
        Encoding::Null => return Err(Error::TypeMismatch),
        Encoding::Bool => ScalarValue::boolean(downcast::<BooleanArray>(array)?.value(index)),
        Encoding::Signed16 => ScalarValue::smallint(downcast::<Int16Array>(array)?.value(index)),
        Encoding::Signed32 => ScalarValue::integer(downcast::<Int32Array>(array)?.value(index)),
        Encoding::Signed64 => ScalarValue::bigint(downcast::<Int64Array>(array)?.value(index)),
        Encoding::Float32 => ScalarValue::float(downcast::<Float32Array>(array)?.value(index)),
        Encoding::Float64 => ScalarValue::double(downcast::<Float64Array>(array)?.value(index)),
        Encoding::Enum => ScalarValue::named_enum(
            declaration.base_type(),
            Oid(downcast::<UInt32Array>(array)?.value(index)),
        )?,
        Encoding::StoredBytes { .. } | Encoding::Bytes { .. } => {
            let (value, width) = byte_field(array, index, encoding)?;
            ScalarValue::from_column_bytes(declaration, value, width)?
        }
        Encoding::Numeric => {
            ScalarValue::decode_column_numeric(declaration, binary(array, index, encoding)?)?
        }
        Encoding::Record => {
            ScalarValue::decode_column_record(declaration, binary(array, index, encoding)?)?
        }
    })
}
