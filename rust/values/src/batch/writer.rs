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

use super::numeric::Numbers;
use super::{ByteKind, ColumnarBatch, ColumnData, Vector};
use crate::{Error, ScalarValueView, Temporal, ScalarValue};
use arrow_array::builder::{ArrayBuilder, BinaryBuilder};
use arrow_buffer::{BooleanBufferBuilder, NullBuffer};

// Numbers already knows the row count. Allocate bits only for a nullable vector.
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
    fn append(&mut self, row: usize, valid: bool) {
        if !valid || self.0.is_some() {
            self.fill(row).append(valid)
        }
    }
    fn build(self) -> Option<NullBuffer> {
        self.0.map(|mut bits| NullBuffer::new(bits.finish()))
    }
}
use types::LogicalType;

/// A column is private until every logical row has a value and the batch is sealed.
pub struct ColumnarBatchWriter {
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
    values: Values,
}

enum Values {
    Nulls(usize),
    Numeric(Numbers, Validity),
    // Keep the offsets builder out of every numeric and still-empty writer.
    Bytes(ByteKind, Box<BinaryBuilder>),
    Single(ScalarValue),
    Calendar(Vec<Option<Temporal>>),
    Decimal(Vec<Option<crate::decimal::Decimal>>),
}

pub type I64Output<'a> = NumericOutput<'a, i64>;

pub struct NumericOutput<'a, T> {
    pub values: &'a mut [T],
    validity: &'a mut Validity,
}

impl<T> NumericOutput<'_, T> {
    pub fn set_valid(&mut self, row: usize, valid: bool) -> Result<(), Error> {
        if row >= self.values.len() {
            return Err(Error::InvalidRow);
        }
        if !valid || self.validity.0.is_some() {
            self.validity.fill(self.values.len()).set_bit(row, valid);
        }
        Ok(())
    }
}

impl ColumnarBatchWriter {
    pub fn new(row_count: usize, width: usize) -> Self {
        Self::with_types(row_count, std::iter::repeat_n(None, width))
    }

    /// Keep the one-word declaration until the first non-null write. Forwarded,
    /// constant and all-null columns never allocate a payload buffer.
    pub fn with_types<'a>(
        row_count: usize,
        types: impl Iterator<Item = Option<&'a LogicalType>>,
    ) -> Self {
        let columns = types
            .map(|logical_type| {
                Output::Write(VectorWriter {
                    row_count,
                    values: Values::Nulls(0),
                    declaration: logical_type.cloned(),
                })
            })
            .collect();
        Self { row_count, columns }
    }

    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    pub fn column(&mut self, slot: usize) -> Result<&mut VectorWriter, Error> {
        match self.columns.get_mut(slot).ok_or(Error::MissingInput)? {
            Output::Write(writer) => Ok(writer),
            Output::Ready(_) => Err(Error::InvalidRow),
        }
    }

    pub fn attach(&mut self, slot: usize, column: Vector) -> Result<(), Error> {
        if column.row_count() != self.row_count || self.column(slot)?.written() != 0 {
            return Err(Error::InvalidRow);
        }
        if self
            .column(slot)?
            .logical_type()
            .is_some_and(|t| t != column.logical_type())
        {
            return Err(Error::TypeMismatch);
        }
        self.columns[slot] = Output::Ready(column);
        Ok(())
    }

    pub fn forward(&mut self, out: usize, input: &ColumnarBatch, src: usize) -> Result<(), Error> {
        self.attach(out, input.column(src)?.clone())
    }

    pub fn finish(self) -> Result<ColumnarBatch, Error> {
        let row_count = self.row_count;
        self.finish_rows(row_count)
    }

    /// Seal a short read when the cursor reaches EOF before the requested capacity.
    pub fn finish_rows(self, row_count: usize) -> Result<ColumnarBatch, Error> {
        if row_count > self.row_count {
            return Err(Error::InvalidRow);
        }
        let columns = self
            .columns
            .into_iter()
            .map(|out| match out {
                Output::Write(mut writer) => {
                    writer.row_count = row_count;
                    writer.finish()
                }
                Output::Ready(col) if col.row_count() == row_count => Ok(col),
                Output::Ready(_) => Err(Error::InvalidRow),
            })
            .collect::<Result<_, _>>()?;
        Ok(ColumnarBatch { row_count, columns })
    }
}

