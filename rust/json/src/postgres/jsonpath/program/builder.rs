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

//! PEG reductions append directly to the stored image. A handle describes
//! the expression at the tail. No pointers survive the grammar action.
use super::{step, tag, IDS, LAX, METHODS, OPERATORS, REGEX, VERSION};
use crate::postgres::jsonpath::{ParseError, Result};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Value,
    Number,
    String,
    Variable,
    Predicate,
}

#[derive(Clone, Copy)]
pub(crate) struct Handle {
    start: usize,
    kind: Kind,
}

impl Handle {
    pub fn predicate(self) -> bool {
        self.kind == Kind::Predicate
    }

    pub fn is_string_or_variable(self) -> bool {
        matches!(self.kind, Kind::String | Kind::Variable)
    }
}

pub(crate) struct Builder(Vec<u8>);

pub(crate) struct Checkpoint {
    start: usize,
    flags: u8,
}

impl Builder {
    const HEADER_LEN: usize = 2 + size_of::<u32>();

    pub fn new(len: usize) -> Self {
        let mut bytes = Vec::with_capacity(len.saturating_mul(2).clamp(32, 4096));
        bytes.extend([VERSION, 0]);
        bytes.resize(Self::HEADER_LEN, 0);
        Self(bytes)
    }

    pub fn finish(mut self, lax: bool) -> Result<Vec<u8>> {
        // Lengths are written as low words. Refuse the whole image if a
        // length could have overflowed before exposing it to any reader.
        if self.0.len() > u32::MAX as usize {
            return Err(ParseError::Depth);
        }
        let len = (self.0.len() - Self::HEADER_LEN) as u32;
        self.0[2..Self::HEADER_LEN].copy_from_slice(&len.to_le_bytes());
        if lax {
            self.0[1] |= LAX;
        }
        Ok(self.0)
    }

    fn word(&mut self, value: usize) {
        self.0.extend_from_slice(&(value as u32).to_le_bytes());
    }

    fn string(&mut self, value: &str) {
        self.word(value.len());
        self.0.extend_from_slice(value.as_bytes());
    }

    fn code(&mut self, table: &[&str], value: &str) {
        let index = table
            .iter()
            .position(|name| *name == value)
            .expect("grammar opcode");
        self.0.push(index as u8);
    }

    fn emit(&mut self, start: usize, opcode: u8, kind: Kind) -> Handle {
        self.0.push(opcode);
        Handle { start, kind }
    }

    pub fn pos(&self) -> usize {
        self.0.len()
    }

    pub fn root(&mut self, name: Option<String>) -> Handle {
        let start = self.pos();
        if let Some(name) = name {
            self.0.extend_from_slice(name.as_bytes());
            self.emit(start, tag::VARIABLE, Kind::Variable)
        } else {
            self.emit(start, tag::ROOT, Kind::Value)
        }
    }

    pub fn current(&mut self) -> Handle {
        self.emit(self.pos(), tag::CURRENT, Kind::Value)
    }

    pub fn last(&mut self) -> Handle {
        self.emit(self.pos(), tag::LAST, Kind::Value)
    }

    pub fn literal(&mut self, s: &str) -> Handle {
        let kind = match s.as_bytes().first() {
            Some(b'"') => Kind::String,
            Some(b'0'..=b'9' | b'-') => Kind::Number,
            _ => Kind::Value,
        };
        let start = self.pos();
        self.0.extend_from_slice(s.as_bytes());
        self.emit(start, tag::LITERAL, kind)
    }

    pub fn unary(&mut self, op: &str, arg: Handle) -> Handle {
        if arg.kind == Kind::Number && matches!(op, "+" | "-") {
            if op == "-" {
                let end = self.pos() - 1;
                if self.0[arg.start] == b'-' {
                    self.0.remove(arg.start);
                } else if self.0[arg.start..end]
                    .iter()
                    .any(|b| matches!(b, b'1'..=b'9'))
                {
                    self.0.insert(arg.start, b'-');
                }
            }
            return arg;
        }
        self.code(OPERATORS, op);
        let kind = if matches!(op, "+" | "-") {
            Kind::Value
        } else {
            Kind::Predicate
        };
        self.emit(arg.start, tag::UNARY, kind)
    }

    pub fn binary(&mut self, op: &str, left: Handle, right: Handle) -> Handle {
        self.word(right.start - left.start);
        self.code(OPERATORS, op);
        let kind = if matches!(op, "+" | "-" | "*" | "/" | "%") {
            Kind::Value
        } else {
            Kind::Predicate
        };
        self.emit(left.start, tag::BINARY, kind)
    }

    pub fn regex(&mut self, arg: Handle, pattern: &str, flags: &str) -> Handle {
        self.0[1] |= REGEX;
        let len = self.pos() - arg.start;
        self.string(pattern);
        self.0.extend_from_slice(flags.as_bytes());
        self.word(len);
        self.emit(arg.start, tag::MATCH, Kind::Predicate)
    }

    pub fn chain(&mut self, base: Handle, steps: usize) -> Handle {
        if self.pos() == steps {
            return base;
        }
        self.word(steps - base.start);
        self.emit(base.start, tag::CHAIN, Kind::Value)
    }

    pub fn begin(&mut self) -> usize {
        let mark = self.pos();
        self.word(0);
        mark
    }

    pub fn end(&mut self, mark: usize) {
        let len = (self.pos() - mark - 4) as u32;
        self.0[mark..mark + 4].copy_from_slice(&len.to_le_bytes());
    }

    // A failed optional step may have emitted nested expressions. Undo
    // both the bytes and the flags they set before PEG resumes.
    pub fn begin_step(&mut self) -> Checkpoint {
        Checkpoint {
            start: self.begin(),
            flags: self.0[1],
        }
    }

    pub fn finish_step(
        &mut self,
        mark: Checkpoint,
        matched: bool,
    ) -> std::result::Result<(), &'static str> {
        if matched {
            self.end(mark.start);
            Ok(())
        } else {
            self.0.truncate(mark.start);
            self.0[1] = mark.flags;
            Err("step")
        }
    }

    pub fn field(&mut self, key: &str) {
        self.0.push(step::FIELD);
        self.string(key);
    }

    pub fn fields(&mut self) {
        self.0.push(step::FIELDS);
    }

    pub fn elements(&mut self) {
        self.0.push(step::ELEMENTS);
    }

    pub fn descend(&mut self, lo: u32, hi: u32) {
        self.0.push(step::DESCEND);
        self.0.extend_from_slice(&lo.to_le_bytes());
        self.0.extend_from_slice(&hi.to_le_bytes());
    }

    pub fn index(&mut self) {
        self.0.push(step::INDEX);
    }

    pub fn filter(&mut self) {
        self.0.push(step::FILTER);
    }

    pub fn method(&mut self, name: &str, args: &[String]) {
        if name == "keyvalue" {
            self.0[1] |= IDS;
        }
        self.0.push(step::METHOD);
        self.code(METHODS, name);
        for s in args {
            self.string(s);
        }
    }
}
