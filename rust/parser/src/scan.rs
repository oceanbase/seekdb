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

use crate::ast::{Literal, LiteralKind as Kind, ScanOptions, ScanResult, ValuesPosition};
use crate::lex::{decode_string_into, identifier, quoted_end, space};

pub fn scan_sql(input: &[u8], options: ScanOptions) -> ScanResult {
    let mut result = ScanResult {
        sql: Vec::with_capacity(input.len()),
        literals: Vec::new(),
        literal_text: Vec::new(),
        parameter_names: Vec::new(),
        ordinal_parameters: 0,
        values: Vec::new(),
        insert_values_offset: 0,
        error: String::new(),
        error_offset: 0,
    };
    if options.mode.postgres {
        let raw = input.strip_suffix(&[0]).unwrap_or(input);
        if let Some(offset) = crate::lex::postgres_utf8_error_offset(raw) {
            result.error = "invalid UTF-8 byte sequence".into();
            result.error_offset = offset;
            return result;
        }
    }
    let sql = &input[..crate::prefix::normalized_sql_length(input)];
    let mut scanner = Scanner {
        sql,
        pos: 0,
        copy_start: 0,
        options,
        result,
        inserts: 0,
        brace_depth: 0,
    };
    scanner.run();
    scanner.result
}

struct Scanner<'a> {
    sql: &'a [u8],
    pos: usize,
    copy_start: usize,
    options: ScanOptions,
    result: ScanResult,
    inserts: usize,
    brace_depth: usize,
}

impl<'a> Scanner<'a> {
    fn run(&mut self) {
        loop {
            self.pos = self.skip_space(self.pos);
            if self.pos == self.sql.len() {
                break;
            }
            let start = self.pos;
            match self.scan_token(start) {
                Ok(false) => {}
                Ok(true) => {
                    self.flush_sql(self.pos);
                    return;
                }
                Err(offset) => {
                    self.flush_sql(start);
                    self.result.error = "invalid SQL token".into();
                    self.result.error_offset = offset;
                    return;
                }
            }
        }
        self.flush_sql(self.pos);
    }

    // Unformatted text passes through as one source range between edits.
    fn flush_sql(&mut self, end: usize) {
        if !self.options.format && self.copy_start < end {
            self.result.sql.extend_from_slice(&self.sql[self.copy_start..end]);
            self.copy_start = end;
        }
    }

    fn skip_sql(&mut self, start: usize) {
        self.flush_sql(start);
        self.copy_start = self.pos;
    }

    fn sql_offset(&self, pos: usize) -> usize {
        if self.options.format {
            self.result.sql.len()
        } else {
            self.result.sql.len() + (pos - self.copy_start)
        }
    }

    fn byte(&self, pos: usize) -> u8 {
        self.sql.get(pos).copied().unwrap_or(0)
    }

    fn skip_space(&self, mut pos: usize) -> usize {
        while space(self.byte(pos)) {
            pos += 1;
        }
        pos
    }

    fn word_end(&self, mut pos: usize) -> usize {
        while identifier(self.byte(pos)) {
            pos += 1;
        }
        pos
    }

    fn qualified_end(&self, mut pos: usize) -> usize {
        while identifier(self.byte(pos)) {
            pos = self.word_end(pos);
            if self.byte(pos) == b'.' {
                pos += 1;
            }
        }
        pos
    }

    fn qualified_tail(&self, mut pos: usize) -> usize {
        while self.byte(pos) == b'.' {
            let next = pos + 1;
            if self.byte(next) == b'`' {
                match quoted_end(self.sql, next, false) {
                    Some(end) => pos = end,
                    None => break,
                }
            } else if identifier(self.byte(next)) {
                pos = self.qualified_end(next);
            } else {
                break;
            }
        }
        pos
    }

    fn normal(&mut self, start: usize, preserve_case: bool) {
        if !self.options.format {
            return;
        }
        let bytes = &self.sql[start..self.pos];
        if !preserve_case && !self.options.preserve_case {
            if let Ok(text) = std::str::from_utf8(bytes) {
                for ch in text.chars() {
                    let mut uppercase = ch.to_uppercase();
                    let first = uppercase.next().unwrap();
                    let formatted = if uppercase.next().is_none() { first } else { ch };
                    let mut encoded = [0; 4];
                    self.result.sql.extend_from_slice(formatted.encode_utf8(&mut encoded).as_bytes());
                }
            } else {
                self.result.sql.extend_from_slice(bytes);
            }
        } else {
            self.result.sql.extend_from_slice(bytes);
        }
        self.result.sql.push(b' ');
    }

