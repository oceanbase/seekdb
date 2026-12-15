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

//! Internal arrays hold PG-relative dates and timestamps. Arrow exchange
//! converts them to and from the Unix epoch.

use std::sync::Arc;

use arrow_array::{
    types::ArrowPrimitiveType, Array, ArrayRef, BinaryArray, Decimal128Array, Decimal256Array,
    Decimal32Array, Decimal64Array, Float32Array, Float64Array, Int32Array, Int64Array,
    PrimitiveArray, UInt16Array, UInt32Array, UInt64Array,
};
use arrow_buffer::NullBuffer;
use types::{LogicalType, LogicalTypeId, PhysicalType};

use super::{DataChunk, DecimalRef};
use crate::record::RecordData;
use types::postgres::Oid;
use crate::scalar_value_view::FloatFormat;
use crate::{Error, ScalarValue, ScalarValueView, Temporal};

/// One typed column in logical row order. Its rows can share a constant,
/// follow an Arrow array directly, or select positions in that array.
#[derive(Clone, Debug)]
pub struct Vector {
    logical_type: LogicalType,
    row_count: usize,
    repr: VectorRepr,
}

/// Row layout is independent of SQL semantics. Selections point directly into
/// the backing array, never into a chain of other vectors.
#[derive(Clone, Debug)]
pub(super) enum VectorRepr {
    Flat(ArrayRef),
    Constant(ScalarValue),
    Record {
        data: Arc<RecordData>,
        indices: Option<Arc<[usize]>>,
        index_offset: usize,
    },
    Selected {
        array: ArrayRef,
        indices: Arc<[usize]>,
        index_offset: usize,
    },
}

pub type I64View<'a> = NumericView<'a, i64>;

pub enum NumericView<'a, T> {
    Dense {
        values: &'a [T],
        validity: Option<NullBuffer>,
    },
    Indexed {
        values: &'a [T],
        validity: Option<&'a NullBuffer>,
        indices: &'a [usize],
    },
    Constant(Option<T>),
}

macro_rules! numeric_reader {
    ($method:ident, $native:ty, $kind:ident, $array:ty, $allowed:expr) => {
        /// Borrow the existing buffers or a broadcast constant without gathering.
        pub fn $method(&self) -> Option<NumericView<'_, $native>> {
            if !($allowed)(self.type_id()) {
                return None;
            }
            if let VectorRepr::Constant(value) = &self.repr {
                return Some(NumericView::Constant(match value.view() {
                    ScalarValueView::$kind { value, .. } => Some(value),
                    ScalarValueView::Null(_) => None,
                    _ => return None,
                }));
            }
            Some(self.numeric_view(self.typed_array::<$array>()?))
        }
    };
}

impl Vector {
    /// Check structure once before publication. The writer checks each append
    /// and the exchange boundary validates any untrusted array contents.
    pub(super) fn flat(
        logical_type: LogicalType,
        array: ArrayRef,
        row_count: usize,
    ) -> Result<Self, Error> {
        if array.len() != row_count {
            return Err(Error::InvalidRow);
        }
        let data = array.as_any();
        let physical = logical_type.physical_type().ok_or(Error::TypeMismatch)?;
        let compatible = if let Some((precision, scale)) = logical_type.decimal_parts() {
            macro_rules! decimal {
                ($array:ty) => {
                    data.downcast_ref::<$array>()
                        .is_some_and(|a| (a.precision(), a.scale()) == (precision, scale as i8))
                };
            }
            match physical {
                PhysicalType::I32 => decimal!(Decimal32Array),
                PhysicalType::I64 => decimal!(Decimal64Array),
                PhysicalType::I128 => decimal!(Decimal128Array),
                PhysicalType::I256 => decimal!(Decimal256Array),
                _ => false,
            }
        } else if logical_type.id() == LogicalTypeId::Decimal {
            logical_type.is_dynamic_numeric() && data.is::<BinaryArray>()
        } else {
            match physical {
                PhysicalType::I32 => data.is::<Int32Array>(),
                PhysicalType::I64 => data.is::<Int64Array>(),
                PhysicalType::U16 => data.is::<UInt16Array>(),
                PhysicalType::U32 => data.is::<UInt32Array>(),
                PhysicalType::U64 => data.is::<UInt64Array>(),
                PhysicalType::F32 => data.is::<Float32Array>(),
                PhysicalType::F64 => data.is::<Float64Array>(),
                PhysicalType::Bytes => data.is::<BinaryArray>(),
                _ => false,
            }
        };
        if !compatible {
            return Err(Error::TypeMismatch);
        }
        Ok(Self {
            logical_type,
            row_count,
            repr: VectorRepr::Flat(array),
        })
    }

