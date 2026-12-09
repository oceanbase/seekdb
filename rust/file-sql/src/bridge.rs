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

use crate::csv::CsvReader;
use std::{fs::File, io::BufReader};

#[cxx::bridge(namespace = "oceanbase::sql::file_sql")]
mod ffi {
    struct CsvField {
        bytes: Vec<u8>,
        quoted: bool,
    }
    enum CsvStatus {
        Ok,
        End,
        Invalid,
        TooLarge,
        Io,
    }
    struct CsvRecord {
        fields: Vec<CsvField>,
        status: CsvStatus,
    }
    struct ColumnSchema {
        name: String,
        physical: i32,
        converted: i32,
        logical: i32,
        width: i32,
        is_signed: bool,
        length: i32,
        optional: bool,
    }
    struct Chunk {
        offset: i64,
        dictionary: i64,
        size: i64,
    }
    struct Group {
        rows: i64,
        chunks: Vec<Chunk>,
    }
    struct Metadata {
        valid: bool,
        supported: bool,
        rows: i64,
        columns: Vec<ColumnSchema>,
        groups: Vec<Group>,
    }
    struct ParquetCell {
        present: bool,
        integer: i64,
        real: f64,
        bytes: Vec<u8>,
    }
    struct ColumnResult {
        valid: bool,
        cells: Vec<ParquetCell>,
    }
    extern "Rust" {
        type ParquetSource;
        unsafe fn new_parquet_source(fd: i32) -> Box<ParquetSource>;
        fn metadata(self: &ParquetSource) -> Metadata;
        fn column(
            self: &ParquetSource,
            group: usize,
            index: usize,
            rows: usize,
            budget: usize,
        ) -> ColumnResult;
        type CsvFile;
        unsafe fn new_csv_file(fd: i32, delimiter: u8, quote: u8, escape: u8) -> Box<CsvFile>;
        fn next_record(self: &mut CsvFile) -> CsvRecord;
    }
}

struct CsvFile(Option<CsvReader<BufReader<File>>>);

// SAFETY: the caller holds this verified descriptor open for the duration of the call.
unsafe fn new_csv_file(fd: i32, delimiter: u8, quote: u8, escape: u8) -> Box<CsvFile> {
    Box::new(CsvFile(unsafe { clone_file(fd) }.map(|f| {
        CsvReader::new(BufReader::new(f), delimiter, quote, escape)
    })))
}

unsafe fn clone_file(fd: i32) -> Option<File> {
    #[cfg(unix)]
    {
        use std::os::fd::BorrowedFd;
        unsafe { BorrowedFd::borrow_raw(fd) }
            .try_clone_to_owned()
            .ok()
            .map(File::from)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::BorrowedHandle;
        // The descriptor is owned by the C++ caller until this function returns.
        let handle = unsafe { libc::get_osfhandle(fd) };
        if handle == -1 || handle == -2 {
            return None;
        }
        unsafe { BorrowedHandle::borrow_raw(handle as _) }
            .try_clone_to_owned()
            .ok()
            .map(File::from)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = fd;
        None
    }
}

impl CsvFile {
    fn next_record(&mut self) -> ffi::CsvRecord {
        let mut result = ffi::CsvRecord {
            fields: Vec::new(),
            status: ffi::CsvStatus::Io,
        };
        if let Some(reader) = &mut self.0 {
            match reader.next_record() {
                Ok(Some(fields)) => {
                    result.status = ffi::CsvStatus::Ok;
                    result.fields = fields
                        .into_iter()
                        .map(|f| ffi::CsvField {
                            bytes: f.bytes,
                            quoted: f.quoted,
                        })
                        .collect()
                }
                Ok(None) => result.status = ffi::CsvStatus::End,
                Err(e) => {
                    result.status = match e.kind() {
                        std::io::ErrorKind::InvalidData => ffi::CsvStatus::Invalid,
                        std::io::ErrorKind::FileTooLarge => ffi::CsvStatus::TooLarge,
                        _ => ffi::CsvStatus::Io,
                    }
                }
            }
        }
        result
    }
}

