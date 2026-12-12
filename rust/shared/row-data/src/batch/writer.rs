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

use super::{Batch, ColumnData, ColumnReader};
use crate::{Error, Value};
use arrow_array::Int64Array;
use arrow_buffer::NullBufferBuilder;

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
    Nulls(usize),
    I64(Vec<i64>, NullBufferBuilder),
    Other(Vec<Value>),
}

pub struct I64Output<'a> {
    pub values: &'a mut [i64],
    validity: &'a mut NullBufferBuilder,
}

impl I64Output<'_> {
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
        let columns = (0..width)
            .map(|_| {
                Output::Write(ColumnWriter {
                    rows,
                    values: Values::Nulls(0),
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

impl ColumnWriter {
    fn written(&self) -> usize {
        match &self.values {
            Values::Nulls(n) => *n,
            Values::I64(v, _) => v.len(),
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
            (Values::Nulls(n), Value::Null) => *n += 1,
            (Values::Nulls(n), Value::Signed(x)) => {
                let mut values = Vec::with_capacity(self.rows.min(64).max(*n + 1));
                values.resize(*n, 0);
                values.push(x);
                let mut validity = NullBufferBuilder::new(values.capacity());
                validity.append_n_nulls(*n);
                validity.append_non_null();
                self.values = Values::I64(values, validity);
            }
            (Values::Nulls(n), value) => {
                let mut values = Vec::with_capacity(self.rows.min(64).max(*n + 1));
                values.resize(*n, Value::Null);
                values.push(value);
                self.values = Values::Other(values);
            }
            (Values::I64(values, validity), Value::Signed(x)) => {
                values.push(x);
                validity.append_non_null();
            }
            (Values::I64(values, validity), Value::Null) => {
                values.push(0);
                validity.append_null();
            }
            (Values::I64(values, validity), value) => {
                // A dynamically typed SQL result can vary across rows.
                let mut scalars: Vec<_> = values
                    .iter()
                    .enumerate()
                    .map(|(i, &x)| {
                        if validity.is_valid(i) {
                            Value::Signed(x)
                        } else {
                            Value::Null
                        }
                    })
                    .collect();
                scalars.push(value);
                self.values = Values::Other(scalars);
            }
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

    /// Reserve the entire output for a typed kernel. Values start at zero and
    /// are all valid. The caller sets the validity of SQL NULL rows explicitly.
    pub fn i64_output(&mut self) -> Option<I64Output<'_>> {
        if !matches!(self.values, Values::Nulls(0)) {
            return None;
        }
        self.values = Values::I64(
            vec![0; self.rows],
            NullBufferBuilder::new_with_len(self.rows),
        );
        let Values::I64(values, validity) = &mut self.values else {
            unreachable!()
        };
        Some(I64Output { values, validity })
    }

    fn finish(self) -> Result<ColumnReader, Error> {
        if self.written() != self.rows {
            return Err(Error::InvalidRow);
        }
        let data = match self.values {
            Values::Nulls(_) => ColumnData::Constant(Value::Null),
            Values::I64(values, validity) => {
                ColumnData::I64(Int64Array::new(values.into(), validity.build()))
            }
            Values::Other(values) => ColumnData::Values(values.into_boxed_slice()),
        };
        Ok(ColumnReader::new(data, self.rows))
    }
}
