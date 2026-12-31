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
use arrow_schema::{DataType, Field};
use sql_types::{Oid, SqlType};
use std::sync::{Arc, LazyLock};
use values::{Error, ScalarValue};

impl Vector {
    /// Bind the two physical columns once per batch. The caller has
    /// established a strict SQL comparison on signed integer slots.
    pub fn filter_integers(
        &self,
        right: &Self,
        rows: &RowSet,
        length: usize,
        cache: &VectorCache,
        keep: impl Fn(i64, i64) -> bool,
    ) -> Result<RowSet, BatchError> {
        enum Integers<'a> {
            Constant(Option<i64>),
            Small(&'a Int16Array),
            Integer(&'a Int32Array),
            Big(&'a Int64Array),
        }
        impl Integers<'_> {
            fn get(&self, position: usize) -> Option<i64> {
                match self {
                    Self::Constant(value) => *value,
                    Self::Small(a) => a.is_valid(position).then(|| i64::from(a.value(position))),
                    Self::Integer(a) => a.is_valid(position).then(|| i64::from(a.value(position))),
                    Self::Big(a) => a.is_valid(position).then(|| a.value(position)),
                }
            }
        }
        fn bind(column: &Vector, length: usize) -> Result<Integers<'_>, Error> {
            Ok(match column {
                Vector::Array(array) if array.len() != length => return Err(Error::InvalidRow),
                Vector::Constant(value) => Integers::Constant(value.as_i64()?),
                Vector::Array(array) => match array.data_type() {
                    DataType::Int16 => Integers::Small(downcast(array)?),
                    DataType::Int32 => Integers::Integer(downcast(array)?),
                    DataType::Int64 => Integers::Big(downcast(array)?),
                    _ => return Err(Error::InvalidRow),
                },
            })
        }
        let (left, right) = (bind(self, length)?, bind(right, length)?);
        rows.filter(length, cache, |position| {
            Ok(left.get(position).zip(right.get(position)).is_some_and(|(a, b)| keep(a, b)))
        })
    }
}

/// All physical types are fixed by the SQL declaration, including the
/// offset width of an empty or all-NULL column.
pub fn arrow_data_type(declaration: &SqlType) -> &'static DataType {
    // Some catalog types (e.g. arrays of named ranges) can only carry NULL.
    if !declaration.supports_projection() {
        return &DataType::Null;
    }
    let base = declaration.base_type();
    let fits_i32 = || {
        base.max_bytes()
            .is_some_and(|bytes| u64::from(bytes) * MAX_ROWS as u64 <= i32::MAX as u64)
    };
    match base.oid() {
        _ if base.is_null() => &DataType::Null,
        Oid::BOOL => &DataType::Boolean,
        Oid::INT2 => &DataType::Int16,
        Oid::INT4 => &DataType::Int32,
        Oid::FLOAT4 => &DataType::Float32,
        Oid::FLOAT8 => &DataType::Float64,
        _ if base.is_integer() => &DataType::Int64,
        _ if base.is_named_enum() => &DataType::UInt32,
        _ if has_storage_width(base) => {
            static SMALL: LazyLock<DataType> = LazyLock::new(|| stored_bytes(DataType::Binary));
            static LARGE: LazyLock<DataType> =
                LazyLock::new(|| stored_bytes(DataType::LargeBinary));
            if fits_i32() {
                &SMALL
            } else {
                &LARGE
            }
        }
        _ if has_raw_bytes(base) && fits_i32() => &DataType::Binary,
        _ => &DataType::LargeBinary,
    }
}

fn stored_bytes(value: DataType) -> DataType {
    DataType::Struct(
        vec![
            Field::new("value", value, false),
            Field::new("storage", DataType::Int32, false),
        ]
        .into(),
    )
}

fn has_storage_width(base: &SqlType) -> bool {
    matches!(
        base.oid(),
        Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::BYTEA
    )
}

/// True when byte access exposes the SQL value without decoding a tagged
/// record or a numeric coefficient.
pub fn has_raw_bytes(declaration: &SqlType) -> bool {
    let base = declaration.base_type();
    has_storage_width(base)
        || base.is_binary_string()
        || matches!(base.oid(), Oid::CHAR | Oid::NAME)
}

