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
use super::{Batch, ByteKind, ColumnData, ColumnReader};
use crate::{Error, Value};
use arrow_array::builder::{ArrayBuilder, BinaryBuilder};
use arrow_buffer::NullBufferBuilder;
use sql_types::LogicalType;

/// A column is private until every logical row has a value and the batch is sealed.
pub struct BatchWriter {
    rows: usize,
    columns: Vec<Output>,
}

enum Output {
    Write(ColumnWriter),
    Ready(ColumnReader),
}

pub struct ColumnWriter {
    rows: usize,
    values: Values,
}

enum Values {
    Nulls(usize, Option<LogicalType>),
    Numeric(Numbers, NullBufferBuilder),
    // Keep the offsets builder out of every numeric and still-empty writer.
    Bytes(ByteKind, Box<BinaryBuilder>),
    Single(Value),
    Other(Vec<Value>),
}

pub type I64Output<'a> = NumericOutput<'a, i64>;

pub struct NumericOutput<'a, T> {
    pub values: &'a mut [T],
    validity: &'a mut NullBufferBuilder,
}

impl<T> NumericOutput<'_, T> {
    pub fn set_valid(&mut self, row: usize, valid: bool) -> Result<(), Error> {
        if row >= self.values.len() {
            return Err(Error::InvalidRow);
        }
        self.validity.set_bit(row, valid);
        Ok(())
    }
}

impl BatchWriter {
    pub fn new(rows: usize, width: usize) -> Self {
        Self::with_types(rows, std::iter::repeat_n(None, width))
    }

    /// Keep the one-word declaration until the first non-null write. Forwarded,
    /// constant and all-null columns never allocate a payload buffer.
    pub fn with_types<'a>(
        rows: usize,
        types: impl Iterator<Item = Option<&'a LogicalType>>,
    ) -> Self {
        let columns = types
            .map(|logical_type| {
                Output::Write(ColumnWriter {
                    rows,
                    values: Values::Nulls(0, logical_type.cloned()),
                })
            })
            .collect();
        Self { rows, columns }
    }

    pub fn column(&mut self, slot: usize) -> Result<&mut ColumnWriter, Error> {
        match self.columns.get_mut(slot).ok_or(Error::MissingInput)? {
            Output::Write(writer) => Ok(writer),
            Output::Ready(_) => Err(Error::InvalidRow),
        }
    }

    pub fn attach(&mut self, slot: usize, column: ColumnReader) -> Result<(), Error> {
        if column.len() != self.rows || self.column(slot)?.written() != 0 {
            return Err(Error::InvalidRow);
        }
        self.columns[slot] = Output::Ready(column);
        Ok(())
    }

    pub fn forward(&mut self, out: usize, input: &Batch, src: usize) -> Result<(), Error> {
        self.attach(out, input.column(src)?.clone())
    }

    pub fn finish(self) -> Result<Batch, Error> {
        let rows = self.rows;
        self.finish_rows(rows)
    }

    /// Seal a short read when the cursor reaches EOF before the requested capacity.
    pub fn finish_rows(self, rows: usize) -> Result<Batch, Error> {
        if rows > self.rows {
            return Err(Error::InvalidRow);
        }
        let columns = self
            .columns
            .into_iter()
            .map(|out| match out {
                Output::Write(mut writer) => {
                    writer.rows = rows;
                    writer.finish()
                }
                Output::Ready(col) if col.len() == rows => Ok(col),
                Output::Ready(_) => Err(Error::InvalidRow),
            })
            .collect::<Result<_, _>>()?;
        Ok(Batch { rows, columns })
    }
}

macro_rules! numeric_output {
    ($method:ident, $native_type:ty, $kind:ident) => {
        /// Borrow an exclusive initialized output. The kernel marks SQL NULLs with set_valid.
        pub fn $method(&mut self) -> Option<NumericOutput<'_, $native_type>> {
            let mut numbers = match self.values {
                Values::Nulls(0, Some(ref declaration)) => Numbers::for_type(declaration)?,
                Values::Nulls(0, None) => Numbers::$kind(Vec::new()),
                _ => return None,
            };
            let Numbers::$kind(values) = &mut numbers else {
                return None;
            };
            values.resize(self.rows, <$native_type>::default());
            self.values = Values::Numeric(numbers, NullBufferBuilder::new_with_len(self.rows));
            let Values::Numeric(Numbers::$kind(values), validity) = &mut self.values else {
                unreachable!()
            };
            Some(NumericOutput { values, validity })
        }
    };
}