struct ParquetSource(Option<crate::parquet::ParquetFile>);

unsafe fn new_parquet_source(fd: i32) -> Box<ParquetSource> {
    Box::new(ParquetSource(
        unsafe { clone_file(fd) }.and_then(|file| crate::parquet::ParquetFile::open(file).ok()),
    ))
}

impl ParquetSource {
    fn metadata(&self) -> ffi::Metadata {
        use parquet::basic::{ConvertedType as C, LogicalType as L, TimeUnit};
        let mut out = ffi::Metadata {
            valid: false,
            supported: true,
            rows: 0,
            columns: vec![],
            groups: vec![],
        };
        let Some(source) = &self.0 else { return out };
        let meta = source.metadata();
        let file = meta.file_metadata();
        out.rows = file.num_rows();
        let schema = file.schema_descr();
        for col in schema.columns() {
            if col.path().parts().len() != 1 || col.max_rep_level() != 0 {
                out.supported = false;
                return out;
            }
            // Use the Parquet format's wire tags for the existing SQL type mapping.
            let converted = match col.converted_type() {
                C::NONE => -1,
                C::UTF8 => 0,
                C::DATE => 6,
                C::TIMESTAMP_MILLIS => 9,
                C::TIMESTAMP_MICROS => 10,
                C::UINT_8 => 11,
                C::UINT_16 => 12,
                C::UINT_32 => 13,
                C::INT_8 => 15,
                C::INT_16 => 16,
                C::INT_32 => 17,
                C::INT_64 => 18,
                _ => {
                    out.supported = false;
                    return out;
                }
            };
            let mut width = 0;
            let mut signed = true;
            let logical = match col.logical_type_ref() {
                None => 0,
                Some(L::String) => 1,
                Some(L::Date) => 2,
                Some(L::Timestamp(t)) => match t.unit {
                    TimeUnit::MILLIS => 3,
                    TimeUnit::MICROS => 4,
                    TimeUnit::NANOS => 5,
                },
                Some(L::Integer(i)) => {
                    width = i32::from(i.bit_width);
                    signed = i.is_signed;
                    6
                }
                _ => {
                    out.supported = false;
                    return out;
                }
            };
            out.columns.push(ffi::ColumnSchema {
                name: col.name().to_owned(),
                physical: col.physical_type() as i32,
                converted,
                logical,
                width,
                is_signed: signed,
                length: col.type_length(),
                optional: col.max_def_level() == 1,
            });
        }
        for group in meta.row_groups() {
            if group.num_columns() != out.columns.len() || group.num_rows() < 0 {
                return out;
            }
            let mut chunks = Vec::with_capacity(group.num_columns());
            for (index, col) in group.columns().iter().enumerate() {
                if col.file_path().is_some()
                    || col.num_values() != group.num_rows()
                    || col.column_path().parts() != [out.columns[index].name.as_str()]
                    || col.column_type() as i32 != out.columns[index].physical
                {
                    return out;
                }
                chunks.push(ffi::Chunk {
                    offset: col.data_page_offset(),
                    dictionary: col.dictionary_page_offset().unwrap_or(-1),
                    size: col.compressed_size(),
                });
            }
            out.groups.push(ffi::Group {
                rows: group.num_rows(),
                chunks,
            });
        }
        out.valid = true;
        out
    }

    fn column(&self, group: usize, index: usize, rows: usize, budget: usize) -> ffi::ColumnResult {
        let cells = self
            .0
            .as_ref()
            .and_then(|source| source.column(group, index, rows, budget).ok());
        match cells {
            Some(cells) => ffi::ColumnResult {
                valid: true,
                cells: cells
                    .into_iter()
                    .map(|v| ffi::ParquetCell {
                        present: v.present,
                        integer: v.integer,
                        real: v.real,
                        bytes: v.bytes,
                    })
                    .collect(),
            },
            None => ffi::ColumnResult {
                valid: false,
                cells: Vec::new(),
            },
        }
    }
}
