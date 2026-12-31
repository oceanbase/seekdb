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

//! Versioned path program. Subexpressions and steps are length-delimited so
//! branches and ranges can be skipped without walking their descendants.
//! All offsets are relative, little-endian and independent of Rust layouts.
use super::{Expr, Path, Step};
use crate::postgres::Error;

type Result<T> = std::result::Result<T, Error>;
const VERSION: u8 = 1;
const LAX: u8 = 1;
const IDS: u8 = 2;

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

pub fn encode(path: &Path) -> Result<Vec<u8>> {
    let flags = u8::from(path.lax) | (u8::from(path.needs_ids) << 1);
    let mut writer = Writer(vec![VERSION, flags]);
    writer.expr(&path.expr)?;
    Ok(writer.0)
}

struct Writer(Vec<u8>);

impl Writer {
    fn code(&mut self, names: &[&str], name: &str) -> Result<()> {
        let index = names.iter().position(|s| *s == name).ok_or(Error::Syntax)?;
        self.0.push(index as u8);
        Ok(())
    }

    fn string(&mut self, s: &str) -> Result<()> {
        let len = u32::try_from(s.len()).map_err(|_| Error::NumberRange)?;
        self.0.extend_from_slice(&len.to_le_bytes());
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }

    fn block(&mut self, write: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let start = self.0.len();
        self.0.extend_from_slice(&[0; 4]);
        write(self)?;
        let len = u32::try_from(self.0.len() - start - 4).map_err(|_| Error::NumberRange)?;
        self.0[start..start + 4].copy_from_slice(&len.to_le_bytes());
        Ok(())
    }

    fn expr(&mut self, expr: &Expr) -> Result<()> {
        match expr {
            Expr::Root => self.0.push(0),
            Expr::Current => self.0.push(1),
            Expr::Last => self.0.push(2),
            Expr::Variable(name) => {
                self.0.push(3);
                self.string(name)?;
            }
            Expr::Literal(value) => {
                self.0.push(4);
                self.string(value)?;
            }
            Expr::Chain(base, steps) => {
                self.0.push(5);
                self.block(|out| out.expr(base))?;
                for step in steps {
                    self.block(|out| out.step(step))?;
                }
            }
            Expr::Unary(op, arg) => {
                self.0.push(6);
                self.code(OPERATORS, op)?;
                self.expr(arg)?;
            }
            Expr::Binary(op, left, right) => {
                self.0.push(7);
                self.code(OPERATORS, op)?;
                self.block(|out| out.expr(left))?;
                self.expr(right)?;
            }
            Expr::Regex(arg, pattern, flags) => {
                self.0.push(8);
                self.string(pattern)?;
                self.string(flags)?;
                self.expr(arg)?;
            }
        }
        Ok(())
    }

    fn step(&mut self, step: &Step) -> Result<()> {
        match step {
            Step::Field(key) => {
                self.0.push(0);
                self.string(key)?;
            }
            Step::Fields => self.0.push(1),
            Step::Elements => self.0.push(2),
            Step::Descend(lo, hi) => {
                self.0.push(3);
                self.0.extend_from_slice(&lo.to_le_bytes());
                self.0.extend_from_slice(&hi.to_le_bytes());
            }
            Step::Index(ranges) => {
                self.0.push(4);
                for (lo, hi) in ranges {
                    self.block(|out| out.expr(lo))?;
                    self.block(|out| {
                        if let Some(end) = hi {
                            out.expr(end)
                        } else {
                            Ok(())
                        }
                    })?;
                }
            }
            Step::Filter(test) => {
                self.0.push(5);
                self.expr(test)?;
            }
            Step::Method(name, args) => {
                self.0.push(6);
                self.code(METHODS, name)?;
                for s in args {
                    self.string(s)?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub struct Program<'a> {
    pub lax: bool,
    pub needs_ids: bool,
    pub expr: Node<'a>,
}

#[derive(Clone, Copy)]
pub struct Node<'a>(&'a [u8]);
#[derive(Clone, Copy)]
pub struct Steps<'a>(&'a [u8]);
#[derive(Clone, Copy)]
pub struct Ranges<'a>(&'a [u8]);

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
        let [VERSION, flags, _, ..] = bytes else {
            return Err(Error::Syntax);
        };
        if flags & !(LAX | IDS) != 0 {
            return Err(Error::Syntax);
        }
        Ok(Self {
            lax: flags & LAX != 0,
            needs_ids: flags & IDS != 0,
            expr: Node(&bytes[2..]),
        })
    }

    /// Only SQL text output needs an owned tree for the canonical renderer.
    pub fn text(self) -> Result<String> {
        Ok(Path {
            lax: self.lax,
            needs_ids: self.needs_ids,
            expr: self.expr.materialize(0)?,
        }
        .to_string())
    }
}