macro_rules! numeric_output {
    ($method:ident, $native_type:ty, $kind:ident,$default:ident) => {
        /// Borrow an exclusive initialized output. The kernel marks SQL NULLs with set_valid.
        pub fn $method(&mut self) -> Option<NumericOutput<'_, $native_type>> {
            if !matches!(self.values, Values::Nulls(0)) {
                return None;
            }
            // A raw slice cannot enforce a narrower integer or unsigned
            // float declaration on each store. Use checked writes for those.
            let declaration = self.declaration.get_or_insert(LogicalType::$default);
            if declaration != &LogicalType::$default {
                return None;
            }
            let mut numbers = Numbers::for_type(declaration)?;
            let Numbers::$kind(values) = &mut numbers else {
                return None;
            };
            values.resize(self.row_count, <$native_type>::default());
            self.values = Values::Numeric(numbers, Validity::default());
            let Values::Numeric(Numbers::$kind(values), validity) = &mut self.values else {
                unreachable!()
            };
            Some(NumericOutput { values, validity })
        }
    };
}

impl VectorWriter {
    fn written(&self) -> usize {
        match &self.values {
            Values::Nulls(n) => *n,
            Values::Numeric(numbers, _) => numbers.len(),
            Values::Bytes(_, data) => data.len(),
            Values::Single(_) => 1,
            Values::Calendar(v) => v.len(),
            Values::Decimal(v) => v.len(),
        }
    }

    pub fn logical_type(&self) -> Option<&LogicalType> {
        self.declaration.as_ref()
    }

    pub fn set(&mut self, row: usize, value: ScalarValue) -> Result<(), Error> {
        if self.row_count == 1
            && row == 0
            && self.written() == 0
            && matches!(
                value.view(),
                ScalarValueView::Text { .. }
                    | ScalarValueView::Binary { .. }
                    | ScalarValueView::Json(_)
                    | ScalarValueView::Geometry(_)
            )
        {
            let t = self.declaration.get_or_insert_with(|| value.to_logical_type());
            self.values = Values::Single(value.with_type(t)?);
            return Ok(());
        }
        self.set_view(row, value.view())
    }