    fn trim_output_space(&mut self) {
        while self.result.sql.last().is_some_and(|byte| space(*byte)) {
            self.result.sql.pop();
        }
    }

    fn comment_separator(&mut self) {
        if self.pos < self.sql.len()
            && !space(self.byte(self.pos))
            && self.result.sql.last().is_some_and(|byte| !space(*byte))
        {
            self.result.sql.push(b' ');
        }
    }

    fn literal(
        &mut self,
        start: usize,
        kind: Kind,
        value: u64,
        content_start: usize,
        first: Option<usize>,
    ) {
        if !self.options.parameterize && !self.options.format {
            self.normal(start, false);
            return;
        }
        self.skip_sql(start);
        self.result.literals.push(Literal {
            kind,
            start,
            end: self.pos,
            sql_offset: self.result.sql.len(),
            value,
            content_start,
            content_end: self.result.literal_text.len(),
            concatenated: first.is_some(),
            first_part_length: first.unwrap_or(0),
        });
        self.result.sql.push(b'?');
        if self.options.format {
            self.result.sql.push(b' ');
        }
    }

    fn comment_end(&self, start: usize) -> Result<usize, usize> {
        let nested = self.options.mode.postgres || self.byte(start + 2) == b'!';
        crate::lex::block_comment_end(self.sql, start, nested).ok_or(start)
    }

    fn whitespace_end(&self, mut pos: usize) -> Option<usize> {
        if space(self.byte(pos)) {
            return Some(self.skip_space(pos));
        }
        if self.byte(pos) == b'#' && !self.options.mode.postgres {
            pos += 1;
        } else if self.byte(pos) == b'-'
            && self.byte(pos + 1) == b'-'
            && (self.options.mode.postgres || space(self.byte(pos + 2)))
        {
            pos = self.skip_space(pos + 2);
        } else {
            return None;
        }
        while pos < self.sql.len() && !matches!(self.byte(pos), b'\n' | b'\r') {
            pos += 1;
        }
        Some(pos)
    }

    fn postgres_string_gap(&self, mut pos: usize) -> Option<usize> {
        let mut saw_newline = false;
        while pos < self.sql.len() {
            let b = self.byte(pos);
            if matches!(b, b'\n' | b'\r') {
                saw_newline = true;
                pos += 1;
            } else if matches!(b, b' ' | b'\t' | 0x0b | 0x0c) {
                pos += 1;
            } else if b == b'-' && self.byte(pos + 1) == b'-' {
                pos += 2;
                while pos < self.sql.len() && !matches!(self.byte(pos), b'\n' | b'\r') {
                    pos += 1;
                }
            } else {
                break;
            }
        }
        saw_newline.then_some(pos)
    }

    fn string_gap_end(&self, pos: usize) -> Option<usize> {
        if self.options.mode.postgres {
            self.postgres_string_gap(pos)
        } else {
            self.whitespace_end(pos)
        }
    }

    fn scan_postgres_uident(&mut self, start: usize, at: usize) -> Result<(), usize> {
        let end = quoted_end(self.sql, at + 2, false).ok_or(start)?;
        self.pos = end;
        let uescape = self.postgres_uescape_value(start)?;
        let decoded = crate::lex::decode_unicode_escape_strings(
            &[&self.sql[at + 2..end]],
            uescape.as_deref(),
        )
        .map_err(|_| start)?;
        if decoded.is_empty() {
            return Err(start);
        }
        Ok(())
    }

