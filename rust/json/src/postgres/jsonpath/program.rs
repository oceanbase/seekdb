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

//! Postorder program. The last byte of each expression is its opcode.
//! A split point before a binary or chain opcode separates its operands.
//! Steps and ranges are length-prefixed for forward iteration.
use crate::postgres::Error;

type Result<T> = std::result::Result<T, Error>;
const VERSION: u8 = 3;
const LAX: u8 = 1;
const IDS: u8 = 2;
const REGEX: u8 = 4;

mod tag {
    pub(super) const ROOT: u8 = 0;
    pub(super) const CURRENT: u8 = 1;
    pub(super) const LAST: u8 = 2;
    pub(super) const VARIABLE: u8 = 3;
    pub(super) const LITERAL: u8 = 4;
    pub(super) const CHAIN: u8 = 5;
    pub(super) const UNARY: u8 = 6;
    pub(super) const BINARY: u8 = 7;
    pub(super) const MATCH: u8 = 8;
}
mod step {
    pub(super) const FIELD: u8 = 0;
    pub(super) const FIELDS: u8 = 1;
    pub(super) const ELEMENTS: u8 = 2;
    pub(super) const DESCEND: u8 = 3;
    pub(super) const INDEX: u8 = 4;
    pub(super) const FILTER: u8 = 5;
    pub(super) const METHOD: u8 = 6;
}
mod builder;
pub(super) use builder::{Builder, Handle};

// These tables define stored ordinals. Append new names, never reorder.
const OPERATORS: &[&str] = &[
    "+",
    "-",
    "*",
    "/",
    "%",
    "==",
    "!=",
    "<",
    ">",
    "<=",
    ">=",
    "&&",
    "||",
    "starts with",
    "!",
    "is unknown",
    "exists",
];
pub(super) const METHODS: &[&str] = &[
    "type",
    "size",
    "abs",
    "floor",
    "ceiling",
    "double",
    "integer",
    "bigint",
    "boolean",
    "number",
    "decimal",
    "string",
    "keyvalue",
    "lower",
    "upper",
    "initcap",
    "replace",
    "split_part",
    "ltrim",
    "rtrim",
    "btrim",
    "datetime",
    "date",
    "time",
    "time_tz",
    "timestamp",
    "timestamp_tz",
];

#[derive(Clone, Copy)]
pub struct Program<'a> {
    pub lax: bool,
    pub needs_ids: bool,
    pub has_regex: bool,
    pub expr: Node<'a>,
}

#[derive(Clone, Copy)]
pub struct Node<'a>(&'a [u8]);
#[derive(Clone, Copy)]
pub struct Steps<'a>(&'a [u8]);
/// A suffix of the current chain, relative to the original program.
#[derive(Clone, Copy)]
pub struct StepPosition {
    start: usize,
    end: usize,
}

impl StepPosition {
    pub fn resume(self, program: &[u8]) -> Result<Steps<'_>> {
        Ok(Steps(
            program.get(self.start..self.end).ok_or(Error::Syntax)?,
        ))
    }
}

#[derive(Clone, Copy)]
pub struct Ranges<'a>(&'a [u8]);

/// Unconsumed subscripts in a comma-separated array accessor.
#[derive(Clone, Copy)]
pub struct RangePosition {
    start: usize,
    end: usize,
}

impl RangePosition {
    pub fn resume(self, program: &[u8]) -> Result<Ranges<'_>> {
        Ok(Ranges(
            program.get(self.start..self.end).ok_or(Error::Syntax)?,
        ))
    }
}

impl Ranges<'_> {
    pub fn position(self, program: &[u8]) -> Result<Option<RangePosition>> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let span = program.subslice_range(self.0).ok_or(Error::Syntax)?;
        Ok(Some(RangePosition {
            start: span.start,
            end: span.end,
        }))
    }
}