    /// Reuse typed child vectors and map selections once at the parent.
    /// The child batch carries the cardinality even for ROW().
    pub fn record(
        declaration: &LogicalType,
        fields: DataChunk,
        validity: Option<NullBuffer>,
    ) -> Result<Self, Error> {
        let row_count = fields.row_count();
        let data = RecordData::columns(declaration, fields, validity)?;
        Ok(Self {
            logical_type: declaration.clone(),
            row_count,
            repr: VectorRepr::Record {
                data: Arc::new(data),
                indices: None,
                index_offset: 0,
            },
        })
    }

    pub fn constant(value: ScalarValue, row_count: usize) -> Self {
        Self {
            logical_type: value.to_logical_type(),
            row_count,
            repr: VectorRepr::Constant(value),
        }
    }

    pub(super) fn repr(&self) -> &VectorRepr {
        &self.repr
    }

    pub(super) fn array(&self) -> Option<&ArrayRef> {
        match &self.repr {
            VectorRepr::Flat(array) | VectorRepr::Selected { array, .. } => Some(array),
            VectorRepr::Constant(_) | VectorRepr::Record { .. } => None,
        }
    }

    pub(super) fn typed_array<A: Array + 'static>(&self) -> Option<&A> {
        self.array()?.as_any().downcast_ref()
    }

    pub(super) fn selection(&self) -> Option<&[usize]> {
        match &self.repr {
            VectorRepr::Record {
                indices: Some(indices),
                index_offset,
                ..
            }
            | VectorRepr::Selected {
                indices,
                index_offset,
                ..
            } => Some(&indices[*index_offset..*index_offset + self.row_count]),
            _ => None,
        }
    }

    pub fn logical_type(&self) -> &LogicalType {
        &self.logical_type
    }
    pub fn type_id(&self) -> LogicalTypeId {
        self.logical_type.id()
    }
    pub fn physical_type(&self) -> PhysicalType {
        self.logical_type
            .physical_type()
            .unwrap_or(PhysicalType::Null)
    }

    /// COLLATE may change comparison identity while retaining the encoding,
    /// type and modifiers. Keep the source declaration and selection intact.
    pub fn with_collation(&self, target: &LogicalType) -> Result<Self, Error> {
        if target.text_collation().is_none()
            || self.type_id() != target.id()
            || self.logical_type.text_collation() != target.text_collation()
            || self
                .logical_type
                .with_collation_oid(target.collation_oid())
                .as_ref()
                != Some(target)
        {
            return Err(Error::TypeMismatch);
        }
        let repr = match &self.repr {
            VectorRepr::Constant(value) => VectorRepr::Constant(value.clone().with_type(target)?),
            array => array.clone(),
        };
        Ok(Self {
            logical_type: target.clone(),
            row_count: self.row_count,
            repr,
        })
    }
    pub fn row_count(&self) -> usize {
        self.row_count
    }
    pub fn is_empty(&self) -> bool {
        self.row_count == 0
    }

    fn index(&self, row_index: usize) -> Result<usize, Error> {
        if row_index >= self.row_count {
            return Err(Error::InvalidRow);
        }
        if let VectorRepr::Record {
            indices: None,
            index_offset,
            ..
        } = &self.repr
        {
            return Ok(row_index + index_offset);
        }
        Ok(self
            .selection()
            .map_or(row_index, |indices| indices[row_index]))
    }

    #[inline]
    pub fn get(&self, row_index: usize) -> Result<ScalarValueView<'_>, Error> {
        let index = self.index(row_index)?;
        match &self.repr {
            VectorRepr::Constant(value) => Ok(value.view()),
            VectorRepr::Record { data, .. } => Ok(data.view(&self.logical_type, index)),
            VectorRepr::Flat(array) | VectorRepr::Selected { array, .. } => {
                read_array_value(array, &self.logical_type, index)
            }
        }
    }

    pub fn read_i64(&self, row_index: usize) -> Result<Option<i64>, Error> {
        let index = self.index(row_index)?;
        if !self.type_id().is_signed_integer() {
            return Err(Error::TypeMismatch);
        }
        if let VectorRepr::Constant(value) = &self.repr {
            return value.as_i64();
        }
        let array = self
            .typed_array::<Int64Array>()
            .ok_or(Error::TypeMismatch)?;
        Ok(array.is_valid(index).then(|| array.value(index)))
    }
    pub fn read_bytes(&self, row_index: usize) -> Result<Option<&[u8]>, Error> {
        self.get(row_index)?.as_bytes()
    }
    pub fn is_null(&self, row_index: usize) -> Result<bool, Error> {
        let index = self.index(row_index)?;
        Ok(match &self.repr {
            VectorRepr::Constant(value) => value.view().is_null(),
            VectorRepr::Record { data, .. } => data.is_null(index),
            VectorRepr::Flat(array) | VectorRepr::Selected { array, .. } => array.is_null(index),
        })
    }

    pub(super) fn numeric_view<'a, T: ArrowPrimitiveType>(
        &'a self,
        array: &'a PrimitiveArray<T>,
    ) -> NumericView<'a, T::Native> {
        match self.selection() {
            None => NumericView::Dense {
                values: array.values(),
                validity: array.nulls().cloned(),
            },
            Some(indices) => NumericView::Indexed {
                values: array.values(),
                validity: array.nulls(),
                indices,
            },
        }
    }

    /// Raw member IDs only. Range operators must resolve the declared ranks.
    pub fn named_enum_view(&self) -> Option<NumericView<'_, u32>> {
        self.logical_type.enum_members()?;
        if let VectorRepr::Constant(value) = &self.repr {
            return Some(NumericView::Constant(match value.view() {
                ScalarValueView::NamedEnum { member, .. } => Some(member.0),
                ScalarValueView::Null(_) => None,
                _ => return None,
            }));
        }
        Some(self.numeric_view(self.typed_array::<UInt32Array>()?))
    }

    numeric_reader!(
        i64_view,
        i64,
        Signed,
        Int64Array,
        LogicalTypeId::is_signed_integer
    );
    numeric_reader!(
        u64_view,
        u64,
        Unsigned,
        UInt64Array,
        LogicalTypeId::is_unsigned_integer
    );
    numeric_reader!(f32_view, f32, Float32, Float32Array, |id| matches!(
        id,
        LogicalTypeId::F32 | LogicalTypeId::UnsignedF32
    ));
    numeric_reader!(f64_view, f64, Float64, Float64Array, |id| matches!(
        id,
        LogicalTypeId::F64 | LogicalTypeId::UnsignedF64
    ));

    #[inline]
    pub fn get_value(&self, row_index: usize) -> Result<ScalarValue, Error> {
        if let VectorRepr::Constant(value) = &self.repr {
            self.index(row_index)?;
            return Ok(value.clone());
        }
        Ok(self.get(row_index)?.into_owned())
    }

    /// DataChunk has checked the logical indices once for all columns.
    /// Compose nested selections so each index addresses the backing array.
    pub(super) fn select(&mut self, indices: &Arc<[usize]>) {
        if !matches!(self.repr, VectorRepr::Constant(_)) {
            let physical = match (self.selection(), &self.repr) {
                (Some(previous), _) => indices.iter().map(|&i| previous[i]).collect(),
                (None, VectorRepr::Record { index_offset, .. }) if *index_offset != 0 => {
                    indices.iter().map(|&i| i + index_offset).collect()
                }
                _ => Arc::clone(indices),
            };
            match &mut self.repr {
                VectorRepr::Record {
                    indices,
                    index_offset,
                    ..
                } => {
                    *indices = Some(physical);
                    *index_offset = 0;
                }
                VectorRepr::Flat(array) | VectorRepr::Selected { array, .. } => {
                    self.repr = VectorRepr::Selected {
                        array: array.clone(),
                        indices: physical,
                        index_offset: 0,
                    };
                }
                VectorRepr::Constant(_) => {}
            }
        }
        self.row_count = indices.len();
    }

    pub(super) fn slice(&mut self, offset: usize, row_count: usize) -> Result<(), Error> {
        if offset
            .checked_add(row_count)
            .is_none_or(|end| end > self.row_count)
        {
            return Err(Error::InvalidRow);
        }
        match &mut self.repr {
            VectorRepr::Constant(_) => {}
            VectorRepr::Flat(array) => *array = array.slice(offset, row_count),
            VectorRepr::Record { index_offset, .. } => *index_offset += offset,
            VectorRepr::Selected {
                index_offset,
                indices,
                ..
            } => {
                let start = index_offset.checked_add(offset).ok_or(Error::InvalidRow)?;
                if start
                    .checked_add(row_count)
                    .is_none_or(|end| end > indices.len())
                {
                    return Err(Error::InvalidRow);
                }
                *index_offset = start;
            }
        }
        self.row_count = row_count;
        Ok(())
    }
}