    fn postgres_qualified_tail(&mut self, start: usize) -> Result<(bool, bool), usize> {
        let mut qualified = false;
        let mut preserve_case = false;
        while self.byte(self.pos) == b'.' {
            qualified = true;
            let next = self.pos + 1;
            if matches!(self.byte(next), b'u' | b'U')
                && self.byte(next + 1) == b'&'
                && self.byte(next + 2) == b'"'
            {
                self.scan_postgres_uident(start, next)?;
                preserve_case = true;
            } else if self.byte(next) == b'"' {
                let end = quoted_end(self.sql, next, false).ok_or(start)?;
                if end == next + 2 {
                    return Err(start);
                }
                self.pos = end;
                preserve_case = true;
            } else if matches!(self.byte(next), b'e' | b'E') && self.byte(next + 1) == b'\''
                || matches!(self.byte(next), b'n' | b'N') && self.byte(next + 1) == b'\''
                || matches!(self.byte(next), b'u' | b'U')
                    && self.byte(next + 1) == b'&'
                    && self.byte(next + 2) == b'\''
            {
                self.pos = next;
                break;
            } else if identifier(self.byte(next))
                && !self.byte(next).is_ascii_digit()
                && self.byte(next) != b'$'
            {
                self.pos = self.word_end(next);
            } else {
                self.pos = next;
                break;
            }
        }
        Ok((qualified, preserve_case))
    }

    fn string(&mut self, start: usize, kind: Kind, backslash_escapes: bool) -> Result<(), usize> {
        let quote = self.byte(self.pos);
        if quote == b'"' && (self.options.mode.postgres || self.options.mode.ansi_quotes) {
            let end = quoted_end(self.sql, self.pos, false).ok_or(start)?;
            if self.options.mode.postgres && end == self.pos + 2 {
                return Err(start);
            }
            self.pos = end;
            if self.options.mode.postgres {
                let (_, preserve) = self.postgres_qualified_tail(start)?;
                self.normal(start, preserve);
            } else {
                self.normal(start, false);
            }
            return Ok(());
        }
        let content_start = self.result.literal_text.len();
        let mut first = None;
        loop {
            let end = quoted_end(self.sql, self.pos, backslash_escapes).ok_or(start)?;
            decode_string_into(
                &self.sql[self.pos..end],
                !backslash_escapes,
                &mut self.result.literal_text,
            );
            self.pos = end;
            if let Some(next) = self.string_gap_end(end) {
                if self.byte(next) == quote {
                    first.get_or_insert(self.result.literal_text.len() - content_start);
                    self.pos = next;
                    continue;
                }
            }
            break;
        }
        if self.options.mode.postgres
            && crate::lex::validate_postgres_utf8(&self.result.literal_text[content_start..]).is_err()
        {
            return Err(start);
        }
        self.literal(start, kind, i64::MAX as u64, content_start, first);
        Ok(())
    }