pub enum Op<'a> {
    Root,
    Current,
    Last,
    Variable(&'a str),
    Literal(&'a str),
    Chain(Node<'a>, Steps<'a>),
    Unary(&'static str, Node<'a>),
    Binary(&'static str, Node<'a>, Node<'a>),
    Regex(Node<'a>, &'a str, &'a str),
}

pub enum Access<'a> {
    Field(&'a str),
    Fields,
    Elements,
    Descend(u32, u32),
    Index(Ranges<'a>),
    Filter(Node<'a>),
    Method(&'static str, Arguments<'a>),
}

/// Methods accept at most two arguments. Borrow both from the program,
/// including for a method invoked once per array element.
pub struct Arguments<'a> {
    values: [&'a str; 2],
    count: usize,
}

impl<'a> Arguments<'a> {
    pub fn as_slice(&self) -> &[&'a str] {
        &self.values[..self.count]
    }
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn byte(&mut self) -> Result<u8> {
        let (&b, rest) = self.0.split_first().ok_or(Error::Syntax)?;
        self.0 = rest;
        Ok(b)
    }
    fn name(&mut self, names: &[&'static str]) -> Result<&'static str> {
        names
            .get(self.byte()? as usize)
            .copied()
            .ok_or(Error::Syntax)
    }
    fn word(&mut self) -> Result<u32> {
        let (n, rest) = self.0.split_first_chunk().ok_or(Error::Syntax)?;
        self.0 = rest;
        Ok(u32::from_le_bytes(*n))
    }
    fn block(&mut self) -> Result<&'a [u8]> {
        let len = self.word()? as usize;
        let (data, rest) = self.0.split_at_checked(len).ok_or(Error::Syntax)?;
        self.0 = rest;
        Ok(data)
    }
    fn string(&mut self) -> Result<&'a str> {
        std::str::from_utf8(self.block()?).map_err(|_| Error::Syntax)
    }
}

impl<'a> Program<'a> {
    pub fn read(bytes: &'a [u8]) -> Result<Self> {
        let [VERSION, flags, rest @ ..] = bytes else {
            return Err(Error::Syntax);
        };
        // A prefix of a postorder program can itself be a legal program.
        // Check the root block before exposing any executable expression.
        let mut reader = Reader(rest);
        let expr = reader.block()?;
        if expr.is_empty() || !reader.0.is_empty() || flags & !(LAX | IDS | REGEX) != 0 {
            return Err(Error::Syntax);
        }
        Ok(Self {
            lax: flags & LAX != 0,
            needs_ids: flags & IDS != 0,
            has_regex: flags & REGEX != 0,
            expr: Node(expr),
        })
    }
}

fn split(data: &[u8]) -> Result<(&[u8], &[u8])> {
    let (payload, n) = data.split_last_chunk().ok_or(Error::Syntax)?;
    payload
        .split_at_checked(u32::from_le_bytes(*n) as usize)
        .ok_or(Error::Syntax)
}

impl<'a> Node<'a> {
    pub fn read(self) -> Result<Op<'a>> {
        let (&opcode, data) = self.0.split_last().ok_or(Error::Syntax)?;
        let text = || std::str::from_utf8(data).map_err(|_| Error::Syntax);
        Ok(match opcode {
            tag::ROOT if data.is_empty() => Op::Root,
            tag::CURRENT if data.is_empty() => Op::Current,
            tag::LAST if data.is_empty() => Op::Last,
            tag::VARIABLE => Op::Variable(text()?),
            tag::LITERAL => Op::Literal(text()?),
            tag::CHAIN => {
                let (base, steps) = split(data)?;
                Op::Chain(Node(base), Steps(steps))
            }
            tag::UNARY | tag::BINARY => {
                let (&code, args) = data.split_last().ok_or(Error::Syntax)?;
                let op = *OPERATORS.get(code as usize).ok_or(Error::Syntax)?;
                if opcode == tag::UNARY {
                    Op::Unary(op, Node(args))
                } else {
                    let (left, right) = split(args)?;
                    Op::Binary(op, Node(left), Node(right))
                }
            }
            tag::MATCH => {
                let (arg, strings) = split(data)?;
                let mut r = Reader(strings);
                let pattern = r.string()?;
                let flags = std::str::from_utf8(r.0).map_err(|_| Error::Syntax)?;
                Op::Regex(Node(arg), pattern, flags)
            }
            _ => return Err(Error::Syntax),
        })
    }
}

impl<'a> Steps<'a> {
    pub fn position(self, program: &[u8]) -> Result<StepPosition> {
        let span = program.subslice_range(self.0).ok_or(Error::Syntax)?;
        Ok(StepPosition {
            start: span.start,
            end: span.end,
        })
    }

    pub fn split_first(self) -> Result<Option<(Access<'a>, Self)>> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let mut input = Reader(self.0);
        let mut r = Reader(input.block()?);
        let step = match r.byte()? {
            step::FIELD => Access::Field(r.string()?),
            step::FIELDS => Access::Fields,
            step::ELEMENTS => Access::Elements,
            step::DESCEND => Access::Descend(r.word()?, r.word()?),
            step::INDEX => Access::Index(Ranges(r.0)),
            step::FILTER => Access::Filter(Node(r.0)),
            step::METHOD => {
                let method = r.name(METHODS)?;
                let mut args = Arguments {
                    values: [""; 2],
                    count: 0,
                };
                while !r.0.is_empty() {
                    if args.count == 2 {
                        return Err(Error::Syntax);
                    }
                    args.values[args.count] = r.string()?;
                    args.count += 1;
                }
                if matches!(method, "replace" | "split_part") && args.count != 2 {
                    return Err(Error::Syntax);
                }
                Access::Method(method, args)
            }
            _ => return Err(Error::Syntax),
        };
        Ok(Some((step, Self(input.0))))
    }
}

impl<'a> Iterator for Ranges<'a> {
    type Item = Result<(Node<'a>, Option<Node<'a>>)>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        let mut r = Reader(std::mem::take(&mut self.0));
        Some((|| {
            let lo = Node(r.block()?);
            let hi = r.block()?;
            self.0 = r.0;
            Ok((lo, (!hi.is_empty()).then_some(Node(hi))))
        })())
    }
}
