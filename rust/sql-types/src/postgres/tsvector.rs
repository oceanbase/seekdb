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

//! Lexemes are ordered by bytes. A position belongs to a lexeme at most
//! once and carries the strongest weight supplied for that position.
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt::{self, Write};

#[derive(Default)]
pub struct TsVector {
    words: BTreeMap<String, BTreeMap<u16, u8>>,
}

#[derive(Clone, Copy, Debug)]
pub enum VectorError {
    Syntax,
    Position,
    LongWord(usize),
    TooLarge(usize),
}

impl TsVector {
    const LAST: u16 = 16383;

    /// Append an occurrence in document order. PostgreSQL stores 14 bits
    /// per position and at most 256 distinct positions per lexeme.
    pub fn push(&mut self, word: String, position: usize) {
        let positions = self.words.entry(word).or_default();
        if positions.len() < 256 {
            positions.insert(position.clamp(1, usize::from(Self::LAST)) as u16, 0);
        }
    }

    pub fn parse(input: &str) -> Result<Self, VectorError> {
        let mut chars = input.chars().peekable();
        let mut vector = Self::default();
        loop {
            while chars.next_if(|ch| ch.is_whitespace()).is_some() {}
            let Some(&first) = chars.peek() else { break };
            let quoted = first == '\'';
            if quoted {
                chars.next();
            }
            let mut word = String::new();
            while let Some(&ch) = chars.peek() {
                if !quoted && (ch.is_whitespace() || ch == ':') {
                    break;
                }
                chars.next();
                if quoted && ch == '\'' {
                    if chars.next_if_eq(&'\'').is_none() {
                        if word.is_empty() {
                            return Err(VectorError::Syntax);
                        }
                        break;
                    }
                }
                if ch == '\\' {
                    word.push(chars.next().ok_or(VectorError::Syntax)?);
                } else {
                    word.push(ch);
                }
                if quoted && chars.peek().is_none() {
                    return Err(VectorError::Syntax);
                }
            }
            if word.is_empty()
                || (quoted
                    && chars
                        .peek()
                        .is_some_and(|c| !c.is_whitespace() && *c != ':'))
            {
                return Err(VectorError::Syntax);
            }
            if word.len() > 2047 {
                return Err(VectorError::LongWord(word.len()));
            }
            let positions = vector.words.entry(word).or_default();
            if chars.next_if_eq(&':').is_none() {
                continue;
            }
            loop {
                let mut pos = None;
                while let Some(digit) = chars.next_if(char::is_ascii_digit) {
                    let n: u16 = pos.unwrap_or(0);
                    pos = Some(
                        n.saturating_mul(10)
                            .saturating_add(digit as u16 - '0' as u16)
                            .min(Self::LAST),
                    );
                }
                let position = pos.ok_or(VectorError::Syntax)?;
                if position == 0 {
                    return Err(VectorError::Position);
                }
                let weight = match chars.peek().map(char::to_ascii_uppercase) {
                    Some('A' | '*') => 3,
                    Some('B') => 2,
                    Some('C') => 1,
                    Some('D') => 0,
                    Some(',') | None => 0,
                    Some(ch) if ch.is_whitespace() => 0,
                    _ => return Err(VectorError::Syntax),
                };
                chars.next_if(|ch| ch.is_ascii_alphabetic() || *ch == '*');
                let old = positions.entry(position).or_default();
                *old = (*old).max(weight);
                if positions.len() > 256 {
                    positions.pop_last();
                }
                if chars.next_if_eq(&',').is_none() {
                    if chars.peek().is_some_and(|c| !c.is_whitespace()) {
                        return Err(VectorError::Syntax);
                    }
                    break;
                }
            }
        }
        let bytes = vector.data_len();
        if bytes > 1048575 {
            return Err(VectorError::TooLarge(bytes));
        }
        Ok(vector)
    }

    pub fn data_len(&self) -> usize {
        self.words.iter().fold(0, |offset, (word, positions)| {
            let end = offset + word.len();
            if positions.is_empty() {
                end
            } else {
                end.next_multiple_of(2) + 2 + positions.len() * 2
            }
        })
    }