    fn postgres_quoted_segments(&mut self, start: usize, backslash_escapes: bool) -> Result<Vec<&'a [u8]>, usize> {
        let mut parts = Vec::new();
        loop {
            let end = quoted_end(self.sql, self.pos, backslash_escapes).ok_or(start)?;
            parts.push(&self.sql[self.pos..end]);
            self.pos = end;
            if let Some(next) = self.postgres_string_gap(end) {
                if self.byte(next) == b'\'' {
                    self.pos = next;
                    continue;
                }
            }
            return Ok(parts);
        }
    }

    fn skip_postgres_trivia(&self, mut pos: usize) -> Result<usize, usize> {
        while pos < self.sql.len() {
            if space(self.byte(pos)) {
                pos = self.skip_space(pos);
            } else if self.byte(pos) == b'-' && self.byte(pos + 1) == b'-' {
                pos += 2;
                while pos < self.sql.len() && !matches!(self.byte(pos), b'\n' | b'\r') {
                    pos += 1;
                }
            } else if self.byte(pos) == b'/' && self.byte(pos + 1) == b'*' {
                pos = self.comment_end(pos)?;
            } else {
                break;
            }
        }
        Ok(pos)
    }

    fn postgres_base_string(&mut self, start: usize, at: usize) -> Result<Option<Vec<u8>>, usize> {
        if let Some(res) = crate::lex::dollar_quoted_body(self.sql, at) {
            let (body, end) = res.map_err(|_| start)?;
            self.pos = end;
            return Ok(Some(body.to_vec()));
        }
        if matches!(self.byte(at), b'e' | b'E') && self.byte(at + 1) == b'\'' {
            self.pos = at + 1;
            let parts = self.postgres_quoted_segments(start, true)?;
            return crate::lex::decode_escape_strings(&parts).map(Some).map_err(|_| start);
        }
        if self.byte(at) == b'\'' {
            self.pos = at;
            let parts = self.postgres_quoted_segments(start, false)?;
            let mut out = Vec::new();
            for p in parts {
                decode_string_into(p, true, &mut out);
            }
            crate::lex::validate_postgres_utf8(&out).map_err(|_| start)?;
            return Ok(Some(out));
        }
        Ok(None)
    }

    fn postgres_uescape_value(&mut self, start: usize) -> Result<Option<Vec<u8>>, usize> {
        let kw_pos = self.skip_postgres_trivia(self.pos)?;
        let Some(word) = self.sql.get(kw_pos..kw_pos + 7) else {
            return Ok(None);
        };
        if !word.eq_ignore_ascii_case(b"uescape")
            || identifier(self.byte(kw_pos + 7))
            || (self.byte(kw_pos + 7) == b'.' && identifier(self.byte(kw_pos + 8)))
        {
            return Ok(None);
        }
        let lit_pos = self.skip_postgres_trivia(kw_pos + 7)?;
        self.postgres_base_string(start, lit_pos)?.ok_or(start).map(Some)
    }

    fn postgres_string_value(&mut self, start: usize, at: usize) -> Result<Option<Vec<u8>>, usize> {
        if matches!(self.byte(at), b'u' | b'U')
            && self.byte(at + 1) == b'&'
            && self.byte(at + 2) == b'\''
        {
            self.pos = at + 2;
            let parts = self.postgres_quoted_segments(start, false)?;
            let uescape = self.postgres_uescape_value(start)?;
            return crate::lex::decode_unicode_escape_strings(&parts, uescape.as_deref())
                .map(Some)
                .map_err(|_| start);
        }
        self.postgres_base_string(start, at)
    }

    fn binary(&mut self, start: usize, quoted: bool, hex: bool) -> Result<bool, usize> {
        let begin = start + 2;
        let mut end = begin;
        while if hex {
            self.byte(end).is_ascii_hexdigit()
        } else {
            matches!(self.byte(end), b'0' | b'1')
        } {
            end += 1;
        }
        if quoted && self.byte(end) != b'\'' {
            if end == self.sql.len() {
                return Err(start);
            }
            self.pos = start + 1;
            self.normal(start, false);
            return Ok(true);
        }
        if !quoted && (end == begin || hex && identifier(self.byte(end))) {
            return Ok(false);
        }
        if quoted && hex && !(end - begin).is_multiple_of(2)
            || !quoted && matches!(self.byte(start + 1), b'X' | b'B')
        {
            return Err(start);
        }
        let content_start = self.result.literal_text.len();
        crate::lex::decode_binary_into(
            &self.sql[begin..end],
            if hex { crate::ast::BinaryNotation::Hex }
            else { crate::ast::BinaryNotation::Bit },
            &mut self.result.literal_text,
        );
        self.pos = end + usize::from(quoted);
        self.literal(start, Kind::Binary, i64::MAX as u64, content_start, None);
        Ok(true)
    }

    fn integer(&self, start: usize, end: usize) -> Option<u64> {
        self.sql[start..end].iter().try_fold(0u64, |value, byte| {
            value.checked_mul(10)?.checked_add(u64::from(byte - b'0'))
        })
    }

    fn number(&mut self, start: usize) {
        let digits = self.pos;
        while self.byte(self.pos).is_ascii_digit() {
            self.pos += 1;
        }
        let mut kind = Kind::Integer;
        let dot = self.byte(self.pos) == b'.';
        if dot {
            kind = Kind::Decimal;
            self.pos += 1;
            while self.byte(self.pos).is_ascii_digit() {
                self.pos += 1;
            }
        }
        let mut exponent_sign = false;
        if matches!(self.byte(self.pos), b'e' | b'E') {
            let exponent = self.pos;
            self.pos += 1;
            exponent_sign = matches!(self.byte(self.pos), b'+' | b'-');
            if exponent_sign {
                self.pos += 1;
            }
            let exponent_digits = self.pos;
            while self.byte(self.pos).is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos > exponent_digits {
                kind = Kind::Float;
            } else if dot {
                self.pos = exponent;
            } else {
                self.pos = self.qualified_end(exponent + 1);
                self.normal(start, false);
                return;
            }
        }
        if !dot && !exponent_sign && identifier(self.byte(self.pos)) {
            self.pos = self.qualified_end(self.pos);
            self.normal(start, false);
            return;
        }
        let mut value = i64::MAX as u64;
        if kind == Kind::Integer {
            if self.byte(start) == b'-' {
                match self.integer(digits, self.pos) {
                    Some(n) if n <= (1u64 << 63) => value = n.wrapping_neg(),
                    _ => {
                        kind = Kind::Decimal;
                        value = i64::MIN as u64;
                    }
                }
            } else {
                match self.integer(start, self.pos) {
                    Some(n) => {
                        value = n;
                        if n > i64::MAX as u64 {
                            kind = Kind::Unsigned;
                        }
                    }
                    None => {
                        kind = Kind::Decimal;
                        value = u64::MAX;
                    }
                }
            }
        }
        self.literal(start, kind, value, self.result.literal_text.len(), None);
    }

    fn placeholder(&mut self, start: usize) -> Result<(), usize> {
        let value = if self.byte(start) == b'?' {
            self.pos += 1;
            let index = self.result.ordinal_parameters;
            self.result.ordinal_parameters += 1;
            index as u64
        } else {
            self.pos += 1;
            if self.byte(self.pos).is_ascii_digit() {
                while self.byte(self.pos).is_ascii_digit() {
                    self.pos += 1;
                }
                self.integer(start + 1, self.pos).ok_or(start)?
            } else {
                self.pos = self.word_end(self.pos);
                let name = std::str::from_utf8(&self.sql[start..self.pos])
                    .map_err(|error| start + error.valid_up_to())?;
                let names = &mut self.result.parameter_names;
                if let Some(index) = names
                    .iter()
                    .position(|item| item.eq_ignore_ascii_case(name))
                {
                    index as u64
                } else {
                    names.push(name.into());
                    (names.len() - 1) as u64
                }
            }
        };
        self.literal(
            start,
            Kind::Placeholder,
            value,
            self.result.literal_text.len(),
            None,
        );
        Ok(())
    }

    fn hint(&mut self, start: usize) -> Result<bool, usize> {
        let mut pos = self.skip_space(self.pos);
        let comment_start = pos;
        while self.byte(pos) == b'/' && self.byte(pos + 1) == b'*' {
            let hint = self.byte(pos + 2) == b'+';
            let end = self.comment_end(pos)?;
            if hint {
                if self.options.filter_hints {
                    self.pos = comment_start;
                    self.normal(start, false);
                    self.pos = end;
                    self.skip_sql(comment_start);
                    self.comment_separator();
                    if self.options.format {
                        self.trim_output_space();
                        self.result.sql.push(b' ');
                    }
                } else {
                    self.pos = end;
                    self.normal(start, false);
                }
                return Ok(true);
            }
            pos = self.skip_space(end);
        }
        Ok(false)
    }

    fn word(&mut self, start: usize) -> Result<(), usize> {
        self.pos = self.word_end(self.pos);
        if self.options.mode.postgres {
            let (qualified, preserve) = self.postgres_qualified_tail(start)?;
            if qualified {
                self.normal(start, preserve);
                return Ok(());
            }
        } else if self.byte(self.pos) == b'.' {
            self.pos = self.qualified_end(self.pos + 1);
            self.normal(start, false);
            return Ok(());
        }
        let word = &self.sql[start..self.pos];
        if word.eq_ignore_ascii_case(b"true") || word.eq_ignore_ascii_case(b"false") {
            self.literal(
                start,
                Kind::Boolean,
                u64::from(word.eq_ignore_ascii_case(b"true")),
                self.result.literal_text.len(),
                None,
            );
            return Ok(());
        }
        if word.eq_ignore_ascii_case(b"null") || word == b"\\N" {
            self.literal(
                start,
                Kind::Null,
                i64::MAX as u64,
                self.result.literal_text.len(),
                None,
            );
            return Ok(());
        }
        if word.eq_ignore_ascii_case(b"date")
            || word.eq_ignore_ascii_case(b"time")
            || word.eq_ignore_ascii_case(b"timestamp")
        {
            let kind = if word.eq_ignore_ascii_case(b"date") {
                Kind::Date
            } else if word.eq_ignore_ascii_case(b"time") {
                Kind::Time
            } else {
                Kind::Timestamp
            };
            if self.options.mode.postgres {
                let lit_pos = self.skip_postgres_trivia(self.pos)?;
                if let Some(decoded) = self.postgres_string_value(start, lit_pos)? {
                    let content_start = self.result.literal_text.len();
                    self.result.literal_text.extend_from_slice(&decoded);
                    self.literal(start, kind, i64::MAX as u64, content_start, None);
                    return Ok(());
                }
            } else {
                let quote = self.whitespace_end(self.pos).unwrap_or(self.pos);
                if matches!(self.byte(quote), b'\'' | b'"') {
                    let end = self.sql[quote + 1..]
                        .iter()
                        .position(|&byte| byte == self.byte(quote))
                        .map(|n| quote + 1 + n)
                        .ok_or(start)?;
                    self.pos = end + 1;
                    let content_start = self.result.literal_text.len();
                    self.result
                        .literal_text
                        .extend_from_slice(&self.sql[quote + 1..end]);
                    self.literal(start, kind, i64::MAX as u64, content_start, None);
                    return Ok(());
                }
            }
        }
        if word.eq_ignore_ascii_case(b"insert") || word.eq_ignore_ascii_case(b"replace") {
            self.inserts += 1;
            if self.inserts > 1 {
                self.result.insert_values_offset = 0;
            }
        }
        if word.eq_ignore_ascii_case(b"values") || word.eq_ignore_ascii_case(b"value") {
            if self.inserts == 1 && self.result.insert_values_offset == 0 {
                self.result.insert_values_offset = self.sql_offset(start) + 1;
            }
            if word.eq_ignore_ascii_case(b"values") {
                self.result.values.push(ValuesPosition {
                    sql_offset: self.sql_offset(start),
                    literal_index: self.result.literals.len(),
                });
            }
        }
        if [b"select".as_slice(), b"insert", b"replace", b"update", b"delete", b"hint"]
            .iter()
            .any(|kw| word.eq_ignore_ascii_case(kw))
        {
            if self.hint(start)? {
                return Ok(());
            }
        } else if word.eq_ignore_ascii_case(b"load") {
            let data = self.skip_space(self.pos);
            if self
                .sql
                .get(data..data + 4)
                .is_some_and(|s| s.eq_ignore_ascii_case(b"data"))
            {
                self.pos = data + 4;
                if self.hint(start)? {
                    return Ok(());
                }
            }
        }
        self.normal(start, false);
        Ok(())
    }

    #[inline]
    fn scan_token(&mut self, start: usize) -> Result<bool, usize> {
        let byte = self.byte(start);
        let escapes = !self.options.mode.postgres && !self.options.mode.no_backslash_escapes;
        match byte {
            b'\'' | b'"' => self.string(start, Kind::String, escapes)?,
            b'`' if !self.options.mode.postgres => {
                self.pos = quoted_end(self.sql, start, false).ok_or(start)?;
                self.pos = self.qualified_tail(self.pos);
                self.normal(start, true);
            }
            b'e' | b'E' if self.options.mode.postgres && self.byte(start + 1) == b'\'' => {
                let decoded = self.postgres_string_value(start, start)?.unwrap();
                let content_start = self.result.literal_text.len();
                self.result.literal_text.extend_from_slice(&decoded);
                self.literal(start, Kind::String, i64::MAX as u64, content_start, None);
            }
            b'u' | b'U'
                if self.options.mode.postgres
                    && self.byte(start + 1) == b'&'
                    && self.byte(start + 2) == b'\'' =>
            {
                let decoded = self.postgres_string_value(start, start)?.unwrap();
                let content_start = self.result.literal_text.len();
                self.result.literal_text.extend_from_slice(&decoded);
                self.literal(start, Kind::String, i64::MAX as u64, content_start, None);
            }
            b'u' | b'U'
                if self.options.mode.postgres
                    && self.byte(start + 1) == b'&'
                    && self.byte(start + 2) == b'"' =>
            {
                self.scan_postgres_uident(start, start)?;
                self.postgres_qualified_tail(start)?;
                self.normal(start, true);
            }
            b'$' if self.options.mode.postgres => {
                if let Some(decoded) = self.postgres_base_string(start, start)? {
                    let content_start = self.result.literal_text.len();
                    self.result.literal_text.extend_from_slice(&decoded);
                    self.literal(start, Kind::String, i64::MAX as u64, content_start, None);
                } else {
                    let mut end = start + 1;
                    while self.byte(end).is_ascii_digit() {
                        end += 1;
                    }
                    if end == start + 1 || identifier(self.byte(end)) {
                        return Err(start);
                    }
                    self.pos = end;
                    self.normal(start, false);
                }
            }
            b'n' | b'N' if self.byte(start + 1) == b'\'' => {
                self.pos += 1;
                let kind = if self.options.mode.postgres {
                    Kind::String
                } else {
                    Kind::NationalString
                };
                self.string(start, kind, escapes)?;
            }
            b'x' | b'X' | b'b' | b'B' if self.byte(start + 1) == b'\'' => {
                self.binary(start, true, byte.eq_ignore_ascii_case(&b'x'))?;
            }
            b'0' if matches!(self.byte(start + 1), b'x' | b'X' | b'b' | b'B') => {
                if !self.binary(
                    start,
                    false,
                    self.byte(start + 1).eq_ignore_ascii_case(&b'x'),
                )? {
                    self.pos = self.qualified_end(start);
                    self.normal(start, false);
                }
            }
            b'0'..=b'9' => self.number(start),
            b'.' if self.byte(start + 1).is_ascii_digit() => self.number(start),
            b'#' if !self.options.mode.postgres => {
                while self.pos < self.sql.len() && !matches!(self.byte(self.pos), b'\n' | b'\r')
                {
                    self.pos += 1;
                }
                if !self.options.format && self.brace_depth > 0 {
                    self.normal(start, false);
                } else {
                    self.skip_sql(start);
                }
            }
            b'-' if self.byte(start + 1) == b'-'
                && (self.options.mode.postgres
                    || matches!(self.byte(start + 2), b' ' | b'\t' | b'\n' | b'\r')) =>
            {
                self.pos += 2;
                while self.pos < self.sql.len() && !matches!(self.byte(self.pos), b'\n' | b'\r')
                {
                    self.pos += 1;
                }
                if !self.options.format && self.brace_depth > 0 {
                    self.normal(start, false);
                } else {
                    self.skip_sql(start);
                }
            }
            b'/' if self.byte(start + 1) == b'*' => {
                self.pos = self.comment_end(start)?;
                if (!self.options.mode.postgres && self.byte(start + 2) == b'!')
                    || !self.options.format && self.brace_depth > 0
                {
                    self.normal(start, false);
                } else {
                    self.skip_sql(start);
                    self.comment_separator();
                }
            }
            b'-' => {
                self.pos = self.skip_space(start + 1);
                if (self.byte(self.pos).is_ascii_digit()
                    && !matches!(self.byte(self.pos + 1), b'x' | b'X' | b'b' | b'B'))
                    || self.byte(self.pos) == b'.' && self.byte(self.pos + 1).is_ascii_digit()
                {
                    self.number(start);
                } else {
                    self.normal(start, false);
                }
            }
            b'?' => self.placeholder(start)?,
            b':' if self.byte(start + 1) == b':' => {
                self.pos += 2;
                self.normal(start, false);
            }
            b':' if self.byte(start + 1).is_ascii_alphanumeric()
                || self.byte(start + 1) >= 0x80 =>
            {
                self.placeholder(start)?;
            }
            b'@' => {
                self.pos += 1;
                if self.byte(self.pos) == b'@' {
                    self.pos += 1;
                }
                if matches!(self.byte(self.pos), b'\'' | b'"' | b'`') {
                    self.pos = quoted_end(
                        self.sql,
                        self.pos,
                        !self.options.mode.no_backslash_escapes,
                    )
                    .ok_or(start)?;
                } else {
                    while identifier(self.byte(self.pos)) || self.byte(self.pos) == b'.' {
                        self.pos += 1;
                    }
                }
                self.normal(start, true);
            }
            b';' => {
                self.pos += 1;
                if self.options.batch_statement {
                    self.skip_sql(start);
                    self.trim_output_space();
                } else {
                    self.normal(start, false);
                }
                return Ok(true);
            }
            b'\\' => {
                self.pos += 1;
                self.word(start)?;
            }
            byte if identifier(byte) => self.word(start)?,
            b'{' | b'}' => {
                self.brace_depth = if byte == b'{' {
                    self.brace_depth + 1
                } else {
                    self.brace_depth.saturating_sub(1)
                };
                self.pos += 1;
                self.normal(start, false);
            }
            b'!' | b'#' | b'%' | b'&' | b'(' | b')' | b'*' | b'+' | b',' | b'.' | b'/' | b':'
            | b'<' | b'=' | b'>' | b'[' | b']' | b'^' | b'`' | b'|' | b'~' => {
                self.pos += 1;
                self.normal(start, false);
            }
            _ => return Err(start),
        }
        Ok(false)
    }
}
