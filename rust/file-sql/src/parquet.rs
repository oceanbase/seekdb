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

use std::fs::File;

use parquet::column::reader::ColumnReader;
use parquet::errors::{ParquetError, Result};
use parquet::file::reader::{FileReader, SerializedFileReader};

pub struct ParquetFile(SerializedFileReader<File>);

#[derive(Default)]
pub struct Cell {
    pub present: bool,
    pub integer: i64,
    pub real: f64,
    pub bytes: Vec<u8>,
}

impl ParquetFile {
    pub fn open(file: File) -> Result<Self> {
        SerializedFileReader::new(file).map(Self)
    }

    pub fn metadata(&self) -> &parquet::file::metadata::ParquetMetaData {
        self.0.metadata()
    }

    pub fn column(
        &self,
        group: usize,
        column: usize,
        count: usize,
        mut string_budget: usize,
    ) -> Result<Vec<Cell>> {
        if group >= self.0.num_row_groups() {
            return Err(invalid());
        }
        let group = self.0.get_row_group(group)?;
        if column >= group.num_columns()
            || group.metadata().num_rows() != count as i64
            || count > (1 << 20)
        {
            return Err(invalid());
        }
        let mut levels = Vec::new();
        let optional = group
            .metadata()
            .column(column)
            .column_descr()
            .max_def_level()
            == 1;
        let mut cells = Vec::with_capacity(count);
        let mut set_bytes = |cell: &mut Cell, bytes: &[u8]| -> Result<()> {
            if bytes.len() > (16 << 20) {
                return Err(invalid());
            }
            string_budget = string_budget.checked_sub(bytes.len()).ok_or_else(invalid)?;
            cell.bytes.extend_from_slice(bytes);
            Ok(())
        };
        // Decode bounded batches so dictionary expansion is charged before the
        // full column is materialized. Only the requested column is opened.
        macro_rules! decode {
            ($reader:expr, |$cell:ident, $value:ident| $convert:block) => {{
                let mut reader = $reader;
                let mut values = Vec::new();
                while cells.len() < count {
                    let batch = (count - cells.len()).min(256);
                    levels.clear();
                    values.clear();
                    let (records, present, _) = reader.read_records(
                        batch,
                        optional.then_some(&mut levels),
                        None,
                        &mut values,
                    )?;
                    if records == 0
                        || records > batch
                        || present != values.len()
                        || (optional && levels.len() != records)
                    {
                        return Err(invalid());
                    }
                    let mut iter = values.iter();
                    for i in 0..records {
                        let mut $cell = Cell::default();
                        if !optional || levels[i] == 1 {
                            let $value = iter.next().ok_or_else(invalid)?;
                            $cell.present = true;
                            $convert
                        } else if levels[i] != 0 {
                            return Err(invalid());
                        }
                        cells.push($cell);
                    }
                    if iter.next().is_some() {
                        return Err(invalid());
                    }
                }
            }};
        }
        match group.get_column_reader(column)? {
            ColumnReader::BoolColumnReader(r) => decode!(r, |cell, v| {
                cell.integer = i64::from(*v);
            }),
            ColumnReader::Int32ColumnReader(r) => decode!(r, |cell, v| {
                cell.integer = i64::from(*v);
            }),
            ColumnReader::Int64ColumnReader(r) => decode!(r, |cell, v| {
                cell.integer = *v;
            }),
            ColumnReader::Int96ColumnReader(r) => decode!(r, |cell, v| {
                let parts = v.data();
                let nanos = (u64::from(parts[1]) << 32) | u64::from(parts[0]);
                if nanos >= 86_400_000_000_000 {
                    return Err(invalid());
                }
                cell.integer = (i64::from(parts[2]) - 2_440_588)
                    .checked_mul(86_400_000_000)
                    .and_then(|day| day.checked_add((nanos / 1000) as i64))
                    .ok_or_else(invalid)?;
            }),
            ColumnReader::FloatColumnReader(r) => decode!(r, |cell, v| {
                cell.real = f64::from(*v);
            }),
            ColumnReader::DoubleColumnReader(r) => decode!(r, |cell, v| {
                cell.real = *v;
            }),
            ColumnReader::ByteArrayColumnReader(r) => decode!(r, |cell, v| {
                set_bytes(&mut cell, v.data())?;
            }),
            ColumnReader::FixedLenByteArrayColumnReader(r) => decode!(r, |cell, v| {
                set_bytes(&mut cell, v.data())?;
            }),
        }
        Ok(cells)
    }
}

fn invalid() -> ParquetError {
    ParquetError::General("invalid File SQL Parquet column or size limit exceeded".into())
}