/// Scalar access only. Numeric kernels downcast once when borrowing a view.
fn read_array_value<'a>(
    array: &'a ArrayRef,
    declaration: &'a LogicalType,
    index: usize,
) -> Result<ScalarValueView<'a>, Error> {
    macro_rules! data {
        ($array:ty) => {{
            let column = array
                .as_any()
                .downcast_ref::<$array>()
                .ok_or(Error::TypeMismatch)?;
            if column.is_null(index) {
                return Ok(ScalarValueView::Null(declaration));
            }
            column
        }};
    }
    let id = declaration.id();
    Ok(match id {
        LogicalTypeId::I8
        | LogicalTypeId::I16
        | LogicalTypeId::I24
        | LogicalTypeId::I32
        | LogicalTypeId::I64 => ScalarValueView::Signed {
            value: data!(Int64Array).value(index),
            declaration,
        },
        LogicalTypeId::U8
        | LogicalTypeId::U16
        | LogicalTypeId::U24
        | LogicalTypeId::U32
        | LogicalTypeId::U64 => ScalarValueView::Unsigned {
            value: data!(UInt64Array).value(index),
            id,
        },
        LogicalTypeId::Bit => ScalarValueView::Bit {
            value: data!(UInt64Array).value(index),
            width: declaration.bit_width().ok_or(Error::TypeMismatch)?,
        },
        LogicalTypeId::NamedEnum => ScalarValueView::NamedEnum {
            member: Oid(data!(UInt32Array).value(index)),
            declaration,
        },
        LogicalTypeId::Enum => ScalarValueView::Enum {
            index: data!(UInt16Array).value(index),
            declaration,
        },
        LogicalTypeId::Set => ScalarValueView::Set {
            mask: data!(UInt64Array).value(index),
            declaration,
        },
        LogicalTypeId::F32 | LogicalTypeId::UnsignedF32 => ScalarValueView::Float32 {
            value: data!(Float32Array).value(index),
            format: FloatFormat::from_type(declaration),
        },
        LogicalTypeId::F64 | LogicalTypeId::UnsignedF64 => ScalarValueView::Float64 {
            value: data!(Float64Array).value(index),
            format: FloatFormat::from_type(declaration),
        },
        LogicalTypeId::Year
        | LogicalTypeId::Date
        | LogicalTypeId::Time
        | LogicalTypeId::DateTime
        | LogicalTypeId::Timestamp => {
            let encoded = match id {
                LogicalTypeId::Year => i64::from(data!(UInt16Array).value(index)),
                LogicalTypeId::Date => i64::from(data!(Int32Array).value(index)),
                _ => data!(Int64Array).value(index),
            };
            ScalarValueView::Temporal {
                value: Temporal::validated(id, encoded),
                precision: declaration.fractional_seconds_precision().unwrap_or(0),
            }
        }
        LogicalTypeId::Decimal if declaration.is_dynamic_numeric() => {
            let value = DecimalRef::decode_dynamic(data!(BinaryArray).value(index))
                .ok_or(Error::TypeMismatch)?;
            ScalarValueView::Decimal { value, declaration }
        }
        LogicalTypeId::Decimal => {
            let scale = declaration.decimal_scale().ok_or(Error::TypeMismatch)?;
            let value = match declaration.physical_type().ok_or(Error::TypeMismatch)? {
                PhysicalType::I32 => DecimalRef::I32(&data!(Decimal32Array).values()[index], scale),
                PhysicalType::I64 => DecimalRef::I64(&data!(Decimal64Array).values()[index], scale),
                PhysicalType::I128 => {
                    DecimalRef::I128(&data!(Decimal128Array).values()[index], scale)
                }
                PhysicalType::I256 => {
                    DecimalRef::I256(&data!(Decimal256Array).values()[index], scale)
                }
                _ => return Err(Error::TypeMismatch),
            };
            ScalarValueView::Decimal { value, declaration }
        }
        _ if declaration.physical_type() == Some(PhysicalType::Bytes) => {
            ScalarValueView::from_bytes(declaration, data!(BinaryArray).value(index))
        }
        _ => return Err(Error::TypeMismatch),
    })
}
