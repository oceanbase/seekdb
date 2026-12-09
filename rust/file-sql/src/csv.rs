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

use std::io::{self, BufRead};

use csv_core::{ReadRecordResult, ReaderBuilder, Terminator};

pub struct Field {
    pub bytes: Vec<u8>,
    pub quoted: bool,
}

#[derive(Clone, Copy)]
enum State {
    Start,
    Plain,
    Quoted,
    Escaped,
    Closed,
}

pub struct CsvReader<R> {
    input: R,
    decoder: csv_core::Reader,
    delimiter: u8,
    quote: u8,
    escape: u8,
    first: bool,
    raw: Vec<u8>,
    quoted: Vec<bool>,
    ends: Vec<usize>,
    decoded: Vec<u8>,
}

const MAX_FIELD: usize = 16 << 20;
const MAX_COLUMNS: usize = 1024;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid CSV record")
}

impl<R: BufRead> CsvReader<R> {
    pub fn new(input: R, delimiter: u8, quote: u8, escape: u8) -> Self {
        let decoder = ReaderBuilder::new()
            .delimiter(delimiter)
            .quote(quote)
            .double_quote(escape == quote)
            .escape((escape != quote).then_some(escape))
            .terminator(Terminator::Any(b'\n'))
            .build();
        Self {
            input,
            decoder,
            delimiter,
            quote,
            escape,
            first: true,
            raw: vec![],
            quoted: vec![],
            ends: vec![],
            decoded: vec![],
        }
    }

    pub fn next_record(&mut self) -> io::Result<Option<Vec<Field>>> {
        if self.first {
            self.first = false;
            if self.input.fill_buf()?.starts_with(b"\xef\xbb\xbf") {
                self.input.consume(3);
            }
        }
        self.raw.clear();
        self.quoted.clear();
        let mut state = State::Start;
        let mut quoted = false;
        let mut size = 0usize;
        // csv-core intentionally accepts malformed quoting and discards quote
        // provenance. Capture both constraints while framing the SQL record.
        'record: loop {
            let input = self.input.fill_buf()?;
            if input.is_empty() {
                if matches!(state, State::Quoted | State::Escaped) {
                    return Err(invalid());
                }
                if self.raw.is_empty() {
                    return Ok(None);
                }
                break;
            }
            let mut consumed = 0;
            let mut end = None;
            for &byte in input {
                consumed += 1;
                state = match state {
                    State::Quoted if self.escape != self.quote && byte == self.escape => {
                        State::Escaped
                    }
                    State::Quoted if byte == self.quote => State::Closed,
                    State::Quoted | State::Escaped => {
                        size += 1;
                        State::Quoted
                    }
                    State::Closed if byte == self.quote && self.escape == self.quote => {
                        size += 1;
                        State::Quoted
                    }
                    State::Start if byte == self.quote => {
                        quoted = true;
                        State::Quoted
                    }
                    _ if byte == self.delimiter => {
                        self.quoted.push(quoted);
                        if self.quoted.len() >= MAX_COLUMNS {
                            return Err(io::ErrorKind::FileTooLarge.into());
                        }
                        quoted = false;
                        size = 0;
                        State::Start
                    }
                    _ if matches!(byte, b'\r' | b'\n') => {
                        end = Some(byte);
                        break;
                    }
                    State::Closed => return Err(invalid()),
                    _ if byte == self.quote => return Err(invalid()),
                    _ => {
                        size += 1;
                        State::Plain
                    }
                };
                if size > MAX_FIELD {
                    return Err(io::ErrorKind::FileTooLarge.into());
                }
            }
            let bytes = consumed - usize::from(end.is_some());
            self.raw.extend_from_slice(&input[..bytes]);
            self.input.consume(consumed);
            if let Some(term) = end {
                if term == b'\r' && self.input.fill_buf()?.first() == Some(&b'\n') {
                    self.input.consume(1);
                }
                break 'record;
            }
        }
        self.quoted.push(quoted);
        if self.raw.is_empty() {
            return Ok(Some(vec![Field {
                bytes: vec![],
                quoted: false,
            }]));
        }
        self.raw.push(b'\n');
        self.decoded.resize(self.raw.len(), 0);
        self.ends.resize(self.quoted.len() + 1, 0);
        let (status, consumed, _, count) =
            self.decoder
                .read_record(&self.raw, &mut self.decoded, &mut self.ends);
        if status != ReadRecordResult::Record
            || consumed != self.raw.len()
            || count != self.quoted.len()
        {
            return Err(invalid());
        }
        let mut start = 0;
        let fields = self
            .quoted
            .iter()
            .zip(&self.ends)
            .map(|(&quoted, &end)| {
                let bytes = self.decoded[start..end].to_vec();
                start = end;
                Field { bytes, quoted }
            })
            .collect();
        Ok(Some(fields))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    #[test]
    fn preserves_null_marker_provenance_and_split_escaped_quotes() {
        let data = b"NULL,\"NULL\",\"a\"\"b\nc\"\r\n\r\nlast,";
        let mut reader = CsvReader::new(BufReader::with_capacity(2, &data[..]), b',', b'"', b'"');
        let row = reader.next_record().unwrap().unwrap();
        assert_eq!(
            row.iter()
                .map(|field| (field.bytes.as_slice(), field.quoted))
                .collect::<Vec<_>>(),
            [
                (b"NULL".as_slice(), false),
                (b"NULL".as_slice(), true),
                (b"a\"b\nc".as_slice(), true)
            ]
        );
        assert_eq!(reader.next_record().unwrap().unwrap()[0].bytes, b"");
        let row = reader.next_record().unwrap().unwrap();
        assert_eq!(row.len(), 2);
        assert_eq!(row[0].bytes, b"last");
        assert!(row[1].bytes.is_empty());
        assert!(reader.next_record().unwrap().is_none());
    }

    #[test]
    fn rejects_malformed_quoting() {
        for bytes in [b"a\"b".as_slice(), b"\"unterminated", b"\"closed\"x"] {
            let mut reader = CsvReader::new(bytes, b',', b'"', b'"');
            assert!(reader.next_record().is_err());
        }
    }
}