impl<'a> Node<'a> {
    pub fn read(self) -> Result<Op<'a>> {
        let mut r = Reader(self.0);
        Ok(match r.byte()? {
            0 => Op::Root,
            1 => Op::Current,
            2 => Op::Last,
            3 => Op::Variable(r.string()?),
            4 => Op::Literal(r.string()?),
            5 => Op::Chain(Node(r.block()?), Steps(r.0)),
            6 => Op::Unary(r.name(OPERATORS)?, Node(r.0)),
            7 => Op::Binary(r.name(OPERATORS)?, Node(r.block()?), Node(r.0)),
            8 => {
                let pattern = r.string()?;
                let flags = r.string()?;
                Op::Regex(Node(r.0), pattern, flags)
            }
            _ => return Err(Error::Syntax),
        })
    }

    fn materialize(self, depth: usize) -> Result<Expr> {
        if depth > 384 {
            return Err(Error::Depth);
        }
        let child = |n: Node<'a>| n.materialize(depth + 1);
        Ok(match self.read()? {
            Op::Root => Expr::Root,
            Op::Current => Expr::Current,
            Op::Last => Expr::Last,
            Op::Literal(s) => Expr::Literal(s.into()),
            Op::Variable(s) => Expr::Variable(s.into()),
            Op::Unary(op, arg) => Expr::Unary(op, Box::new(child(arg)?)),
            Op::Binary(op, l, r) => Expr::Binary(op, Box::new(child(l)?), Box::new(child(r)?)),
            Op::Regex(arg, s, f) => Expr::Regex(Box::new(child(arg)?), s.into(), f.into()),
            Op::Chain(base, mut steps) => {
                let mut items = Vec::new();
                while let Some((step, tail)) = steps.split_first()? {
                    items.push(match step {
                        Access::Field(k) => Step::Field(k.into()),
                        Access::Fields => Step::Fields,
                        Access::Elements => Step::Elements,
                        Access::Descend(a, b) => Step::Descend(a, b),
                        Access::Method(name, args) => Step::Method(
                            name,
                            args.as_slice().iter().map(|s| (*s).to_owned()).collect(),
                        ),
                        Access::Filter(n) => Step::Filter(child(n)?),
                        Access::Index(ranges) => {
                            let mut pairs = Vec::new();
                            for pair in ranges {
                                let (a, b) = pair?;
                                pairs.push((child(a)?, b.map(child).transpose()?));
                            }
                            Step::Index(pairs)
                        }
                    });
                    steps = tail;
                }
                Expr::Chain(Box::new(child(base)?), items)
            }
        })
    }
}

impl<'a> Steps<'a> {
    pub fn split_first(self) -> Result<Option<(Access<'a>, Self)>> {
        if self.0.is_empty() {
            return Ok(None);
        }
        let mut input = Reader(self.0);
        let mut r = Reader(input.block()?);
        let step = match r.byte()? {
            0 => Access::Field(r.string()?),
            1 => Access::Fields,
            2 => Access::Elements,
            3 => Access::Descend(r.word()?, r.word()?),
            4 => Access::Index(Ranges(r.0)),
            5 => Access::Filter(Node(r.0)),
            6 => {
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