fn offset_width(data_type: &DataType) -> usize {
    match data_type {
        DataType::Binary => 4,
        DataType::LargeBinary => 8,
        DataType::Struct(fields) => offset_width(fields[0].data_type()),
        _ => 0,
    }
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
    data_type: &'static DataType,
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
        let data_type = arrow_data_type(declaration);
        let bitmap_len = capacity.div_ceil(8);
        let mut validity = cache.borrow(bitmap_len)?;
        validity.resize(bitmap_len)?;
        let mut values = cache.borrow(if data_type == &DataType::Boolean {
            bitmap_len
        } else {
            capacity * data_type.primitive_width().unwrap_or(0)
        })?;
        if data_type == &DataType::Boolean {
            values.resize(bitmap_len)?;
        }
        let width = offset_width(data_type);
        let offsets = if width > 0 {
            let mut offsets = cache.borrow((capacity + 1) * width)?;
            offsets.resize(width)?;
            Some(offsets)
        } else {
            None
        };
        let storage = matches!(data_type, DataType::Struct(_))
            .then(|| cache.borrow(capacity * 4))
            .transpose()?;
        Ok(Self {
            declaration,
            data_type,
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
        self.write(self.destinations.is_none().then_some(index), |writer| {
            writer.push(value)
        })
    }

    pub fn append(&mut self, value: &ScalarValue) -> Result<(), BatchError> {
        self.write(self.destination(), |writer| writer.push(value))
    }

    fn destination(&self) -> Option<usize> {
        match &self.destinations {
            Some(rows) => rows.position(self.produced, self.capacity),
            None => Some(self.len),
        }
    }

    /// A compact copy stays within the same SQL declaration. Borrow
    /// large fields directly from the source until the append completes.
    pub fn append_from(&mut self, vector: &Vector, index: usize) -> Result<(), BatchError> {
        self.write(self.destination(), |writer| {
            writer.copy_value(vector, index)
        })
    }

    /// Scatter the value of a single-position expression back to its source row.
    pub fn append_from_at(
        &mut self,
        target: usize,
        vector: &Vector,
        source: usize,
    ) -> Result<(), BatchError> {
        self.write(self.destinations.is_none().then_some(target), |writer| {
            writer.copy_value(vector, source)
        })
    }

    fn copy_value(&mut self, vector: &Vector, index: usize) -> Result<(), BatchError> {
        if let Vector::Array(array) = vector {
            if has_raw_bytes(self.declaration.base_type()) {
                if index >= array.len() {
                    return Err(Error::InvalidRow.into());
                }
                if array.is_null(index) {
                    return self.push(&ScalarValue::NULL);
                }
                let (bytes, width) = byte_field(array.as_ref(), index, self.data_type)?;
                ScalarValue::validate_bytes(self.declaration.base_type(), bytes)?;
                self.values
                    .append_bytes(bytes, self.capacity - self.len - 1)?;
                self.validity.bytes_mut()[self.len / 8] |= 1 << (self.len % 8);
                return self.finish_value(width, self.values.len());
            }
        }
        self.push(&vector.read(self.declaration, index)?)
    }

    fn write(
        &mut self,
        index: Option<usize>,
        append: impl FnOnce(&mut Self) -> Result<(), BatchError>,
    ) -> Result<(), BatchError> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let Some(index) = index.filter(|&index| index >= self.len && index < self.capacity) else {
            let error = BatchError::Value(Error::InvalidRow);
            self.failure = Some(error);
            return Err(error);
        };
        self.prefix.resume(&mut self.values);
        let result = self.fill_to(index).and_then(|_| append(self));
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
            if let Some(width) = self.data_type.primitive_width() {
                self.values.resize(self.values.len() + width)?;
            }
        } else {
            value.validate_type(self.declaration)?;
            match self.data_type {
                DataType::Int16 => self.values.extend(&(signed(value)? as i16).to_ne_bytes())?,
                DataType::Int32 => self.values.extend(&(signed(value)? as i32).to_ne_bytes())?,
                DataType::Int64 => self.values.extend(&signed(value)?.to_ne_bytes())?,
                DataType::UInt32 => self.values.extend(
                    &value
                        .enum_member()
                        .ok_or(Error::TypeMismatch)?
                        .0
                        .to_ne_bytes(),
                )?,
                DataType::Float32 => self.values.extend(&float32(value)?.to_ne_bytes())?,
                DataType::Float64 => self
                    .values
                    .extend(&value.as_float()?.ok_or(Error::TypeMismatch)?.to_ne_bytes())?,
                DataType::Boolean => {
                    if signed(value)? != 0 {
                        let index = self.len;
                        self.values.bytes_mut()[index / 8] |= 1 << (index % 8);
                    }
                }
                DataType::Binary | DataType::LargeBinary | DataType::Struct(_) => {
                    let base = self.declaration.base_type();
                    if has_raw_bytes(base) {
                        let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
                        self.values
                            .append_bytes(bytes, self.capacity - self.len - 1)?;
                    } else if base.is_decimal() {
                        value.encode_column_numeric(&mut self.values)?;
                    } else {
                        value.encode_column_record(&mut self.values)?;
                    }
                }
                _ => return Err(Error::TypeMismatch.into()),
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
            if offset_width(self.data_type) == 4 {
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
        if self.storage.is_none() {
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
            self.values.len() + self.prefix.len() + (rows + 1) * offset_width(self.data_type)
        } else if self.data_type == &DataType::Boolean {
            bitmap
        } else {
            rows * self.data_type.primitive_width().unwrap_or(0)
        };
        data + bitmap + self.storage.as_ref().map_or(0, |_| 4 * rows)
    }

    /// In a one-row batch the entire byte payload is already contiguous.
    /// Keep its owner in Arrow and write only the offsets and storage width.
    pub fn singleton(
        declaration: &'a SqlType,
        value: &ScalarValue,
        cache: &VectorCache,
    ) -> Result<Vector, BatchError> {
        let mut writer = Self::new(declaration, 1, cache)?;
        let retained = value.retained_payload_bytes();
        if retained == 0 || !has_raw_bytes(declaration.base_type()) {
            writer.append(value)?;
            return writer.seal_written();
        }
        value.validate_type(declaration)?;
        let bytes = value.clone().into_bytes()?;
        writer.validity.bytes_mut()[0] = 1;
        writer.finish_value(value.column_storage_width(), bytes.len())?;
        writer.finish(false, Some(cache.share(bytes, retained)?))
    }

    pub fn seal_written(self) -> Result<Vector, BatchError> {
        self.finish(false, None)
    }

    /// A retained cursor prefix can outlive an arbitrary number of later
    /// pulls. Release unused fixed regions before lending it to Arrow.
    pub(super) fn seal_retained(self) -> Result<Vector, BatchError> {
        self.finish(true, None)
    }

    fn finish(
        mut self,
        retain: bool,
        shared: Option<arrow_buffer::Buffer>,
    ) -> Result<Vector, BatchError> {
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
        if self.data_type == &DataType::Boolean {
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
            data_type,
            nullable,
            validity,
            values,
            offsets,
            storage,
            ..
        } = self;
        let nulls = nullable.then(|| NullBuffer::new(BooleanBuffer::new(validity.seal(), 0, len)));
        let values = shared.unwrap_or_else(|| values.seal());
        macro_rules! primitive {
            ($array:ident) => {
                Arc::new($array::new(ScalarBuffer::new(values, 0, len), nulls))
            };
        }
        let array: ArrayRef = match data_type {
            DataType::Null => Arc::new(NullArray::new(len)),
            DataType::Boolean => {
                Arc::new(BooleanArray::new(BooleanBuffer::new(values, 0, len), nulls))
            }
            DataType::Int16 => primitive!(Int16Array),
            DataType::Int32 => primitive!(Int32Array),
            DataType::Int64 => primitive!(Int64Array),
            DataType::Float32 => primitive!(Float32Array),
            DataType::Float64 => primitive!(Float64Array),
            DataType::UInt32 => primitive!(UInt32Array),
            DataType::Binary | DataType::LargeBinary | DataType::Struct(_) => {
                let offsets = offsets.ok_or(Error::InvalidRow)?.seal();
                let (value_nulls, parent_nulls) = if storage.is_some() {
                    (None, nulls)
                } else {
                    (nulls, None)
                };
                let value: ArrayRef = if offset_width(data_type) == 4 {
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
                match data_type {
                    DataType::Struct(fields) => {
                        let storage = storage.ok_or(Error::InvalidRow)?;
                        let storage = Arc::new(Int32Array::new(
                            ScalarBuffer::new(storage.seal(), 0, len),
                            None,
                        ));
                        Arc::new(
                            StructArray::try_new(
                                fields.clone(),
                                vec![value, storage],
                                parent_nulls,
                            )
                            .map_err(|_| Error::InvalidRow)?,
                        )
                    }
                    _ => value,
                }
            }
            _ => return Err(Error::TypeMismatch.into()),
        };
        Ok(Vector::Array(array))
    }
}

impl DataChunk {
    /// A small selection can otherwise pin every input buffer until the
    /// last scroll or inner-table probe. Contiguous Arrow slices also pin it.
    pub fn sparse_for_retention(&self) -> bool {
        if self.logical_len() == self.physical_len() {
            return false;
        }
        let (selected, total) = self.variable_bytes();
        if total == 0 {
            self.logical_len() * 4 < self.physical_len()
        } else {
            selected.saturating_mul(4) < total
        }
    }

    /// Selected and physical variable-width bytes, without decoding any values.
    /// Constant vectors stay shared and cannot benefit from compaction.
    pub fn variable_bytes(&self) -> (usize, usize) {
        self.variable_bytes_for(&self.rows)
    }

    /// Compare a merge winner with the source storage it would keep alive.
    pub fn position_bytes(&self, position: usize) -> (usize, usize) {
        if position >= self.physical_len {
            return (0, 0);
        }
        let (visible, total) = self.variable_bytes_for(&RowSet::Range(position..position + 1));
        // Writing a constant into a builder expands its payload. A one-row
        // view can instead carry the original shared scalar.
        let constants = self
            .columns()
            .iter()
            .fold(0usize, |bytes, column| match column {
                Vector::Constant(value) => bytes.saturating_add(value.retained_payload_bytes()),
                Vector::Array(_) => bytes,
            });
        (
            visible.saturating_add(constants),
            total.saturating_add(constants),
        )
    }

    fn variable_bytes_for(&self, rows: &RowSet) -> (usize, usize) {
        fn sizes<O: arrow_array::OffsetSizeTrait>(
            values: &arrow_array::GenericBinaryArray<O>,
            rows: &RowSet,
        ) -> (usize, usize) {
            let offsets = values.value_offsets();
            let bytes = |start: usize, end: usize| (offsets[end] - offsets[start]).as_usize();
            let selected = match rows.contiguous(values.len()) {
                Some(range) => bytes(range.start, range.end),
                None => rows.iter(values.len()).map(|i| bytes(i, i + 1)).sum(),
            };
            (selected, bytes(0, values.len()))
        }

        let mut selected = 0usize;
        let mut total = 0usize;
        for vector in self.distinct_columns() {
            let Vector::Array(array) = vector else {
                continue;
            };
            // Text and bytea store their payload beside the storage width.
            let value = array
                .as_any()
                .downcast_ref::<StructArray>()
                .map_or(array, |a| a.column(0));
            let (visible, physical) =
                if let Some(values) = value.as_any().downcast_ref::<BinaryArray>() {
                    sizes(values, rows)
                } else if let Some(values) = value.as_any().downcast_ref::<LargeBinaryArray>() {
                    sizes(values, rows)
                } else {
                    continue;
                };
            selected = selected.saturating_add(visible);
            total = total.saturating_add(physical);
        }
        (selected, total)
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

fn byte_field<'a>(
    array: &'a dyn Array,
    index: usize,
    data_type: &DataType,
) -> Result<(&'a [u8], i32), Error> {
    let (array, data_type, width) = if let DataType::Struct(fields) = data_type {
        let [value, storage] = downcast::<StructArray>(array)?.columns() else {
            return Err(Error::InvalidRow);
        };
        let width = downcast::<Int32Array>(storage.as_ref())?.value(index);
        if width == i32::MIN {
            return Err(Error::InvalidRow);
        }
        (value.as_ref(), fields[0].data_type(), width)
    } else {
        (array, data_type, 0)
    };
    let bytes = match data_type {
        DataType::Binary => downcast::<BinaryArray>(array)?.value(index),
        DataType::LargeBinary => downcast::<LargeBinaryArray>(array)?.value(index),
        _ => return Err(Error::TypeMismatch),
    };
    Ok((bytes, width))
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
    let base = declaration.base_type();
    if base.is_decimal() {
        return Err(Error::TypeMismatch);
    }
    let (payload, _) = byte_field(array, index, arrow_data_type(declaration))?;
    if has_raw_bytes(base) {
        Ok(Some(payload))
    } else {
        ScalarValue::column_record_payload(declaration, payload).map(Some)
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
    let data_type = arrow_data_type(declaration);
    Ok(match data_type {
        DataType::Boolean => ScalarValue::boolean(downcast::<BooleanArray>(array)?.value(index)),
        DataType::Int16 => ScalarValue::smallint(downcast::<Int16Array>(array)?.value(index)),
        DataType::Int32 => ScalarValue::integer(downcast::<Int32Array>(array)?.value(index)),
        // Int64 also carries SQL identifiers with a narrower unsigned domain.
        DataType::Int64 => ScalarValue::bigint(downcast::<Int64Array>(array)?.value(index))
            .with_type(declaration)?,
        DataType::Float32 => ScalarValue::float(downcast::<Float32Array>(array)?.value(index)),
        DataType::Float64 => ScalarValue::double(downcast::<Float64Array>(array)?.value(index)),
        DataType::UInt32 => ScalarValue::named_enum(
            declaration.base_type(),
            Oid(downcast::<UInt32Array>(array)?.value(index)),
        )?,
        DataType::Binary | DataType::LargeBinary | DataType::Struct(_) => {
            let (payload, width) = byte_field(array, index, data_type)?;
            let base = declaration.base_type();
            if has_raw_bytes(base) {
                ScalarValue::from_column_bytes(declaration, payload, width)?
            } else if base.is_decimal() {
                ScalarValue::decode_column_numeric(declaration, payload)?
            } else {
                ScalarValue::decode_column_record(declaration, payload)?
            }
        }
        _ => return Err(Error::TypeMismatch),
    })
}