    fn sort_size(&self) -> usize {
        self.data_len() + 4 * self.words.len()
    }

    /// Ordered, self-delimiting representation of the SQL comparison below.
    /// Word bytes are ascending. Longer position lists and higher positions
    /// or weights come first, so these unsigned fields are complemented.
    pub fn append_key(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.sort_size() as u32).to_be_bytes());
        out.extend_from_slice(&(self.words.len() as u32).to_be_bytes());
        for (word, positions) in &self.words {
            out.push(u8::from(positions.is_empty()));
            for b in word.bytes() {
                out.push(b);
                if b == 0 { out.push(255); }
            }
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(&(!(positions.len() as u16)).to_be_bytes());
            for (&pos, &weight) in positions {
                out.extend_from_slice(&(!pos).to_be_bytes());
                out.push(!weight);
            }
        }
    }

    /// Consume a key and leave subsequent tuple components in the input.
    pub fn read_key(bytes: &mut &[u8]) -> Option<Self> {
        fn take<const N: usize>(bytes: &mut &[u8]) -> Option<[u8; N]> {
            let (head, rest) = bytes.split_first_chunk()?;
            *bytes = rest;
            Some(*head)
        }
        let size = u32::from_be_bytes(take(bytes)?) as usize;
        let count = u32::from_be_bytes(take(bytes)?) as usize;
        let mut vector = Self::default();
        for _ in 0..count {
            let empty = *bytes.split_off_first()?;
            let mut word = Vec::new();
            loop {
                let b = *bytes.split_off_first()?;
                if b == 0 {
                    match bytes.split_off_first()? {
                        0 => break,
                        255 => {}
                        _ => return None,
                    }
                }
                word.push(b);
                if word.len() > 2047 { return None; }
            }
            let word = String::from_utf8(word).ok()?;
            if word.is_empty() || vector.words.last_key_value().is_some_and(|(w, _)| *w >= word) {
                return None;
            }
            let len = !u16::from_be_bytes(take(bytes)?);
            if len > 256 || empty != u8::from(len == 0) { return None; }
            let mut positions = BTreeMap::new();
            for _ in 0..len {
                let position = !u16::from_be_bytes(take(bytes)?);
                let weight = !*bytes.split_off_first()?;
                if position == 0 || position > Self::LAST || weight > 3
                    || positions.last_key_value().is_some_and(|(&pos, _)| pos >= position) {
                    return None;
                }
                positions.insert(position, weight);
            }
            vector.words.insert(word, positions);
        }
        (size == vector.sort_size() && vector.data_len() <= 1048575).then_some(vector)
    }

    /// PostgreSQL compares the native varlena length before the entries.
    pub fn compare(&self, other: &Self) -> Ordering {
        self.sort_size()
            .cmp(&other.sort_size())
            .then(self.words.len().cmp(&other.words.len()))
            .then_with(|| {
                for ((a, x), (b, y)) in self.words.iter().zip(&other.words) {
                    let order = x
                        .is_empty()
                        .cmp(&y.is_empty())
                        .then_with(|| a.cmp(b))
                        .then(y.len().cmp(&x.len()))
                        .then_with(|| y.iter().cmp(x.iter()));
                    if order != Ordering::Equal {
                        return order;
                    }
                }
                Ordering::Equal
            })
    }
}

impl fmt::Display for TsVector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, (word, positions)) in self.words.iter().enumerate() {
            if i > 0 {
                f.write_char(' ')?;
            }
            f.write_char('\'')?;
            for c in word.chars() {
                if matches!(c, '\'' | '\\') {
                    f.write_char(c)?;
                }
                f.write_char(c)?;
            }
            f.write_char('\'')?;
            for (j, (position, weight)) in positions.iter().enumerate() {
                f.write_char(if j == 0 { ':' } else { ',' })?;
                write!(f, "{position}{}", ["", "C", "B", "A"][*weight as usize])?;
            }
        }
        Ok(())
    }
}