    /// Append in logical order. A borrowed cursor may advance after this call.
    pub fn set_view(&mut self, row: usize, value: ScalarValueView<'_>) -> Result<(), Error> {
        if row != self.written() || row >= self.row_count {
            return Err(Error::InvalidRow);
        }
        if self.declaration.is_none() && value.type_id() != types::LogicalTypeId::Null {
            self.declaration = Some(value.to_logical_type());
        }
        if let Values::Nulls(n) = &mut self.values {
            if value.is_null() {
                *n += 1;
                return Ok(());
            }
        }
        let declaration = self.declaration.as_ref().ok_or(Error::TypeMismatch)?;
        let converted;
        let value = if value.is_null() || value.matches_declaration(declaration) {
            value
        } else {
            converted = value.into_owned().with_type(declaration)?;
            converted.view()
        };
        if let Values::Nulls(n) = self.values {
            let capacity = self.row_count.min(64).max(n + 1);
            if let Some(data) = Numbers::start(declaration, n, capacity) {
                let validity = Validity::with_nulls(n, capacity);
                self.values = Values::Numeric(data, validity);
            } else if let Some(kind) = ByteKind::for_type(declaration) {
                let mut data = BinaryBuilder::with_capacity(capacity, 0);
                data.append_nulls(n);
                self.values = Values::Bytes(kind, Box::new(data));
            } else {
                return Err(Error::TypeMismatch);
            }
        }
        match (&mut self.values, value) {
            (Values::Numeric(data, validity), v) => {
                if data.push(v) {
                    validity.append(row, !v.is_null());
                    return Ok(());
                }
                // Calendar dates and display-sensitive decimals have no lossless
                // primitive representation. Rebuild only this column once.
                if !matches!(v, ScalarValueView::Temporal { .. } | ScalarValueView::Decimal { .. }) {
                    return Err(Error::TypeMismatch);
                }
                let Values::Numeric(data, validity) =
                    std::mem::replace(&mut self.values, Values::Nulls(0))
                else {
                    unreachable!()
                };
                let packed = data.finish(validity.build());
                self.values = match v {
                    ScalarValueView::Temporal { value: x, .. } => {
                        let mut items = Vec::with_capacity(row + 1);
                        items.extend((0..row).map(|i| match packed.get(i, declaration) {
                            ScalarValueView::Temporal { value: x, .. } => Some(x),
                            _ => None,
                        }));
                        items.push(Some(x));
                        Values::Calendar(items)
                    }
                    ScalarValueView::Decimal { value: x, .. } => {
                        let mut items = Vec::with_capacity(row + 1);
                        items.extend((0..row).map(|i| match packed.get(i, declaration) {
                            ScalarValueView::Decimal { value: x, .. } => {
                                Some(x.as_decimal().into_owned())
                            }
                            _ => None,
                        }));
                        items.push(Some(x.as_decimal().into_owned()));
                        Values::Decimal(items)
                    }
                    _ => unreachable!(),
                };
            }
            (Values::Bytes(kind, data), v) => {
                if !kind.push(data, v) {
                    return Err(Error::TypeMismatch);
                }
            }
            (Values::Calendar(items), ScalarValueView::Temporal { value: v, .. }) => items.push(Some(v)),
            (Values::Calendar(items), ScalarValueView::Null(_)) => items.push(None),
            (Values::Decimal(items), ScalarValueView::Decimal { value: v, .. }) => {
                items.push(Some(v.as_decimal().into_owned()))
            }
            (Values::Decimal(items), ScalarValueView::Null(_)) => items.push(None),
            _ => return Err(Error::TypeMismatch),
        }
        Ok(())
    }

    pub fn set_i64(&mut self, row: usize, value: i64) -> Result<(), Error> {
        self.set(row, ScalarValue::bigint(value))
    }
    pub fn set_null(&mut self, row: usize) -> Result<(), Error> {
        self.set(row, ScalarValue::NULL)
    }
    pub fn set_bytes(&mut self, row: usize, value: &[u8]) -> Result<(), Error> {
        let Some(declaration) = self.declaration.as_ref() else {
            return self.set(row, ScalarValue::binary(value.into()));
        };
        if declaration.physical_type() != types::PhysicalType::Bytes {
            return Err(Error::TypeMismatch);
        }
        ScalarValue::validate_bytes(declaration, value)?;
        self.set_view(row, ScalarValueView::from_bytes(declaration, value))
    }

    numeric_output!(i64_output, i64, Signed, I64);
    numeric_output!(u64_output, u64, Unsigned, U64);
    numeric_output!(f32_output, f32, Float32, F32);
    numeric_output!(f64_output, f64, Float64, F64);

    fn finish(self) -> Result<Vector, Error> {
        if self.written() != self.row_count {
            return Err(Error::InvalidRow);
        }
        let declaration = self.declaration.unwrap_or(LogicalType::NULL);
        let data = match self.values {
            Values::Nulls(..) => ColumnData::Constant(ScalarValue::null(declaration.clone())),
            Values::Numeric(numbers, validity) => {
                ColumnData::Numeric(numbers.finish(validity.build()))
            }
            Values::Bytes(kind, mut data) => ColumnData::Bytes(kind, data.finish()),
            Values::Single(value) => ColumnData::Constant(value),
            Values::Calendar(values) => ColumnData::Calendar(values.into_boxed_slice()),
            Values::Decimal(values) => ColumnData::Decimal(values.into_boxed_slice()),
        };
        Ok(Vector::new(data, self.row_count, declaration))
    }
}