impl ColumnWriter {
    fn written(&self) -> usize {
        match &self.values {
            Values::Nulls(n, _) => *n,
            Values::Numeric(_, validity) => validity.len(),
            Values::Bytes(_, data) => data.len(),
            Values::Single(_) => 1,
            Values::Other(v) => v.len(),
        }
    }

    /// Write logical rows in order. Untyped NULLs acquire their physical
    /// representation when the first non-NULL value arrives.
    pub fn set(&mut self, row: usize, value: Value) -> Result<(), Error> {
        if row != self.written() || row >= self.rows {
            return Err(Error::InvalidRow);
        }
        match (&mut self.values, value) {
            (Values::Nulls(n, _), Value::Null) => *n += 1,
            (Values::Nulls(n, declaration), value) => {
                let capacity = self.rows.min(64).max(*n + 1);
                if let Some(data) = Numbers::start(declaration.as_ref(), &value, *n, capacity) {
                    let mut validity = NullBufferBuilder::new(capacity);
                    validity.append_n_nulls(*n);
                    validity.append_non_null();
                    self.values = Values::Numeric(data, validity);
                } else if self.rows == 1 {
                    // Keep shared expression results alive. Copying a single string into
                    // offsets and data buffers would break sharing with other outputs.
                    self.values = Values::Single(value);
                } else if let Some((kind, data)) =
                    ByteKind::start(declaration.as_ref(), &value, *n, capacity)
                {
                    self.values = Values::Bytes(kind, Box::new(data));
                } else {
                    let mut values = Vec::with_capacity(capacity);
                    values.resize(*n, Value::Null);
                    values.push(value);
                    self.values = Values::Other(values);
                }
            }
            (Values::Numeric(values, validity), value) => {
                if values.push(&value) {
                    validity.append(!value.is_null());
                } else {
                    // Untyped SQL expressions can change their payload kind between rows.
                    let mut mixed: Vec<_> = (0..row)
                        .map(|i| {
                            if validity.is_valid(i) {
                                values.value(i)
                            } else {
                                Value::Null
                            }
                        })
                        .collect();
                    mixed.push(value);
                    self.values = Values::Other(mixed);
                }
            }
            (Values::Bytes(kind, data), value) => {
                if !kind.push(data, &value) {
                    let packed = data.finish();
                    let mut mixed = Vec::with_capacity(row + 1);
                    mixed.extend((0..row).map(|i| kind.get(&packed, i).into_owned()));
                    mixed.push(value);
                    self.values = Values::Other(mixed);
                }
            }
            (Values::Single(_), _) => return Err(Error::InvalidRow),
            (Values::Other(values), value) => values.push(value),
        }
        Ok(())
    }

    pub fn set_i64(&mut self, row: usize, value: i64) -> Result<(), Error> {
        self.set(row, Value::Signed(value))
    }
    pub fn set_null(&mut self, row: usize) -> Result<(), Error> {
        self.set(row, Value::Null)
    }
    pub fn set_bytes(&mut self, row: usize, value: &[u8]) -> Result<(), Error> {
        self.set(row, Value::Binary(value.into()))
    }

    numeric_output!(i64_output, i64, Signed);
    numeric_output!(u64_output, u64, Unsigned);
    numeric_output!(f32_output, f32, Float32);
    numeric_output!(f64_output, f64, Float64);

    fn finish(self) -> Result<ColumnReader, Error> {
        if self.written() != self.rows {
            return Err(Error::InvalidRow);
        }
        let data = match self.values {
            Values::Nulls(..) => ColumnData::Constant(Value::Null),
            Values::Numeric(numbers, validity) => {
                ColumnData::Numeric(numbers.finish(validity.build()))
            }
            Values::Bytes(kind, mut data) => ColumnData::Bytes(kind, data.finish()),
            Values::Single(value) => ColumnData::Constant(value),
            Values::Other(values) => ColumnData::Values(values.into_boxed_slice()),
        };
        Ok(ColumnReader::new(data, self.rows))
    }
}
